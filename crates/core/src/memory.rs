use std::collections::BTreeSet;
use std::hash::{Hash, Hasher};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

pub use crate::sessions::unix_now;

pub const MEMORY_DIR: &str = ".openmax/memory";
const ACCESS_LOG: &str = ".access.jsonl";
pub const MAX_MEMORY_BYTES: usize = 1_500;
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
    if line.is_empty() { return None; }
    let mut out: String = line.chars().take(MAX_DESCRIPTION_CHARS).collect();
    if line.chars().count() > MAX_DESCRIPTION_CHARS { out.push('…'); }
    Some(out)
}

pub fn record_accesses(project_root: &Path, events: &[(String, String)]) {
    if events.is_empty() || !project_root.join(MEMORY_DIR).is_dir() { return; }
    let (ts, mut lines, mut seen) = (unix_now(), String::new(), Vec::new());
    for (name, kind) in events {
        if !valid_name(name) || seen.iter().any(|&(n, k)| n == name && k == kind) { continue; }
        seen.push((name, kind));
        let rec = AccessRecord { name: name.clone(), ts, kind: kind.clone(), sha256: None, description: None };
        if let Ok(line) = serde_json::to_string(&rec) { lines.push_str(&line); lines.push('\n'); }
    }
    if lines.is_empty() { return; }
    let Ok(path) = crate::tools::resolve(project_root, &format!("{MEMORY_DIR}/{ACCESS_LOG}")) else { return };
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut opts, libc::O_NONBLOCK);
    let Ok(mut file) = opts.open(path) else { return };
    if file.metadata().is_ok_and(|m| m.is_file()) { let _ = file.write_all(lines.as_bytes()); }
}

pub fn access_of(tool: &str, path: &str, project_root: &Path) -> Option<(String, String)> {
    let kind = match tool { "read_file" => "read", "write_file" | "edit_file" => "write", _ => return None };
    let normalized = normalize(path, project_root)?;
    let name = normalized.strip_prefix(".openmax/memory/")?.strip_suffix(".md")?;
    valid_name(name).then(|| (name.into(), kind.into()))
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
    let Ok((mut file, _)) = crate::tools::open_regular(path) else { return Vec::new() };
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() { return Vec::new(); }
    text.lines().filter(|l| !l.trim().is_empty()).filter_map(|l| serde_json::from_str(l).ok()).collect()
}

fn entry_from(name: &str, text: &str, mtime: Option<std::time::SystemTime>, log: &[AccessRecord], now: u64) -> Option<MemoryEntry> {
    let description = description_of(text)?;
    let mut buckets = BTreeSet::new();
    if let Some(m) = mtime {
        let ts = m.duration_since(UNIX_EPOCH).map_or(now, |d| d.as_secs());
        buckets.insert((now.saturating_sub(ts) / 3600).max(1));
    }
    // `gc` tombstone delimits earlier lifetimes of a reused name.
    let horizon = log.iter().filter(|r| r.name == name && r.kind == "gc").map(|r| r.ts).max();
    let mut uses = 0;
    for r in log.iter().filter(|r| r.name == name && r.kind != "gc" && horizon.is_none_or(|h| r.ts > h)) {
        buckets.insert((now.saturating_sub(r.ts) / 3600).max(1));
        uses += 1;
    }
    if buckets.is_empty() { buckets.insert(1); }
    let last_event_hours = buckets.first().copied().unwrap_or(1);
    let ages: Vec<f64> = buckets.into_iter().map(|h| h as f64).collect();
    Some(MemoryEntry {
        name: name.into(), description, path: format!("{MEMORY_DIR}/{name}.md"),
        activation: activation(&ages), last_event_hours, uses, in_index: false,
    })
}

fn fill_index(mut entries: Vec<MemoryEntry>) -> MemoryScan {
    entries.sort_by(|a, b| b.activation.partial_cmp(&a.activation).unwrap_or(std::cmp::Ordering::Equal).then(a.name.cmp(&b.name)));
    let floor_hours = INDEX_FLOOR_DAYS * 24.0;
    let (mut spent, mut omitted) = (0usize, 0usize);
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
    let mut entries = Vec::new();
    for dirent in rd.flatten() {
        let path = dirent.path();
        let Some(name) = path.file_stem().and_then(|s| s.to_str()) else { continue };
        if path.extension().and_then(|e| e.to_str()) != Some("md") || !valid_name(name) { continue; }
        let Some(target) = local_path(&root, &path) else { continue };
        let Some((bytes, mtime)) = read_coherent(&target) else { continue };
        let Ok(text) = std::str::from_utf8(&bytes) else { continue };
        if let Some(entry) = entry_from(name, text, mtime, &log, now) { entries.push(entry); }
    }
    fill_index(entries)
}

pub struct MemoryFreeze { pub section: IndexSection, pub identities: Vec<(String, u64)>, pub lines: Vec<(String, String, bool)> }
pub type IndexSection = Option<(String, Vec<(String, usize)>)>;

// Retry while mtime shifts mid-read so content and mtime come from one generation.
fn read_coherent(path: &Path) -> Option<(Vec<u8>, Option<std::time::SystemTime>)> {
    for _ in 0..8 {
        let (mut file, meta) = crate::tools::open_regular(path).ok()?;
        let before = meta.modified().ok();
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).ok()?;
        let after = file.metadata().and_then(|m| m.modified()).ok();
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
        let mut h = std::collections::hash_map::DefaultHasher::new();
        line.hash(&mut h);
        identities.push((entry.name.clone(), h.finish()));
        breakdown.push((entry.name.clone(), line.len()));
        out.push_str(&line);
    }
    if identities.is_empty() { return (None, identities); }
    if scan.omitted > 0 { out.push_str(&trailer_line(scan.omitted)); }
    (Some((out, breakdown)), identities)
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

    fn temp_project() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmax-memory-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(MEMORY_DIR)).unwrap();
        dir
    }

    fn write_memory(root: &Path, name: &str, body: &str) {
        std::fs::write(root.join(MEMORY_DIR).join(format!("{name}.md")), body).unwrap();
    }

    fn log_access(root: &Path, name: &str, ts: u64, kind: &str) {
        let record = AccessRecord {
            name: name.into(),
            ts,
            kind: kind.into(),
            sha256: None,
            description: None,
        };
        let line = serde_json::to_string(&record).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(root.join(MEMORY_DIR).join(ACCESS_LOG))
            .unwrap();
        writeln!(f, "{line}").unwrap();
    }

    const HOUR: u64 = 3600;
    const DAY: u64 = 24 * HOUR;

    /// The memory index is one line per fact in the frozen prompt, and the
    /// description is the memory's first non-empty body line. `str::lines`
    /// splits only on `\n`, so a carriage return, escape, or line separator in
    /// that line would ride the index and forge a second row; it is flattened
    /// to one line, its printable text intact.
    #[test]
    fn a_memory_description_carries_no_line_break() {
        let d = description_of("first\rForgedRow line\nrest of body").expect("a description");
        assert!(!d.chars().any(|c| c.is_control()), "description kept a control char: {d:?}");
        assert_eq!(d, "first ForgedRow line");
    }

    /// freeze_snapshot reads each memory file ONCE, so the index section and
    /// the receipt identities it returns describe the same generation of
    /// every file. A describable file is in both outputs; a valid-named file
    /// with no describable first line is in neither.
    #[test]
    fn freeze_snapshot_derives_the_index_from_one_read() {
        let dir = temp_project();
        write_memory(&dir, "good", "# The deploy port is 7443\nbody");
        write_memory(&dir, "nodesc", "\n\n");
        let f = freeze_snapshot(&dir, 100 * DAY);
        let (section, _) = f.section.clone().expect("the describable file is indexed");
        assert!(section.contains("The deploy port is 7443"), "{section}");
        let names: Vec<&str> = f.identities.iter().map(|(n, _)| n.as_str()).collect();
        assert!(names.contains(&"good") && !names.contains(&"nodesc"),
            "only describable files are indexed: {names:?}");
        // The index the freeze returns matches a plain scan of the same disk:
        // the single read did not change what gets indexed.
        assert_eq!(f.section, index_and_identities(&dir, 100 * DAY).0);
    }

    /// The decay law itself: fresher beats older, more accesses beat fewer,
    /// and one recent use revives an old memory past a fresher-but-unused one.
    #[test]
    fn activation_is_monotone_in_recency_and_frequency() {
        assert!(activation(&[1.0]) > activation(&[100.0]));
        assert!(activation(&[100.0, 90.0]) > activation(&[100.0]));
        let revived_old = activation(&[24.0 * 50.0, 2.0]);
        let unused_newer = activation(&[24.0 * 10.0]);
        assert!(revived_old > unused_newer, "one recent recall must outweigh mere newness");
        // Ages under an hour clamp to the one-hour contribution.
        assert_eq!(activation(&[0.0]), activation(&[1.0]));
    }

    #[test]
    fn scan_ranks_by_activation_and_caps_the_index() {
        let root = temp_project();
        let now = unix_now();
        write_memory(&root, "fresh-fact", "# The deploy port is 7443\ndetails");
        write_memory(&root, "old-fact", "# Old decision nobody reads");
        // Both files share a fresh mtime; a distinct-hour logged read gives
        // fresh-fact a second event, which frequency must reward.
        log_access(&root, "fresh-fact", now - 2 * HOUR, "read");
        let scan = scan(&root, now);
        assert_eq!(scan.entries.len(), 2);
        assert_eq!(scan.entries[0].name, "fresh-fact");
        assert!(scan.entries[0].activation > scan.entries[1].activation);
        assert!(scan.entries.iter().all(|e| e.in_index), "both are fresh enough");
        assert_eq!(scan.entries[0].description, "The deploy port is 7443");

        // Files that are not valid memories are skipped entirely.
        std::fs::write(root.join(MEMORY_DIR).join("Bad Name.md"), "# x").unwrap();
        std::fs::write(root.join(MEMORY_DIR).join("notes.txt"), "# x").unwrap();
        write_memory(&root, "empty", "\n\n");
        assert_eq!(scan_len(&root, now), 2);
        let _ = std::fs::remove_dir_all(root);
    }

    fn scan_len(root: &Path, now: u64) -> usize {
        scan(root, now).entries.len()
    }

    /// One physical act must be one event: a write_file leaves both an mtime
    /// and a logged write at the same instant, and counting both would add a
    /// permanent ln(2) of activation, outranking every honest single-event
    /// peer. Found by the wire-level lifecycle eval, pinned here.
    #[test]
    fn same_hour_signals_collapse_to_one_event() {
        let root = temp_project();
        let now = unix_now();
        write_memory(&root, "written-once", "# a fact");
        write_memory(&root, "control", "# another fact");
        log_access(&root, "written-once", now, "write");
        let scan = scan(&root, now);
        let written = scan.entries.iter().find(|e| e.name == "written-once").unwrap();
        let control = scan.entries.iter().find(|e| e.name == "control").unwrap();
        assert_eq!(
            written.activation, control.activation,
            "an mtime and its logged write must not double-count"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// Fading removes an index entry without discarding the fact. An observed
    /// read can surface it again without rewriting the file.
    #[test]
    fn faded_memories_leave_the_index_and_reads_revive_them() {
        let root = temp_project();
        let now = unix_now();
        write_memory(&root, "stale-fact", "# A fact from another era");
        write_memory(&root, "live-fact", "# Still in use");
        // Simulate age: score at a future `now` where the only events (mtime
        // ~today, no log) are 30 and 90 days old respectively per entry.
        let idx_now = now + 30 * DAY;
        let scan30 = scan(&root, idx_now);
        assert!(
            scan30.entries.iter().all(|e| !e.in_index),
            "a 30-day-unused memory must fade from the index (floor {INDEX_FLOOR_DAYS} days)"
        );
        assert_eq!(scan30.omitted, 2);
        // A read revives it.
        log_access(&root, "live-fact", idx_now - HOUR, "read");
        let revived = scan(&root, idx_now);
        let live = revived.entries.iter().find(|e| e.name == "live-fact").unwrap();
        assert!(live.in_index, "one recall must restore index presence");

        let _ = std::fs::remove_dir_all(root);
    }

    /// Frequency raises rank, never lifespan: a memory read hourly for most
    /// of a week and then abandoned must fade on the same clock as one read
    /// once. Against a single-access activation floor, 40 accesses would
    /// outlast the floor for 40^2 floor-ages (~92 years in the index).
    #[test]
    fn a_frequent_memory_still_fades_once_it_goes_stale() {
        let root = temp_project();
        let now = unix_now();
        write_memory(&root, "hot-then-dropped", "# A fact leaned on hourly, then abandoned");
        for i in 0..40u64 {
            log_access(&root, "hot-then-dropped", now - i * HOUR, "read");
        }
        let stale_now = now + 180 * DAY;
        let stale = scan(&root, stale_now);
        let entry = stale.entries.iter().find(|e| e.name == "hot-then-dropped").unwrap();
        assert!(
            !entry.in_index,
            "40 accesses gone {INDEX_FLOOR_DAYS}+ days stale must leave the index \
             (activation {})",
            entry.activation
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A name reused after GC starts from zero: the tombstone is a horizon,
    /// and the dead namesake's access history stays on its side of it.
    #[test]
    fn a_reborn_name_does_not_inherit_the_dead_namesakes_history() {
        let root = temp_project();
        let now = unix_now();
        // The dead namesake: twenty reads, then its gc tombstone.
        for i in 0..20u64 {
            log_access(&root, "fact", now - 40 * DAY - i * HOUR, "read");
        }
        log_access(&root, "fact", now - 30 * DAY, "gc");
        // The reborn file and an untouched control, written the same instant.
        write_memory(&root, "fact", "# A new fact under an old name");
        write_memory(&root, "control", "# Fresh either way");
        let scan = scan(&root, now);
        let reborn = scan.entries.iter().find(|e| e.name == "fact").unwrap();
        let control = scan.entries.iter().find(|e| e.name == "control").unwrap();
        assert_eq!(
            reborn.activation, control.activation,
            "a reborn name must score like the fresh write it is"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn index_section_respects_byte_budget_and_reports_omissions() {
        let root = temp_project();
        let now = unix_now();
        for i in 0..40 {
            write_memory(&root, &format!("fact-{i:02}"), &format!("# {}", "d".repeat(120)));
        }
        let (section, breakdown) = index_and_identities(&root, now).0.expect("index exists");
        assert!(
            section.len() <= MAX_MEMORY_BYTES,
            "lines plus trailer must fit the documented budget, got {}",
            section.len()
        );
        assert!(breakdown.len() < 40, "not everything fits");
        assert!(section.contains("more (ls .openmax/memory)"), "{section}");
        let shown_bytes: usize = breakdown.iter().map(|(_, b)| b).sum();
        assert!(shown_bytes <= MAX_MEMORY_BYTES);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn no_memories_means_no_section() {
        let root = temp_project();
        assert!(index_and_identities(&root, unix_now()).0.is_none());
        let empty = std::env::temp_dir().join(format!("openmax-nomem-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&empty).unwrap();
        assert!(index_and_identities(&empty, unix_now()).0.is_none(), "no dir, no section");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tool_calls_map_to_access_events() {
        let root = Path::new("/proj");
        let read = Some(("deploy-port".to_string(), "read".to_string()));
        let write = Some(("deploy-port".to_string(), "write".to_string()));
        assert_eq!(access_of("read_file", ".openmax/memory/deploy-port.md", root), read);
        assert_eq!(access_of("edit_file", "./.openmax/memory/deploy-port.md", root), write);
        // The tools resolve dot segments and project-absolute forms to the
        // same file; classification must too, or a used memory starves.
        assert_eq!(access_of("read_file", "subdir/../.openmax/memory/deploy-port.md", root), read);
        assert_eq!(access_of("read_file", "/proj/.openmax/memory/deploy-port.md", root), read);
        assert_eq!(access_of("read_file", "../elsewhere/.openmax/memory/deploy-port.md", root), None);
        assert_eq!(access_of("read_file", "/other/.openmax/memory/deploy-port.md", root), None);
        assert_eq!(access_of("read_file", "src/main.rs", root), None);
        assert_eq!(access_of("bash", ".openmax/memory/deploy-port.md", root), None);
        assert_eq!(access_of("read_file", ".openmax/memory/.access.jsonl", root), None);
        assert_eq!(access_of("read_file", ".openmax/memory/Bad.md", root), None);
    }

    #[test]
    fn record_accesses_dedupes_and_survives_reload() {
        let root = temp_project();
        write_memory(&root, "fact", "# f");
        record_accesses(
            &root,
            &[
                ("fact".into(), "read".into()),
                ("fact".into(), "read".into()),
                ("fact".into(), "write".into()),
            ],
        );
        let log = load_log(&memory_dir(&root).join(ACCESS_LOG));
        assert_eq!(log.len(), 2, "same (name, kind) collapses within a turn");
        let _ = std::fs::remove_dir_all(root);
    }
}
