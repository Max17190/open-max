//! Shared utilities: edit distance, ANSI stripping, base64 sizing,
//! UTF-8 truncation, formatting, fail-closed stat-cached JSON, and sanitized `git`.

use crate::lock;
use serde::de::DeserializeOwned;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

pub fn edit_distance(a: &str, b: &str) -> usize {
    let (ac, bc): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let (s, l) = if ac.len() <= bc.len() {
        (&ac, &bc)
    } else {
        (&bc, &ac)
    };
    let (mut prev, mut cur): (Vec<_>, Vec<_>) = ((0..=s.len()).collect(), vec![0; s.len() + 1]);
    for (i, lx) in l.iter().enumerate() {
        cur[0] = i + 1;
        for (j, sx) in s.iter().enumerate() {
            let sub = prev[j] + usize::from(lx != sx);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(sub);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[s.len()]
}
pub fn base64_decoded_len(s: &str) -> usize {
    let s = s.trim_end();
    let pad = s.bytes().rev().take_while(|&b| b == b'=').count();
    (s.len() / 4 * 3).saturating_sub(pad)
}
fn ansi_escape_len(s: &[u8]) -> Option<usize> {
    match *s.get(1)? {
        b'(' | b')' | b'*' | b'+' => (0x30..=0x7e).contains(s.get(2)?).then_some(3),
        b'[' => {
            let p = s[2..].iter().position(|b| !(0x30..=0x3f).contains(b))?;
            let q = s[2 + p..].iter().position(|b| !(0x20..=0x2f).contains(b))?;
            (0x40..=0x7e).contains(&s[2 + p + q]).then_some(3 + p + q)
        }
        b']' => {
            let i = 2 + memchr::memchr3(0x07, 0x1b, b'\n', &s[2..])?;
            match s[i] {
                0x07 => Some(i + 1),
                0x1b => (s.get(i + 1) == Some(&b'\\')).then_some(i + 2),
                _ => None,
            }
        }
        _ => None,
    }
}
/// Strips ANSI CSI/OSC/charset escapes to a fixpoint with a `memchr(0x1b)` zero-alloc fast path.
pub fn strip_ansi(s: &str) -> Cow<'_, str> {
    let mut cur = Cow::Borrowed(s);
    loop {
        let b = cur.as_bytes();
        let Some(mut at) = memchr::memchr(0x1b, b) else { return cur };
        let (mut out, mut kept) = (String::new(), 0);
        loop {
            if let Some(n) = ansi_escape_len(&b[at..]) {
                out.push_str(&cur[kept..at]);
                (at, kept) = (at + n, at + n);
            } else {
                at += 1;
            }
            let Some(rel) = memchr::memchr(0x1b, &b[at..]) else { break };
            at += rel;
        }
        if kept == 0 { return cur; }
        out.push_str(&cur[kept..]);
        cur = Cow::Owned(out);
    }
}
pub(crate) fn parse_cgroup_memory_max_mib(raw: &str) -> Option<u64> {
    let bytes: u64 = raw.trim().parse().ok()?;
    (bytes > 0 && bytes < (1u64 << 60)).then_some((bytes / (1024 * 1024)).max(1))
}
pub fn truncate_bytes(s: &str, max: usize) -> &str {
    &s[..crate::text::floor_char_boundary(s, max)]
}
pub fn plural<'a>(n: usize, singular: &'a str, plural: &'a str) -> &'a str {
    [plural, singular][usize::from(n == 1)]
}
pub fn format_age(secs: u64) -> String {
    match secs {
        0..=59 => "just now".into(),
        60..=3_599 => format!("{}m ago", secs / 60),
        3_600..=86_399 => format!("{}h ago", secs / 3_600),
        _ => format!("{}d ago", secs / 86_400),
    }
}
pub fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let d = ring::digest::digest(&ring::digest::SHA256, bytes);
    d.as_ref().try_into().unwrap()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StatStamp {
    pub dev: u64,
    pub ino: u64,
    pub len: u64,
    pub mtime: (i64, i64),
    pub ctime: (i64, i64),
}
impl StatStamp {
    #[cfg(unix)]
    pub fn from_any_metadata(m: &Metadata) -> Option<Self> {
        use std::os::unix::fs::MetadataExt;
        let cut = std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |d| d.as_secs() as i64)
            .saturating_sub(1);
        let (dev, ino, len) = (m.dev(), m.ino(), m.len());
        let (mtime, ctime) = ((m.mtime(), m.mtime_nsec()), (m.ctime(), m.ctime_nsec()));
        (mtime.0 < cut && ctime.0 < cut).then_some(Self {
            dev,
            ino,
            len,
            mtime,
            ctime,
        })
    }
    #[cfg(not(unix))]
    pub fn from_any_metadata(_: &Metadata) -> Option<Self> {
        None
    }
    pub fn from_metadata(m: &Metadata) -> Option<Self> {
        m.is_file().then(|| Self::from_any_metadata(m)).flatten()
    }
}

type Slot<T> = (Option<StatStamp>, [u8; 32], Arc<T>);
type CacheRes<T> = Result<Option<(Arc<T>, [u8; 32])>, String>;
pub type MetaCheck = fn(&Metadata) -> Result<(), String>;

/// Fail-closed `(StatStamp, sha256)` cache for JSON and small config files.
pub struct StatCachedJson<T> {
    max_entries: usize,
    max_bytes: u64,
    pub no_follow: bool,
    pub check_meta: Option<MetaCheck>,
    entries: Mutex<HashMap<PathBuf, Slot<T>>>,
}
impl<T> StatCachedJson<T> {
    pub fn new(max_entries: usize, max_bytes: u64) -> Self {
        let (no_follow, check_meta, entries) = (false, None, Mutex::default());
        Self {
            max_entries: max_entries.max(1),
            max_bytes,
            no_follow,
            check_meta,
            entries,
        }
    }
    pub fn invalidate(&self, path: &Path) {
        lock(&self.entries).remove(path);
    }
    pub fn clear(&self) {
        lock(&self.entries).clear();
    }
    pub fn load_with<F>(&self, p: &Path, parse: F) -> CacheRes<T>
    where
        F: FnOnce(&[u8]) -> Result<T, String>,
    {
        let res = self.load_raw(p, parse);
        if !matches!(res, Ok(Some(_))) {
            self.invalidate(p);
        }
        res
    }
    fn load_raw(&self, p: &Path, parse: impl FnOnce(&[u8]) -> Result<T, String>) -> CacheRes<T> {
        let io_err = |e| format!("cannot read {}: {e}", p.display());
        let ok = |m: &Metadata| -> Result<(), String> {
            if m.is_dir()
                || (self.no_follow && !m.is_file())
                || (m.is_file() && m.len() > self.max_bytes)
            {
                return Err(format!("{}: invalid or oversize", p.display()));
            }
            self.check_meta.map_or(Ok(()), |f| f(m))
        };
        let st = if self.no_follow {
            fs::symlink_metadata(p)
        } else {
            fs::metadata(p)
        };
        let m = st.ok().filter(|m| ok(m).is_ok());
        if let Some(cur) = m.as_ref().and_then(StatStamp::from_metadata) {
            if let Some((_, sha, v)) = lock(&self.entries).get(p).filter(|e| e.0 == Some(cur)) {
                return Ok(Some((Arc::clone(v), *sha)));
            }
        }
        let mut opts = OpenOptions::new();
        opts.read(true);
        #[cfg(unix)]
        if self.no_follow {
            use std::os::unix::fs::OpenOptionsExt;
            opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = match opts.open(p) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err(e)),
        };
        let fmeta = file.metadata().map_err(io_err)?;
        ok(&fmeta)?;
        let pre = StatStamp::from_metadata(&fmeta);
        let mut buf = Vec::with_capacity(if fmeta.is_file() {
            fmeta.len() as usize
        } else {
            0
        });
        let mut rd = file.take(self.max_bytes.saturating_add(1));
        rd.read_to_end(&mut buf).map_err(io_err)?;
        if buf.len() as u64 > self.max_bytes {
            return Err(format!("{}: oversize", p.display()));
        }
        let (sha, fm2) = (sha256_bytes(&buf), rd.into_inner().metadata().ok());
        let post = pre.filter(|&s| fm2.as_ref().and_then(StatStamp::from_metadata) == Some(s));
        if fmeta.is_file() {
            if let Some(slot) = lock(&self.entries).get_mut(p).filter(|e| e.1 == sha) {
                slot.0 = post;
                return Ok(Some((Arc::clone(&slot.2), sha)));
            }
        }
        let arc = Arc::new(parse(&buf)?);
        if fmeta.is_file() {
            let mut g = lock(&self.entries);
            if g.len() >= self.max_entries && !g.contains_key(p) {
                g.clear();
            }
            g.insert(p.to_path_buf(), (post, sha, Arc::clone(&arc)));
        }
        Ok(Some((arc, sha)))
    }
}
impl<T: DeserializeOwned> StatCachedJson<T> {
    pub fn load_json(&self, path: &Path) -> CacheRes<T> {
        let parse = |b: &[u8]| serde_json::from_slice(b).map_err(|e| e.to_string());
        self.load_with(path, parse)
    }
}
pub(crate) fn confine_to_root(root_canon: &Path, path: &Path) -> Option<PathBuf> {
    let canon = path.canonicalize().ok()?;
    canon.starts_with(root_canon).then_some(canon)
}
fn read_regular_bounded_inner(
    path: &Path,
    max_bytes: u64,
    follow_links: bool,
) -> std::io::Result<Vec<u8>> {
    use crate::tools::NotRegular;
    let opened = if follow_links {
        crate::tools::open_regular_following_links(path)
    } else {
        crate::tools::open_regular(path)
    };
    let (file, meta) = opened.map_err(|e| match e {
        NotRegular::Io(io) => io,
        NotRegular::Directory => std::io::Error::new(ErrorKind::InvalidInput, "is a directory"),
        NotRegular::Special(k) => {
            std::io::Error::new(ErrorKind::InvalidInput, format!("is a {k}"))
        }
    })?;
    if meta.len() > max_bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(std::io::Error::new(
            ErrorKind::InvalidData,
            "file exceeds size limit",
        ));
    }
    Ok(buf)
}
pub(crate) fn read_regular_bounded(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    read_regular_bounded_inner(path, max_bytes, false)
}
pub(crate) fn read_regular_bounded_follow(path: &Path, max_bytes: u64) -> std::io::Result<Vec<u8>> {
    read_regular_bounded_inner(path, max_bytes, true)
}
pub(crate) fn read_regular_string(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = read_regular_bounded(path, max_bytes)?;
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "not valid UTF-8"))
}
pub(crate) fn read_regular_string_follow(path: &Path, max_bytes: u64) -> std::io::Result<String> {
    let bytes = read_regular_bounded_follow(path, max_bytes)?;
    String::from_utf8(bytes)
        .map_err(|_| std::io::Error::new(ErrorKind::InvalidData, "not valid UTF-8"))
}
pub fn git_cmd(root: &Path, args: &[&str]) -> Command {
    let mut c = Command::new("git");
    c.current_dir(root)
        .envs([("GIT_OPTIONAL_LOCKS", "0"), ("GIT_TERMINAL_PROMPT", "0")]);
    c.args([
        "-c",
        "core.fsmonitor=false",
        "-c",
        "gc.auto=0",
        "-c",
        "core.quotepath=false",
        "-c",
        "diff.external=",
        "-c",
        "status.submoduleSummary=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "core.attributesFile=/dev/null",
    ]);
    c.args(args).stdin(Stdio::null()).stderr(Stdio::null());
    c
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    fn temp_dir(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("omx-util-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn edit_distance_cases() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("abc", ""), 3);
        assert_eq!(edit_distance("", "abc"), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("sitting", "kitten"), 3);
        assert_eq!(edit_distance("café", "cafe"), 1);
        assert_eq!(edit_distance("🦀a", "🦀b"), 1);
        let a = "a".repeat(200);
        let b = format!("{}bc", "a".repeat(199));
        assert_eq!(edit_distance(&a, &b), 2);
    }

    #[test]
    fn base64_decoded_len_edge_cases() {
        assert_eq!(base64_decoded_len(""), 0);
        assert_eq!(base64_decoded_len("AAAA"), 3);
        assert_eq!(base64_decoded_len("AAA="), 2);
        assert_eq!(base64_decoded_len("AA=="), 1);
        assert_eq!(base64_decoded_len("AA==\n  "), 1);
        assert_eq!(base64_decoded_len("=="), 0);
        assert_eq!(base64_decoded_len("==="), 0);
    }

    #[test]
    fn strip_ansi_zero_alloc_and_sequences() {
        assert!(matches!(
            strip_ansi("plain text 123"),
            Cow::Borrowed("plain text 123")
        ));
        assert!(matches!(strip_ansi("a\x1b"), Cow::Borrowed("a\x1b")));
        assert!(matches!(strip_ansi("a\x1b[31"), Cow::Borrowed("a\x1b[31")));
        assert!(matches!(
            strip_ansi("a\x1b]0;no-end\nnext"),
            Cow::Borrowed("a\x1b]0;no-end\nnext")
        ));
        assert_eq!(
            strip_ansi("\x1b[31merr\x1b[0m \x1b]0;t\x07café"),
            "err café"
        );
        assert_eq!(
            strip_ansi("\x1b[31mhi\x1b[0m \x1b]8;;https://x\x07link\x1b]8;;\x1b\\"),
            "hi link"
        );
        assert_eq!(strip_ansi("\x1b(Bhello\x1b[1 q!"), "hello!");
        assert_eq!(strip_ansi("\x1b]unterm\x1b[32mok\x1b[0m"), "\x1b]untermok");
    }

    #[test]
    fn truncate_plural_and_format_age() {
        assert_eq!(truncate_bytes("hello", 10), "hello");
        assert_eq!(truncate_bytes("hello", 3), "hel");
        assert_eq!(truncate_bytes("café", 4), "caf");
        assert_eq!(truncate_bytes("🦀ok", 2), "");
        assert_eq!(truncate_bytes("🦀ok", 4), "🦀");

        let s: &'static str = plural(1, "session", "sessions");
        assert_eq!(s, "session");
        assert_eq!(plural(0, "match", "matches"), "matches");
        assert_eq!(plural(2, "match", "matches"), "matches");

        assert_eq!(format_age(0), "just now");
        assert_eq!(format_age(59), "just now");
        assert_eq!(format_age(60), "1m ago");
        assert_eq!(format_age(3_599), "59m ago");
        assert_eq!(format_age(3_600), "1h ago");
        assert_eq!(format_age(86_399), "23h ago");
        assert_eq!(format_age(86_400), "1d ago");
        assert_eq!(format_age(259_200), "3d ago");
    }

    #[test]
    fn stat_cached_json_hits_dedups_and_fails_closed() {
        #[derive(serde::Deserialize, Debug, PartialEq, Eq)]
        struct Doc {
            v: u32,
        }
        let dir = temp_dir("cache");
        let path = dir.join("doc.json");
        let cache = StatCachedJson::<Doc>::new(4, 1024);
        assert_eq!(cache.load_json(&path).unwrap(), None);

        let parses = AtomicUsize::new(0);
        let parse_doc = |b: &[u8]| -> Result<Doc, String> {
            parses.fetch_add(1, Ordering::Relaxed);
            serde_json::from_slice(b).map_err(|e| e.to_string())
        };

        fs::write(&path, br#"{"v":1}"#).unwrap();
        let (v1, h1) = cache.load_with(&path, parse_doc).unwrap().unwrap();
        assert_eq!((v1.v, parses.load(Ordering::Relaxed)), (1, 1));

        let (v1b, h1b) = cache.load_with(&path, parse_doc).unwrap().unwrap();
        assert_eq!((v1b.v, h1b, parses.load(Ordering::Relaxed)), (1, h1, 1));

        fs::write(&path, br#"{"v":2}"#).unwrap();
        let (v2, h2) = cache.load_with(&path, parse_doc).unwrap().unwrap();
        assert_eq!((v2.v, parses.load(Ordering::Relaxed)), (2, 2));
        assert_ne!(h1, h2);

        fs::write(&path, b"{bad").unwrap();
        assert!(cache.load_json(&path).is_err());

        fs::write(&path, br#"{"v":3}"#).unwrap();
        assert_eq!(cache.load_json(&path).unwrap().unwrap().0.v, 3);

        fs::write(&path, vec![b' '; 2048]).unwrap();
        assert!(cache.load_json(&path).is_err());

        fs::remove_file(&path).unwrap();
        assert_eq!(cache.load_json(&path).unwrap(), None);

        fs::write(&path, br#"{"v":4}"#).unwrap();
        let old = SystemTime::now() - Duration::from_secs(10);
        let _ = fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(old);
        assert_eq!(cache.load_json(&path).unwrap().unwrap().0.v, 4);

        cache.clear();
        assert_eq!(cache.load_json(&path).unwrap().unwrap().0.v, 4);

        #[cfg(unix)]
        {
            let link = dir.join("link.json");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            let mut strict = StatCachedJson::<Doc>::new(4, 1024);
            strict.no_follow = true;
            assert!(strict.load_json(&link).is_err());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_cmd_builds_sanitized_command() {
        let dir = temp_dir("git");
        let cmd = git_cmd(&dir, &["--version"]);
        assert_eq!(cmd.get_program(), "git");
        assert_eq!(cmd.get_current_dir(), Some(dir.as_path()));
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs
            .iter()
            .any(|&(k, v)| k == "GIT_OPTIONAL_LOCKS" && v == Some("0".as_ref())));
        assert!(envs
            .iter()
            .any(|&(k, v)| k == "GIT_TERMINAL_PROMPT" && v == Some("0".as_ref())));
        let args: Vec<_> = cmd.get_args().collect();
        assert!(args.contains(&"core.fsmonitor=false".as_ref()));
        assert!(args.contains(&"gc.auto=0".as_ref()));
        assert!(args.contains(&"core.quotepath=false".as_ref()));
        assert!(args.contains(&"diff.external=".as_ref()));
        assert!(args.contains(&"status.submoduleSummary=false".as_ref()));
        assert!(args.contains(&"core.hooksPath=/dev/null".as_ref()));
        assert!(args.contains(&"core.attributesFile=/dev/null".as_ref()));
        assert_eq!(args.last(), Some(&"--version".as_ref()));
        let _ = fs::remove_dir_all(&dir);
    }
}
