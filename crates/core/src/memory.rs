use std::collections::{BTreeSet, HashSet};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use serde::{Deserialize, Serialize};
pub use crate::sessions::unix_now;
pub const MEMORY_DIR: &str = ".openmax/memory";
const ACCESS_LOG: &str = ".access.jsonl";
pub const MAX_MEMORY_BYTES: usize = 1_500;
const MAX_MEMORY_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub(crate) const MAX_DESCRIPTION_CHARS: usize = 160;
const MAX_NAME_CHARS: usize = 64;
pub const INDEX_FLOOR_DAYS: f64 = 21.0;
// ACT-R base-level learning decay exponent.
const DECAY_EXPONENT: f64 = 0.5;
fn activation(ages_hours: &[f64]) -> f64 {
    ages_hours.iter().map(|t| t.max(1.0).powf(-DECAY_EXPONENT)).sum::<f64>().ln()
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccessRecord {
    pub name: String,
    pub ts: u64,
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}
#[derive(Clone, Debug)]
pub struct MemoryEntry {
    pub name: String,
    pub description: String,
    pub path: String,
    pub activation: f64,
    pub last_event_hours: u64,
    pub uses: usize,
    pub in_index: bool,
}
impl MemoryEntry {
    pub fn description_clipped(&self) -> bool { self.description.chars().count() > MAX_DESCRIPTION_CHARS }
}
#[derive(Clone, Debug, Default)]
pub struct MemoryScan { pub entries: Vec<MemoryEntry>, pub omitted: usize }
pub(crate) fn project_memory_dir(project_root: &Path) -> Option<(PathBuf, PathBuf)> {
    let (dir, root) = (project_root.join(MEMORY_DIR).canonicalize().ok()?, project_root.canonicalize().ok()?);
    dir.starts_with(&root).then_some((root, dir))
}
pub(crate) fn local_path(root: &Path, path: &Path) -> Option<PathBuf> {
    let target = path.canonicalize().ok()?;
    (target.starts_with(root) && (path == target || path.metadata().is_ok())).then_some(target)
}
fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_NAME_CHARS && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn description_of(text: &str) -> Option<String> {
    let line = crate::text::one_line(text.lines().map(str::trim).find(|l| !l.is_empty())?);
    let line = line.trim_start_matches('#').trim();
    (!line.is_empty()).then(|| crate::text::clip_chars(line, MAX_DESCRIPTION_CHARS))
}
pub fn record_accesses(project_root: &Path, events: &[(String, String)]) {
    if events.is_empty() { return; }
    let Some((_, dir)) = project_memory_dir(project_root) else { return };
    let (ts, mut lines, mut seen) = (unix_now(), String::new(), HashSet::new());
    for (name, kind) in events {
        if !valid_name(name) || !seen.insert((name.as_str(), kind.as_str())) { continue; }
        let rec = AccessRecord { name: name.clone(), ts, kind: kind.clone(), sha256: None, description: None };
        if let Ok(line) = serde_json::to_string(&rec) { lines.push_str(&line); lines.push('\n'); }
    }
    if lines.is_empty() { return; }
    let path = dir.join(ACCESS_LOG);
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK | libc::O_NOFOLLOW);
    if let Ok(mut file) = opts.open(path) {
        if file.metadata().is_ok_and(|m| m.is_file()) { let _ = file.write_all(lines.as_bytes()); }
    }
}
pub fn access_of(tool: &str, path: &str, project_root: &Path) -> Option<(String, String)> {
    let kind = match tool { "read_file" => "read", "write_file" | "edit_file" => "write", _ => return None };
    let name = normalize(path, project_root)?.strip_prefix(".openmax/memory/")?.strip_suffix(".md")?.to_owned();
    valid_name(&name).then(|| (name, kind.into()))
}
fn normalize(path: &str, project_root: &Path) -> Option<String> {
    let p = Path::new(path);
    let mut parts = Vec::new();
    for comp in p.strip_prefix(project_root).unwrap_or(p).components() {
        match comp {
            std::path::Component::Normal(s) => parts.push(s),
            std::path::Component::ParentDir => { parts.pop()?; }
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    parts.iter().collect::<PathBuf>().to_str().map(str::to_string)
}
fn load_log(path: &Path) -> Vec<AccessRecord> {
    let Ok((file, _)) = crate::tools::open_regular(path) else { return Vec::new() };
    let mut buf = Vec::new();
    if file.take(MAX_MEMORY_FILE_BYTES).read_to_end(&mut buf).is_err() { return Vec::new(); }
    let text = String::from_utf8_lossy(&buf);
    text.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).ok()).collect()
}
fn entry_from(name: &str, text: &str, mtime: Option<std::time::SystemTime>, log: &[AccessRecord], now: u64) -> Option<MemoryEntry> {
    let description = description_of(text)?;
    let bucket = |ts: u64| (now.saturating_sub(ts) / 3600).max(1);
    let mut buckets = BTreeSet::new();
    if let Some(m) = mtime { buckets.insert(bucket(m.duration_since(UNIX_EPOCH).map_or(now, |d| d.as_secs()))); }
    // `gc` tombstone delimits earlier lifetimes of a reused name.
    let horizon = log.iter().filter(|r| r.name == name && r.kind == "gc").map(|r| r.ts).max();
    let mut uses = 0;
    for r in log.iter().filter(|r| r.name == name && r.kind != "gc" && horizon.is_none_or(|h| r.ts > h)) {
        buckets.insert(bucket(r.ts));
        uses += 1;
    }
    if buckets.is_empty() { buckets.insert(1); }
    let last_event_hours = buckets.first().copied().unwrap_or(1);
    let ages: Vec<f64> = buckets.into_iter().map(|h| h as f64).collect();
    Some(MemoryEntry { name: name.into(), description, path: format!("{MEMORY_DIR}/{name}.md"), activation: activation(&ages), last_event_hours, uses, in_index: false })
}
fn fill_index(mut entries: Vec<MemoryEntry>) -> MemoryScan {
    entries.sort_by(|a, b| b.activation.total_cmp(&a.activation).then(a.name.cmp(&b.name)));
    let (floor_hours, mut spent, mut omitted) = (INDEX_FLOOR_DAYS * 24.0, 0usize, 0usize);
    for entry in &mut entries {
        let len = index_line(entry).len();
        if entry.last_event_hours as f64 <= floor_hours && spent + len <= MAX_MEMORY_BYTES {
            entry.in_index = true;
            spent += len;
        } else { omitted += 1; }
    }
    while omitted > 0 && spent + trailer_line(omitted).len() > MAX_MEMORY_BYTES {
        let Some(last_in) = entries.iter_mut().rev().find(|e| e.in_index) else { break };
        last_in.in_index = false;
        spent -= index_line(last_in).len();
        omitted += 1;
    }
    MemoryScan { entries, omitted }
}
pub fn scan(project_root: &Path, now: u64) -> MemoryScan {
    #[cfg(test)]
    scan_test::wait(project_root);
    let Some((root, dir)) = project_memory_dir(project_root) else { return MemoryScan::default() };
    let Ok(rd) = std::fs::read_dir(&dir) else { return MemoryScan::default() };
    let log = local_path(&root, &dir.join(ACCESS_LOG)).map(|p| load_log(&p)).unwrap_or_default();
    let entries = rd.flatten().filter_map(|dirent| {
        let path = dirent.path();
        let name = path.file_stem()?.to_str()?;
        if path.extension().and_then(|e| e.to_str()) != Some("md") || !valid_name(name) { return None; }
        let (bytes, mtime) = read_coherent(&local_path(&root, &path)?)?;
        entry_from(name, std::str::from_utf8(&bytes).ok()?, mtime, &log, now)
    }).collect();
    fill_index(entries)
}
pub struct MemoryFreeze { pub section: IndexSection, pub identities: Vec<(String, u64)>, pub lines: Vec<(String, String, bool)> }
pub type IndexSection = Option<(String, Vec<(String, usize)>)>;
// Retry while mtime shifts mid-read so content and mtime come from one generation.
fn read_coherent(path: &Path) -> Option<(Vec<u8>, Option<std::time::SystemTime>)> {
    for _ in 0..8 {
        let (file, meta) = crate::tools::open_regular(path).ok()?;
        if meta.len() > MAX_MEMORY_FILE_BYTES { return None; }
        let (before, mut bytes) = (meta.modified().ok(), Vec::new());
        let mut rd = file.take(MAX_MEMORY_FILE_BYTES.saturating_add(1));
        rd.read_to_end(&mut bytes).ok()?;
        if bytes.len() as u64 > MAX_MEMORY_FILE_BYTES { return None; }
        let after = rd.into_inner().metadata().and_then(|m| m.modified()).ok();
        if before == after { return Some((bytes, after)); }
    }
    None
}
pub fn freeze_snapshot(project_root: &Path, now: u64) -> MemoryFreeze {
    let scan = scan(project_root, now);
    let (section, identities) = section_and_identities(&scan);
    let lines = scan.entries.iter().map(|e| (e.name.clone(), index_line(e), e.in_index)).collect();
    MemoryFreeze { section, identities, lines }
}
fn trailer_line(omitted: usize) -> String { format!("… {omitted} more (ls {MEMORY_DIR})\n") }
fn index_line(entry: &MemoryEntry) -> String { format!("- {}: {} — {}\n", entry.name, entry.description, entry.path) }
fn section_and_identities(scan: &MemoryScan) -> (IndexSection, Vec<(String, u64)>) {
    let (mut out, mut breakdown, mut identities) = (String::new(), Vec::new(), Vec::new());
    for entry in scan.entries.iter().filter(|e| e.in_index) {
        let line = index_line(entry);
        identities.push((entry.name.clone(), crate::registry::hash_val(&line)));
        breakdown.push((entry.name.clone(), line.len()));
        out.push_str(&line);
    }
    if identities.is_empty() { return (None, identities); }
    if scan.omitted > 0 { out.push_str(&trailer_line(scan.omitted)); }
    (Some((out, breakdown)), identities)
}

#[cfg(test)]
pub(crate) fn activation_for_test(ages_hours: &[f64]) -> f64 {
    activation(ages_hours)
}
#[cfg(test)]
fn memory_dir(project_root: &Path) -> PathBuf {
    project_root.join(MEMORY_DIR)
}

#[cfg(test)]
fn index_and_identities(project_root: &Path, now: u64) -> (IndexSection, Vec<(String, u64)>) {
    section_and_identities(&scan(project_root, now))
}

#[cfg(test)]
pub(crate) mod scan_test {
    use std::path::{Path, PathBuf};
    use std::sync::{mpsc, Mutex};
    use std::thread::ThreadId;
    use std::time::Duration;
    use tokio::sync::oneshot;

    type Pause = (PathBuf, oneshot::Sender<ThreadId>, mpsc::Receiver<()>);
    static PAUSES: Mutex<Vec<Pause>> = Mutex::new(Vec::new());

    pub(crate) fn hold(project: &Path) -> (oneshot::Receiver<ThreadId>, mpsc::Sender<()>) {
        let (started, seen) = oneshot::channel();
        let (release, released) = mpsc::channel();
        PAUSES.lock().unwrap().push((project.to_path_buf(), started, released));
        (seen, release)
    }

    pub(super) fn wait(project: &Path) {
        let pause = {
            let mut pauses = PAUSES.lock().unwrap();
            pauses.iter().position(|(root, ..)| root == project).map(|i| pauses.swap_remove(i))
        };
        if let Some((_, started, released)) = pause {
            let _ = started.send(std::thread::current().id());
            let _ = released.recv_timeout(Duration::from_secs(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;

    fn temp_project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-mem-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(MEMORY_DIR)).unwrap();
        dir
    }

    fn write_memory(root: &Path, name: &str, body: &str) {
        std::fs::write(root.join(MEMORY_DIR).join(format!("{name}.md")), body).unwrap();
    }

    fn log_access(root: &Path, name: &str, ts: u64, kind: &str) {
        let rec = AccessRecord { name: name.into(), ts, kind: kind.into(), sha256: None, description: None };
        let mut f = std::fs::OpenOptions::new().create(true).append(true).open(root.join(MEMORY_DIR).join(ACCESS_LOG)).unwrap();
        writeln!(f, "{}", serde_json::to_string(&rec).unwrap()).unwrap();
    }

    #[test]
    fn activation_ranking_fading_revival_and_tombstone_horizon() {
        assert_eq!(description_of("first\rForgedRow line\nrest").unwrap(), "first ForgedRow line");
        assert!(activation(&[1.0]) > activation(&[100.0]));
        assert!(activation(&[100.0, 90.0]) > activation(&[100.0]));
        assert!(activation(&[24.0 * 50.0, 2.0]) > activation(&[24.0 * 10.0]));
        assert_eq!(activation(&[0.0]), activation(&[1.0]));

        let root = temp_project();
        let now = unix_now();
        write_memory(&root, "fresh", "# Deploy port 7443\ndetails");
        write_memory(&root, "old", "# Old decision");
        write_memory(&root, "empty", "\n\n");
        std::fs::write(root.join(MEMORY_DIR).join("Bad Name.md"), "# x").unwrap();
        std::fs::write(root.join(MEMORY_DIR).join("notes.txt"), "# x").unwrap();
        // Same-hour write collapses with mtime; distinct-hour read boosts activation.
        log_access(&root, "old", now, "write");
        let s0 = scan(&root, now);
        assert_eq!(s0.entries.len(), 2);
        assert_eq!(s0.entries[0].activation, s0.entries[1].activation);

        log_access(&root, "fresh", now - 2 * HOUR, "read");
        let s1 = scan(&root, now);
        assert_eq!(s1.entries[0].name, "fresh");
        assert!(s1.entries[0].activation > s1.entries[1].activation);
        assert_eq!(freeze_snapshot(&root, now).section, index_and_identities(&root, now).0);

        // Stale memories fade even after 40 past accesses; one recent read revives.
        for i in 0..40u64 {
            log_access(&root, "old", now - i * HOUR, "read");
        }
        let stale_now = now + 180 * DAY;
        let stale = scan(&root, stale_now);
        assert!(stale.entries.iter().all(|e| !e.in_index) && stale.omitted == 2);
        log_access(&root, "fresh", stale_now - HOUR, "read");
        assert!(scan(&root, stale_now).entries.iter().find(|e| e.name == "fresh").unwrap().in_index);

        // Reborn name after gc tombstone starts from zero.
        let r2 = temp_project();
        for i in 0..20u64 {
            log_access(&r2, "fact", now - 40 * DAY - i * HOUR, "read");
        }
        log_access(&r2, "fact", now - 30 * DAY, "gc");
        write_memory(&r2, "fact", "# New fact");
        write_memory(&r2, "ctrl", "# Control");
        let s2 = scan(&r2, now);
        assert_eq!(s2.entries[0].activation, s2.entries[1].activation);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(r2);
    }

    #[test]
    fn index_byte_budget_and_access_tracking() {
        let root = temp_project();
        assert!(index_and_identities(&root, unix_now()).0.is_none());
        let now = unix_now();
        for i in 0..40 {
            write_memory(&root, &format!("fact-{i:02}"), &format!("# {}", "d".repeat(120)));
        }
        let (section, breakdown) = index_and_identities(&root, now).0.unwrap();
        assert!(section.len() <= MAX_MEMORY_BYTES && breakdown.len() < 40);
        assert!(section.contains("more (ls .openmax/memory)"));

        record_accesses(&root, &[("fact-00".into(), "read".into()), ("fact-00".into(), "read".into()), ("fact-00".into(), "write".into())]);
        assert_eq!(load_log(&memory_dir(&root).join(ACCESS_LOG)).len(), 2);

        let proj = Path::new("/proj");
        let rd = Some(("deploy-port".to_string(), "read".to_string()));
        let wr = Some(("deploy-port".to_string(), "write".to_string()));
        assert_eq!(access_of("read_file", ".openmax/memory/deploy-port.md", proj), rd);
        assert_eq!(access_of("edit_file", "./.openmax/memory/deploy-port.md", proj), wr);
        assert_eq!(access_of("read_file", "sub/../.openmax/memory/deploy-port.md", proj), rd);
        assert_eq!(access_of("read_file", "/proj/.openmax/memory/deploy-port.md", proj), rd);
        for skip in [
            ("read_file", "../elsewhere/.openmax/memory/deploy-port.md"),
            ("read_file", "/other/.openmax/memory/deploy-port.md"),
            ("bash", ".openmax/memory/deploy-port.md"),
            ("read_file", ".openmax/memory/.access.jsonl"),
            ("read_file", ".openmax/memory/Bad.md"),
        ] {
            assert_eq!(access_of(skip.0, skip.1, proj), None, "{skip:?}");
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn security_m05_symlink_access_log_and_bounded_reads() {
        let root = temp_project();
        let big = format!("# title\n{}", "a".repeat((MAX_MEMORY_FILE_BYTES as usize) + 64));
        write_memory(&root, "giant", &big);
        write_memory(&root, "small", "# small ok\n");
        let s = scan(&root, unix_now());
        assert_eq!(s.entries.len(), 1);
        assert_eq!(s.entries[0].name, "small");

        #[cfg(unix)]
        {
            let victim = root.join("victim.txt");
            std::fs::write(&victim, "untouched\n").unwrap();
            let log_link = memory_dir(&root).join(ACCESS_LOG);
            std::os::unix::fs::symlink(&victim, &log_link).unwrap();
            record_accesses(&root, &[("small".into(), "read".into())]);
            assert_eq!(
                std::fs::read_to_string(&victim).unwrap(),
                "untouched\n",
                "record_accesses MUST refuse symlinked .access.jsonl via O_NOFOLLOW"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }
}
