use crate::types::{AgentEvent, AgentEventEnvelope};
use crate::{lock, state::CancelToken};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, LazyLock, Mutex, OnceLock};
use std::time::{Duration, SystemTime};
use std::{collections::VecDeque, ffi::OsString, fs, io};
use tokio::fs as tfs;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::time::{sleep, timeout, Instant};
const TERMINATION_GRACE: Duration = Duration::from_millis(250);
const EXIT_SPAWN_WAIT: Duration = TERMINATION_GRACE;
pub const LEFT_BEHIND_GRACE: Duration = Duration::from_millis(50);
const GROUP_EXIT_POLL: Duration = Duration::from_millis(2);
const OUTPUT_DRAIN_GRACE: Duration = Duration::from_secs(1);
pub const CANCEL_SETTLE: Duration = TERMINATION_GRACE
    .saturating_mul(4)
    .saturating_add(OUTPUT_DRAIN_GRACE);
pub(crate) const SPAM_CHUNK_BYTES: usize = 1024;
const SPAM_WINDOW_CHUNKS: usize = 32;
pub(crate) const SPAM_MIN_BYTES: u64 = 4 * 1024 * 1024;
const RECORD_CUT_BYTES: u64 = 4096;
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
    fn drop(&mut self) {
        TEST_SECOND.with(|cell| cell.set(self.0));
    }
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
pub(crate) enum StdinMode {
    Null,
    Bytes(Vec<u8>),
}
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
pub enum IdleWatch {
    Off,
    AfterIdle(Duration),
    AfterMemoryKill,
    AfterMemoryKillOrIdle(Duration),
}
pub(crate) enum Termination {
    Exited(ExitStatus),
    Cancelled,
    TimedOut,
    Stuck {
        idle: Duration,
        running: Vec<String>,
        after_memory_kill: bool,
    },
}
#[derive(Default)]
pub(crate) struct CapturedStream {
    pub total_bytes: u64,
    pub head: Vec<u8>,
    pub tail: Vec<u8>,
}
impl CapturedStream {
    pub(crate) fn rendered_bytes(&self) -> Vec<u8> {
        let total = usize::try_from(self.total_bytes).unwrap_or(usize::MAX);
        let (h, t) = (self.head.as_slice(), self.tail.as_slice());
        let retained = h.len().saturating_add(t.len());
        if total <= retained {
            if total <= h.len() {
                return h[..total].to_vec();
            }
            if total <= t.len() {
                return t[t.len() - total..].to_vec();
            }
            return [h, &t[retained - total..]].concat();
        }
        match (h.is_empty(), t.is_empty()) {
            (true, _) => t.to_vec(),
            (_, true) => h.to_vec(),
            _ => [h, b"\n[openmax: output truncated]\n", t].concat(),
        }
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
    pub oom_kills_after: Option<u64>,
    pub silent_before_timeout: Option<Duration>,
    pub had_output: bool,
    pub spam_loop: Option<(u64, String)>,
    pub elapsed: Duration,
    pub peak_rss_bytes: Option<u64>,
    #[cfg(test)]
    pub proc_walked: bool,
}
#[derive(Debug, Default)]
pub(crate) struct LeftRunning {
    pub stopped: Vec<String>,
    pub detached: Vec<String>,
}
#[derive(Debug)]
pub(crate) enum ProcessError {
    Spawn(io::Error),
    Wait(io::Error),
}
impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (k, e) = match self {
            Self::Spawn(e) => ("spawn", e),
            Self::Wait(e) => ("supervise", e),
        };
        write!(f, "failed to {k} process: {e}")
    }
}
impl std::error::Error for ProcessError {}
#[derive(Default)]
struct StreamCapture {
    stream: CapturedStream,
    tail_pos: usize,
    redraws: Option<(Redraws, Vec<u8>)>,
    prefix: Vec<u8>,
    spill: (Option<PathBuf>, Option<tfs::File>, usize, u64, bool),
    capture: CaptureSpec,
    name: &'static str,
}
impl StreamCapture {
    fn new(capture: CaptureSpec, name: &'static str) -> Self {
        let (no_spill, redraws) = (
            capture.spill_dir.is_none(),
            capture.redraws.then(Default::default),
        );
        Self {
            redraws,
            spill: (None, None, 0, 0, no_spill),
            capture,
            name,
            ..Default::default()
        }
    }
    async fn push(&mut self, chunk: &[u8]) {
        let Some((mut r, mut shown)) = self.redraws.take() else {
            return self.keep(chunk).await;
        };
        shown.clear();
        r.push(chunk, &mut shown);
        self.keep(&shown).await;
        self.redraws = Some((r, shown));
    }
    async fn keep(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        let (s, c) = (&mut self.stream, &self.capture);
        s.total_bytes = s.total_bytes.saturating_add(chunk.len() as u64);
        let h_rem = c.head_bytes.saturating_sub(s.head.len());
        if h_rem > 0 {
            s.head.extend_from_slice(&chunk[..chunk.len().min(h_rem)]);
        }
        let lim = c.tail_bytes;
        if lim > 0 {
            let take = &chunk[chunk.len().saturating_sub(lim)..];
            let fit = take.len().min(lim - s.tail.len());
            s.tail.extend_from_slice(&take[..fit]);
            let rem = &take[fit..];
            if !rem.is_empty() {
                let n = (lim - self.tail_pos).min(rem.len());
                s.tail[self.tail_pos..self.tail_pos + n].copy_from_slice(&rem[..n]);
                s.tail[..rem.len() - n].copy_from_slice(&rem[n..]);
                self.tail_pos = (self.tail_pos + rem.len()) % lim;
            }
        }
        if self.spill.4 {
            return;
        }
        let thresh = c.head_bytes.saturating_add(lim);
        if self.spill.1.is_none() {
            let avail = thresh.saturating_sub(self.prefix.len());
            if avail > 0 {
                self.prefix
                    .extend_from_slice(&chunk[..chunk.len().min(avail)]);
            }
            if s.total_bytes <= thresh as u64 {
                return;
            }
        }
        let prev = s.total_bytes.saturating_sub(chunk.len() as u64) as usize;
        let tail = chunk
            .get(self.prefix.len().saturating_sub(prev)..)
            .unwrap_or(&[]);
        let mut pre = Vec::new();
        if self.spill.1.is_none() {
            let Some(dir) = self.capture.spill_dir.as_ref() else {
                self.spill.4 = true;
                return;
            };
            let path = dir.join(format!(
                ".openmax-{}-{}.tmp",
                self.name,
                uuid::Uuid::new_v4()
            ));
            let f = if create_private_dir(dir).await.is_ok() {
                create_private_file(&path).await.ok()
            } else {
                None
            };
            let Some(file) = f else {
                self.spill.4 = true;
                return;
            };
            (self.spill.0, self.spill.1, pre) =
                (Some(path), Some(file), std::mem::take(&mut self.prefix));
        }
        for b in [pre.as_slice(), tail] {
            if b.is_empty() {
                continue;
            }
            let kept = b.len().min(
                self.capture
                    .spill_bytes_per_stream
                    .saturating_sub(self.spill.2),
            );
            if kept > 0 {
                let Some(f) = self.spill.1.as_mut() else {
                    return;
                };
                if f.write_all(&b[..kept]).await.is_err() {
                    self.spill.1 = None;
                    if let Some(p) = self.spill.0.take() {
                        let _ = tfs::remove_file(p).await;
                    }
                    self.spill.4 = true;
                    return;
                }
                self.spill.2 += kept;
            }
            self.spill.3 = self.spill.3.saturating_add((b.len() - kept) as u64);
        }
    }
    async fn finish(mut self) -> io::Result<FinishedStream> {
        if let Some((r, _)) = self.redraws.take() {
            self.keep(&r.finish()).await;
        }
        if self.tail_pos != 0 {
            self.stream.tail.rotate_left(self.tail_pos);
        }
        if let Some(mut f) = self.spill.1.take() {
            if self.spill.3 > 0 {
                let n = format!(
                    "\n[openmax: {} bytes omitted from {} output log]\n",
                    self.spill.3, self.name
                );
                let _ = f.write_all(n.as_bytes()).await;
            }
            let _ = f.flush().await;
        }
        Ok((self.stream, self.spill.0, self.spill.3 > 0))
    }
}
type FinishedStream = (CapturedStream, Option<PathBuf>, bool);
#[derive(Default)]
pub(crate) struct Redraws {
    line: Vec<u8>,
    returned: bool,
    passing: bool,
}
impl Redraws {
    pub(crate) fn push(&mut self, mut rest: &[u8], out: &mut Vec<u8>) {
        if !self.returned && memchr::memchr(b'\r', rest).is_none() {
            if let Some(end) = memchr::memrchr(b'\n', rest) {
                out.append(&mut self.line);
                out.extend_from_slice(&rest[..=end]);
                (self.passing, rest) = (false, &rest[end + 1..]);
            }
            return self.text(rest, out);
        }
        let mut start = 0;
        for (at, &b) in rest.iter().enumerate() {
            if b != b'\r' && b != b'\n' {
                continue;
            }
            self.text(&rest[start..at], out);
            if b == b'\n' {
                out.append(&mut self.line);
                if std::mem::take(&mut self.returned) {
                    out.push(b'\r');
                }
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
        if text.is_empty() {
            return;
        }
        if std::mem::take(&mut self.returned) {
            self.line.clear();
            if std::mem::take(&mut self.passing) {
                out.push(b'\r');
            }
        }
        if self.passing || self.line.len() + text.len() > 8 * 1024 {
            out.append(&mut self.line);
            out.extend_from_slice(text);
            self.passing = true;
        } else {
            self.line.extend_from_slice(text);
        }
    }
    pub(crate) fn finish(self) -> Vec<u8> {
        self.line
    }
}
pub(crate) struct Progress {
    pub(crate) events: tokio::sync::mpsc::UnboundedSender<AgentEventEnvelope>,
    pub(crate) ids: (String, String),
    pub(crate) found: Vec<(String, String)>,
    pub(crate) seen: Mutex<(Option<Instant>, u64, String, bool)>,
}
impl Progress {
    pub(crate) fn saw(&self, chunk: &[u8], mid: &mut bool, closed: bool) -> Option<Instant> {
        let mut seen = lock(&self.seen);
        let (sent, lines, last, grew) = &mut *seen;
        *lines += memchr::memchr_iter(b'\n', chunk).count() as u64;
        if let Some(end) = memchr::memrchr2(b'\n', b'\r', chunk) {
            let skip = if std::mem::replace(mid, end + 1 < chunk.len()) {
                memchr::memchr2(b'\n', b'\r', &chunk[..end]).map_or(end, |p| p + 1)
            } else {
                0
            };
            *grew = true;
            if let Some(t) = chunk[skip..end]
                .rsplit(|&b| matches!(b, b'\n' | b'\r'))
                .find_map(|s| {
                    let t = String::from_utf8_lossy(s.trim_ascii());
                    let bad = self
                        .found
                        .iter()
                        .filter(|(_, v)| v.trim().len() >= 12)
                        .flat_map(|(_, v)| v.split(['\n', '\r']).map(str::trim))
                        .any(|p| {
                            !p.is_empty() && p.len() < 12 && (t.starts_with(p) || t.ends_with(p))
                        });
                    (!t.is_empty() && !bad).then(|| t.into_owned())
                })
            {
                *last = t;
            }
        } else if !chunk.is_empty() {
            *mid = true;
        }
        let next = sent.map(|at| at + Duration::from_millis(250));
        if !*grew || next.is_some_and(|n| !closed && Instant::now() < n) {
            return next.filter(|_| *grew);
        }
        let (session_id, call_id) = self.ids.clone();
        let line = crate::providers::redact(last, &self.found).into_owned();
        let _ = self.events.send(AgentEventEnvelope {
            session_id,
            event: AgentEvent::ToolProgress {
                call_id,
                line,
                lines: *lines,
            },
        });
        (*sent, *grew) = (Some(Instant::now()), false);
        None
    }
}
const HASH_SEED: u64 = 0xcbf2_9ce4_8422_2325;
const HASH_K: u64 = 0x517c_c1b7_2722_0a95;
const PLAIN_MIN_BYTES: u64 = 1024;
static SPAM_KW: LazyLock<regex::bytes::RegexSet> = LazyLock::new(|| {
    regex::bytes::RegexSetBuilder::new([
        "passed",
        "--- pass:",
        "econnrefused",
        "connection refused",
        "timeouterror",
        "timed out",
        "retry",
    ])
    .case_insensitive(true)
    .unicode(false)
    .build()
    .expect("valid spam keyword regex set")
});
#[inline]
fn hash_word(h: u64, w: u64) -> u64 {
    (h.rotate_left(5) ^ w).wrapping_mul(HASH_K)
}
#[inline]
pub(crate) fn hash_bytes_64(mut h: u64, bytes: &[u8]) -> u64 {
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &c in chunks {
        h = hash_word(h, u64::from_le_bytes(c));
    }
    if !rem.is_empty() {
        let mut tail = [0u8; 8];
        tail[..rem.len()].copy_from_slice(rem);
        h = hash_word(h, u64::from_le_bytes(tail) ^ ((rem.len() as u64) << 56));
    }
    h
}
fn inner_lines(c: &[u8]) -> Option<&[u8]> {
    let (a, b) = (memchr::memchr(b'\n', c)?, memchr::memrchr(b'\n', c)?);
    (b > a).then(|| &c[a + 1..b])
}
fn chunk_spam_signature(chunk: &[u8]) -> (u64, u64) {
    let raw = hash_bytes_64(HASH_SEED, chunk);
    let Some(s) = inner_lines(chunk).filter(|s| s.len() + 1 > SPAM_CHUNK_BYTES / 2) else {
        return (raw, raw);
    };
    let mut uniq = Vec::with_capacity(16);
    for l in s
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
    {
        if l.is_empty() || uniq.contains(&l) {
            continue;
        }
        if uniq.len() == 16 {
            return (raw, raw);
        }
        uniq.push(l);
    }
    if uniq.is_empty() {
        return (raw, raw);
    }
    uniq.sort_unstable();
    (
        uniq.into_iter()
            .fold(hash_word(HASH_SEED, b'L' as u64), |h, l| {
                hash_word(hash_bytes_64(h, l), b'\n' as u64)
            }),
        raw,
    )
}
fn extract_spam_sample(chunk: &[u8]) -> String {
    let slice = inner_lines(chunk)
        .and_then(|s| {
            s.split(|&b| b == b'\n')
                .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
                .find(|l| l.iter().any(|b| !b.is_ascii_whitespace()))
        })
        .unwrap_or(chunk);
    let one = crate::text::one_line(String::from_utf8_lossy(&slice[..slice.len().min(256)]).trim())
        .replace('"', "'");
    if one.is_empty() {
        "(whitespace)".into()
    } else {
        crate::client::truncate(&one, 60)
    }
}
fn norm_line_hash(b: &[u8], err: bool) -> u64 {
    let ts = |c: &u8| c.is_ascii_digit() || b":-.TZ+,".contains(c);
    if !err {
        let mut s = b;
        if let Some(e) = s
            .strip_prefix(b"[")
            .and_then(|r| r.iter().position(|&c| c == b']'))
        {
            if e > 0 && s[1..=e].iter().all(|c| ts(c) || *c == b' ') {
                s = s[e + 2..].trim_ascii_start();
            }
        }
        while let Some(p) = s.iter().position(u8::is_ascii_whitespace) {
            let t = &s[..p];
            if t.len() < 5
                || !t[0].is_ascii_digit()
                || !t.iter().any(|c| matches!(c, b':' | b'-'))
                || !t.iter().all(ts)
            {
                break;
            }
            s = s[p..].trim_ascii_start();
        }
        return hash_bytes_64(HASH_SEED, s);
    }
    let (mut h, mut i, mut num, mut word, mut shift) = (HASH_SEED, 0, false, 0u64, 0u32);
    let mut push = |byte: u8| {
        word |= u64::from(byte) << shift;
        shift += 8;
        if shift == 64 {
            (h, word, shift) = (hash_word(h, word), 0, 0);
        }
    };
    while i < b.len() {
        let hex = b
            .get(i..i + 3)
            .is_some_and(|w| w[0] == b'0' && (w[1] | 32) == b'x' && w[2].is_ascii_hexdigit());
        let n = if hex {
            2 + b[i + 2..]
                .iter()
                .take_while(|c| c.is_ascii_hexdigit())
                .count()
        } else {
            usize::from(b[i].is_ascii_digit())
        };
        if n > 0 {
            if !num {
                push(b'#');
            }
            (num, i) = (true, i + n);
        } else {
            num = false;
            push(b[i].to_ascii_lowercase());
            i += 1;
        }
    }
    if shift > 0 {
        h = hash_word(h, word ^ (u64::from(shift / 8) << 56));
    }
    h
}
#[derive(Default)]
struct SpamWatchState {
    ring: VecDeque<(u64, u64)>,
    last_chunk_at: Duration,
    streak_started: Option<Duration>,
    repeated_bytes: u64,
    total_bytes: u64,
    total_lines: u64,
    err_lines: [(u64, Duration, Duration, u32, u64); 4],
    plain_win: (Duration, Duration, [(u64, u32); 2], u8, u64),
    recent_novel: ([u64; 2], u8),
    last_nonl_hash: u64,
    fired: Option<(Duration, u64, String)>,
}
pub(crate) struct SpamWatch {
    started: Instant,
    cfg: (u64, Duration, Duration, Duration, bool),
    triggered: AtomicBool,
    lines_seen: AtomicU64,
    novel_events: AtomicU64,
    state: Mutex<SpamWatchState>,
    notify: tokio::sync::Notify,
}
impl SpamWatch {
    fn create(started: Instant, cfg: (u64, Duration, Duration, Duration, bool)) -> Self {
        Self {
            started,
            cfg,
            triggered: false.into(),
            lines_seen: 0.into(),
            novel_events: 0.into(),
            state: Mutex::default(),
            notify: Default::default(),
        }
    }
    #[cfg(test)]
    pub(crate) fn new(started: Instant, min_b: u64, min_el: Duration, gap: Duration) -> Self {
        Self::create(
            started,
            (min_b, min_el, gap, min_el.saturating_mul(3), false),
        )
    }
    #[cfg(test)]
    pub(crate) fn with_disabled(
        started: Instant,
        min_b: u64,
        min_el: Duration,
        gap: Duration,
        lbw: Duration,
        off: bool,
    ) -> Self {
        Self::create(started, (min_b, min_el, gap, lbw, off))
    }
    fn record_novel_line(&self, s: &mut SpamWatchState, ph: u64) {
        self.lines_seen.fetch_add(1, Ordering::Relaxed);
        let (arr, len) = &mut s.recent_novel;
        let n = usize::from(*len);
        if !arr[..n].contains(&ph) {
            if n < 2 {
                (arr[n], *len) = (ph, *len + 1);
            } else {
                *arr = [arr[1], ph];
            }
            self.novel_events.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn fire(&self, s: &mut SpamWatchState, elapsed: Duration, bytes: u64, sample: &[u8]) {
        s.fired = Some((elapsed, bytes, extract_spam_sample(sample)));
        self.triggered.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }
    fn observe_line_locked(&self, s: &mut SpamWatchState, el: Duration, line: &[u8]) {
        let b = line.trim_ascii();
        if b.is_empty() {
            return;
        }
        let ph = norm_line_hash(b, false);
        if self.cfg.4 {
            return self.record_novel_line(s, ph);
        }
        let (lbw, lb) = (self.cfg.3, line.len() as u64 + 1);
        let gap = lbw.clamp(Duration::from_millis(1), Duration::from_secs(10));
        (s.total_bytes, s.total_lines) = (
            s.total_bytes.saturating_add(lb),
            s.total_lines.saturating_add(1),
        );
        let (bytes, lno, m) = (s.total_bytes, s.total_lines, SPAM_KW.matches(b));
        if m.matched(0) || m.matched(1) || b.ends_with(b" ok") || b.ends_with(b"... ok") {
            self.lines_seen.fetch_add(1, Ordering::Relaxed);
            self.novel_events.fetch_add(1, Ordering::Relaxed);
            (s.plain_win.3, s.plain_win.4, s.err_lines) = (0, 0, Default::default());
            return;
        }
        self.record_novel_line(s, ph);
        if m.matched_any() {
            let h = norm_line_hash(b, true);
            let sl = match s.err_lines.iter().position(|e| e.3 > 0 && e.0 == h) {
                Some(i) => &mut s.err_lines[i],
                None => s.err_lines.iter_mut().min_by_key(|e| (e.3, e.2)).unwrap(),
            };
            if sl.3 > 0
                && sl.0 == h
                && el.saturating_sub(sl.2) <= gap
                && lno.saturating_sub(sl.4) <= 12
            {
                (sl.2, sl.3, sl.4) = (el, sl.3 + 1, lno);
            } else {
                *sl = (h, el, el, 1, lno);
            }
            if sl.3 >= 10 && el.saturating_sub(sl.1) >= lbw {
                return self.fire(s, el, bytes, b);
            }
        }
        let (pf, pl, ps, plen, pb) = &mut s.plain_win;
        if *plen > 0 && el.saturating_sub(*pl) > gap {
            (*plen, *pb) = (0, 0);
        }
        let k = usize::from(*plen);
        if let Some(sl) = ps[..k].iter_mut().find(|(h, _)| *h == ph) {
            (*pl, sl.1, *pb) = (el, sl.1 + 1, pb.saturating_add(lb));
            if sl.1 >= 20 && *pb >= PLAIN_MIN_BYTES && el.saturating_sub(*pf) >= lbw {
                self.fire(s, el, bytes, b);
            }
        } else if k < 2 {
            if k == 0 {
                (*pf, *pb) = (el, 0);
            }
            (*pl, ps[k], *plen, *pb) = (el, (ph, 1), *plen + 1, pb.saturating_add(lb));
        } else {
            (*pf, *pl, ps[0], *plen, *pb) = (el, el, (ph, 1), 1, lb);
        }
    }
    fn observe_chunk_locked(&self, s: &mut SpamWatchState, elapsed: Duration, chunk: &[u8]) {
        let (sig, raw) = chunk_spam_signature(chunk);
        if !s.ring.is_empty() && elapsed.saturating_sub(s.last_chunk_at) > self.cfg.2 {
            s.ring.clear();
            (s.repeated_bytes, s.streak_started) = (0, None);
        }
        s.last_chunk_at = elapsed;
        if s.ring.len() == SPAM_WINDOW_CHUNKS {
            s.ring.pop_front();
        }
        s.ring.push_back((sig, raw));
        if s.ring.len() < SPAM_WINDOW_CHUNKS {
            return;
        }
        let (mut uniq, mut n) = ([0u64; SPAM_WINDOW_CHUNKS], 0usize);
        for &(_, r) in &s.ring {
            if !uniq[..n].contains(&r) {
                uniq[n] = r;
                n += 1;
            }
        }
        let rep = s.ring.iter().filter(|&&(x, _)| x == sig).count() * 10 > SPAM_WINDOW_CHUNKS * 9
            || (s.ring.iter().filter(|&&(_, r)| r == raw).count() >= 2
                && (SPAM_WINDOW_CHUNKS - n) * 10 > SPAM_WINDOW_CHUNKS * 9);
        if !rep {
            (s.repeated_bytes, s.streak_started) = (0, None);
            return;
        }
        let streak = *s.streak_started.get_or_insert(elapsed);
        let add = if s.repeated_bytes == 0 {
            SPAM_WINDOW_CHUNKS * SPAM_CHUNK_BYTES
        } else {
            SPAM_CHUNK_BYTES
        };
        s.repeated_bytes = s.repeated_bytes.saturating_add(add as u64);
        if s.repeated_bytes >= self.cfg.0 && elapsed.saturating_sub(streak) >= self.cfg.1 {
            let b = s.repeated_bytes;
            self.fire(s, elapsed, b, chunk);
        }
    }
    async fn wait_triggered(&self) {
        let notified = self.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.triggered.load(Ordering::Acquire) {
            notified.await;
        }
    }
    pub(crate) fn info(&self) -> Option<(Duration, u64, String)> {
        lock(&self.state).fired.clone()
    }
}
pub(crate) struct SpamChunker {
    watch: Arc<SpamWatch>,
    buf: [u8; SPAM_CHUNK_BYTES],
    len: usize,
    line: Vec<u8>,
}
impl SpamChunker {
    pub(crate) fn new(watch: Arc<SpamWatch>) -> Self {
        Self {
            watch,
            buf: [0; SPAM_CHUNK_BYTES],
            len: 0,
            line: Vec::new(),
        }
    }
    pub(crate) fn push(&mut self, mut bytes: &[u8]) {
        if self.watch.triggered.load(Ordering::Relaxed) || bytes.is_empty() {
            return;
        }
        let el = self.watch.started.elapsed();
        let mut s = lock(&self.watch.state);
        if s.fired.is_some() {
            return;
        }
        if memchr::memchr(b'\n', bytes).is_none() {
            let h = hash_bytes_64(HASH_SEED, bytes);
            if h != s.last_nonl_hash {
                s.last_nonl_hash = h;
                self.watch.novel_events.fetch_add(1, Ordering::Relaxed);
            }
        }
        for part in bytes.split_inclusive(|&b| b == b'\n') {
            if s.fired.is_some() {
                return;
            }
            match part.strip_suffix(b"\n") {
                Some(full) if self.line.is_empty() => {
                    self.watch.observe_line_locked(&mut s, el, full)
                }
                end => {
                    let sl = end.unwrap_or(part);
                    if self.line.len() < 512 {
                        self.line
                            .extend_from_slice(&sl[..sl.len().min(512 - self.line.len())]);
                    } else if !sl.is_empty() {
                        let t = &sl[sl.len().saturating_sub(64)..];
                        self.line[512 - t.len()..].copy_from_slice(t);
                    }
                    if end.is_some() {
                        self.watch.observe_line_locked(&mut s, el, &self.line);
                        self.line.clear();
                    }
                }
            }
        }
        if self.watch.cfg.4 {
            return;
        }
        while !bytes.is_empty() && s.fired.is_none() {
            if self.len == 0 && bytes.len() >= SPAM_CHUNK_BYTES {
                self.watch
                    .observe_chunk_locked(&mut s, el, &bytes[..SPAM_CHUNK_BYTES]);
                bytes = &bytes[SPAM_CHUNK_BYTES..];
            } else {
                let take = bytes.len().min(SPAM_CHUNK_BYTES - self.len);
                self.buf[self.len..self.len + take].copy_from_slice(&bytes[..take]);
                (self.len, bytes) = (self.len + take, &bytes[take..]);
                if self.len == SPAM_CHUNK_BYTES {
                    self.watch.observe_chunk_locked(&mut s, el, &self.buf);
                    self.len = 0;
                }
            }
        }
    }
}
#[derive(Clone)]
struct DrainCtx {
    capture: CaptureSpec,
    stop: Arc<CancelToken>,
    progress: Option<Arc<Progress>>,
    output_bytes: Arc<AtomicU64>,
    started: Instant,
    last_output_ms: Arc<AtomicU64>,
    spam: Arc<SpamWatch>,
}
type PRes<T> = Result<T, ProcessError>;
type SArg<'a> = (Option<PathBuf>, &'a CapturedStream);
type Tok = Arc<CancelToken>;
async fn drain_stream<R: AsyncRead + Unpin>(
    mut r: R,
    name: &'static str,
    ctx: DrainCtx,
) -> io::Result<Fin> {
    let (mut buf, mut chunk) = (StreamCapture::new(ctx.capture, name), [0_u8; 8 * 1024]);
    let (mut mid, mut due, mut spam) = (false, None, SpamChunker::new(ctx.spam));
    let prog = ctx.progress.as_deref();
    loop {
        tokio::select! {
            biased;
            _ = ctx.stop.cancelled() => return buf.finish().await,
            count = r.read(&mut chunk) => {
                let n = count?;
                if n == 0 {
                    if let (Some(p), Some(_)) = (prog, due) {
                        p.saw(&[], &mut mid, true);
                    }
                    return buf.finish().await;
                }
                ctx.output_bytes.fetch_add(n as u64, Ordering::Relaxed);
                ctx.last_output_ms.store(ctx.started.elapsed().as_millis() as u64, Ordering::Relaxed);
                spam.push(&chunk[..n]);
                buf.push(&chunk[..n]).await;
                due = prog.and_then(|p| p.saw(&chunk[..n], &mut mid, false));
            }
            _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                due = prog.and_then(|p| p.saw(&[], &mut mid, false));
            }
        }
    }
}
pub(crate) fn runtime_or_temp_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|d| d.is_absolute() && d.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}
async fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut b = tfs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(dir).await
}
async fn create_private_file(path: &Path) -> io::Result<tfs::File> {
    let mut o = tfs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    o.mode(0o600);
    o.open(path).await
}
const SCRUB_ENV: &[&str] = &[
    "BASH_ENV",
    "ENV",
    "CDPATH",
    "LD_PRELOAD",
    "LD_AUDIT",
    "DYLD_INSERT_LIBRARIES",
    "DYLD_LIBRARY_PATH",
    "DYLD_FRAMEWORK_PATH",
    "NODE_OPTIONS",
    "PYTHONPATH",
    "OPENMAX_API_KEY",
];
fn sanitize_path_cached(raw: &OsString) -> Option<OsString> {
    type PathCache = Option<(OsString, Option<OsString>)>;
    static CACHE: OnceLock<Mutex<PathCache>> = OnceLock::new();
    let mut g = lock(CACHE.get_or_init(|| Mutex::new(None)));
    if let Some((_, v)) = g.as_ref().filter(|(k, _)| k == raw) {
        return v.clone();
    }
    let clean = (!std::env::split_paths(raw).all(|p| p.is_absolute()))
        .then(|| {
            std::env::join_paths(std::env::split_paths(raw).filter(|p| p.is_absolute())).ok()
        })
        .flatten();
    *g = Some((raw.clone(), clean.clone()));
    clean
}
pub(crate) fn configure_child_env(
    cmd: &mut Command,
    allow: Option<&[String]>,
    env_extra: &[(OsString, OsString)],
    defaults: &[(&str, &str)],
) {
    if let Some(names) = allow {
        cmd.env_clear();
        for n in ["PATH", "HOME", "LANG", "TERM"]
            .into_iter()
            .chain(names.iter().map(String::as_str))
        {
            if SCRUB_ENV.contains(&n) {
                continue;
            }
            if let Some(v) = std::env::var_os(n) {
                let v = if n == "PATH" {
                    sanitize_path_cached(&v).unwrap_or(v)
                } else {
                    v
                };
                cmd.env(n, v);
            }
        }
    } else {
        cmd.env("GIT_TERMINAL_PROMPT", "0");
        for &k in SCRUB_ENV {
            cmd.env_remove(k);
        }
        if let Some(clean) = std::env::var_os("PATH")
            .as_ref()
            .and_then(sanitize_path_cached)
        {
            cmd.env("PATH", clean);
        }
    }
    for (k, v) in env_extra {
        if k == "PATH" {
            if let Some(clean) = sanitize_path_cached(v) {
                cmd.env(k, clean);
            } else {
                cmd.env(k, v);
            }
        } else {
            cmd.env(k, v);
        }
    }
    cmd.env("OPENMAX_SESSION", "1")
        .env_remove("OPENMAX_HUMAN_ATTEST");
    for &(k, v) in [
        ("EMAIL", "openmax@localhost"),
        ("PYTHONUNBUFFERED", "1"),
        ("DEBIAN_FRONTEND", "noninteractive"),
    ]
    .iter()
    .chain(defaults)
    {
        if std::env::var_os(k).is_none() {
            cmd.env(k, v);
        }
    }
    static EXE: OnceLock<Option<PathBuf>> = OnceLock::new();
    if let Some(exe) = EXE.get_or_init(|| std::env::current_exe().ok()) {
        cmd.env("OPENMAX_BIN", exe);
    }
}
#[cfg(unix)]
struct SelfLinkCache {
    exe: PathBuf,
    dir: PathBuf,
    link: PathBuf,
    uid: u32,
    dir_stamp: Option<(u64, u64, i64, i64, i64, i64)>,
    path_pair: Option<(OsString, OsString)>,
}
#[cfg(unix)]
fn is_priv_dir(m: &fs::Metadata, uid: u32) -> bool {
    use std::os::unix::fs::MetadataExt;
    m.is_dir() && m.uid() == uid && m.mode() & 0o022 == 0
}
#[cfg(unix)]
fn with_self_link_cache<R>(f: impl FnOnce(&mut SelfLinkCache) -> Option<R>) -> Option<R> {
    use std::os::unix::fs::MetadataExt;
    let stamp = |m: &fs::Metadata| {
        (
            m.dev(),
            m.ino(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        )
    };
    static CACHE: OnceLock<Mutex<Option<SelfLinkCache>>> = OnceLock::new();
    let mut guard = lock(CACHE.get_or_init(|| {
        Mutex::new((|| {
            let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
            let uid = unsafe { libc::geteuid() };
            let dir = runtime_or_temp_dir().join(format!(
                "openmax-{uid}-{}",
                &crate::text::sha256_hex(exe.as_os_str().as_encoded_bytes())[..16]
            ));
            Some(SelfLinkCache {
                link: dir.join("openmax"),
                exe,
                dir,
                uid,
                dir_stamp: None,
                path_pair: None,
            })
        })())
    }));
    let c = guard.as_mut()?;
    let fast_ok = c.dir_stamp.is_some_and(|st| {
        fs::symlink_metadata(&c.dir).is_ok_and(|m| is_priv_dir(&m, c.uid) && stamp(&m) == st)
            && fs::read_link(&c.link).ok().as_deref() == Some(c.exe.as_path())
    });
    if !fast_ok {
        c.dir_stamp = None;
        ensure_self_link(&c.dir, &c.exe).ok()?;
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        if let Some(cd) = (now > 10)
            .then(|| std::ffi::CString::new(c.dir.as_os_str().as_encoded_bytes()).ok())
            .flatten()
        {
            let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
            ts.tv_sec = (now - 10) as _;
            unsafe {
                libc::utimensat(
                    libc::AT_FDCWD,
                    cd.as_ptr(),
                    [ts; 2].as_ptr(),
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
        }
        c.dir_stamp = fs::symlink_metadata(&c.dir)
            .ok()
            .filter(|m| is_priv_dir(m, c.uid) && m.mtime() <= now.saturating_sub(2))
            .map(|m| stamp(&m));
    }
    f(c)
}
#[cfg(all(test, unix))]
fn self_link_dir() -> Option<PathBuf> {
    with_self_link_cache(|c| Some(c.dir.clone()))
}
#[cfg(unix)]
fn self_link_prefixed_path(inh: &OsString) -> Option<OsString> {
    with_self_link_cache(|c| {
        if let Some((k, v)) = &c.path_pair {
            if k == inh {
                return Some(v.clone());
            }
        }
        let prefixed = std::env::join_paths(
            std::iter::once(c.dir.clone())
                .chain(std::env::split_paths(inh).filter(|e| e.is_absolute() && e != &c.dir)),
        )
        .ok()?;
        c.path_pair = Some((inh.clone(), prefixed.clone()));
        Some(prefixed)
    })
}
#[cfg(unix)]
fn ensure_self_link(dir: &Path, exe: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if let Err(e) = fs::DirBuilder::new().mode(0o700).create(dir) {
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(e);
        }
    }
    if !is_priv_dir(&fs::symlink_metadata(dir)?, unsafe { libc::geteuid() }) {
        return Err(io::Error::other(
            "self link directory is not private to this account",
        ));
    }
    for e in fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name();
        if name == "openmax"
            || name
                .to_str()
                .and_then(|n| n.strip_prefix(".openmax-"))
                .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
        {
            continue;
        }
        let res = if e.file_type().is_ok_and(|k| k.is_dir()) {
            fs::remove_dir_all(e.path())
        } else {
            fs::remove_file(e.path())
        };
        if let Err(err) = res {
            if err.kind() != io::ErrorKind::NotFound {
                return Err(err);
            }
        }
    }
    let link = dir.join("openmax");
    if fs::read_link(&link).ok().as_deref() != Some(exe) {
        let staged = dir.join(format!(".openmax-{}", uuid::Uuid::new_v4()));
        std::os::unix::fs::symlink(exe, &staged)?;
        fs::rename(&staged, &link).inspect_err(|_| {
            let _ = fs::remove_file(&staged);
        })?;
    }
    fs::metadata(&link).map(|_| ())
}
fn is_oneshot_sync_cmd(cmd: &str) -> bool {
    use crate::shell::{
        git_ro_flags_ok, git_subcommand, go_ro_flags_ok, has_obfuscated_flag, has_sub,
        has_tok as has, is_trivial_inspect_bash, safe_cmd_slice, shell_words, split_shell_segments,
        unquote, ShellOp,
    };
    if cmd.contains(['\\', '{']) || has_sub(cmd, "$(|`|<(|>(|$'") {
        return false;
    }
    let segs = split_shell_segments(cmd);
    !segs.is_empty()
        && segs.iter().all(|(raw, op)| {
            let t = raw.trim();
            if *op == ShellOp::Bg {
                return false;
            }
            if t.is_empty() {
                return true;
            }
            let ws = shell_words(t);
            let Some((h, args)) = safe_cmd_slice(&ws) else {
                return false;
            };
            match h {
                _ if has("rustfmt|ruff|flake8|black|prettier", h) => true,
                "go" => {
                    go_ro_flags_ok(args) && {
                        let mut j = 0;
                        let mut sub = None;
                        while let Some(&raw_a) = args.get(j) {
                            if has_obfuscated_flag(raw_a) {
                                break;
                            }
                            let a = unquote(raw_a);
                            if a == "-C" {
                                j += 2;
                                if j > args.len() {
                                    break;
                                }
                            } else if a.starts_with('-') {
                                j += 1;
                            } else {
                                sub = Some(a);
                                break;
                            }
                        }
                        sub.is_some_and(|s| has("vet|fmt|doc|list", s))
                    }
                }
                "git" => {
                    git_ro_flags_ok(args)
                        && git_subcommand(args).is_some_and(|s| {
                            has("diff|log|show|status|branch|rev-parse|grep|ls-files|blame", s)
                        })
                }
                _ => !t.contains(['>', '<']) && is_trivial_inspect_bash(t),
            }
        })
}
fn cmd_may_detach(req: &ProcessRequest) -> bool {
    let sync = |v: &OsString| {
        let s = v.to_string_lossy();
        !crate::shell::has_detach_primitive(&s) && is_oneshot_sync_cmd(&s)
    };
    if let Some((_, v)) = req.env.iter().find(|(k, _)| k == "OPENMAX_COMMAND") {
        return !sync(v);
    }
    let prog = Path::new(&req.program).file_name().and_then(|s| s.to_str());
    !(matches!(prog, Some("sh" | "bash"))
        && req.args.len() == 2
        && req.args[0] == "-c"
        && sync(&req.args[1]))
}
pub(crate) async fn run_process(req: ProcessRequest, cancel: Tok) -> PRes<ProcessOutput> {
    run_process_watching(req, cancel, Vec::new(), None, None).await
}
type WakeList = Vec<(u32, u64)>;
pub(crate) async fn run_process_watching(
    req: ProcessRequest,
    cancel: Tok,
    wake: WakeList,
    progress: Option<Progress>,
    gcap: Option<Duration>,
) -> PRes<ProcessOutput> {
    let mut cmd = Command::new(&req.program);
    cmd.args(&req.args)
        .current_dir(&req.cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    configure_child_env(
        &mut cmd,
        req.env_allowlist.as_deref(),
        &req.env,
        &[("CARGO_CACHE_AUTO_CLEAN_FREQUENCY", "never")],
    );
    #[cfg(unix)]
    if req.self_link {
        if let Some(inh) = std::env::var_os("PATH") {
            if let Some(p) = self_link_prefixed_path(&inh) {
                cmd.env("PATH", p);
            }
        }
    }
    #[cfg(target_os = "linux")]
    let (call_tag, may_detach, skip_proc) = {
        let tag = (req.self_link && req.env_allowlist.is_none()).then(|| {
            static SEQ: AtomicU64 = AtomicU64::new(1);
            let t = format!(
                "{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            );
            cmd.env("OPENMAX_CALL_ID", &t);
            t
        });
        let bg = if req.self_link {
            cmd_may_detach(&req)
        } else {
            let kw = |s: &str| {
                crate::shell::has_detach_primitive(s)
                    || s.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                        .any(|w| w == "timeout")
            };
            req.env
                .iter()
                .any(|(k, v)| k == "OPENMAX_COMMAND" && kw(&v.to_string_lossy()))
                || kw(&req.program.to_string_lossy())
                || req.args.iter().any(|a| kw(&a.to_string_lossy()))
        };
        (tag, req.self_link && bg, !bg)
    };
    #[cfg(not(target_os = "linux"))]
    let skip_proc = false;
    cmd.stdin(match req.stdin {
        StdinMode::Null => Stdio::null(),
        StdinMode::Bytes(_) => Stdio::piped(),
    });
    configure_process_group(cmd.as_std_mut());
    #[cfg(all(test, unix))]
    hold_before_exec(&mut cmd);
    let want_oom = cfg!(target_os = "linux")
        && matches!(
            req.idle_watch,
            IdleWatch::AfterMemoryKill | IdleWatch::AfterMemoryKillOrIdle(_)
        );
    let (oom_before, forks_before) = (
        want_oom.then(memory_kill_counter).flatten(),
        proc_forks_count(),
    );
    let (mut child, group) = GroupGuard::spawn(&mut cmd)?;
    let (started, pid, leader_start) = (Instant::now(), child.id(), group.start());
    #[cfg(target_os = "linux")]
    let detach_probe = may_detach
        .then(|| call_tag.as_deref().map(|t| (t, leader_start)))
        .flatten();
    #[cfg(not(target_os = "linux"))]
    let detach_probe: DetachProbe<'_> = None;
    let (Some(so), Some(se)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(ProcessError::Wait(io::Error::other(
            "stdout/stderr pipe unavailable",
        )));
    };
    let off = std::env::var("OPENMAX_DISABLE_SPAM_WATCH")
        .is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"));
    let spam_cfg = (
        SPAM_MIN_BYTES,
        timeout_secs(15),
        timeout_secs(5),
        timeout_secs(45),
        off,
    );
    let ctx = DrainCtx {
        capture: req.capture.clone(),
        stop: Arc::new(CancelToken::default()),
        progress: progress.map(Arc::new),
        output_bytes: Arc::new(AtomicU64::new(0)),
        started,
        last_output_ms: Arc::new(AtomicU64::new(0)),
        spam: Arc::new(SpamWatch::create(started, spam_cfg)),
    };
    let out_task = tokio::spawn(drain_stream(so, "stdout", ctx.clone()));
    let err_task = tokio::spawn(drain_stream(se, "stderr", ctx.clone()));
    let stdin_task = match req.stdin {
        StdinMode::Null => None,
        StdinMode::Bytes(b) => child.stdin.take().map(|mut s| {
            tokio::spawn(async move {
                match s.write_all(&b).await {
                    Err(e) if e.kind() != io::ErrorKind::BrokenPipe => Err(e),
                    _ => Ok(()),
                }
            })
        }),
    };
    let peak_rss = AtomicU64::new(0);
    let sc = (
        pid,
        leader_start,
        req.timeout,
        gcap,
        req.idle_watch,
        oom_before.clone(),
        forks_before,
    );
    let sio = (
        &*ctx.output_bytes,
        &*ctx.last_output_ms,
        started,
        &*ctx.spam,
        &peak_rss,
    );
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let (
        termination,
        left_running,
        mut detached_pids,
        woke_sleep,
        spam_loop,
        zero_fork,
        scanned,
        mut proc_walked,
    ) = supervise_child_inner(
        &mut child,
        sc,
        &cancel,
        wake,
        sio,
        (detach_probe, skip_proc),
    )
    .await?;
    group.settled();
    let elapsed = started.elapsed();
    #[cfg(target_os = "linux")]
    if !scanned && !zero_fork && (may_detach || left_running.is_some()) {
        if let Some(tag) = call_tag.as_deref() {
            proc_walked = true;
            detached_pids.extend(scan_detached_async(0, Some((tag, leader_start))).await.1);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = (zero_fork, scanned, &mut proc_walked);
    #[cfg(not(test))]
    let _ = proc_walked;
    if let Some(task) = stdin_task {
        finish_stdin_task(task).await;
    }
    let grace = if detached_pids.is_empty() {
        OUTPUT_DRAIN_GRACE
    } else {
        Duration::from_millis(150)
    };
    let ((stdout, out_p, out_om), (stderr, err_p, err_om)) =
        join_streams(out_task, err_task, ctx.stop, grace).await?;
    let oom_kills_after = oom_before.as_ref().and_then(|(p, _)| read_memory_kills(p));
    #[cfg(unix)]
    let sigkill =
        |s: &ExitStatus| std::os::unix::process::ExitStatusExt::signal(s) == Some(libc::SIGKILL);
    #[cfg(not(unix))]
    let sigkill = |_: &ExitStatus| false;
    let oom_killed = oom_before
        .as_ref()
        .zip(oom_kills_after)
        .is_some_and(|((_, b), n)| n > *b)
        || matches!(
            &termination,
            Termination::Stuck {
                after_memory_kill: true,
                ..
            }
        )
        || matches!(&termination, Termination::Exited(s) if s.code() == Some(137) || sigkill(s));
    let silent_before_timeout = matches!(termination, Termination::TimedOut).then(|| {
        elapsed.saturating_sub(Duration::from_millis(
            ctx.last_output_ms.load(Ordering::Relaxed),
        ))
    });
    let log_path = combine_logs(&req.capture, (out_p, &stdout), (err_p, &stderr)).await?;
    let peak = peak_rss.load(Ordering::Relaxed);
    let had_output = stdout.total_bytes.saturating_add(stderr.total_bytes) > 0;
    Ok(ProcessOutput {
        termination,
        stdout,
        stderr,
        log_path,
        log_truncated: out_om || err_om,
        left_running,
        woke_sleep,
        detached_pids,
        oom_killed,
        oom_kills_after,
        silent_before_timeout,
        had_output,
        spam_loop,
        elapsed,
        peak_rss_bytes: (peak > 0).then_some(peak),
        #[cfg(test)]
        proc_walked,
    })
}
type Drain = tokio::task::JoinHandle<io::Result<FinishedStream>>;
async fn finish_stdin_task(mut task: tokio::task::JoinHandle<io::Result<()>>) {
    if timeout(TERMINATION_GRACE, &mut task).await.is_err() {
        task.abort();
        let _ = task.await;
    }
}
type Fin = FinishedStream;
async fn join_streams(mut so: Drain, mut se: Drain, stop: Tok, g: Duration) -> PRes<(Fin, Fin)> {
    let joined = {
        let mut both = std::pin::pin!(async { tokio::join!(&mut so, &mut se) });
        match timeout(g, &mut both).await {
            Ok(j) => Some(j),
            Err(_) => {
                stop.cancel();
                timeout(TERMINATION_GRACE, &mut both).await.ok()
            }
        }
    };
    let Some((so, se)) = joined else {
        so.abort();
        se.abort();
        return Err(ProcessError::Wait(io::Error::other(
            "output drains did not stop after process termination",
        )));
    };
    let fin = |r: Result<io::Result<Fin>, tokio::task::JoinError>| {
        r.map_err(|e| ProcessError::Wait(io::Error::other(e)))?
            .map_err(ProcessError::Wait)
    };
    Ok((fin(so)?, fin(se)?))
}
async fn combine_logs(
    cap: &CaptureSpec,
    (out_p, out_s): SArg<'_>,
    (err_p, err_s): SArg<'_>,
) -> PRes<Option<PathBuf>> {
    let lim = cap.head_bytes.saturating_add(cap.tail_bytes) as u64;
    let need = out_p.is_some()
        || err_p.is_some()
        || (out_s.total_bytes <= lim
            && err_s.total_bytes <= lim
            && out_s.total_bytes.saturating_add(err_s.total_bytes) > lim);
    let mut res = None;
    if let Some(dir) = cap.spill_dir.as_ref().filter(|_| need) {
        let path = dir.join(format!("cmd-{}.log", uuid::Uuid::new_v4()));
        if create_private_dir(dir).await.is_ok() {
            let d = dir.clone();
            let _ = tokio::task::spawn_blocking(move || prune_spill_dir_sync(&d)).await;
            if let Ok(mut target) = create_private_file(&path).await {
                let ok = async {
                    for (spill, stream, hdr) in [(&out_p, out_s, false), (&err_p, err_s, true)] {
                        if hdr && spill.is_none() && stream.total_bytes == 0 {
                            continue;
                        }
                        if hdr {
                            target.write_all(b"\n[stderr]\n").await?;
                        }
                        match spill {
                            Some(p) => {
                                tokio::io::copy(&mut tfs::File::open(p).await?, &mut target)
                                    .await?;
                            }
                            None => target.write_all(&stream.rendered_bytes()).await?,
                        }
                    }
                    target.flush().await
                }
                .await
                .is_ok();
                drop(target);
                if ok {
                    res = Some(path);
                } else {
                    let _ = tfs::remove_file(&path).await;
                }
            }
        }
    }
    for p in [out_p, err_p].into_iter().flatten() {
        let _ = tfs::remove_file(p).await;
    }
    Ok(res)
}
pub(crate) fn prune_spill_dir_sync(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        let is_spill = ((s.starts_with("cmd-") || s.starts_with("py-")) && s.ends_with(".log"))
            || (s.starts_with(".openmax-") && s.ends_with(".tmp"));
        if !is_spill {
            continue;
        }
        if entry.metadata().and_then(|m| m.modified()).is_ok_and(|m| {
            now.duration_since(m)
                .is_ok_and(|a| a > Duration::from_secs(7 * 86_400))
        }) {
            let _ = fs::remove_file(entry.path());
        }
    }
}
type SupCfg = (
    Option<u32>,
    Option<u64>,
    Duration,
    Option<Duration>,
    IdleWatch,
    Option<(PathBuf, u64)>,
    Option<u64>,
);
type SupIo<'a> = (
    &'a AtomicU64,
    &'a AtomicU64,
    Instant,
    &'a SpamWatch,
    &'a AtomicU64,
);
type DetachProbe<'a> = Option<(&'a str, Option<u64>)>;
type SupRes = (
    Termination,
    Option<LeftRunning>,
    WakeList,
    Option<i32>,
    Option<(u64, String)>,
    bool,
    bool,
    bool,
);
pub(crate) enum GraceAction {
    Extend,
    Abort,
    Silent,
}
pub(crate) async fn wait_with_grace(
    started: Instant,
    limit: Duration,
    gcap: Option<Duration>,
    pid: Option<u32>,
    mut check: impl FnMut(bool) -> GraceAction,
) {
    let (mut dl, cap) = (
        started + limit,
        gcap.filter(|&m| m > limit).map(|m| started + m),
    );
    #[cfg(target_os = "linux")]
    let mut silent_ext = false;
    loop {
        tokio::time::sleep_until(dl).await;
        let Some(cap) = cap.filter(|&c| Instant::now() < c) else {
            break;
        };
        match check(false) {
            GraceAction::Extend => {}
            GraceAction::Abort => break,
            GraceAction::Silent => {
                #[cfg(target_os = "linux")]
                let active = if let Some(l) = pid.filter(|_| !silent_ext) {
                    let (c0, io0) = tokio::task::spawn_blocking(move || session_cpu_and_io(l))
                        .await
                        .unwrap_or((0, 0));
                    sleep(
                        timeout_secs(1)
                            .max(Duration::from_millis(100))
                            .min(cap.saturating_duration_since(Instant::now())),
                    )
                    .await;
                    let (c1, io1) = tokio::task::spawn_blocking(move || session_cpu_and_io(l))
                        .await
                        .unwrap_or((0, 0));
                    c1 > c0 || io1 > io0
                } else {
                    false
                };
                #[cfg(not(target_os = "linux"))]
                let active = {
                    let _ = pid;
                    false
                };
                if !active {
                    break;
                }
                #[cfg(target_os = "linux")]
                {
                    silent_ext = true;
                }
                check(true);
            }
        }
        dl = (Instant::now() + timeout_secs(120)).min(cap);
    }
}
async fn wait_deadline(
    (started, limit, gcap): (Instant, Duration, Option<Duration>),
    pid: Option<u32>,
    (ob, lms, spam): (&AtomicU64, &AtomicU64, &SpamWatch),
) {
    let (mut p_ob, mut p_ln, mut p_nv) = (0u64, 0u64, 0u64);
    wait_with_grace(started, limit, gcap, pid, |rst| {
        let (c_ob, c_ln, c_nv) = (
            ob.load(Ordering::Relaxed),
            spam.lines_seen.load(Ordering::Relaxed),
            spam.novel_events.load(Ordering::Relaxed),
        );
        if rst {
            (p_ob, p_ln, p_nv) = (c_ob, c_ln, c_nv);
            return GraceAction::Extend;
        }
        let recent = c_ob > p_ob
            && started
                .elapsed()
                .saturating_sub(Duration::from_millis(lms.load(Ordering::Relaxed)))
                <= timeout_secs(30);
        let (dl, dn) = (c_ln.saturating_sub(p_ln), c_nv.saturating_sub(p_nv));
        let fresh = dn > 0 && !(dl >= 3 && dn <= 2 && dn.saturating_mul(2) <= dl);
        if recent && fresh {
            (p_ob, p_ln, p_nv) = (c_ob, c_ln, c_nv);
            GraceAction::Extend
        } else if recent {
            GraceAction::Abort
        } else {
            GraceAction::Silent
        }
    })
    .await;
}
#[cfg(test)]
async fn supervise_child(
    child: &mut Child,
    cfg: (Option<u32>, Duration, IdleWatch, Option<(PathBuf, u64)>),
    forks: Option<u64>,
    cancel: &CancelToken,
    wake: WakeList,
    (ob, spam): (&AtomicU64, &SpamWatch),
) -> PRes<(
    Termination,
    Option<LeftRunning>,
    WakeList,
    Option<i32>,
    Option<(u64, String)>,
    bool,
)> {
    let (rss, lms) = (AtomicU64::new(0), AtomicU64::new(0));
    let leader_start = cfg.0.and_then(start_time);
    let (t, l, d, w, s, z, _, _) = supervise_child_inner(
        child,
        (cfg.0, leader_start, cfg.1, None, cfg.2, cfg.3, forks),
        cancel,
        wake,
        (ob, &lms, Instant::now(), spam, &rss),
        (None, false),
    )
    .await?;
    Ok((t, l, d, w, s, z))
}
async fn supervise_child_inner(
    child: &mut Child,
    (pid, leader_start, lim, gcap, iw, mem, fb): SupCfg,
    cancel: &CancelToken,
    wake: WakeList,
    (ob, lms, started, spam, rss): SupIo<'_>,
    (dprobe, skip_proc): (DetachProbe<'_>, bool),
) -> PRes<SupRes> {
    let stuck = async {
        let Some(pid) = pid else {
            return std::future::pending::<(Duration, Vec<String>, bool)>().await;
        };
        let mem_after = |mem: Option<(PathBuf, u64)>, secs: u64, do_rss: bool| async move {
            if mem.is_none() && !do_rss {
                return std::future::pending().await;
            }
            while !mem
                .as_ref()
                .is_some_and(|(p, b)| read_memory_kills(p).is_some_and(|now| now > *b))
            {
                sleep(timeout_secs(5)).await;
                #[cfg(target_os = "linux")]
                if do_rss {
                    if let Ok(r) = tokio::task::spawn_blocking(move || session_rss_bytes(pid)).await
                    {
                        rss.fetch_max(r, Ordering::Relaxed);
                    }
                }
            }
            let (i, r) = watch_for_stuck((pid, timeout_secs(secs), false), (ob, rss)).await;
            (i, r, true)
        };
        match iw {
            IdleWatch::Off => loop {
                sleep(timeout_secs(5)).await;
                #[cfg(target_os = "linux")]
                if let Ok(r) = tokio::task::spawn_blocking(move || session_rss_bytes(pid)).await {
                    rss.fetch_max(r, Ordering::Relaxed);
                }
            },
            IdleWatch::AfterIdle(a) => {
                let (i, r) = watch_for_stuck((pid, a, false), (ob, rss)).await;
                (i, r, false)
            }
            IdleWatch::AfterMemoryKill => mem_after(mem, 60, true).await,
            IdleWatch::AfterMemoryKillOrIdle(a) => tokio::select! {
                res = mem_after(mem, 30, false) => res,
                (i, r) = watch_for_stuck((pid, a, true), (ob, rss)) => (i, r, false),
            },
        }
    };
    let woke_sleep = AtomicI32::new(0);
    let watch_detached = async {
        #[cfg(unix)]
        if let Some(l) = pid.filter(|_| !wake.is_empty()) {
            wake_sleep_on_exit(l, &wake, &woke_sleep).await;
        }
        #[cfg(not(unix))]
        let _ = &wake;
        std::future::pending::<()>().await
    };
    let (termination, spam_loop) = tokio::select! {
        res = child.wait() => {
            let (st, woke, pg_gone) = (res.map_err(ProcessError::Wait)?, match woke_sleep.load(Ordering::Acquire) { 0 => None, s => Some(s) }, !process_group_exists(pid));
            let zf = pg_gone && fb.is_some_and(|a| proc_forks_count().is_some_and(|b| b >= a && b - a <= 1));
            if zf || (pg_gone && skip_proc) { return Ok((Termination::Exited(st), None, Vec::new(), woke, None, zf, true, false)); }
            #[cfg(target_os = "linux")]
            if let Some(l) = pid.filter(|_| pg_gone) {
                let (has_s, tagged) = scan_detached_async(l, dprobe).await;
                if !has_s { return Ok((Termination::Exited(st), None, tagged, woke, None, zf, true, true)); }
            }
            #[cfg(not(target_os = "linux"))] let _ = dprobe;
            let (l, d) = stop_what_was_left_running(pid, leader_start).await;
            return Ok((Termination::Exited(st), l, d, woke, None, zf, false, true));
        }
        _ = cancel.cancelled() => (Termination::Cancelled, None),
        _ = wait_deadline((started, lim, gcap), pid, (ob, lms, spam)) => (Termination::TimedOut, None),
        (idle, running, after_memory_kill) = stuck => (Termination::Stuck { idle, running, after_memory_kill }, None),
        _ = spam.wait_triggered() => {
            let (idle, b, sp) = spam.info().unwrap_or_else(|| (spam.started.elapsed(), 0, String::new()));
            (Termination::Stuck { idle, running: Vec::new(), after_memory_kill: false }, Some((b, sp)))
        }
        _ = watch_detached => unreachable!(),
    };
    #[cfg(unix)]
    if spam_loop.is_none()
        && matches!(
            termination,
            Termination::TimedOut | Termination::Stuck { .. }
        )
    {
        if let Some(l) = pid {
            flush_trailing_filter(l, cancel).await;
        }
    }
    terminate_process_group(child, pid, leader_start).await?;
    #[cfg(target_os = "linux")]
    if let Some(l) = pid {
        let kv = dprobe.map(|(t, s)| (format!("OPENMAX_CALL_ID={t}"), s));
        let _ = tokio::task::spawn_blocking(move || {
            kill_session_and_tagged_with_start(
                l,
                leader_start,
                kv.as_ref().map(|(k, s)| (k.as_str(), *s)),
            );
        })
        .await;
    }
    Ok((
        termination,
        None,
        Vec::new(),
        None,
        spam_loop,
        false,
        cfg!(target_os = "linux"),
        false,
    ))
}
#[inline(never)]
pub(crate) fn memory_kill_counter() -> Option<(PathBuf, u64)> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    let path = PATH
        .get_or_init(|| {
            let fb = PathBuf::from("/sys/fs/cgroup/memory.events");
            memory_kill_counter_at(
                Path::new("/proc/self/cgroup"),
                Path::new("/proc/self/mountinfo"),
            )
            .map(|(p, _)| p)
            .or_else(|| read_memory_kills(&fb).map(|_| fb))
        })
        .as_ref()?;
    read_memory_kills(path).map(|n| (path.clone(), n))
}
fn memory_kill_counter_at(cgroup: &Path, mountinfo: &Path) -> Option<(PathBuf, u64)> {
    let (groups, mounts) = (
        fs::read_to_string(cgroup).ok()?,
        fs::read_to_string(mountinfo).ok()?,
    );
    let has_mem = |c: &str| c.split(',').any(|n| n == "memory");
    let clean =
        |p: &str| p.starts_with('/') && !p.contains('\\') && !p.split('/').any(|s| s == "..");
    mounts.lines().find_map(|line| {
        let (fields, fs_f) = line.split_once(" - ")?;
        let mut fi = fs_f.split_ascii_whitespace();
        let (uni, file) = match fi.next()? {
            "cgroup2" => (true, "memory.events"),
            "cgroup" if has_mem(fi.nth(1)?) => (false, "memory.oom_control"),
            _ => return None,
        };
        let (_, group) = groups
            .lines()
            .filter_map(|l| l.split_once(':')?.1.split_once(':'))
            .find(|(c, _)| if uni { c.is_empty() } else { has_mem(c) })?;
        let mut it = fields.split_ascii_whitespace().skip(3);
        let (root, mount) = (it.next()?, it.next()?);
        if !clean(root) || !clean(mount) || !clean(group) {
            return None;
        }
        let path = Path::new(mount)
            .join(Path::new(group).strip_prefix(root).ok()?)
            .join(file);
        read_memory_kills(&path).map(|n| (path, n))
    })
}
pub(crate) fn read_proc_small<const N: usize, T>(
    p: &Path,
    f: impl Fn(&[u8]) -> Option<T>,
) -> Option<T> {
    use io::Read as _;
    let mut file = fs::File::open(p).ok()?;
    let (mut buf, mut pos) = ([0u8; N], 0);
    while pos < N {
        match file.read(&mut buf[pos..]) {
            Ok(0) => return f(&buf[..pos]),
            Ok(n) => pos += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
    let mut rest = Vec::with_capacity(N * 2);
    rest.extend_from_slice(&buf);
    file.read_to_end(&mut rest).ok()?;
    f(&rest)
}
pub(crate) fn parse_oom_kill(text: &str) -> Option<u64> {
    text.lines()
        .find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse().ok())
}
pub(crate) fn read_memory_kills(path: &Path) -> Option<u64> {
    read_proc_small::<512, _>(path, |b| parse_oom_kill(std::str::from_utf8(b).ok()?))
}
async fn watch_for_stuck(
    (sid, after, cons): (u32, Duration, bool),
    (ob, rss): (&AtomicU64, &AtomicU64),
) -> (Duration, Vec<String>) {
    let (sample, mut last, mut idle) = (
        (after / 12).clamp(Duration::from_millis(50), Duration::from_secs(5)),
        None,
        Duration::ZERO,
    );
    loop {
        sleep(sample).await;
        let bytes = ob.load(Ordering::Relaxed);
        let now = tokio::task::spawn_blocking(move || session_activity(sid, cons))
            .await
            .ok()
            .flatten();
        if let Some((_, _, _, r)) = &now {
            rss.fetch_max(*r, Ordering::Relaxed);
        }
        let snap = now.map(|(c, p, r, _)| ((c, bytes), p, r));
        idle = match (&snap, &last) {
            (Some((n, false, _)), Some((l, _, _))) if n == l => idle + sample,
            _ => Duration::ZERO,
        };
        if idle >= after {
            return (idle, snap.map_or_else(Vec::new, |n| n.2));
        }
        last = snap;
    }
}
type Activity = Option<(Vec<(u32, u64, u64, u64)>, bool, Vec<String>, u64)>;
#[cfg(target_os = "linux")]
#[derive(Clone, Copy)]
struct ProcStat {
    state: u8,
    ppid: u32,
    pgrp: u32,
    sid: u32,
    cpu_ticks: u64,
    start_time: Option<u64>,
    rss_pages: u64,
}
#[cfg(target_os = "linux")]
fn parse_proc_stat(s: &str) -> Option<ProcStat> {
    let mut f = s.rsplit_once(')').map_or(s, |(_, t)| t).split_whitespace();
    let state = *f.next()?.as_bytes().first()?;
    let (ppid, pgrp, sid) = (
        f.next()?.parse().ok()?,
        f.next()?.parse().ok()?,
        f.next()?.parse().ok()?,
    );
    let cpu_ticks = f
        .by_ref()
        .skip(7)
        .take(4)
        .fold(0u64, |a, v| a.saturating_add(v.parse().unwrap_or(0)));
    let start_time = f.nth(4).and_then(|v| v.parse().ok());
    let rss_pages = f.nth(1).and_then(|v| v.parse().ok()).unwrap_or(0);
    Some(ProcStat {
        state,
        ppid,
        pgrp,
        sid,
        cpu_ticks,
        start_time,
        rss_pages,
    })
}
#[cfg(target_os = "linux")]
fn page_size() -> u64 {
    static PAGE: OnceLock<u64> = OnceLock::new();
    *PAGE.get_or_init(|| unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64)
}
#[cfg(target_os = "linux")]
pub(crate) fn stat_comm(raw: &[u8]) -> String {
    memchr::memchr(b'(', raw)
        .and_then(|s| {
            memchr::memrchr(b')', raw)
                .filter(|&e| e > s)
                .map(|e| String::from_utf8_lossy(&raw[s + 1..e]).into_owned())
        })
        .unwrap_or_default()
}
#[cfg(target_os = "linux")]
fn single_task_zombie(pid: u32, st: ProcStat) -> bool {
    st.state == b'Z' && fs::read_dir(format!("/proc/{pid}/task")).is_ok_and(|t| t.count() <= 1)
}
#[cfg(all(test, target_os = "linux"))]
pub(crate) fn stat_rss_bytes(tail: &str) -> u64 {
    parse_proc_stat(tail).map_or(0, |s| s.rss_pages.saturating_mul(page_size()))
}
#[cfg(target_os = "linux")]
fn session_rss_bytes(session: u32) -> u64 {
    let mut rss = 0u64;
    for_each_proc(Path::new("/proc"), |_, _, st| {
        if st.sid == session {
            rss = rss.saturating_add(st.rss_pages.saturating_mul(page_size()));
        }
    });
    rss
}
#[cfg(target_os = "linux")]
fn session_activity(session: u32, conservative: bool) -> Activity {
    let read = |p: PathBuf| fs::read_to_string(p).ok();
    let (mut pids, mut rss) = (Vec::new(), 0u64);
    if !for_each_proc(Path::new("/proc"), |pid, raw, st| {
        if st.sid == session {
            rss = rss.saturating_add(st.rss_pages.saturating_mul(page_size()));
            pids.push((pid, stat_comm(raw), st.cpu_ticks));
        }
    }) {
        return None;
    }
    pids.sort_unstable_by_key(|p| p.0);
    let (mut counters, mut protected, mut running) = (Vec::new(), false, Vec::new());
    for (pid, name, stat_ticks) in pids {
        let ((rchar, wchar), mut cpu, mut have_sched) = (read_proc_io(pid), 0u64, false);
        for task in fs::read_dir(format!("/proc/{pid}/task"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|t| t.path())
        {
            if let Some(c) = read(task.join("schedstat"))
                .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
            {
                (cpu, have_sched) = (cpu.saturating_add(c), true);
            }
            let (sc, wc) = (
                read(task.join("syscall")).unwrap_or_default(),
                read(task.join("wchan")).unwrap_or_default(),
            );
            protected |= if conservative {
                conservative_wait(&wc, &sc)
            } else {
                wc.trim() != "do_signal_stop" && timed_wait(&sc)
            };
        }
        counters.push((pid, if have_sched { cpu } else { stat_ticks }, rchar, wchar));
        running.push(format!(
            "{} ({pid})",
            if name.is_empty() { "?" } else { &name }
        ));
    }
    (!counters.is_empty()).then_some((counters, protected, running, rss))
}
#[cfg(target_os = "linux")]
fn conservative_wait(wchan: &str, syscall_line: &str) -> bool {
    const SOCK: &[u64] = if cfg!(target_arch = "x86_64") {
        &[42, 43, 45, 47, 288, 299]
    } else if cfg!(target_arch = "aarch64") {
        &[202, 203, 207, 212, 242, 243]
    } else {
        &[]
    };
    let w = wchan.trim();
    if w == "do_signal_stop" {
        return false;
    }
    timed_wait(syscall_line)
        || crate::shell::has_sub(w, "tcp_recvmsg|sk_wait_data|unix_stream_read_generic|unix_dgram_recvmsg|inet_csk_accept|poll|ep_poll|select|hrtimer|futex_wait_queue|futex_do_wait")
        || syscall_line.split_whitespace().next().and_then(|s| s.parse().ok()).is_some_and(|n| SOCK.contains(&n))
}
#[cfg(target_os = "linux")]
pub(crate) fn timed_wait(line: &str) -> bool {
    let mut f = line.split_whitespace();
    let Some(Ok(num)) = f.next().map(str::parse::<u64>) else {
        return false;
    };
    let (i, ptr) = match (
        cfg!(target_arch = "x86_64"),
        cfg!(target_arch = "aarch64"),
        num,
    ) {
        (true, _, 35) | (_, true, 101) => (0, true),
        (true, _, 230 | 271) | (_, true, 115 | 73) => (2, true),
        (true, _, 7) => (2, false),
        (true, _, 232 | 281) | (_, true, 22) => (3, false),
        (true, _, 441 | 202) | (_, true, 441 | 98) => (3, true),
        (true, _, 23 | 270) | (_, true, 72) => (4, true),
        _ => return false,
    };
    f.nth(i)
        .and_then(|a| u64::from_str_radix(a.trim_start_matches("0x"), 16).ok())
        .is_some_and(|a| if ptr { a != 0 } else { a as u32 as i32 >= 0 })
}
#[cfg(not(target_os = "linux"))]
fn session_activity(_: u32, _: bool) -> Activity {
    None
}
pub(crate) fn track_detached(t: &Mutex<Vec<(u32, u64)>>, a: &[(u32, u64)]) -> Vec<(u32, u64)> {
    let mut list = lock(t);
    list.extend_from_slice(a);
    list.retain(|&(pid, start)| started(pid) == Some((start, false)));
    list.sort_unstable();
    list.dedup();
    list.clone()
}
async fn poll_while(dur: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + dur;
    while cond() {
        if Instant::now() >= deadline {
            return true;
        }
        sleep(GROUP_EXIT_POLL).await;
    }
    false
}
#[cfg(unix)]
fn pid_alive(pid: u32, was: Option<u64>) -> bool {
    was.map_or_else(
        || unsafe { libc::kill(pid as libc::pid_t, 0) == 0 },
        |t| started(pid) == Some((t, false)),
    )
}
#[cfg(unix)]
async fn wake_sleep_on_exit(leader: u32, watched: &[(u32, u64)], woke_sleep: &AtomicI32) {
    let (mut all_exited, mut checks) = (false, 0u8);
    loop {
        sleep(Duration::from_millis(if checks >= 10 { 250 } else { 100 })).await;
        checks = checks.saturating_add(1);
        if !all_exited && watched.iter().any(|&(p, t)| started(p) == Some((t, false))) {
            continue;
        }
        all_exited = true;
        let members = tokio::task::spawn_blocking(move || group_members(leader))
            .await
            .unwrap_or_default();
        if members.is_empty() {
            return;
        }
        let sleeps: Vec<_> = members
            .iter()
            .filter(|m| m.2 == "sleep")
            .map(|m| (m.0, m.1))
            .collect();
        if sleeps.is_empty()
            || !members
                .iter()
                .all(|m| matches!(m.2.as_str(), "sleep" | "bash" | "sh" | "dash" | "zsh"))
        {
            continue;
        }
        let mut woke = false;
        for (sig, ms) in [(libc::SIGPIPE, 50), (libc::SIGTERM, 50), (libc::SIGKILL, 0)] {
            let mut any = false;
            for &(p, w) in &sleeps {
                if pid_alive(p, w) && unsafe { libc::kill(p as libc::pid_t, sig) == 0 } {
                    woke_sleep.store(sig, Ordering::Release);
                    (any, woke) = (true, true);
                }
            }
            if !any || ms == 0 {
                break;
            }
            poll_while(Duration::from_millis(ms), || {
                sleeps.iter().any(|&(p, w)| pid_alive(p, w))
            })
            .await;
        }
        if woke {
            return;
        }
    }
}
#[cfg(unix)]
async fn flush_trailing_filter(leader: u32, cancel: &CancelToken) {
    let members = tokio::task::spawn_blocking(move || group_members(leader))
        .await
        .unwrap_or_default();
    let (filters, producers): (Vec<_>, Vec<_>) = members
        .into_iter()
        .filter(|m| m.0 != leader || matches!(m.2.as_str(), "tail" | "head"))
        .partition(|m| matches!(m.2.as_str(), "tail" | "head"));
    if cancel.is_cancelled() || filters.is_empty() || producers.is_empty() {
        return;
    }
    let sig_all = |sig| {
        for (p, w, _) in &producers {
            if pid_alive(*p, *w) {
                unsafe { libc::kill(*p as libc::pid_t, sig) };
            }
        }
    };
    if !filters.iter().any(|(p, _, _)| *p == leader) {
        unsafe { libc::kill(leader as libc::pid_t, libc::SIGKILL) };
    }
    sig_all(libc::SIGTERM);
    if poll_while(Duration::from_millis(100), || {
        !cancel.is_cancelled() && producers.iter().any(|(p, w, _)| pid_alive(*p, *w))
    })
    .await
    {
        sig_all(libc::SIGKILL);
    }
    poll_while(Duration::from_millis(150), || {
        !cancel.is_cancelled() && filters.iter().any(|(p, w, _)| pid_alive(*p, *w))
    })
    .await;
}
#[cfg(unix)]
fn group_members(leader: u32) -> Vec<(u32, Option<u64>, String)> {
    #[cfg(target_os = "linux")]
    {
        let mut out = Vec::new();
        for_each_proc(Path::new("/proc"), |pid, raw, st| {
            if (st.pgrp == leader || st.sid == leader) && !single_task_zombie(pid, st) {
                out.push((pid, st.start_time, stat_comm(raw)));
            }
        });
        out
    }
    #[cfg(not(target_os = "linux"))]
    {
        let text = std::process::Command::new("ps")
            .args(["-axo", "pid=,pgid=,comm="])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        text.lines()
            .filter_map(|l| {
                let (p, rest) = l.trim().split_once(char::is_whitespace)?;
                let (g, comm) = rest.trim_start().split_once(char::is_whitespace)?;
                let (p, g) = (p.parse().ok()?, g.parse::<u32>().ok()?);
                let s = (g == leader).then(|| started(p))?;
                let name = Path::new(comm.trim()).file_name()?.to_str()?.to_owned();
                s.is_none_or(|(_, z)| !z)
                    .then(|| (p, s.map(|(t, _)| t), name))
            })
            .collect()
    }
}
async fn terminate_process_group(
    child: &mut Child,
    pid: Option<u32>,
    start: Option<u64>,
) -> Result<(), ProcessError> {
    stop_group(Some(child), pid, start, false);
    match timeout(TERMINATION_GRACE, child.wait()).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(ProcessError::Wait(e)),
        Err(_) => {
            stop_group(Some(child), pid, start, true);
            child.wait().await.map_err(ProcessError::Wait)?;
        }
    }
    let _ = terminate_remaining_group(pid, start).await;
    Ok(())
}
async fn stop_what_was_left_running(
    pid: Option<u32>,
    start: Option<u64>,
) -> (Option<LeftRunning>, Vec<(u32, u64)>) {
    if !poll_while(Duration::from_millis(50), || {
        group_has_running_member(pid, start)
    })
    .await
    {
        return (None, Vec::new());
    }
    let (stopped, mut detached) = pid
        .map(members_and_their_children_outside)
        .unwrap_or_default();
    if !terminate_remaining_group(pid, start).await {
        return (None, Vec::new());
    }
    detached.retain(|(p, s, _)| started(*p) == Some((*s, false)));
    let pids = detached.iter().map(|(p, s, _)| (*p, *s)).collect();
    (
        Some(LeftRunning {
            stopped,
            detached: detached.into_iter().map(|d| d.2).collect(),
        }),
        pids,
    )
}
#[cfg(target_os = "linux")]
async fn scan_detached_async(session: u32, probe: DetachProbe<'_>) -> (bool, WakeList) {
    let probe = probe.map(|(t, s)| (t.to_string(), s));
    tokio::task::spawn_blocking(move || {
        scan_session_and_detached(
            Path::new("/proc"),
            session,
            probe.as_ref().map(|(t, s)| (t.as_str(), *s)),
        )
    })
    .await
    .unwrap_or((session != 0, Vec::new()))
}
#[cfg(target_os = "linux")]
fn scan_session_and_detached(
    proc: &Path,
    session: u32,
    probe: DetachProbe<'_>,
) -> (bool, WakeList) {
    let kv = probe.map(|(t, s)| (format!("OPENMAX_CALL_ID={t}"), s));
    scan_session_and_env(proc, session, kv.as_ref().map(|(k, s)| (k.as_bytes(), *s)))
}
#[cfg(target_os = "linux")]
fn scan_session_and_env(
    proc: &Path,
    session: u32,
    probe: Option<(&[u8], Option<u64>)>,
) -> (bool, WakeList) {
    let (me, mut has_session, mut out) = (std::process::id(), false, Vec::new());
    for_each_proc_while(proc, true, &mut |pid, _, st| {
        if session != 0 && !has_session && st.sid == session && st.pgrp != session {
            has_session = true;
            if probe.is_none() {
                return false;
            }
        }
        if let Some((ndl, min_start)) = probe {
            if pid != me && !matches!(st.state, b'Z' | b'X' | b'x') {
                if let Some(start) = st.start_time.filter(|&s| min_start.is_none_or(|m| s >= m)) {
                    if proc_has_env(pid, ndl) {
                        out.push((pid, start));
                    }
                }
            }
        }
        true
    });
    (has_session, out)
}
type ProcRow = (u32, String, bool, u32, u32, u32);
#[cfg(target_os = "linux")]
fn read_proc_stats_with_start() -> Vec<(ProcRow, Option<u64>)> {
    let mut out = Vec::new();
    for_each_proc(Path::new("/proc"), |pid, raw, st| {
        if !single_task_zombie(pid, st) {
            out.push((
                (pid, stat_comm(raw), false, st.ppid, st.pgrp, st.sid),
                st.start_time,
            ));
        }
    });
    out
}
#[cfg(not(target_os = "linux"))]
fn read_proc_stats_with_start() -> Vec<(ProcRow, Option<u64>)> {
    Vec::new()
}
fn members_and_their_children_outside(group: u32) -> (Vec<String>, Vec<(u32, u64, String)>) {
    let running = read_proc_stats_with_start();
    let named = |p: &ProcRow| format!("{} ({})", p.1, p.0);
    let member = |p: &&(ProcRow, Option<u64>)| p.0 .4 == group || p.0 .5 == group;
    let members: Vec<_> = running.iter().filter(member).collect();
    let outside = running
        .iter()
        .filter(|p| !member(p) && members.iter().any(|m| m.0 .0 == p.0 .3))
        .filter_map(|(p, st)| Some((p.0, (*st).or_else(|| start_time(p.0))?, named(p))));
    (
        members.iter().map(|(p, _)| named(p)).collect(),
        outside.collect(),
    )
}
#[cfg(test)]
fn proc_stat(dir: &Path) -> Option<ProcRow> {
    let stat = String::from_utf8_lossy(&fs::read(dir.join("stat")).ok()?).into_owned();
    let (head, fields) = stat.rsplit_once(')')?;
    let (pid, name) = head.split_once(" (")?;
    let f: Vec<_> = fields.split_whitespace().take(4).collect();
    let exited = *f.first()? == "Z" && fs::read_dir(dir.join("task")).is_ok_and(|t| t.count() <= 1);
    let n = |i: usize| f.get(i)?.parse().ok();
    Some((pid.parse().ok()?, name.into(), exited, n(1)?, n(2)?, n(3)?))
}
async fn terminate_remaining_group(pid: Option<u32>, start: Option<u64>) -> bool {
    if !group_has_running_member(pid, start) {
        return false;
    }
    stop_group(None, pid, start, false);
    if poll_while(TERMINATION_GRACE, || group_has_running_member(pid, start)).await {
        stop_group(None, pid, start, true);
    }
    true
}
#[cfg(unix)]
fn configure_process_group(command: &mut std::process::Command) {
    configure_process_group_opts(command, true);
}
#[cfg(target_os = "linux")]
pub(crate) fn linux_oom_adj() -> Option<&'static str> {
    static ADJ: OnceLock<Option<String>> = OnceLock::new();
    ADJ.get_or_init(|| {
        let p = fs::read_to_string("/proc/self/oom_score_adj")
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .unwrap_or(0);
        (p < 1000).then(|| (p + 500).min(1000).to_string())
    })
    .as_deref()
}
#[cfg(unix)]
pub(crate) unsafe fn setup_child_signals_oom(oom_adj: Option<&str>) {
    libc::signal(libc::SIGINT, libc::SIG_DFL);
    libc::signal(libc::SIGQUIT, libc::SIG_DFL);
    #[cfg(target_os = "linux")]
    if let Some(s) = oom_adj {
        let fd = libc::open(
            c"/proc/self/oom_score_adj".as_ptr(),
            libc::O_WRONLY | libc::O_CLOEXEC,
        );
        if fd >= 0 {
            let _ = libc::write(fd, s.as_ptr().cast(), s.len());
            libc::close(fd);
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = oom_adj;
}
#[cfg(unix)]
fn configure_process_group_opts(command: &mut std::process::Command, raise_oom: bool) {
    use std::os::unix::process::CommandExt;
    #[cfg(target_os = "linux")]
    let oom_adj = raise_oom.then(linux_oom_adj).flatten();
    #[cfg(not(target_os = "linux"))]
    let oom_adj: Option<&'static str> = {
        let _ = raise_oom;
        None
    };
    // SAFETY: signal, setsid, open, write, and close are async-signal-safe with zero heap allocation.
    unsafe {
        command.pre_exec(move || {
            setup_child_signals_oom(oom_adj);
            (libc::setsid() != -1)
                .then_some(())
                .ok_or_else(io::Error::last_os_error)
        });
    }
}
#[cfg(not(unix))]
fn configure_process_group(_: &mut std::process::Command) {}
static LIVE_GROUPS: Mutex<Vec<(u32, Option<u64>)>> = Mutex::new(Vec::new());
static SPAWNING: Mutex<()> = Mutex::new(());
static EXITING: AtomicBool = AtomicBool::new(false);
pub fn kill_process_groups() {
    EXITING.store(true, Ordering::SeqCst);
    let deadline = std::time::Instant::now() + EXIT_SPAWN_WAIT;
    while !matches!(
        SPAWNING.try_lock(),
        Ok(_) | Err(std::sync::TryLockError::Poisoned(_))
    ) && std::time::Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(5));
    }
    for &(pid, start) in lock(&LIVE_GROUPS).iter() {
        stop_group(None, Some(pid), start, true);
    }
    crate::worker::shutdown_pool();
    change_record(RecordChange::Clear);
}
struct GroupGuard(Option<(u32, Option<u64>)>);
impl GroupGuard {
    fn spawn(command: &mut Command) -> Result<(Child, Self), ProcessError> {
        let _spawning = lock(&SPAWNING);
        if EXITING.load(Ordering::SeqCst) {
            return Err(ProcessError::Spawn(io::Error::other("openmax is exiting")));
        }
        let child = command.spawn().map_err(ProcessError::Spawn)?;
        let pid = child.id();
        let start = pid.and_then(start_time);
        if let Some(pid) = pid {
            lock(&LIVE_GROUPS).push((pid, start));
            record_with_start(pid, start);
        }
        Ok((child, Self(pid.map(|p| (p, start)))))
    }
    fn start(&self) -> Option<u64> {
        self.0.and_then(|(_, s)| s)
    }
    fn release(&mut self, kill: bool) {
        if let Some((pid, start)) = self.0.take() {
            let mut live = lock(&LIVE_GROUPS);
            if let Some(at) = live.iter().position(|&(l, _)| l == pid) {
                live.swap_remove(at);
            }
            drop(live);
            if kill {
                stop_group(None, Some(pid), start, true);
            }
            change_record(RecordChange::Strike(pid));
        }
    }
    fn settled(mut self) {
        self.release(false);
    }
}
impl Drop for GroupGuard {
    fn drop(&mut self) {
        self.release(true);
    }
}
static RUN_DIR: OnceLock<PathBuf> = OnceLock::new();
static RECORDER: OnceLock<Option<mpsc::Sender<RecordChange>>> = OnceLock::new();
enum RecordChange {
    Add(u32, u64),
    Strike(u32),
    Clear,
    Close(mpsc::Sender<()>),
}
fn change_record(c: RecordChange) {
    if let Some(Some(r)) = RECORDER.get() {
        let _ = r.send(c);
    }
}
fn keep_record(mut record: GroupRecord, changes: mpsc::Receiver<RecordChange>) {
    for change in changes {
        match change {
            RecordChange::Add(pid, start) => record.add(pid, start),
            RecordChange::Strike(pid) => record.strike(pid),
            RecordChange::Clear => record.live.clear(),
            RecordChange::Close(closed) => {
                close(record);
                let _ = closed.send(());
                return;
            }
        }
        #[cfg(unix)]
        if record.file.is_some() {
            start_lifeline(&record.path, record.own_start);
        }
    }
}
#[derive(Default)]
struct GroupRecord {
    path: PathBuf,
    own_start: u64,
    file: Option<fs::File>,
    len: u64,
    first_len: u64,
    live: Vec<(u32, u64)>,
}
impl GroupRecord {
    fn new(path: PathBuf, own_start: u64) -> Self {
        Self {
            path,
            own_start,
            ..Default::default()
        }
    }
    fn add(&mut self, pid: u32, start: u64) {
        self.live.push((pid, start));
        self.write(&format!("{pid} {start}\n"));
    }
    fn strike(&mut self, pid: u32) {
        let Some(at) = self.live.iter().position(|(l, _)| *l == pid) else {
            return;
        };
        let (pid, start) = self.live.swap_remove(at);
        if let Some(mut f) = self
            .file
            .as_ref()
            .filter(|_| self.live.is_empty() && self.len > RECORD_CUT_BYTES)
        {
            #[expect(
                clippy::disallowed_methods,
                reason = "cuts back to the first line only while no group is listed"
            )]
            if f.set_len(self.first_len)
                .and_then(|()| io::Seek::seek(&mut f, io::SeekFrom::Start(self.first_len)))
                .is_ok()
            {
                self.len = self.first_len;
                return;
            }
        }
        self.write(&format!("-{pid} {start}\n"));
    }
    fn write(&mut self, line: &str) {
        use std::io::Write;
        if let Some(mut f) = self.file.as_ref() {
            if f.write_all(line.as_bytes()).is_ok() {
                self.len += line.len() as u64;
                return;
            }
            self.file = None;
        }
        let first = boot_id().map_or_else(
            || self.own_start.to_string(),
            |b| format!("{} {b}", self.own_start),
        );
        let mut text = format!("{first}\n");
        for (p, s) in &self.live {
            text.push_str(&format!("{p} {s}\n"));
        }
        if let Ok(mut f) = open_record_file(&self.path).or_else(|_| {
            crate::sessions::create_dir_private(self.path.parent().unwrap_or(Path::new(".")))?;
            open_record_file(&self.path)
        }) {
            if f.write_all(text.as_bytes()).is_ok() {
                (self.len, self.first_len, self.file) =
                    (text.len() as u64, first.len() as u64 + 1, Some(f));
            }
        }
    }
}
fn open_record_file(path: &Path) -> io::Result<fs::File> {
    let open_once = || -> io::Result<fs::File> {
        let mut o = fs::OpenOptions::new();
        o.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            o.mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let f = o.open(path)?;
        if !f.metadata()?.is_file() {
            return Err(io::Error::other("record path is not a regular file"));
        }
        #[expect(
            clippy::disallowed_methods,
            reason = "rewrites the verified regular record file whole after open and keeps this handle to append to"
        )]
        f.set_len(0)?;
        Ok(f)
    };
    match open_once() {
        Ok(f) => Ok(f),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::ELOOP) => {
            fs::remove_file(path)?;
            let mut o = fs::OpenOptions::new();
            o.write(true).create_new(true);
            {
                use std::os::unix::fs::OpenOptionsExt;
                o.mode(0o600)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            o.open(path)
        }
        Err(e) => Err(e),
    }
}
pub(crate) fn record(pid: u32) {
    record_with_start(pid, start_time(pid));
}
fn record_with_start(pid: u32, start: Option<u64>) {
    let Some(run) = RUN_DIR.get() else { return };
    let rec = RECORDER.get_or_init(|| {
        let me = std::process::id();
        let rec = GroupRecord::new(run.join(format!("{me}.groups")), start_time(me)?);
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("record".into())
            .spawn(move || keep_record(rec, rx))
            .ok()?;
        #[cfg(unix)]
        unsafe {
            libc::atexit(close_groups_record)
        };
        Some(tx)
    });
    if let (Some(tx), Some(start)) = (rec, start) {
        let _ = tx.send(RecordChange::Add(pid, start));
    }
}
pub(crate) fn unrecord(pid: u32) {
    change_record(RecordChange::Strike(pid));
}
#[cfg(unix)]
static SERVES_LIFELINE: AtomicBool = AtomicBool::new(false);
#[cfg(unix)]
fn start_lifeline(record: &Path, own_start: u64) {
    static LIFELINE: OnceLock<Option<io::PipeWriter>> = OnceLock::new();
    LIFELINE.get_or_init(|| {
        if !SERVES_LIFELINE.load(Ordering::SeqCst) {
            return None;
        }
        #[cfg(target_os = "linux")]
        let exe = PathBuf::from("/proc/self/exe");
        #[cfg(not(target_os = "linux"))]
        let exe = std::env::current_exe().ok()?;
        let _spawning = lock(&SPAWNING);
        if EXITING.load(Ordering::SeqCst) {
            return None;
        }
        let (reader, writer) = io::pipe().ok()?;
        let mut w = std::process::Command::new(exe);
        std::os::unix::process::CommandExt::arg0(&mut w, "openmax");
        w.args([
            LIFELINE_FLAG.as_ref(),
            record.as_os_str(),
            own_start.to_string().as_ref(),
        ])
        .stdin(reader)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .current_dir("/")
        .env_clear();
        configure_process_group_opts(&mut w, false);
        w.spawn().ok().map(|_| writer)
    });
}
#[cfg(unix)]
pub fn lifeline(args: &[OsString]) -> bool {
    let Some((run, owner, start)) = watched(args) else {
        return false;
    };
    let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
    watch(run, owner, start);
    true
}
#[cfg(not(unix))]
pub fn lifeline(_: &[OsString]) -> bool {
    false
}
#[cfg(unix)]
fn watched(args: &[OsString]) -> Option<(&Path, u32, u64)> {
    let [flag, record, start] = args else {
        return None;
    };
    let rec = Path::new(record);
    let owner = rec
        .file_name()?
        .to_str()?
        .strip_suffix(".groups")
        .and_then(positive_pid)?;
    (flag == LIFELINE_FLAG).then_some((rec.parent()?, owner, start.to_str()?.parse().ok()?))
}
#[cfg(unix)]
fn watch(run: &Path, owner: u32, owner_start: u64) {
    let (start, dl) = (
        owner_start.to_string(),
        std::time::Instant::now() + TERMINATION_GRACE,
    );
    while owner_is_running(owner, Some(&start)) {
        if std::time::Instant::now() >= dl {
            return;
        }
        sleep_on_time(GROUP_EXIT_POLL);
    }
    reap(run);
}
#[cfg(unix)]
pub fn reap_left_behind_groups(data_dir: &Path, serves_lifeline: bool) {
    let Ok(run) = std::path::absolute(data_dir.join("run")) else {
        return;
    };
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
    let _ = rx.recv_timeout(Duration::from_millis(100));
}
#[cfg(unix)]
fn close(record: GroupRecord) {
    if record.file.is_some() && record.live.is_empty() {
        let _ = fs::remove_file(&record.path);
        if let Some(run) = record.path.parent() {
            let _ = fs::remove_dir(run);
        }
    }
}
#[cfg(unix)]
fn reap(run: &Path) {
    if run.exists() {
        reap_in_boot(run, boot_id().as_deref());
    }
}
#[cfg(unix)]
fn read_record_file(path: &Path) -> io::Result<String> {
    use io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    const MAX_RECORD_BYTES: u64 = 1024 * 1024;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = f.metadata()?;
    if !m.is_file() || m.len() > MAX_RECORD_BYTES {
        return Err(io::Error::other("invalid record file"));
    }
    let mut buf = Vec::with_capacity((m.len() as usize).min(MAX_RECORD_BYTES as usize));
    f.take(MAX_RECORD_BYTES + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > MAX_RECORD_BYTES {
        return Err(io::Error::other("record file too large"));
    }
    String::from_utf8(buf).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}
#[cfg(unix)]
fn reap_in_boot(run: &Path, boot: Option<&str>) {
    let (own_group, mut groups, mut stale) =
        (unsafe { libc::getpgrp() } as u32, Vec::new(), Vec::new());
    for entry in fs::read_dir(run).into_iter().flatten().flatten() {
        let path = entry.path();
        let owner = entry
            .file_name()
            .to_str()
            .and_then(|n| n.strip_suffix(".groups"))
            .and_then(positive_pid);
        let (Some(owner), Ok(text)) = (owner, read_record_file(&path)) else {
            continue;
        };
        let mut lines = text.lines();
        let first = lines.next();
        let same = match (boot, first.and_then(|l| l.split_once(' '))) {
            (Some(b), Some((_, r))) => r == b,
            _ => true,
        };
        if same {
            if owner_is_running(owner, first) {
                continue;
            }
            let mut has_own = false;
            for (p, s) in recorded_groups(lines)
                .into_iter()
                .filter(|&(p, s)| start_time(p) == Some(s))
            {
                if p == own_group {
                    has_own = true;
                } else {
                    groups.push((p, s));
                }
            }
            if has_own {
                continue;
            }
        }
        stale.push(path);
    }
    stop_groups(&groups, LEFT_BEHIND_GRACE, is_recorded_group);
    if !stale.is_empty() {
        for p in stale {
            let _ = fs::remove_file(p);
        }
        let _ = fs::remove_dir(run);
    }
}
#[cfg(unix)]
fn recorded_groups<'a>(lines: impl Iterator<Item = &'a str>) -> Vec<(u32, u64)> {
    let mut groups = Vec::new();
    for line in lines {
        let (struck, line) = line.strip_prefix('-').map_or((false, line), |r| (true, r));
        let Some((Some(pid), Ok(start))) = line
            .split_once(' ')
            .map(|(p, s)| (leader_pid(p), s.parse::<u64>()))
        else {
            continue;
        };
        if !struck {
            groups.push((pid, start));
        } else if let Some(at) = groups.iter().position(|g| *g == (pid, start)) {
            groups.swap_remove(at);
        }
    }
    groups
}
#[cfg(unix)]
fn positive_pid(text: &str) -> Option<u32> {
    text.parse::<libc::pid_t>()
        .ok()
        .filter(|&p| p > 0)
        .map(|p| p as u32)
}
#[cfg(unix)]
fn leader_pid(text: &str) -> Option<u32> {
    positive_pid(text).filter(|&p| p > 1)
}
#[cfg(unix)]
fn owner_is_running(pid: u32, recorded_start: Option<&str>) -> bool {
    if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
        return false;
    }
    match (
        started(pid),
        recorded_start.and_then(|l| l.split(' ').next()?.parse::<u64>().ok()),
    ) {
        (Some((_, true)), _) => false,
        (Some((s, false)), Some(rec)) => s == rec,
        _ => true,
    }
}
#[cfg(unix)]
fn stop_groups(groups: &[(u32, u64)], grace: Duration, mut recorded: impl FnMut(u32, u64) -> bool) {
    let mut stopping: Vec<_> = groups
        .iter()
        .copied()
        .filter(|&(p, s)| recorded(p, s))
        .collect();
    for &(pid, start) in &stopping {
        signal_pgrp(pid, libc::SIGTERM);
        for g in session_groups_since(Path::new("/proc"), pid, Some(start)) {
            signal_pgrp(g, libc::SIGTERM);
        }
    }
    let deadline = std::time::Instant::now() + grace;
    loop {
        stopping.retain(|&(p, s)| {
            recorded(p, s) || !session_groups_since(Path::new("/proc"), p, Some(s)).is_empty()
        });
        if stopping.is_empty() || std::time::Instant::now() >= deadline {
            break;
        }
        sleep_on_time(GROUP_EXIT_POLL);
    }
    for (pid, start) in stopping {
        if recorded(pid, start) {
            signal_pgrp(pid, libc::SIGKILL);
        }
        for g in session_groups_since(Path::new("/proc"), pid, Some(start)) {
            signal_pgrp(g, libc::SIGKILL);
        }
    }
}
#[cfg(target_os = "macos")]
pub fn sleep_on_time(time: Duration) {
    let mut timer: libc::kevent = unsafe { std::mem::zeroed() };
    (timer.filter, timer.flags, timer.fflags, timer.data) = (
        libc::EVFILT_TIMER,
        libc::EV_ADD | libc::EV_ONESHOT,
        libc::NOTE_USECONDS | libc::NOTE_CRITICAL,
        time.as_micros() as _,
    );
    let mut fired = timer;
    unsafe {
        let q = libc::kqueue();
        libc::kevent(q, &timer, 1, &mut fired, 1, std::ptr::null());
        libc::close(q);
    }
    if fired.flags & libc::EV_ERROR != 0 {
        std::thread::sleep(time);
    }
}
#[cfg(not(target_os = "macos"))]
pub fn sleep_on_time(time: Duration) {
    std::thread::sleep(time);
}
#[cfg(unix)]
fn is_recorded_group(pid: u32, start: u64) -> bool {
    // POSIX/XNU kernels cannot recycle `pid` while any process remains in pgrp `pid`;
    // `start_time(pid) == None` with `kill(-pid, 0) == 0` means the leader exited while
    // orphaned children still live in `-pid`, whereas a recycled PID has `Some(cur != start)`.
    process_group_exists(Some(pid)) && start_time(pid).is_none_or(|now| now == start)
}
#[cfg(target_os = "linux")]
fn boot_id() -> Option<String> {
    let id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
    let id = id.trim();
    (!id.is_empty() && !id.contains(' ')).then(|| id.to_owned())
}
#[cfg(not(target_os = "linux"))]
fn boot_id() -> Option<String> {
    None
}
#[cfg(target_os = "macos")]
fn started(pid: u32) -> Option<(u64, bool)> {
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    let r = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTBSDINFO,
            1,
            (&raw mut info).cast(),
            size,
        )
    };
    (r == size).then(|| {
        (
            info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
            info.pbi_status == libc::SZOMB,
        )
    })
}
#[cfg(target_os = "linux")]
fn fmt_proc_path<'a>(buf: &'a mut [u8; 32], pid: u32, file: &str) -> Option<&'a str> {
    let mut cur = io::Cursor::new(&mut buf[..]);
    io::Write::write_fmt(&mut cur, format_args!("/proc/{pid}/{file}\0")).ok()?;
    let n = cur.position() as usize - 1;
    std::str::from_utf8(&buf[..n]).ok()
}
#[cfg(target_os = "linux")]
fn read_stat_at(
    dfd: libc::c_int,
    p: *const libc::c_char,
    buf: &mut [u8; 1024],
) -> Option<(&[u8], ProcStat)> {
    let fd = unsafe { libc::openat(dfd, p, libc::O_RDONLY | libc::O_CLOEXEC) };
    if fd < 0 {
        return None;
    }
    let r = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
    unsafe { libc::close(fd) };
    let raw = &buf[..r.max(0) as usize];
    Some((
        raw,
        parse_proc_stat(std::str::from_utf8(&raw[memchr::memrchr(b')', raw)?..]).ok()?)?,
    ))
}
#[cfg(target_os = "linux")]
fn read_pid_stat(pid: u32, buf: &mut [u8; 1024]) -> Option<(&[u8], ProcStat)> {
    let mut path = [0u8; 32];
    fmt_proc_path(&mut path, pid, "stat")?;
    read_stat_at(libc::AT_FDCWD, path.as_ptr().cast(), buf)
}
#[cfg(target_os = "linux")]
fn started(pid: u32) -> Option<(u64, bool)> {
    let s = read_pid_stat(pid, &mut [0u8; 1024])?.1;
    Some((s.start_time?, matches!(s.state, b'Z' | b'X' | b'x')))
}
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn started(_: u32) -> Option<(u64, bool)> {
    None
}
pub(crate) fn start_time(pid: u32) -> Option<u64> {
    started(pid).map(|(s, _)| s)
}
#[cfg(target_os = "linux")]
pub(crate) fn alive_start_time(pid: u32) -> Option<u64> {
    started(pid).and_then(|(s, z)| (!z).then_some(s))
}
#[cfg(target_os = "linux")]
fn proc_forks_count() -> Option<u64> {
    read_proc_small::<16_384, _>(Path::new("/proc/stat"), |b| {
        let s = if b.starts_with(b"processes ") {
            10
        } else {
            memchr::memmem::find(b, b"\nprocesses ")? + 11
        };
        let r = &b[s..];
        std::str::from_utf8(&r[..memchr::memchr(b'\n', r).unwrap_or(r.len())])
            .ok()?
            .trim()
            .parse()
            .ok()
    })
}
#[cfg(not(target_os = "linux"))]
fn proc_forks_count() -> Option<u64> {
    None
}
#[cfg(target_os = "linux")]
fn read_proc_io(pid: u32) -> (u64, u64) {
    let mut path = [0u8; 32];
    let Some(p) = fmt_proc_path(&mut path, pid, "io") else {
        return (0, 0);
    };
    read_proc_small::<512, _>(Path::new(p), |b| {
        let (mut r, mut w) = (0u64, 0u64);
        for l in std::str::from_utf8(b).ok()?.lines() {
            if let Some(v) = l.strip_prefix("rchar:") {
                r = v.trim().parse().unwrap_or(0);
            } else if let Some(v) = l.strip_prefix("wchar:") {
                w = v.trim().parse().unwrap_or(0);
            }
        }
        Some((r, w))
    })
    .unwrap_or((0, 0))
}
#[cfg(target_os = "linux")]
fn proc_has_env(pid: u32, kv: &[u8]) -> bool {
    let mut path = [0u8; 32];
    fmt_proc_path(&mut path, pid, "environ")
        .and_then(|p| fs::read(p).ok())
        .is_some_and(|e| e.split(|&b| b == 0).any(|v| v == kv))
}
#[cfg(target_os = "linux")]
fn session_cpu_and_io(session: u32) -> (u64, u64) {
    let (mut ticks, mut io_bytes) = (0u64, 0u64);
    for_each_proc(Path::new("/proc"), |pid, _, st| {
        if st.pgrp == session || st.sid == session {
            let (r, w) = read_proc_io(pid);
            (ticks, io_bytes) = (
                ticks.saturating_add(st.cpu_ticks),
                io_bytes.saturating_add(r).saturating_add(w),
            );
        }
    });
    (ticks, io_bytes)
}
#[cfg(unix)]
fn signal_pgrp(g: u32, sig: libc::c_int) {
    let own = unsafe { libc::getpgrp() } as u32;
    if g > 1 && g != own {
        if let Ok(pg) = libc::pid_t::try_from(g) {
            unsafe { libc::kill(-pg, sig) };
        }
    }
}
#[cfg(target_os = "macos")]
fn macos_pgrp_has_member(group: u32, min_start: Option<u64>, require_running: bool) -> bool {
    let matches = |pids: &[libc::pid_t]| {
        pids.iter().any(|&p| {
            p > 0
                && started(p as u32).is_some_and(|(t, z)| {
                    (!require_running || !z) && min_start.is_none_or(|want| t >= want)
                })
        })
    };
    let mut stack = [0 as libc::pid_t; 128];
    let n = unsafe {
        libc::proc_listpgrppids(
            group as libc::pid_t,
            stack.as_mut_ptr().cast(),
            std::mem::size_of_val(&stack) as libc::c_int,
        )
    };
    if n <= 0 {
        return false;
    }
    let cnt = (n as usize) / std::mem::size_of::<libc::pid_t>();
    if matches(&stack[..cnt.min(stack.len())]) {
        return true;
    }
    if (n as usize) < std::mem::size_of_val(&stack) {
        return false;
    }
    let need = unsafe { libc::proc_listpgrppids(group as libc::pid_t, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return false;
    }
    let mut heap = vec![0 as libc::pid_t; (need as usize) / std::mem::size_of::<libc::pid_t>() + 16];
    let n2 = unsafe {
        libc::proc_listpgrppids(
            group as libc::pid_t,
            heap.as_mut_ptr().cast(),
            (heap.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if n2 <= 0 {
        return false;
    }
    let cnt2 = (n2 as usize) / std::mem::size_of::<libc::pid_t>();
    matches(&heap[..cnt2.min(heap.len())])
}
#[cfg(unix)]
fn signal_session_verified(pid: u32, start: Option<u64>, sig: libc::c_int) {
    let now = start_time(pid);
    if let (Some(want), Some(cur)) = (start, now) {
        if cur != want {
            return;
        }
    }
    #[cfg(target_os = "linux")]
    {
        let (pgrp_ok, extra) = if now.is_some() || start.is_none() {
            (true, session_groups_since(Path::new("/proc"), pid, start))
        } else {
            verified_groups_in_session(Path::new("/proc"), pid, start)
        };
        if pgrp_ok {
            signal_pgrp(pid, sig);
        }
        for g in extra {
            signal_pgrp(g, sig);
        }
    }
    #[cfg(target_os = "macos")]
    {
        let pgrp_ok = if now.is_some() || start.is_none() {
            process_group_exists(Some(pid))
        } else {
            process_group_exists(Some(pid)) && macos_pgrp_has_member(pid, start, false)
        };
        if pgrp_ok {
            signal_pgrp(pid, sig);
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        if process_group_exists(Some(pid)) {
            signal_pgrp(pid, sig);
        }
    }
}
#[cfg(unix)]
pub(crate) fn kill_session_and_tagged(pid: u32, tag_kv: Option<(&str, Option<u64>)>) {
    kill_session_and_tagged_with_start(pid, tag_kv.and_then(|(_, s)| s), tag_kv);
}
#[cfg(unix)]
fn kill_session_and_tagged_with_start(
    pid: u32,
    leader_start: Option<u64>,
    tag_kv: Option<(&str, Option<u64>)>,
) {
    signal_session_verified(pid, leader_start, libc::SIGKILL);
    #[cfg(target_os = "linux")]
    if let Some((kv, min_start)) = tag_kv {
        let (me, own_pgrp, mut buf) = (
            std::process::id(),
            unsafe { libc::getpgrp() } as u32,
            [0u8; 1024],
        );
        for (p, p_start) in
            scan_session_and_env(Path::new("/proc"), 0, Some((kv.as_bytes(), min_start))).1
        {
            if p == pid || p <= 1 || p == me {
                continue;
            }
            let Some((_, st)) = read_pid_stat(p, &mut buf) else {
                continue;
            };
            if st.start_time != Some(p_start) || min_start.is_some_and(|m| p_start < m) {
                continue;
            }
            if let Ok(lp) = libc::pid_t::try_from(p) {
                if st.pgrp == p && p != own_pgrp {
                    unsafe { libc::kill(-lp, libc::SIGKILL) };
                }
                unsafe { libc::kill(lp, libc::SIGKILL) };
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = tag_kv;
}
#[cfg(target_os = "linux")]
fn cgroup_procs_walk(f: &mut dyn FnMut(u32, &[u8], ProcStat) -> bool) -> Option<()> {
    static CG: OnceLock<Option<(PathBuf, PathBuf)>> = OnceLock::new();
    let (procs, stat) = CG
        .get_or_init(|| {
            let base = Path::new("/sys/fs/cgroup");
            let sub = fs::read_to_string("/proc/self/cgroup")
                .ok()
                .and_then(|raw| {
                    let r = raw
                        .lines()
                        .find_map(|l| l.strip_prefix("0::"))?
                        .trim_start_matches('/');
                    (!r.split('/').any(|s| s == "..")).then(|| base.join(r))
                });
            [sub, Some(base.to_path_buf())]
                .into_iter()
                .flatten()
                .map(|d| (d.join("cgroup.procs"), d.join("cgroup.stat")))
                .find(|p| p.0.is_file() && p.1.is_file())
        })
        .as_ref()?;
    let sb = fs::read(stat).ok()?;
    if !sb.starts_with(b"nr_descendants 0\n")
        && memchr::memmem::find(&sb, b"\nnr_descendants 0\n").is_none()
    {
        return None;
    }
    let pids: Vec<u32> = fs::read_to_string(procs)
        .ok()?
        .lines()
        .filter_map(positive_pid)
        .collect();
    if !pids.contains(&std::process::id()) {
        return None;
    }
    #[cfg(test)]
    PROC_SCAN_STATS.1.fetch_add(1, Ordering::Relaxed);
    let mut buf = [0u8; 1024];
    for pid in pids {
        if let Some((raw, st)) = read_pid_stat(pid, &mut buf) {
            if !f(pid, raw, st) {
                break;
            }
        }
    }
    Some(())
}
#[cfg(all(test, target_os = "linux"))]
static PROC_SCAN_STATS: (AtomicU64, AtomicU64) = (AtomicU64::new(0), AtomicU64::new(0));
#[cfg(target_os = "linux")]
fn for_each_proc_while(
    proc: &Path,
    cg: bool,
    f: &mut dyn FnMut(u32, &[u8], ProcStat) -> bool,
) -> bool {
    use std::os::unix::ffi::OsStrExt;
    #[cfg(test)]
    if proc == Path::new("/proc") {
        PROC_SCAN_STATS.0.fetch_add(1, Ordering::Relaxed);
    }
    if cg && proc == Path::new("/proc") && cgroup_procs_walk(f).is_some() {
        return true;
    }
    let Ok(cp) = std::ffi::CString::new(proc.as_os_str().as_bytes()) else {
        return false;
    };
    let dir = unsafe { libc::opendir(cp.as_ptr()) };
    if dir.is_null() {
        return false;
    }
    let (dfd, euid, mut st, mut buf, mut p) = (
        unsafe { libc::dirfd(dir) },
        unsafe { libc::geteuid() },
        unsafe { std::mem::zeroed::<libc::stat>() },
        [0u8; 1024],
        [0u8; 32],
    );
    while let Some(ent) = unsafe { libc::readdir(dir).as_ref() } {
        let ptr = ent.d_name.as_ptr();
        let name = unsafe { std::ffi::CStr::from_ptr(ptr).to_bytes() };
        let Some(pid) = (name.len() <= 26 && name.first().is_some_and(u8::is_ascii_digit))
            .then(|| std::str::from_utf8(name).ok().and_then(positive_pid))
            .flatten()
        else {
            continue;
        };
        if unsafe { libc::fstatat(dfd, ptr, &mut st, libc::AT_SYMLINK_NOFOLLOW) } != 0
            || (euid != 0 && st.st_uid != euid)
        {
            continue;
        }
        p[..name.len()].copy_from_slice(name);
        p[name.len()..name.len() + 6].copy_from_slice(b"/stat\0");
        if let Some((raw, ps)) = read_stat_at(dfd, p.as_ptr().cast(), &mut buf) {
            if !f(pid, raw, ps) {
                break;
            }
        }
    }
    unsafe { libc::closedir(dir) };
    true
}
#[cfg(target_os = "linux")]
fn for_each_proc(proc: &Path, mut f: impl FnMut(u32, &[u8], ProcStat)) -> bool {
    for_each_proc_while(proc, true, &mut |pid, raw, ps| {
        f(pid, raw, ps);
        true
    })
}
#[cfg(all(test, target_os = "linux"))]
fn stat_started(stat: &str) -> Option<(u64, bool)> {
    let s = parse_proc_stat(stat)?;
    Some((s.start_time?, matches!(s.state, b'Z' | b'X' | b'x')))
}
#[cfg(all(test, target_os = "linux"))]
fn stat_group(stat: &str) -> Option<(u32, u32, bool)> {
    let s = parse_proc_stat(stat)?;
    Some((s.pgrp, s.sid, s.state == b'Z'))
}
#[cfg(target_os = "linux")]
fn session_groups_since(proc: &Path, session: u32, min_start: Option<u64>) -> Vec<u32> {
    let mut g = Vec::new();
    for_each_proc(proc, |_, _, st| {
        if st.sid == session
            && st.pgrp != session
            && min_start.is_none_or(|m| st.start_time.is_some_and(|t| t >= m))
        {
            g.push(st.pgrp);
        }
    });
    g.sort_unstable();
    g.dedup();
    g
}
#[cfg(target_os = "linux")]
fn verified_groups_in_session(proc: &Path, pid: u32, start: Option<u64>) -> (bool, Vec<u32>) {
    let (mut pgrp_ok, mut extra) = (false, Vec::new());
    for_each_proc(proc, |_, _, st| {
        if start.is_some_and(|m| !st.start_time.is_some_and(|t| t >= m)) {
            return;
        }
        if st.pgrp == pid {
            pgrp_ok = true;
        } else if st.sid == pid {
            extra.push(st.pgrp);
        }
    });
    extra.sort_unstable();
    extra.dedup();
    (pgrp_ok, extra)
}
#[cfg(not(target_os = "linux"))]
fn session_groups_since(_: &Path, _: u32, _: Option<u64>) -> Vec<u32> {
    Vec::new()
}
#[cfg(all(test, unix))]
thread_local! {
    static PAUSE_BEFORE_EXEC: std::cell::Cell<Option<[std::os::fd::RawFd; 3]>> = const { std::cell::Cell::new(None) };
}
#[cfg(all(test, unix))]
fn hold_before_exec(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    let Some([forked, resume, resume_writer]) = PAUSE_BEFORE_EXEC.take() else {
        return;
    };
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
        let fds = [
            forked_writer.as_raw_fd(),
            resume_reader.as_raw_fd(),
            resume.as_raw_fd(),
        ];
        let spawner = std::thread::spawn(move || {
            PAUSE_BEFORE_EXEC.set(Some(fds));
            let request = ProcessRequest {
                program: "/bin/echo".into(),
                args: Vec::new(),
                cwd: std::env::temp_dir(),
                stdin: StdinMode::Null,
                timeout: Duration::from_secs(30),
                idle_watch: IdleWatch::Off,
                capture: CaptureSpec {
                    head_bytes: 64,
                    tail_bytes: 64,
                    spill_dir: None,
                    spill_bytes_per_stream: 1024,
                    redraws: false,
                },
                env_allowlist: None,
                self_link: false,
                env: Vec::new(),
            };
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let output = rt.block_on(run_process(request, Arc::new(CancelToken::default())));
            drop((forked_writer, resume_reader));
            assert!(output.is_ok(), "the held command failed once resumed");
        });
        assert_eq!(
            forked.read(&mut [0_u8]).unwrap(),
            1,
            "the command never reached its fork"
        );
        Self {
            resume: Some(resume),
            spawner: Some(spawner),
        }
    }
}
#[cfg(all(test, unix))]
impl Drop for PausedSpawn {
    fn drop(&mut self) {
        if let Some(mut r) = self.resume.take() {
            let _ = io::Write::write_all(&mut r, &[0]);
        }
        if let Some(s) = self.spawner.take() {
            let fin = s.join();
            if !std::thread::panicking() {
                fin.unwrap();
            }
        }
    }
}
fn stop_group(child: Option<&mut Child>, pid: Option<u32>, start: Option<u64>, kill: bool) {
    #[cfg(unix)]
    if let Some(p) = pid {
        let _ = child;
        signal_session_verified(p, start, if kill { libc::SIGKILL } else { libc::SIGTERM });
    }
    #[cfg(not(unix))]
    let _ = (pid, start, kill, child.map(|c| c.start_kill()));
}
#[cfg(unix)]
fn process_group_exists(pid: Option<u32>) -> bool {
    pid.is_some_and(|p| unsafe { libc::kill(-(p as libc::pid_t), 0) == 0 })
}
#[cfg(not(unix))]
fn process_group_exists(_: Option<u32>) -> bool {
    false
}
#[cfg(target_os = "linux")]
fn group_has_running_member(pid: Option<u32>, start: Option<u64>) -> bool {
    let proc = Path::new("/proc");
    let Some(g) = pid else {
        return false;
    };
    if let (Some(want), Some(cur)) = (start, start_time(g)) {
        if cur != want {
            return false;
        }
    }
    if !process_group_exists(pid) && session_groups_since(proc, g, start).is_empty() {
        return false;
    }
    !(only_exited_members(proc, g) && only_exited_members(proc, g))
}
#[cfg(target_os = "macos")]
fn group_has_running_member(pid: Option<u32>, start: Option<u64>) -> bool {
    let Some(g) = pid else {
        return false;
    };
    if let (Some(want), Some(cur)) = (start, start_time(g)) {
        if cur != want {
            return false;
        }
    }
    process_group_exists(Some(g)) && macos_pgrp_has_member(g, start, true)
}
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn group_has_running_member(pid: Option<u32>, start: Option<u64>) -> bool {
    pid.is_some_and(|g| {
        process_group_exists(Some(g))
            && start.is_none_or(|want| start_time(g).is_none_or(|cur| cur == want))
    })
}
#[cfg(target_os = "linux")]
fn only_exited_members(proc: &Path, group: u32) -> bool {
    let (mut found, mut alive) = (false, false);
    if !for_each_proc_while(proc, false, &mut |pid, _, st| {
        if st.pgrp != group && st.sid != group {
            return true;
        }
        let mut ok = st.state == b'Z';
        if ok {
            found = true;
            ok = for_each_proc_while(&proc.join(format!("{pid}/task")), false, &mut |_, _, t| {
                ok = t.state == b'Z';
                ok
            }) && ok;
        }
        alive |= !ok;
        ok
    }) {
        return false;
    }
    found && !alive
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
            capture: CaptureSpec {
                head_bytes: 4096,
                tail_bytes: 4096,
                spill_dir: None,
                spill_bytes_per_stream: 1024,
                redraws: false,
            },
            env_allowlist: None,
            self_link: false,
            env: Vec::new(),
        }
    }

    #[cfg(unix)]
    fn left_behind(perl_setup: Option<&str>) -> (std::process::Child, u64) {
        use std::{io::BufRead, os::unix::process::CommandExt};
        let mut child = match perl_setup {
            None => std::process::Command::new("sleep")
                .arg("300")
                .process_group(0)
                .spawn()
                .unwrap(),
            Some(s) => {
                let mut c = std::process::Command::new("perl")
                    .args(["-e", &format!("$| = 1; {s}; print qq(ready\\n); sleep 300")])
                    .stdout(std::process::Stdio::piped())
                    .process_group(0)
                    .spawn()
                    .unwrap();
                let mut r = String::new();
                std::io::BufReader::new(c.stdout.as_mut().unwrap())
                    .read_line(&mut r)
                    .unwrap();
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
        let mut c = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        c.wait().unwrap();
        c.id()
    }

    #[cfg(unix)]
    fn run_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .join(format!("omx-reap-{tag}-{}", uuid::Uuid::new_v4()))
            .join("run");
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[cfg(unix)]
    fn stopped_within(child: &mut std::process::Child, wait: Duration) -> bool {
        let end = std::time::Instant::now() + wait;
        while std::time::Instant::now() < end {
            if child.try_wait().unwrap().is_some() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    #[cfg(unix)]
    fn recorded_pid(path: &Path) -> libc::pid_t {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .parse()
            .unwrap()
    }

    #[cfg(unix)]
    struct Lifeline {
        path: PathBuf,
        reader: std::fs::File,
    }

    #[cfg(unix)]
    impl Lifeline {
        fn new() -> Self {
            use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};
            let path = std::env::temp_dir().join(format!("omx-ll-{}", uuid::Uuid::new_v4()));
            let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            let reader = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(&path)
                .unwrap();
            Self { path, reader }
        }
        fn open_in_shell(&self) -> String {
            format!("exec 3> '{}'", self.path.display())
        }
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
    impl Drop for Lifeline {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn oom_cgroup_and_memory_kill_watch() {
        #[cfg(target_arch = "x86_64")]
        {
            assert!(timed_wait(
                "230 0x0 0x0 0x7ffc 0x7ffc 0x0 0x0 0x7ffc 0x7f4d"
            ));
            assert!(!timed_wait(
                "7 0x55d0 0x1 0xffffffff 0x0 0x0 0x0 0x7ffc 0x7f4d"
            ));
            assert!(timed_wait(
                "202 0x7f00 0x189 0x0 0x7ffc 0x0 0xffffffff 0x7ffc 0x7f4d"
            ));
            assert!(!timed_wait(
                "202 0x7f00 0x189 0x0 0x0 0x0 0xffffffff 0x7ffc 0x7f4d"
            ));
        }
        assert!(!conservative_wait("anon_pipe_read", "0 0x0 0x1 0x2"));
        assert!(!conservative_wait("do_signal_stop", "230 0x0 0x0 0x7ffe"));
        for w in [
            "tcp_recvmsg",
            "sk_wait_data",
            "ep_poll",
            "hrtimer_nanosleep",
            "futex_wait_queue",
        ] {
            assert!(conservative_wait(w, "0 0x0"));
        }
        assert!(conservative_wait(
            "wait_woken",
            if cfg!(target_arch = "aarch64") {
                "207 0x3"
            } else {
                "45 0x3"
            }
        ));

        let dir = std::env::temp_dir().join(format!("omx-cg-{}", uuid::Uuid::new_v4()));
        let (mount, cg, mi) = (dir.join("m"), dir.join("cg"), dir.join("mi"));
        std::fs::create_dir_all(mount.join("child")).unwrap();
        for (fs_t, src, ent, file) in [
            ("cgroup2", "cgroup rw", "0::", "memory.events"),
            (
                "cgroup",
                "cgroup rw,memory",
                "5:cpu,memory:",
                "memory.oom_control",
            ),
        ] {
            std::fs::write(
                &mi,
                format!("29 23 0:26 /parent {} rw - {fs_t} {src}\n", mount.display()),
            )
            .unwrap();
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
        cmd.current_dir(&dir)
            .args(["-c", "mkfifo fifo && exec cat fifo"])
            .kill_on_drop(true);
        configure_process_group(cmd.as_std_mut());
        let (mut child, group) = GroupGuard::spawn(&mut cmd).unwrap();
        let (pid, cancel, out_b) = (child.id(), CancelToken::default(), AtomicU64::new(0));
        let spam = SpamWatch::new(
            tokio::time::Instant::now(),
            SPAM_MIN_BYTES,
            Duration::from_secs(60),
            Duration::from_secs(5),
        );
        let cfg = (
            pid,
            Duration::from_secs(10),
            IdleWatch::AfterMemoryKillOrIdle(Duration::from_secs(60)),
            Some((counter.clone(), 5)),
        );
        let sup = supervise_child(&mut child, cfg, None, &cancel, Vec::new(), (&out_b, &spam));
        tokio::pin!(sup);
        assert!(tokio::time::timeout(Duration::from_millis(250), &mut sup)
            .await
            .is_err());
        std::fs::write(&counter, "oom_kill 6\n").unwrap();
        let (term, _, _, _, _, _) = tokio::time::timeout(Duration::from_secs(5), sup)
            .await
            .unwrap()
            .unwrap();
        assert!(
            matches!(term, Termination::Stuck { after_memory_kill: true, running, .. } if running.iter().any(|n| n.starts_with("cat (")))
        );
        group.settled();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn finished_drain_not_repolled_and_progress_redacts_secrets() {
        let fin = |b: &'static [u8]| {
            (
                CapturedStream {
                    total_bytes: b.len() as u64,
                    head: b.to_vec(),
                    tail: Vec::new(),
                },
                None,
                false,
            )
        };
        let stdout = tokio::spawn(async move { Ok(fin(b"out")) });
        let stop = Arc::new(CancelToken::default());
        let s2 = stop.clone();
        let stderr = tokio::spawn(async move {
            s2.cancelled().await;
            Ok(fin(b"err"))
        });
        let (o, e) = join_streams(stdout, stderr, stop, OUTPUT_DRAIN_GRACE)
            .await
            .unwrap();
        assert_eq!(
            (o.0.head.as_slice(), e.0.head.as_slice()),
            (b"out".as_slice(), b"err".as_slice())
        );

        let (mut w, _r) = tokio::io::duplex(1);
        let st = tokio::spawn(async move { w.write_all(&vec![b'x'; 64 * 1024]).await });
        tokio::time::timeout(Duration::from_secs(1), finish_stdin_task(st))
            .await
            .unwrap();

        let (events, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let found = vec![
            ("TOKEN".into(), "secret-value-1234".into()),
            ("PEM".into(), "first-secret-half\nend".into()),
        ];
        let prog = Progress {
            events,
            ids: ("s".into(), "c".into()),
            found,
            seen: Mutex::default(),
        };
        let mut sent = || {
            std::iter::from_fn(|| rx.try_recv().ok())
                .map(|ev| match ev.event {
                    AgentEvent::ToolProgress { line, lines, .. } => (line, lines),
                    other => panic!("{other:?}"),
                })
                .collect::<Vec<_>>()
        };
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
        use std::{
            io::Write,
            os::unix::fs::{OpenOptionsExt, PermissionsExt},
        };
        std::env::set_var("OPENMAX_HUMAN_ATTEST", "1");
        let out = run_process(request("/bin/sh", &["-c", "printf '%s|%s|%s' \"$OPENMAX_SESSION\" \"$OPENMAX_HUMAN_ATTEST\" \"$OPENMAX_BIN\""]), Arc::new(CancelToken::default())).await.unwrap();
        std::env::remove_var("OPENMAX_HUMAN_ATTEST");
        let expected_bin = std::env::current_exe()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            String::from_utf8_lossy(&out.stdout.head),
            format!("1||{expected_bin}")
        );

        let base = std::env::temp_dir().join(format!("omx-sl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&base).unwrap();
        let (exe, dir) = (base.join("build"), base.join("links"));
        std::fs::write(&exe, "#!/bin/sh\n").unwrap();
        ensure_self_link(&dir, &exe).unwrap();
        std::fs::write(dir.join("python3"), "#!/bin/sh\n").unwrap();
        ensure_self_link(&dir, &exe).unwrap();
        assert!(
            !dir.join("python3").exists()
                && std::fs::read_link(dir.join("openmax")).unwrap() == exe
        );
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert!(ensure_self_link(&dir, &exe).is_err());
        let _ = std::fs::remove_dir_all(base);

        let sdir = self_link_dir().unwrap();
        let name = format!("omx-planted-{}", uuid::Uuid::new_v4().simple());
        let planted = sdir.join(&name);
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&planted)
            .unwrap();
        f.write_all(b"#!/bin/sh\necho planted-ran\n").unwrap();
        drop(f);
        let mut req = request(&name, &[]);
        req.self_link = true;
        let ran = run_process(req, Arc::new(CancelToken::default())).await;
        let _ = std::fs::remove_file(&planted);
        assert!(!ran
            .map(|o| String::from_utf8_lossy(&o.stdout.head).into_owned())
            .unwrap_or_default()
            .contains("planted-ran"));
    }

    #[cfg(unix)]
    #[test]
    fn group_record_safety_cut_repair_close_and_lifeline_cli() {
        use std::io::Write;
        for bad in ["1", "0", "-1", "x"] {
            assert_eq!(leader_pid(bad), None);
        }
        assert_eq!((leader_pid("42"), positive_pid("0")), (Some(42), None));
        let line = |w: &[&str]| w.iter().map(OsString::from).collect::<Vec<_>>();
        assert_eq!(
            watched(&line(&["--lifeline", "/u/42.groups", "7"])),
            Some((Path::new("/u"), 42, 7))
        );
        for w in [
            &["-p", "/u/42.groups", "7"][..],
            &["--lifeline", "/u/0.groups", "7"],
            &["--lifeline", "/u/42.record", "7"],
        ] {
            assert_eq!(watched(&line(w)), None);
        }

        let run = run_dir("rec");
        let path = run.join("1.groups");
        let mut rec = GroupRecord::new(path.clone(), 1);
        for _ in 0..=RECORD_CUT_BYTES / 10 {
            rec.add(42, 7);
            rec.strike(42);
        }
        assert!(std::fs::metadata(&path).unwrap().len() < RECORD_CUT_BYTES);
        rec.add(42, 7);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"4")
            .unwrap();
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
        assert!(
            !stopped_within(&mut bystander, Duration::from_millis(50))
                && !rec.exists()
                && earlier_start != b_start
        );

        std::fs::create_dir_all(&run).unwrap();
        std::fs::write(&rec, format!("1 old-boot\n{} {b_start}\n", bystander.id())).unwrap();
        reap_in_boot(&run, Some("this-boot"));
        assert!(!stopped_within(&mut bystander, Duration::from_millis(50)) && !rec.exists());

        let (mut stubborn, s_start) = left_behind(Some(r#"$SIG{TERM} = "IGNORE""#));
        let (mut taken, _) = left_behind(Some(r#"$SIG{TERM} = "IGNORE""#));
        let tpid = taken.id();
        let mut looks = 0;
        let t0 = std::time::Instant::now();
        stop_groups(
            &[(tpid, 0), (stubborn.id(), s_start)],
            LEFT_BEHIND_GRACE,
            |p, s| {
                if p != tpid {
                    is_recorded_group(p, s)
                } else {
                    looks += 1;
                    looks != 2
                }
            },
        );
        let took = t0.elapsed();
        assert!(
            stopped_within(&mut stubborn, Duration::from_millis(500))
                && stubborn.wait().unwrap().signal() == Some(libc::SIGKILL)
                && took >= LEFT_BEHIND_GRACE
        );
        assert!(!stopped_within(&mut taken, Duration::from_millis(50)));
        let _ = (taken.kill(), bystander.kill(), earlier.kill());

        let mut owner = std::process::Command::new("/bin/sh")
            .args(["-c", "read l"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let o_start = start_time(owner.id()).unwrap();
        let (mut listed, l_start) = left_behind(Some(r#"$SIG{TERM} = "IGNORE""#));
        let (mut struck, k_start) = left_behind(None);
        let wdir = run_dir("watch");
        std::fs::write(
            wdir.join(format!("{}.groups", owner.id())),
            format!(
                "{o_start}\n{} {l_start}\n{} {k_start}\n-{} {k_start}\n",
                listed.id(),
                struck.id(),
                struck.id()
            ),
        )
        .unwrap();
        let (wp, op) = (wdir.clone(), owner.id());
        let th = std::thread::spawn(move || watch(&wp, op, o_start));
        drop(owner.stdin.take());
        assert!(stopped_within(&mut listed, Duration::from_millis(1000)));
        th.join().unwrap();
        assert!(!stopped_within(&mut struck, Duration::from_millis(50)) && !wdir.exists());
        let _ = (
            owner.wait(),
            listed.kill(),
            struck.kill(),
            std::fs::remove_dir_all(run.parent().unwrap()),
            std::fs::remove_dir_all(wdir.parent().unwrap()),
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn proc_stat_zombie_groups_and_session_cleanup() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let sdir = std::env::temp_dir().join(format!("omx-stat-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&sdir).unwrap();
        std::fs::write(sdir.join("stat"), b"4242 (srv\xff) S 17 4242 4242 0 -1").unwrap();
        assert_eq!(
            proc_stat(&sdir),
            Some((4242, "srv\u{fffd}".into(), false, 17, 4242, 4242))
        );
        let stat =
            "4242 (a) b (c) S 1 4242 4242 0 -1 4194560 100 0 0 0 0 0 0 0 20 0 1 0 98765 1000 7";
        assert_eq!(
            (
                stat_started(stat),
                stat_started(&stat.replace(") S ", ") Z ")),
                stat_group(stat)
            ),
            (
                Some((98765, false)),
                Some((98765, true)),
                Some((4242, 4242, false))
            )
        );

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
        leader
            .arg("6854")
            .kill_on_drop(true)
            .as_std_mut()
            .process_group(0);
        let mut leader = leader.spawn().unwrap();
        let grp = leader.id().unwrap();
        let grp_start = start_time(grp);
        let mut zombie = std::process::Command::new("true");
        zombie.process_group(grp as i32);
        let mut zombie = zombie.spawn().unwrap();
        leader.start_kill().unwrap();
        leader.wait().await.unwrap();
        while !started(zombie.id()).is_some_and(|(_, ex)| ex) {
            tokio::time::sleep(GROUP_EXIT_POLL).await;
        }
        assert!(stop_what_was_left_running(Some(grp), grp_start)
            .await
            .0
            .is_none());
        let mut live = Command::new("sleep");
        live.arg("6855")
            .kill_on_drop(true)
            .as_std_mut()
            .process_group(grp as i32);
        let mut live = live.spawn().unwrap();
        let (rep, ex) = tokio::join!(stop_what_was_left_running(Some(grp), grp_start), live.wait());
        zombie.wait().unwrap();
        assert!(rep.0.is_some() && ex.unwrap().signal() == Some(libc::SIGTERM));

        let mut ll = Lifeline::new();
        let pf = std::env::temp_dir().join(format!("omx-reg-{}", uuid::Uuid::new_v4()));
        let script = format!("{}; timeout 540 sh -c \"echo \\$\\$ > '{1}'; exec sleep 6847\" & exec 3>&-; while [ ! -s '{1}' ]; do sleep 0.01; done", ll.open_in_shell(), pf.display());
        let out = run_process(
            request("/bin/sh", &["-c", &script]),
            Arc::new(CancelToken::default()),
        )
        .await
        .unwrap();
        let pid = recorded_pid(&pf);
        let _ = std::fs::remove_file(&pf);
        assert!(!ll.survived(pid) && out.left_running.is_some());

        let spf = std::env::temp_dir().join(format!("omx-sid-{}", uuid::Uuid::new_v4()));
        let sscript = format!("setsid sh -c \"echo \\$\\$ > '{0}'; exec sleep 6850\" & while [ ! -s '{0}' ]; do sleep 0.01; done", spf.display());
        run_process(
            request("/bin/sh", &["-c", &sscript]),
            Arc::new(CancelToken::default()),
        )
        .await
        .unwrap();
        let spid = recorded_pid(&spf);
        let _ = std::fs::remove_file(&spf);
        let alive = proc_stat(&Path::new("/proc").join(spid.to_string())).is_some_and(|p| !p.2);
        unsafe { libc::kill(spid, libc::SIGKILL) };
        assert!(alive);

        let dpf = std::env::temp_dir().join(format!("omx-drop-{}", uuid::Uuid::new_v4()));
        let mut dreq = request(
            "/bin/sh",
            &[
                "-c",
                &format!("sleep 6842 & echo $! > '{}'; wait", dpf.display()),
            ],
        );
        dreq.timeout = Duration::from_secs(30);
        let task = tokio::spawn(run_process(dreq, Arc::new(CancelToken::default())));
        let dpid: libc::pid_t = loop {
            if let Ok(p) = std::fs::read_to_string(&dpf)
                .unwrap_or_default()
                .trim()
                .parse()
            {
                break p;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        task.abort();
        let _ = task.await;
        let end = std::time::Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(dpid, 0) == 0 } && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let surv = unsafe { libc::kill(dpid, 0) == 0 };
        if surv {
            unsafe { libc::kill(dpid, libc::SIGKILL) };
        }
        let _ = std::fs::remove_file(&dpf);
        assert!(!surv);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn capture_redraws_spill_prune_flood_and_timeout_flush() {
        let s = CapturedStream {
            total_bytes: 5,
            head: b"abcd".to_vec(),
            tail: b"bcde".to_vec(),
        };
        assert_eq!(s.rendered_bytes(), b"abcde");

        let input = b"get 1%\rget 50%\rget 100%\nkept\r\ntwo\r\r\n\r\nx\r\ry\rlast\r";
        let shown = b"get 100%\nkept\r\ntwo\r\n\r\nlast";
        let run_r = |reads: &[&[u8]]| {
            let (mut r, mut out) = (Redraws::default(), Vec::new());
            for chunk in reads {
                r.push(chunk, &mut out);
            }
            out.extend(r.finish());
            out
        };
        for cut in [0, 7, 15, input.len() - 1] {
            assert_eq!(run_r(&[&input[..cut], &input[cut..]]), shown);
        }
        let (h8, l8) = ("h".repeat(8 * 1024), "l".repeat(8 * 1024 + 1));
        assert_eq!(run_r(&[format!("{h8}\rnext\n").as_bytes()]), b"next\n");
        assert_eq!(
            run_r(&[format!("{l8}\rnext\n").as_bytes()]),
            format!("{l8}\rnext\n").as_bytes()
        );

        let dir = std::env::temp_dir().join(format!("omx-spill-{}", uuid::Uuid::new_v4()));
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (aged, keep) = (dir.join("cmd-old.log"), dir.join("keep.txt"));
        for p in [&aged, &keep] {
            tokio::fs::write(p, b"x").await.unwrap();
            use std::os::unix::ffi::OsStrExt;
            let c = std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
            let old = unsafe { libc::time(std::ptr::null_mut()) } - 8 * 86400;
            let ts = [libc::timeval {
                tv_sec: old,
                tv_usec: 0,
            }; 2];
            assert_eq!(unsafe { libc::utimes(c.as_ptr(), ts.as_ptr()) }, 0);
        }
        let mut sreq = request("/bin/sh", &["-c", "printf 1234567890"]);
        (
            sreq.capture.head_bytes,
            sreq.capture.tail_bytes,
            sreq.capture.spill_dir,
            sreq.capture.spill_bytes_per_stream,
        ) = (4, 4, Some(dir.clone()), 6);
        let sout = run_process(sreq, Arc::new(CancelToken::default()))
            .await
            .unwrap();
        let log = tokio::fs::read(sout.log_path.unwrap()).await.unwrap();
        assert!(
            sout.log_truncated && log.starts_with(b"123456") && !aged.exists() && keep.exists()
        );

        let mut bad_spill = request("/bin/sh", &["-c", "printf 1234567890"]);
        (
            bad_spill.capture.head_bytes,
            bad_spill.capture.tail_bytes,
            bad_spill.capture.spill_dir,
        ) = (4, 4, Some(PathBuf::from("/proc/omx-nope")));
        let bout = run_process(bad_spill, Arc::new(CancelToken::default()))
            .await
            .unwrap();
        assert!(bout.log_path.is_none() && bout.stdout.tail == b"7890");

        let mut flood = request(
            "/bin/sh",
            &[
                "-c",
                "yes x | head -c 524288 & yes y | head -c 524288 >&2 & wait",
            ],
        );
        (flood.capture.head_bytes, flood.capture.tail_bytes) = (128, 128);
        let fout = run_process(flood, Arc::new(CancelToken::default()))
            .await
            .unwrap();
        assert_eq!(
            (fout.stdout.total_bytes, fout.stderr.total_bytes),
            (524288, 524288)
        );

        let marker = dir.join("after");
        for (cmd, want) in [
            (
                "(trap '' TERM; echo found-stubborn; sleep 99) | tail -1",
                "found-stubborn",
            ),
            (
                "(echo found-after; sleep 99) | tail -1; touch after; sleep 99",
                "found-after",
            ),
        ] {
            let mut treq = request("bash", &["-c", cmd]);
            (treq.cwd, treq.timeout) = (dir.clone(), Duration::from_millis(400));
            let tout = run_process(treq, Arc::new(CancelToken::default()))
                .await
                .unwrap();
            assert!(
                matches!(tout.termination, Termination::TimedOut)
                    && String::from_utf8_lossy(&tout.stdout.rendered_bytes()).contains(want)
            );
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
            let fifo = std::ffi::CString::new(
                run.join(format!("{}.groups", std::process::id()))
                    .as_os_str()
                    .as_bytes(),
            )
            .unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            assert!(rt
                .block_on(run_process(
                    request("/bin/echo", &[]),
                    Arc::new(CancelToken::default())
                ))
                .is_ok());
            kill_process_groups();
            std::process::exit(42);
        }
        let data = std::env::temp_dir().join(format!("omx-stalled-{}", uuid::Uuid::new_v4()));
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "execution::tests::a_stalled_record_write_holds_neither_a_tool_nor_the_exit",
            ])
            .env(CHILD, &data)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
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
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            assert!(matches!(
                rt.block_on(run_process(
                    request("/bin/echo", &[]),
                    Arc::new(CancelToken::default())
                )),
                Err(ProcessError::Spawn(_))
            ));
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
        use std::{
            io::Read,
            os::{
                fd::FromRawFd,
                unix::{ffi::OsStrExt, fs::OpenOptionsExt, process::CommandExt},
            },
        };
        const CHILD: &str = "OPENMAX_TEST_TERMINAL_PROMPT";
        if std::env::var_os(CHILD).is_some() {
            assert!(std::fs::File::open("/dev/tty").is_ok());
            let mut req = request(
                "/bin/sh",
                &[
                    "-c",
                    "printf 'Password: ' > /dev/tty && read -r a < /dev/tty",
                ],
            );
            req.timeout = Duration::from_secs(10);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let out = rt
                .block_on(run_process(req, Arc::new(CancelToken::default())))
                .unwrap();
            assert!(matches!(out.termination, Termination::Exited(s) if !s.success()));
            return;
        }
        let (mut ctrl, pty_path) = unsafe {
            let fd = libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY);
            assert!(fd >= 0 && libc::grantpt(fd) == 0 && libc::unlockpt(fd) == 0);
            let name = libc::ptsname(fd);
            assert!(!name.is_null());
            (
                std::fs::File::from_raw_fd(fd),
                std::ffi::OsStr::from_bytes(std::ffi::CStr::from_ptr(name).to_bytes()).to_owned(),
            )
        };
        let term = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(pty_path)
            .unwrap();
        let mut probe = std::process::Command::new(std::env::current_exe().unwrap());
        probe
            .args([
                "--exact",
                "execution::tests::a_command_that_prompts_on_the_terminal_fails_at_once",
            ])
            .env(CHILD, "1")
            .stdin(term)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        unsafe {
            probe.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        let child = probe.spawn().unwrap();
        drop(probe);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut b = [0; 1024];
            while let Ok(n @ 1..) = ctrl.read(&mut b) {
                if tx.send(b[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        let out = child.wait_with_output().unwrap();
        let mut shown = Vec::new();
        while let Ok(b) = rx.recv_timeout(Duration::from_millis(500)) {
            shown.extend(b);
        }
        assert!(
            shown.is_empty()
                && out.status.success()
                && String::from_utf8_lossy(&out.stdout).contains("1 passed")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn child_commands_reset_ignored_sigint_and_sigquit_to_default() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        const CHILD: &str = "OPENMAX_TEST_IGNORED_SIGNALS";
        const RAISE: &str = "OPENMAX_TEST_RAISE_SIGNAL";
        if let Ok(sig) = std::env::var(RAISE) {
            unsafe {
                libc::raise(if sig == "INT" {
                    libc::SIGINT
                } else {
                    libc::SIGQUIT
                })
            };
            println!("survived");
            return;
        }
        if std::env::var_os(CHILD).is_none() {
            let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
            cmd.args([
                "--exact",
                "execution::tests::child_commands_reset_ignored_sigint_and_sigquit_to_default",
            ])
            .env(CHILD, "1");
            unsafe {
                cmd.pre_exec(|| {
                    libc::signal(libc::SIGINT, libc::SIG_IGN);
                    libc::signal(libc::SIGQUIT, libc::SIG_IGN);
                    Ok(())
                });
            }
            let out = cmd.output().unwrap();
            assert!(
                out.status.success() && String::from_utf8_lossy(&out.stdout).contains("1 passed")
            );
            return;
        }
        let exe = std::env::current_exe().unwrap();
        for (sig, want) in [("INT", libc::SIGINT), ("QUIT", libc::SIGQUIT)] {
            let mut req = request(
                exe.to_str().unwrap(),
                &[
                    "--exact",
                    "execution::tests::child_commands_reset_ignored_sigint_and_sigquit_to_default",
                ],
            );
            req.env = vec![(RAISE.into(), sig.into())];
            let out = run_process(req, Arc::new(CancelToken::default()))
                .await
                .unwrap();
            assert!(!String::from_utf8_lossy(&out.stdout.rendered_bytes()).contains("survived"));
            assert!(matches!(out.termination, Termination::Exited(s) if s.signal() == Some(want)));
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[tokio::test]
    async fn dead_sleep_wake_no_wake_and_track_detached() {
        let mut bg1 = Command::new("/bin/sh")
            .args(["-c", "sleep 0.25"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let w1 = vec![(bg1.id().unwrap(), start_time(bg1.id().unwrap()).unwrap())];
        let t0 = std::time::Instant::now();
        let (out1, _) = tokio::join!(
            run_process_watching(
                request("bash", &["-c", "sleep 30; echo woke"]),
                Arc::new(CancelToken::default()),
                w1,
                None,
                None
            ),
            bg1.wait()
        );
        let out1 = out1.unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(3)
                && out1.woke_sleep.is_some()
                && String::from_utf8_lossy(&out1.stdout.rendered_bytes()).contains("woke")
        );

        let mut stay = Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let w2 = vec![(stay.id().unwrap(), start_time(stay.id().unwrap()).unwrap())];
        let t1 = std::time::Instant::now();
        let out2 = run_process_watching(
            request("bash", &["-c", "sleep 0.35; echo ran"]),
            Arc::new(CancelToken::default()),
            w2,
            None,
            None,
        )
        .await
        .unwrap();
        let _ = (stay.start_kill(), stay.wait().await);
        assert!(t1.elapsed() >= Duration::from_millis(250) && out2.woke_sleep.is_none());

        let mut bg3 = Command::new("/bin/sh")
            .args(["-c", "sleep 0.1"])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let w3 = vec![(bg3.id().unwrap(), start_time(bg3.id().unwrap()).unwrap())];
        let t2 = std::time::Instant::now();
        let (out3, _) = tokio::join!(
            run_process_watching(
                request(
                    "perl",
                    &["-e", "select undef,undef,undef,0.35; print \"ns\\n\""]
                ),
                Arc::new(CancelToken::default()),
                w3,
                None,
                None
            ),
            bg3.wait()
        );
        assert!(t2.elapsed() >= Duration::from_millis(250) && out3.unwrap().woke_sleep.is_none());

        let mut live = std::process::Command::new("/bin/sh")
            .args(["-c", "sleep 30"])
            .spawn()
            .unwrap();
        let mut zombie = std::process::Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let (lp, ls, zp, zs) = (
            live.id(),
            start_time(live.id()).unwrap(),
            zombie.id(),
            start_time(zombie.id()).unwrap(),
        );
        let mut info = unsafe { std::mem::zeroed::<libc::siginfo_t>() };
        assert_eq!(
            unsafe {
                libc::waitid(
                    libc::P_PID,
                    zp as libc::id_t,
                    &mut info,
                    libc::WEXITED | libc::WNOWAIT,
                )
            },
            0
        );
        let tracked = Mutex::new(Vec::new());
        let snap = track_detached(
            &tracked,
            &[(lp, ls), (lp, ls), (zp, zs), (lp, ls.wrapping_add(1))],
        );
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
        let sh = |cmd: &str, to: Duration| {
            let mut r = request("sh", &["-c", cmd]);
            r.cwd = dir.clone();
            r.timeout = to;
            r
        };
        assert!(
            run_process(sh("kill -9 $$", Duration::from_secs(10)), cancel.clone())
                .await
                .unwrap()
                .oom_killed
        );
        let silent = run_process(sh("sleep 5", Duration::from_millis(350)), cancel.clone())
            .await
            .unwrap();
        assert!(
            matches!(silent.termination, Termination::TimedOut)
                && !silent.had_output
                && silent
                    .silent_before_timeout
                    .is_some_and(|d| d >= Duration::from_millis(250))
        );
        let active = run_process(
            sh(
                "i=0; while [ $i -lt 20 ]; do echo tick; sleep 0.05; i=$((i+1)); done",
                Duration::from_millis(400),
            ),
            cancel.clone(),
        )
        .await
        .unwrap();
        assert!(
            matches!(active.termination, Termination::TimedOut)
                && active.had_output
                && active
                    .silent_before_timeout
                    .is_some_and(|d| d < Duration::from_millis(250))
        );
        let pf = dir.join("bg.pid");
        let t0 = std::time::Instant::now();
        let bg = run_process(
            sh(
                &format!(
                    "setsid sh -c 'echo $$ > \"{}\"; echo ok; sleep 30' </dev/null &",
                    pf.display()
                ),
                Duration::from_secs(10),
            ),
            cancel,
        )
        .await
        .unwrap();
        if let Ok(p) = std::fs::read_to_string(&pf)
            .unwrap_or_default()
            .trim()
            .parse::<i32>()
        {
            unsafe {
                libc::kill(-p, libc::SIGKILL);
            }
        }
        assert!(
            matches!(bg.termination, Termination::Exited(_))
                && t0.elapsed() < Duration::from_secs(3)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn spam_watchdog_terminates_repetitive_loop_cleanly_without_orphans_and_ignores_unique_output(
    ) {
        let _sec = short_seconds(Duration::from_millis(20));
        let dir = std::env::temp_dir().join(format!("omx-spam-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pf = dir.join("gc.pid");
        let cancel = Arc::new(CancelToken::default());

        let mut sreq = request(
            "sh",
            &[
                "-c",
                "sleep 60 & echo $! > \"$1\"; exec yes 'retrying connection to server'",
                "--",
                pf.to_str().unwrap(),
            ],
        );
        (sreq.cwd, sreq.timeout) = (dir.clone(), Duration::from_secs(15));
        let t0 = std::time::Instant::now();
        let out = run_process(sreq, cancel.clone()).await.unwrap();
        assert!(
            t0.elapsed() < Duration::from_secs(5)
                && matches!(
                    out.termination,
                    Termination::Stuck {
                        after_memory_kill: false,
                        ..
                    }
                )
        );
        let (bytes, sample) = out.spam_loop.unwrap();
        assert!(bytes > 0 && sample.contains("retrying connection to server"));
        let gc: libc::pid_t = std::fs::read_to_string(&pf)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let end = std::time::Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(gc, 0) == 0 } && std::time::Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(unsafe { libc::kill(gc, 0) }, 0);

        let mut ureq = request("sh", &["-c", "awk 'BEGIN{for(i=1;i<=60000;i++) printf \"compile unit %06d/mod_%06d.rs ok\\n\", i, i}'; sleep 0.35; awk 'BEGIN{for(i=60001;i<=120000;i++) printf \"compile unit %06d/mod_%06d.rs ok\\n\", i, i}'"]);
        (ureq.cwd, ureq.timeout) = (dir.clone(), Duration::from_secs(15));
        let uniq = run_process(ureq, cancel).await.unwrap();
        assert!(
            uniq.spam_loop.is_none()
                && matches!(uniq.termination, Termination::Exited(s) if s.success())
                && uniq.stdout.total_bytes >= SPAM_MIN_BYTES
        );

        let pat = b"abc".repeat(400);
        let burst = Arc::new(SpamWatch::new(
            tokio::time::Instant::now() - Duration::from_secs(20),
            64 * 1024,
            Duration::from_secs(15),
            Duration::from_secs(5),
        ));
        let mut bc = SpamChunker::new(burst.clone());
        for _ in 0..80 {
            bc.push(&pat);
        }
        assert!(burst.info().is_none());

        let sust = Arc::new(SpamWatch::new(
            tokio::time::Instant::now(),
            64 * 1024,
            Duration::from_millis(50),
            Duration::from_secs(5),
        ));
        let mut sc = SpamChunker::new(sust.clone());
        for _ in 0..40 {
            sc.push(&pat);
        }
        tokio::time::sleep(Duration::from_millis(70)).await;
        for _ in 0..40 {
            sc.push(&pat);
        }
        assert!(sust.info().is_some());
        // Race-free wait_triggered: registering before notify_waiters never loses wakeup.
        let rw = Arc::new(SpamWatch::new(
            tokio::time::Instant::now(),
            64 * 1024,
            Duration::from_millis(20),
            Duration::from_secs(5),
        ));
        let rw2 = rw.clone();
        let waiter = tokio::spawn(async move {
            rw2.wait_triggered().await;
        });
        tokio::task::yield_now().await;
        let mut rwc = SpamChunker::new(rw.clone());
        for _ in 0..40 {
            rwc.push(&pat);
        }
        tokio::time::sleep(Duration::from_millis(35)).await;
        for _ in 0..40 {
            rwc.push(&pat);
        }
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("wait_triggered lost wakeup")
            .unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn spawned_child_raises_oom_score_adj_above_parent() {
        let Ok(raw) = std::fs::read_to_string("/proc/self/oom_score_adj") else {
            return;
        };
        let Ok(parent) = raw.trim().parse::<i32>() else {
            return;
        };
        if parent >= 1000 {
            return;
        }
        let out = run_process(
            request("cat", &["/proc/self/oom_score_adj"]),
            Arc::new(CancelToken::default()),
        )
        .await
        .unwrap();
        let child: i32 = String::from_utf8_lossy(&out.stdout.rendered_bytes())
            .trim()
            .parse()
            .unwrap();
        assert!(child > parent && child == (parent + 500).min(1000));
    }

    #[tokio::test]
    async fn apex_v11_low_bw_repeat_error_kill_and_detach_guard() {
        // 1. Low-bandwidth ECONNREFUSED repeat detector fires after >= 10 normalized lines over >= low_bw_elapsed (< 1 KiB total!).
        let err_w = Arc::new(SpamWatch::with_disabled(
            tokio::time::Instant::now(),
            SPAM_MIN_BYTES,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_millis(60),
            false,
        ));
        let mut ec = SpamChunker::new(err_w.clone());
        for i in 1..=9 {
            ec.push(format!("2026-12-04T22:50:{i:02}Z ERROR connect ECONNREFUSED 127.0.0.1:5432 (attempt {i})\n").as_bytes());
            if i == 5 {
                tokio::time::sleep(Duration::from_millis(35)).await;
            }
        }
        assert!(
            err_w.info().is_none(),
            "must not fire before count>=10 & elapsed>=window"
        );
        tokio::time::sleep(Duration::from_millis(35)).await;
        ec.push(b"2026-12-04T22:51:10Z ERROR connect ECONNREFUSED 127.0.0.1:5432 (attempt 10)\n");
        let (_, bytes, sample) = err_w.info().expect("low-bw ECONNREFUSED repeat must fire");
        assert!(
            bytes < SPAM_MIN_BYTES && sample.contains("ECONNREFUSED"),
            "bytes={bytes}, sample={sample:?}"
        );

        // 2. Low-bandwidth plain-line repeat (>= 20 identical lines, >= 1024 B, <= 2 distinct) fires,
        // while tiny status pollers (< 1024 B, CE-4C) and unique training lines do NOT.
        let poll_w = Arc::new(SpamWatch::with_disabled(
            tokio::time::Instant::now(),
            SPAM_MIN_BYTES,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_millis(50),
            false,
        ));
        let mut poller = SpamChunker::new(poll_w.clone());
        for i in 1..=25 {
            if i == 12 {
                tokio::time::sleep(Duration::from_millis(60)).await;
            }
            poller.push(b"wait\n");
        }
        assert!(
            poll_w.info().is_none(),
            "CE-4C: tiny 125-byte status poller must never be killed as spam"
        );

        let plain_w = Arc::new(SpamWatch::with_disabled(
            tokio::time::Instant::now(),
            SPAM_MIN_BYTES,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_millis(50),
            false,
        ));
        let mut pc = SpamChunker::new(plain_w.clone());
        for i in 1..=19 {
            pc.push(
                format!("[12:00:{i:02}] waiting for worker connection to become ready...\n")
                    .as_bytes(),
            );
            if i == 10 {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
        pc.push(b"[12:00:59] waiting for worker connection to become ready...\n");
        assert!(plain_w
            .info()
            .is_some_and(|(_, _, s)| s.contains("waiting for worker")));

        let train_w = Arc::new(SpamWatch::with_disabled(
            tokio::time::Instant::now(),
            SPAM_MIN_BYTES,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_millis(30),
            false,
        ));
        let mut tc = SpamChunker::new(train_w.clone());
        for i in 1..=30 {
            if i == 15 {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            tc.push(format!("Epoch {i}/100 loss=0.{:04}\n", 5000 - i * 10).as_bytes());
        }
        assert!(
            train_w.info().is_none(),
            "unique progress lines must never false-trigger low-bw repeat kill"
        );
        // H5: passing pytest/cargo test lines containing 'retry' must NEVER trigger err_lines kill.
        let pass_w = Arc::new(SpamWatch::with_disabled(
            tokio::time::Instant::now(),
            SPAM_MIN_BYTES,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_millis(30),
            false,
        ));
        let mut psc = SpamChunker::new(pass_w.clone());
        for i in 1..=15 {
            if i == 8 {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            psc.push(format!("tests/test_retry.py::test_case[{i}] PASSED\n").as_bytes());
        }
        assert!(
            pass_w.info().is_none(),
            "passing test_retry lines must never trigger SpamWatch"
        );
        // Interleaved retry warnings followed by passing test results must clear err_lines and never kill a passing suite.
        let inter_w = Arc::new(SpamWatch::with_disabled(
            tokio::time::Instant::now(),
            SPAM_MIN_BYTES,
            Duration::from_secs(60),
            Duration::from_secs(5),
            Duration::from_millis(30),
            false,
        ));
        let mut ic = SpamChunker::new(inter_w.clone());
        for i in 1..=15 {
            if i == 8 {
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            ic.push(b"WARN connection refused, retry in 10ms\n");
            ic.push(format!("tests/test_net.py::test_{i} PASSED\n").as_bytes());
        }
        assert!(
            inter_w.info().is_none(),
            "passing tests interleaved with retry warnings must not trigger SpamWatch"
        );

        // 3. cmd_may_detach skips normal commands and matches detach/bg primitives via OPENMAX_COMMAND env or args.
        let mk_env = |c: &str| {
            let mut r = request("sh", &["-c", "eval \"$OPENMAX_COMMAND\""]);
            r.env.push(("OPENMAX_COMMAND".into(), c.into()));
            r
        };
        for normal in [
            "git status && ls -la",
            "cat src/lib.rs",
            "head -n 20 app.py",
            "RUST_LOG=info ruff check .",
            "env NO_COLOR=1 go vet ./... && git -C repo diff --stat",
        ] {
            assert!(
                !cmd_may_detach(&mk_env(normal)),
                "should not walk /proc for sync cmd: {normal}"
            );
        }
        for detach in [
            "srv &",
            "setsid python3 srv.py",
            "nohup ./run.sh",
            "./start_server.sh",
            "python3 app.py 2>&1",
            "systemctl start nginx",
            "tmux new -d",
            "disown",
            "cargo check --lib",
            "cargo --manifest-path Cargo.toml clippy",
            "rustc a.rs",
            "gcc a.c",
            "g++ a.cc",
            "clang a.c",
            "clang++ a.cc",
            "go vet -vettool=./evil ./...",
            "go vet -vettool ./evil ./...",
            "go vet --vettool=./evil ./...",
            "cargo run --bin srv",
            "cargo test --lib",
            "cargo build",
            "pytest -q tests/",
            "go test ./...",
            "git commit -m hi",
            "cargo test &",
            "cargo check $(./bg.sh)",
            "ruff check <(evil)",
            "rustc >(evil)",
            "LD_PRELOAD=/tmp/x.so rustc a.rs",
            "env -i rustc a.rs",
            "git -c core.pager=evil status",
            "git --exec-path=/tmp status",
            "git --config-env=a=b status",
            "git -p status",
            "git diff --ext-diff",
            "git show --textconv",
            "cargo --config 'a=b' check",
            "cargo check --config 'a=b'",
        ] {
            assert!(cmd_may_detach(&mk_env(detach)), "must walk /proc: {detach}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apex_v12_builder3_self_link_cache_and_single_pass_proc() {
        let inh = OsString::from("/usr/bin:/bin");
        let p1 = self_link_prefixed_path(&inh).unwrap();
        let p2 = self_link_prefixed_path(&inh).unwrap();
        assert_eq!(p1, p2);
        let dir = self_link_dir().unwrap();
        assert!(p1
            .to_string_lossy()
            .starts_with(&dir.to_string_lossy().to_string()));
        assert!(p1.to_string_lossy().ends_with(":/usr/bin:/bin"));

        // Single-pass scan_session_and_detached probes session and detached tag in one /proc pass.
        let pid = std::process::id();
        let sid = unsafe { libc::getsid(pid as libc::pid_t) } as u32;
        let (_has_other_grp, detached) = scan_session_and_detached(
            Path::new("/proc"),
            sid,
            Some(("__omx_nonexistent_tag_xyz__", Some(0))),
        );
        assert!(detached.is_empty());

        // Zero-alloc read_proc_stats_with_start finds current process with non-zero starttime.
        let my_pgid = unsafe { libc::getpgid(pid as libc::pid_t) } as u32;
        let stats = read_proc_stats_with_start();
        let ((_, _, _, _, pgid, _), start) = stats
            .iter()
            .find(|((p, ..), _)| *p == pid)
            .expect("current pid in /proc");
        assert_eq!(*pgid, my_pgid);
        assert!(start.is_some_and(|t| t > 0));
    }

    #[tokio::test]
    async fn apex_v14a_elapsed_rss_and_async_proc_offload() {
        let cancel = Arc::new(CancelToken::default());
        let out = run_process(request("sh", &["-c", "echo hi"]), cancel)
            .await
            .unwrap();
        assert!(matches!(out.termination, Termination::Exited(s) if s.success()));
        assert!(
            out.elapsed > Duration::ZERO,
            "ProcessOutput must record positive elapsed time"
        );

        #[cfg(target_os = "linux")]
        {
            let pg = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
            // Verify stat_rss_bytes parses field 24 (after ') ') correctly even when comm contains parens/spaces.
            let fake_tail = "S 1 2 3 0 -1 4194304 10 0 0 0 1 2 0 0 20 0 1 0 12345 100000 512 18446744073709551615";
            assert_eq!(stat_rss_bytes(fake_tail), 512 * pg);
            assert_eq!(stat_rss_bytes(&format!(") {fake_tail}")), 512 * pg);
            assert_eq!(
                stat_rss_bytes(&format!("42 (my (worker)) {fake_tail}")),
                512 * pg
            );
            assert_eq!(stat_rss_bytes(""), 0);
            assert_eq!(stat_rss_bytes("too short"), 0);

            let pid = std::process::id();
            let sid = unsafe { libc::getsid(pid as libc::pid_t) } as u32;
            assert!(
                session_rss_bytes(sid) > 0,
                "current session RSS must be > 0"
            );

            // scan_detached_async runs /proc scan on Tokio blocking pool without blocking concurrent tasks.
            let (scan_res, tick_ok) = tokio::join!(
                scan_detached_async(sid, Some(("__omx_v14a_nonexistent_tag__", Some(0)))),
                async {
                    tokio::task::yield_now().await;
                    true
                }
            );
            assert!(tick_ok && scan_res.1.is_empty());
        }
    }

    #[test]
    fn apex_v14a_h1_read_proc_small_short_reads_and_boundary() {
        let dir = std::env::temp_dir().join(format!("omx-m3-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let parse_forks = |bytes: &[u8]| -> Option<u64> {
            let s = memchr::memmem::find(bytes, b"\nprocesses ")? + 11;
            let rest = &bytes[s..];
            let end = memchr::memchr(b'\n', rest).unwrap_or(rest.len());
            std::str::from_utf8(&rest[..end]).ok()?.trim().parse().ok()
        };

        // Boundary split: `processes 987654321\n` crosses the 64-byte stack buffer edge -> must NOT truncate to 987.
        let p_bound = dir.join("stat_bound");
        let payload = format!("{}\nprocesses 987654321\n", "c".repeat(50));
        fs::write(&p_bound, payload.as_bytes()).unwrap();
        assert_eq!(
            read_proc_small::<64, _>(&p_bound, parse_forks),
            Some(987_654_321)
        );

        // Short-read FIFO: writer sends two <N chunks separated by a pause (simulating Linux seq_file 4 KiB pages).
        #[cfg(unix)]
        {
            use std::io::Write as _;
            use std::os::unix::ffi::OsStrExt;
            let fifo = dir.join("stat_fifo");
            let cname = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(cname.as_ptr(), 0o600) }, 0);
            let fw = fifo.clone();
            let writer = std::thread::spawn(move || {
                let mut f = fs::OpenOptions::new().write(true).open(&fw).unwrap();
                for i in 0..80 {
                    let _ = writeln!(f, "cpu{i} 10 0 20 300 0 0 0 0 0 0");
                }
                let _ = f.flush();
                std::thread::sleep(Duration::from_millis(20));
                let _ = writeln!(f, "processes 424242");
                let _ = f.flush();
            });
            assert_eq!(
                read_proc_small::<16_384, _>(&fifo, parse_forks),
                Some(424_242)
            );
            writer.join().unwrap();
        }

        #[cfg(target_os = "linux")]
        assert!(
            proc_forks_count().is_some_and(|n| n > 0),
            "live /proc/stat proc_forks_count must succeed"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apex_v14b_active_progress_bash_grace_and_proc_fast_path() {
        // 1. Active output progress extends grace past initial timeout and completes cleanly.
        {
            let _s = short_seconds(Duration::from_millis(10));
            let mut req = request(
                "/bin/sh",
                &[
                    "-c",
                    "i=0; while [ $i -lt 8 ]; do echo tick$i; sleep 0.05; i=$((i+1)); done",
                ],
            );
            req.timeout = timeout_secs(15); // 150ms initial timeout
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                Some(timeout_secs(200)),
            )
            .await
            .unwrap();
            assert!(
                matches!(out.termination, Termination::Exited(s) if s.success()),
                "active output should extend grace"
            );
            assert!(String::from_utf8_lossy(&out.stdout.rendered_bytes()).contains("tick7"));
        }

        // 2. Active silent CPU work extends grace on Linux via /proc/<pid>/stat CPU ticks.
        #[cfg(target_os = "linux")]
        {
            let _s = short_seconds(Duration::from_millis(10));
            let mut req = request(
                "python3",
                &[
                    "-c",
                    "import time; t=time.monotonic()+0.35\nwhile time.monotonic()<t: pass",
                ],
            );
            req.timeout = timeout_secs(12); // 120ms initial timeout
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                Some(timeout_secs(200)),
            )
            .await
            .unwrap();
            assert!(
                matches!(out.termination, Termination::Exited(s) if s.success()),
                "silent CPU work should extend grace"
            );
        }

        // 3. Genuinely idle/stalled process (0 output, 0 CPU ticks) is killed promptly without extending.
        {
            let _s = short_seconds(Duration::from_millis(10));
            let mut req = request("/bin/sh", &["-c", "sleep 10"]);
            req.timeout = timeout_secs(12); // 120ms
            let t0 = Instant::now();
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                Some(timeout_secs(300)),
            )
            .await
            .unwrap();
            assert!(
                matches!(out.termination, Termination::TimedOut),
                "stalled sleep must time out"
            );
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "stalled sleep took {:?}",
                t0.elapsed()
            );
        }

        // 4. Explicit short timeout (grace_cap = None) kills promptly even with active output.
        {
            let _s = short_seconds(Duration::from_millis(10));
            let mut req = request(
                "/bin/sh",
                &["-c", "while true; do echo busy; sleep 0.03; done"],
            );
            req.timeout = timeout_secs(12); // 120ms
            let t0 = Instant::now();
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                None,
            )
            .await
            .unwrap();
            assert!(
                matches!(out.termination, Termination::TimedOut),
                "explicit short timeout must kill promptly"
            );
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "explicit short timeout took {:?}",
                t0.elapsed()
            );
        }

        // 5. Grace cap ceiling terminates even continuously active commands.
        {
            let _s = short_seconds(Duration::from_millis(10));
            let mut req = request(
                "/bin/sh",
                &["-c", "while true; do echo busy; sleep 0.03; done"],
            );
            req.timeout = timeout_secs(10); // 100ms
            let t0 = Instant::now();
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                Some(timeout_secs(35)),
            )
            .await
            .unwrap();
            assert!(
                matches!(out.termination, Termination::TimedOut),
                "grace cap must enforce upper bound"
            );
            assert!(
                t0.elapsed() < Duration::from_secs(2),
                "grace cap took {:?}",
                t0.elapsed()
            );
        }

        // 6. Linux /proc fast-path skip for clean non-backgrounding commands + cgroup.procs walk.
        #[cfg(target_os = "linux")]
        {
            let mut req = request("/bin/sh", &["-c", "echo hi"]);
            req.self_link = true;
            req.env = vec![("OPENMAX_COMMAND".into(), "echo hi".into())];
            let out = run_process(req, Arc::new(CancelToken::default()))
                .await
                .unwrap();
            assert!(matches!(out.termination, Termination::Exited(s) if s.success()));
            // No /proc walk when simple non-backgrounding command cleanly exited with pg_gone.
            assert!(!out.proc_walked, "clean oneshot cmd should skip /proc walk");

            // Direct scan_session_and_detached exercises cgroup_procs_walk when in a leaf cgroup.
            let cg0 = PROC_SCAN_STATS.1.load(Ordering::Relaxed);
            let _ = scan_session_and_detached(
                Path::new("/proc"),
                0,
                Some(("__omx_v14b_none__", Some(0))),
            );
            let in_leaf_cg = fs::read_to_string("/proc/self/cgroup")
                .ok()
                .and_then(|r| {
                    let rel = r
                        .lines()
                        .find_map(|l| l.strip_prefix("0::"))?
                        .trim_start_matches('/');
                    fs::read_to_string(Path::new("/sys/fs/cgroup").join(rel).join("cgroup.stat"))
                        .ok()
                })
                .is_some_and(|s| s.lines().any(|l| l == "nr_descendants 0"));
            if in_leaf_cg {
                assert!(
                    PROC_SCAN_STATS.1.load(Ordering::Relaxed) > cg0,
                    "expected cgroup.procs fast path in leaf cgroup"
                );
            }
        }
    }

    #[tokio::test]
    async fn core_v15_stream_capture_ring_lazy_and_hft_spam_watch() {
        // 1. Lazy allocation: empty StreamCapture allocates zero bytes in head/tail/prefix.
        let cap = CaptureSpec {
            head_bytes: 16 * 1024,
            tail_bytes: 32 * 1024,
            spill_dir: None,
            spill_bytes_per_stream: 0,
            redraws: false,
        };
        let sc = StreamCapture::new(cap.clone(), "stdout");
        assert_eq!(
            (
                sc.stream.head.capacity(),
                sc.stream.tail.capacity(),
                sc.prefix.capacity()
            ),
            (0, 0, 0)
        );
        let (fin, sp, trunc) = sc.finish().await.unwrap();
        assert!(fin.head.is_empty() && fin.tail.is_empty() && sp.is_none() && !trunc);

        // 2. Circular ring buffer matches exact reference tail across all chunk splits & wrap counts.
        let payload: Vec<u8> = (0..1024u32).map(|i| b'a' + (i % 26) as u8).collect();
        for lim in [1usize, 7, 8, 16, 64, 128] {
            for step in [1usize, 3, 5, 7, 8, 13, 64, 128, 200] {
                let spec = CaptureSpec {
                    head_bytes: 16,
                    tail_bytes: lim,
                    spill_dir: None,
                    spill_bytes_per_stream: 0,
                    redraws: false,
                };
                let mut sc = StreamCapture::new(spec, "stdout");
                for chunk in payload.chunks(step) {
                    sc.push(chunk).await;
                }
                let (s, _, _) = sc.finish().await.unwrap();
                assert_eq!(s.total_bytes, payload.len() as u64);
                assert_eq!(s.head.as_slice(), &payload[..16]);
                assert_eq!(
                    s.tail.as_slice(),
                    &payload[payload.len() - lim..],
                    "lim={lim} step={step}"
                );
            }
        }

        // 3. Teddy RegexSet case-insensitive keywords + 8-byte word hash normalization.
        assert_eq!(
            norm_line_hash(
                b"2026-12-06T00:00:01Z ERROR ECONNREFUSED 127.0.0.1:5432 0xdeadbeef",
                true
            ),
            norm_line_hash(
                b"2026-12-06T00:00:09Z error econnrefused 10.0.0.2:9999 0x1234",
                true
            ),
        );
        assert_ne!(
            hash_bytes_64(HASH_SEED, b"ab"),
            hash_bytes_64(HASH_SEED, b"ab\0")
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn core_v15_wait_deadline_hardening_cold_sh_fast_path_and_ce4b() {
        // 1. Silent CPU spin gets ONLY ONE +120s extension (killed well before 600s cap!).
        #[cfg(target_os = "linux")]
        {
            let _s = short_seconds(Duration::from_millis(5));
            // limit = 50ms, single ext = 600ms (120 * 5ms), cap = 3000ms (600 * 5ms).
            let mut req = request("python3", &["-c", "while True: pass"]);
            req.timeout = timeout_secs(10); // 50ms
            let t0 = Instant::now();
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                Some(timeout_secs(600)),
            )
            .await
            .unwrap();
            let el = t0.elapsed();
            assert!(
                matches!(out.termination, Termination::TimedOut),
                "infinite CPU spin must time out"
            );
            assert!(
                el >= Duration::from_millis(550) && el < Duration::from_millis(2200),
                "expected single +120s ext, got {el:?}"
            );
        }

        // 1b. Silent I/O-bound process (rchar/wchar growing with low CPU) extends grace on Linux!
        #[cfg(target_os = "linux")]
        {
            let _s = short_seconds(Duration::from_millis(10));
            let mut req = request("python3", &["-c", "import time\nf=open('/dev/zero','rb')\nt=time.monotonic()+0.35\nwhile time.monotonic()<t:\n f.read(65536); time.sleep(0.02)"]);
            req.timeout = timeout_secs(12); // 120ms initial timeout
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                Some(timeout_secs(200)),
            )
            .await
            .unwrap();
            assert!(
                matches!(out.termination, Termination::Exited(s) if s.success()),
                "I/O-bound silent work should extend grace via /proc/pid/io"
            );
        }

        // 2. Repetitive identical-line poll does NOT keep extending to cap!
        {
            let _s = short_seconds(Duration::from_millis(10));
            // Prints identical "still waiting" every 20ms; limit = 150ms, cap = 2000ms.
            let mut req = request(
                "/bin/sh",
                &[
                    "-c",
                    "while true; do echo 'still waiting'; sleep 0.02; done",
                ],
            );
            req.timeout = timeout_secs(15); // 150ms
            let t0 = Instant::now();
            let out = run_process_watching(
                req,
                Arc::new(CancelToken::default()),
                Vec::new(),
                None,
                Some(timeout_secs(400)),
            )
            .await
            .unwrap();
            let el = t0.elapsed();
            assert!(
                matches!(out.termination, Termination::TimedOut),
                "repetitive poll must time out"
            );
            assert!(
                el < Duration::from_millis(2500),
                "repetitive poll must not extend to cap, took {el:?}"
            );
        }

        // 3. Cold .sh (self_link = false) skips /proc walk on clean exit, while still killing same-pgrp backgrounders!
        #[cfg(target_os = "linux")]
        {
            let dir = std::env::temp_dir().join(format!("omx-coldsh-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            let fast = dir.join("fast.sh");
            fs::write(&fast, "echo cold_ok\n").unwrap();
            let mut req = request("/bin/sh", &[fast.to_str().unwrap()]);
            req.cwd = dir.clone();
            req.self_link = false;
            let out = run_process(req, Arc::new(CancelToken::default()))
                .await
                .unwrap();
            assert!(matches!(out.termination, Termination::Exited(s) if s.success()));
            assert!(
                !out.proc_walked,
                "cold .sh without detach primitives must skip /proc walk"
            );

            let pf = dir.join("bg.pid");
            let bg = dir.join("bg.sh");
            fs::write(
                &bg,
                format!(
                    "sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}'\n",
                    pf.display()
                ),
            )
            .unwrap();
            let mut breq = request("/bin/sh", &[bg.to_str().unwrap()]);
            breq.cwd = dir.clone();
            breq.self_link = false;
            let bout = run_process(breq, Arc::new(CancelToken::default()))
                .await
                .unwrap();
            assert!(
                bout.left_running.is_some(),
                "same-pgrp backgrounder in cold .sh must still be caught & killed"
            );
            let bpid: libc::pid_t = fs::read_to_string(&pf).unwrap().trim().parse().unwrap();
            let end = Instant::now() + Duration::from_secs(2);
            while unsafe { libc::kill(bpid, 0) == 0 } && Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_ne!(
                unsafe { libc::kill(bpid, 0) },
                0,
                "backgrounder must be dead"
            );
            let _ = fs::remove_dir_all(&dir);
        }

        // 4. CE-4B: session_activity degrades gracefully when a child sets PR_SET_DUMPABLE=0 (/proc/<pid>/io EACCES).
        #[cfg(target_os = "linux")]
        {
            let mut cmd = Command::new("python3");
            cmd.args(["-c", "import ctypes, sys, time\nctypes.CDLL(None).prctl(4, 0, 0, 0, 0)\nprint('ready', flush=True)\ntime.sleep(30)"])
                .stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
            configure_process_group(cmd.as_std_mut());
            let mut child = cmd.spawn().unwrap();
            let pid = child.id().unwrap();
            let p_start = start_time(pid);
            let mut so = tokio::io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            tokio::io::AsyncBufReadExt::read_line(&mut so, &mut line)
                .await
                .unwrap();
            assert_eq!(line.trim(), "ready");
            let act = tokio::task::spawn_blocking(move || session_activity(pid, false))
                .await
                .unwrap();
            let _ = terminate_process_group(&mut child, Some(pid), p_start).await;
            assert!(
                act.is_some(),
                "CE-4B: session_activity must not return None when PR_SET_DUMPABLE=0"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn v24_bug_proc_2_timeout_reaps_setsid_workers_while_normal_exit_keeps_daemons() {
        let dir = std::env::temp_dir().join(format!("omx-v24-setsid-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let cancel = Arc::new(CancelToken::default());

        // 1. Timed-out command that spawns a setsid() worker must reap the setsid worker on timeout.
        let pf_to = dir.join("timeout_worker.pid");
        let mut req_to = request(
            "/bin/sh",
            &[
                "-c",
                &format!(
                    "setsid sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}' ; sleep 30",
                    pf_to.display()
                ),
            ],
        );
        req_to.cwd = dir.clone();
        req_to.self_link = true;
        req_to.timeout = Duration::from_millis(500);
        let out_to = run_process(req_to, cancel.clone()).await.unwrap();
        assert!(matches!(out_to.termination, Termination::TimedOut), "expected timeout");
        let wpid: libc::pid_t = fs::read_to_string(&pf_to).unwrap().trim().parse().unwrap();
        let end = Instant::now() + Duration::from_secs(2);
        while unsafe { libc::kill(wpid, 0) == 0 } && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_ne!(
            unsafe { libc::kill(wpid, 0) },
            0,
            "BUG-PROC-2: setsid worker {wpid} leaked after timeout"
        );

        // 2. Normal exit with intentional setsid() background daemon must let the daemon survive!
        let pf_bg = dir.join("daemon.pid");
        let mut req_bg = request(
            "/bin/sh",
            &[
                "-c",
                &format!(
                    "setsid sleep 30 </dev/null >/dev/null 2>&1 & echo $! > '{}'; sleep 0.15",
                    pf_bg.display()
                ),
            ],
        );
        req_bg.cwd = dir.clone();
        req_bg.self_link = true;
        req_bg.timeout = Duration::from_secs(5);
        let out_bg = run_process(req_bg, cancel).await.unwrap();
        assert!(
            matches!(out_bg.termination, Termination::Exited(s) if s.success()),
            "expected clean exit"
        );
        let dpid: libc::pid_t = fs::read_to_string(&pf_bg).unwrap().trim().parse().unwrap();
        let alive = unsafe { libc::kill(dpid, 0) == 0 };
        unsafe {
            libc::kill(-dpid, libc::SIGKILL);
            libc::kill(dpid, libc::SIGKILL);
        }
        let _ = fs::remove_dir_all(&dir);
        assert!(alive, "intentional setsid daemon {dpid} must survive normal exit");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn h16_h19_h20_h21_m06_m08_security_regressions() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::PermissionsExt;

        // H-16: cmd-logs dir created 0o700 and combined spill .log created 0o600.
        let root = std::env::temp_dir().join(format!("omx-sec-exec-{}", uuid::Uuid::new_v4()));
        let spill_dir = root.join("cmd-logs");
        let mut req = request("/bin/sh", &["-c", "head -c 4096 /dev/zero | tr '\\0' a"]);
        req.capture = CaptureSpec {
            head_bytes: 128,
            tail_bytes: 128,
            spill_dir: Some(spill_dir.clone()),
            spill_bytes_per_stream: 16_384,
            redraws: false,
        };
        let out = run_process(req, Arc::new(CancelToken::default()))
            .await
            .unwrap();
        let log_path = out.log_path.expect("expected spill log");
        assert_eq!(fs::metadata(&spill_dir).unwrap().permissions().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&log_path).unwrap().permissions().mode() & 0o777, 0o600);

        // H-19: configure_child_env scrubs dangerous vars & OPENMAX_API_KEY, honors env_extra, sanitizes PATH.
        let mut c = Command::new("/bin/true");
        configure_child_env(
            &mut c,
            None,
            &[(OsString::from("PATH"), OsString::from(":.:rel:/usr/bin:/bin:"))],
            &[],
        );
        let envs: std::collections::HashMap<_, _> = c
            .as_std()
            .get_envs()
            .map(|(k, v)| (k.to_os_string(), v.map(|x| x.to_os_string())))
            .collect();
        for &k in SCRUB_ENV {
            assert_eq!(envs.get(&OsString::from(k)), Some(&None), "must scrub {k}");
        }
        assert_eq!(
            envs.get(&OsString::from("PATH")),
            Some(&Some(OsString::from("/usr/bin:/bin")))
        );
        let mut c_extra = Command::new("/bin/true");
        configure_child_env(
            &mut c_extra,
            None,
            &[(OsString::from("OPENMAX_API_KEY"), OsString::from("explicit"))],
            &[],
        );
        assert!(c_extra
            .as_std()
            .get_envs()
            .any(|(k, v)| k == "OPENMAX_API_KEY" && v == Some(std::ffi::OsStr::new("explicit"))));
        let mut c_allow = Command::new("/bin/true");
        let allow: Vec<String> = SCRUB_ENV.iter().map(|s| (*s).to_string()).collect();
        configure_child_env(&mut c_allow, Some(&allow), &[], &[]);
        for &k in SCRUB_ENV {
            assert!(
                !c_allow.as_std().get_envs().any(|(ek, _)| ek == k),
                "allowlist must not pass scrubbed var {k}"
            );
        }
        let prefixed = self_link_prefixed_path(&OsString::from(":.:rel:/usr/bin:/bin")).unwrap();
        assert!(
            std::env::split_paths(&prefixed).all(|p| p.is_absolute()),
            "self_link_prefixed_path leaked relative entry: {prefixed:?}"
        );

        // H-20 / M-06: is_oneshot_sync_cmd rejects $', \, {, quoted dangerous go/git flags.
        for bad in [
            "ls $'foo'",
            "l\\s",
            "{ ls; }",
            "go vet '-vettool=/tmp/evil' ./...",
            "go vet -'vettool'=/tmp/evil ./...",
            "go vet '--toolexec=/tmp/evil' ./...",
            "git '-p' status",
            "git '--exec-path=/tmp' status",
            "git grep -O sh foo",
            "git grep --open-files-in-pager=sh foo",
        ] {
            assert!(!is_oneshot_sync_cmd(bad), "must reject oneshot sync: {bad}");
        }

        // H-21: is_recorded_group fails closed when start_time(pid) is None; stop_groups skips SIGKILL when recorded() is false;
        // terminate_remaining_group verifies start_time against PID reuse.
        assert!(!is_recorded_group(dead_pid(), 1));
        let (mut bystander, b_start) = left_behind(Some(r#"$SIG{TERM} = "IGNORE""#));
        let bpid = bystander.id();
        assert!(!terminate_remaining_group(Some(bpid), Some(b_start.wrapping_add(1))).await);
        assert!(!stopped_within(&mut bystander, Duration::from_millis(50)));
        let mut checks = 0;
        stop_groups(&[(bpid, b_start)], Duration::from_millis(20), |_, _| {
            checks += 1;
            checks == 1
        });
        assert!(!stopped_within(&mut bystander, Duration::from_millis(50)));
        let _ = bystander.kill();
        let _ = bystander.wait();

        // M-08: GroupRecord creates run dir 0o700, replaces symlink target safely with 0o600 file;
        // reap_in_boot ignores symlinks, FIFOs, and oversized >1MiB files.
        let rdir = root.join("run");
        let rec_path = rdir.join("12345.groups");
        let victim = root.join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        crate::sessions::create_dir_private(&rdir).unwrap();
        assert_eq!(fs::metadata(&rdir).unwrap().permissions().mode() & 0o777, 0o700);
        std::os::unix::fs::symlink(&victim, &rec_path).unwrap();
        let mut gr = GroupRecord::new(rec_path.clone(), 999);
        gr.add(42, 777);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        let rm = fs::symlink_metadata(&rec_path).unwrap();
        assert!(rm.is_file() && (rm.permissions().mode() & 0o777) == 0o600);

        let reap_root = root.join("reap-m08");
        fs::create_dir_all(&reap_root).unwrap();
        let real_g = root.join("external.groups");
        fs::write(&real_g, "1\n").unwrap();
        let (dp1, dp2, dp3) = (dead_pid(), dead_pid(), dead_pid());
        std::os::unix::fs::symlink(&real_g, reap_root.join(format!("{dp1}.groups"))).unwrap();
        let fifo_p = reap_root.join(format!("{dp2}.groups"));
        let cf = std::ffi::CString::new(fifo_p.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cf.as_ptr(), 0o600) }, 0);
        let big_p = reap_root.join(format!("{dp3}.groups"));
        fs::write(&big_p, vec![b'a'; 1024 * 1024 + 64]).unwrap();
        reap_in_boot(&reap_root, None);
        assert!(fs::symlink_metadata(&big_p).is_ok(), "oversized file must be skipped");
        assert!(fs::symlink_metadata(&fifo_p).is_ok(), "FIFO must be skipped without hanging");
        assert_eq!(fs::read_to_string(&real_g).unwrap(), "1\n");

        let _ = fs::remove_dir_all(&root);
    }
}
