use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use serde_json::{json, Value};
use crate::execution::{self, CaptureSpec, IdleWatch, ProcessError, ProcessRequest, StdinMode, Termination};
use crate::skills::{self, SkillSpec};
use crate::state::CancelToken;
use crate::tools::{self, StatStamp, ToolOutcome};
use crate::worker::{self, WorkerKind};
pub const MAX_EXTERNAL_DESC_CHARS: usize = 200;
pub const MAX_EXTERNAL_PARAMS_BYTES: usize = 4_096;
pub const MAX_EXTERNAL_TOOLS: usize = 64;
pub(crate) const MIN_TIMEOUT_SECS: u64 = 1;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 300;
pub(crate) const MAX_ENV_NAMES: usize = 16;
pub const MANIFEST_VERSION: u32 = 6;
const PY_ONESHOT_SHIM: &str = r#"import asyncio,inspect,json,sys,types;p=sys.argv[1];m=types.ModuleType("_t");m.__file__=p;exec(compile(open(p,"rb").read(),p,"exec"),m.__dict__);f=getattr(m,"run",None);r=f(**json.loads(sys.stdin.read() or "{}")) if f else None;r=asyncio.run(r) if inspect.isawaitable(r) else r;None if r is None else print(r if isinstance(r,str) else json.dumps(r))"#;
const NODE_ONESHOT_SHIM: &str = r#"const f=require("fs"),p=require("path").resolve(process.argv[1]),u=require("url");(async()=>{const m=await import(u.pathToFileURL(p).href),fn=m.run||(m.default&&m.default.run),a=JSON.parse(f.readFileSync(0,"utf8")||"{}"),r=await fn(a);if(r!==undefined&&r!==null)console.log(typeof r==="string"?r:JSON.stringify(r));})()"#;
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolProtocol { #[default] Oneshot, Python, PythonScript, Node, Ndjson, Mcp }
pub(crate) fn python_script_target<'a>(command: &str, args: &'a [String]) -> Option<(&'a str, &'a [String])> {
    if !Path::new(command.trim()).file_name().and_then(|n| n.to_str()).is_some_and(|n| matches!(n, "python3" | "python")) {
        return None;
    }
    let mut i = 0;
    while i < args.len() {
        let a = args[i].trim();
        if a.is_empty() { return None; }
        if a.starts_with('-') {
            if a.len() >= 2 && a.as_bytes()[1..].iter().all(|b| matches!(b, b'u' | b'B')) {
                i += 1;
                continue;
            }
            return None;
        }
        break;
    }
    let target = args.get(i)?.trim();
    if target.is_empty() || target.starts_with('-') || Path::new(target).extension().and_then(|e| e.to_str()) != Some("py") {
        return None;
    }
    Some((target, &args[i + 1..]))
}
fn is_os_unsafe(t: &str) -> bool {
    matches!(t, "system" | "popen" | "fork" | "read" | "write" | "fdopen" | "dup" | "dup2" | "forkpty" | "openpty" | "posix_spawn" | "posix_spawnp")
        || t.starts_with("exec") || t.starts_with("spawn")
}
pub(crate) fn python_src_is_warm_safe(src: &str) -> bool {
    let (b, mut i, id) = (src.as_bytes(), 0, |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80);
    let pfx = |t: &[u8]| match t {
        [a] => matches!(a.to_ascii_lowercase(), b'r' | b'u' | b'b' | b'f'),
        [a, c] => matches!((a.to_ascii_lowercase(), c.to_ascii_lowercase()), (b'r', b'f' | b'b') | (b'f' | b'b', b'r')),
        _ => false,
    };
    let (mut dot, mut os, mut imp, mut par, mut ias, mut cont, mut bare_imp) = (false, 0u8, 0u8, 0u32, false, false, 0u8);
    let mut fstack: Vec<(u8, bool, bool, u32)> = Vec::new();
    let skip_str = |i: &mut usize, q: u8, tri: bool, raw: bool, is_f: bool, fstack: &mut Vec<(u8, bool, bool, u32)>| {
        while *i < b.len() {
            if b[*i] == b'\\' && *i + 1 < b.len() { *i += 2 + usize::from(!raw && b[*i + 1] == b'\r' && b.get(*i + 2) == Some(&b'\n')); continue; }
            if is_f && b[*i] == b'{' {
                if b.get(*i + 1) == Some(&b'{') { *i += 2; continue; }
                fstack.push((q, tri, raw, 1));
                *i += 1;
                return;
            }
            if is_f && b[*i] == b'}' && b.get(*i + 1) == Some(&b'}') { *i += 2; continue; }
            if tri && b[*i..].starts_with(&[q, q, q]) { *i += 3; return; }
            if !tri && (b[*i] == q || b[*i] == b'\n') { *i += usize::from(b[*i] == q); return; }
            *i += 1;
        }
    };
    while i < b.len() {
        match b[i] {
            b'#' => { while i < b.len() && b[i] != b'\n' { i += 1; } continue; }
            b' ' | b'\t' | b'\r' => { i += 1; continue; }
            b'\\' => { (cont, i) = (true, i + 1); continue; }
            b'\n' => { if !cont && par == 0 { (imp, ias, bare_imp) = (0, false, 0); } (cont, i) = (false, i + 1); continue; }
            _ => cont = false,
        }
        let str_kind = if id(b[i]) {
            let s = i; while i < b.len() && id(b[i]) { i += 1; }
            let tok = &src[s..i];
            if matches!(b.get(i), Some(b'\'' | b'"')) && pfx(tok.as_bytes()) {
                Some((
                    tok.as_bytes().iter().any(|x| x.eq_ignore_ascii_case(&b'r')),
                    tok.as_bytes().iter().any(|x| x.eq_ignore_ascii_case(&b'f')),
                ))
            } else {
                if matches!(tok, "subprocess" | "multiprocessing" | "ctypes" | "logging" | "pty") || (os == 2 && is_os_unsafe(tok)) { return false; }
                os = u8::from(!dot && tok == "os");
                match bare_imp {
                    0 if imp == 0 && !dot && tok == "import" => bare_imp = 1,
                    1 if tok == "os" => bare_imp = 2,
                    2 if tok == "as" => return false,
                    1 | 2 => bare_imp = u8::from(tok == "os") * 2 + u8::from(tok != "os"),
                    _ => bare_imp = 0,
                }
                match imp {
                    0 if !dot && tok == "from" => imp = 1, 1 if tok == "os" => imp = 2, 2 if tok == "import" => (imp, ias) = (3, false),
                    3 if tok == "as" => ias = true, 3 => { if !ias && is_os_unsafe(tok) { return false; } ias = false; } _ => (imp, ias) = (0, false),
                }
                dot = false; continue;
            }
        } else { matches!(b[i], b'\'' | b'"').then_some((false, false)) };
        if let Some((raw, is_f)) = str_kind {
            let (q, tri) = (b[i], b.get(i + 1) == Some(&b[i]) && b.get(i + 2) == Some(&b[i]));
            i += if tri { 3 } else { 1 };
            skip_str(&mut i, q, tri, raw, is_f, &mut fstack);
            (dot, os, bare_imp) = (false, 0, 0); continue;
        }
        match b[i] {
            b'{' if !fstack.is_empty() => { fstack.last_mut().unwrap().3 += 1; (dot, os, bare_imp) = (false, 0, 0); }
            b'}' if !fstack.is_empty() => {
                let top = fstack.last_mut().unwrap();
                top.3 -= 1;
                if top.3 == 0 {
                    let (q, tri, raw, _) = fstack.pop().unwrap();
                    i += 1;
                    skip_str(&mut i, q, tri, raw, true, &mut fstack);
                    (dot, os, bare_imp) = (false, 0, 0);
                    continue;
                }
                (dot, os, bare_imp) = (false, 0, 0);
            }
            b'.' => { os = u8::from(os == 1) * 2; if imp == 1 || imp == 2 { imp = 0; } dot = true; }
            b',' if bare_imp > 0 => { bare_imp = 1; (dot, os) = (false, 0); }
            b'(' | b')' if imp == 3 => { par = if b[i] == b'(' { par + 1 } else { par.saturating_sub(1) }; (dot, os) = (false, 0); }
            b'*' if imp == 3 => return false, b';' => (dot, os, imp, par, ias, bare_imp) = (false, 0, 0, 0, false, 0),
            _ => { (dot, os) = (false, 0); if imp < 3 { imp = 0; } bare_imp = 0; }
        }
        i += 1;
    }
    true
}
static WARM_SAFE_CACHE: OnceLock<Mutex<HashMap<PathBuf, (StatStamp, bool)>>> = OnceLock::new();
fn python_script_warm_safe_meta(cwd: &Path, target: &str) -> Option<std::fs::Metadata> {
    let (path, cache) = (cwd.join(target), || WARM_SAFE_CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner()));
    let meta = std::fs::metadata(&path).ok()?;
    if let Some(cur) = tools::stat_stamp(&meta) { if let Some(&(_, ok)) = cache().get(&path).filter(|&&(st, _)| st == cur) { return ok.then_some(meta); } }
    let (Ok(mut f), mut bytes) = (std::fs::File::open(&path), Vec::new()) else { return None };
    let pre = f.metadata().ok().as_ref().and_then(tools::stat_stamp);
    if std::io::Read::read_to_end(&mut f, &mut bytes).is_err() { return None; }
    let safe = std::str::from_utf8(&bytes).is_ok_and(python_src_is_warm_safe);
    let mut g = cache();
    match pre.filter(|s| f.metadata().ok().as_ref().and_then(tools::stat_stamp) == Some(*s)) {
        Some(st) => { if g.len() >= 256 && !g.contains_key(&path) { g.clear(); } g.insert(path, (st, safe)); }
        None => { g.remove(&path); }
    }
    safe.then_some(meta)
}
pub(crate) fn resolve_warm_python_script<'a>(
    cwd: &Path, command: &str, args: &'a [String],
) -> Option<(WorkerKind, &'a Path, &'a [String], std::fs::Metadata)> {
    let (p, argv) = python_script_target(command, args)?;
    let meta = python_script_warm_safe_meta(cwd, p)?;
    let kind = if command == "python3" { WorkerKind::Python } else { WorkerKind::PythonBin(command.to_string()) };
    Some((kind, Path::new(p), argv, meta))
}
#[derive(Clone, Debug)]
pub enum ToolKind { Builtin, External(ExternalTool) }
#[derive(Clone, Debug)]
pub struct ExternalTool {
    pub source_sha256: String,
    pub example: Option<ToolExample>,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub timeout_secs: u64,
    pub source_path: PathBuf,
    pub(crate) protocol: ToolProtocol,
}
impl ExternalTool {
    fn script_target(&self) -> &Path {
        if is_script_ext(&self.source_path) { &self.source_path }
        else { crate::hooks::interpreter_script(&self.command, &self.args).map(Path::new).unwrap_or_else(|| Path::new(&self.command)) }
    }
    pub(crate) fn command_line(&self) -> String {
        let q = |a: &str| crate::doctor::shell_quote(Path::new(a));
        let join = || std::iter::once(&self.command).chain(&self.args).map(|a| q(a)).collect::<Vec<_>>().join(" ");
        match self.protocol {
            ToolProtocol::Python => format!("python3 -c '{}' {}", PY_ONESHOT_SHIM, crate::doctor::shell_quote(self.script_target())),
            ToolProtocol::Node => format!("node -e '{}' {}", NODE_ONESHOT_SHIM, crate::doctor::shell_quote(self.script_target())),
            ToolProtocol::Mcp => format!("openmax --mcp-call -- {}", join()),
            ToolProtocol::Oneshot | ToolProtocol::PythonScript | ToolProtocol::Ndjson => join(),
        }
    }
}
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub mutating: bool,
    pub kind: ToolKind,
}
pub struct Registry {
    pub tools: Vec<ToolSpec>,
    pub skills: Vec<SkillSpec>,
    pub skills_omitted: usize,
    pub tools_omitted: usize,
    pub ext_fingerprint: u64,
    pub broken: Vec<(PathBuf, String)>,
    pub(crate) read_paths: Option<HashMap<PathBuf, u64>>,
    pub(crate) broken_tools: Vec<(PathBuf, String)>,
    pub(crate) shadowed_skills: Vec<(String, Vec<PathBuf>, PathBuf, bool)>,
    pub memory_files: Option<Vec<(String, u64)>>,
    pub memory_section: Option<(String, Vec<(String, usize)>)>,
    pub(crate) memory_lines: Vec<(String, String, bool)>,
    pub(crate) frozen_memory_rows: Option<Vec<(String, usize)>>,
    pub prompt_index: Arc<crate::prompt::PromptIndex>,
    pub memory_scanned: bool,
    schemas: Arc<Value>,
    schemas_wire: Arc<str>,
    by_name: Arc<HashMap<String, usize>>,
    background: tools::SessionBackground,
}
struct BuiltExtCache {
    tools: Vec<ToolSpec>,
    skills: Vec<SkillSpec>,
    schemas: Arc<Value>,
    schemas_wire: Arc<str>,
    by_name: Arc<HashMap<String, usize>>,
    read_paths: HashMap<PathBuf, u64>,
    broken: Vec<(PathBuf, String)>,
    broken_tools: Vec<(PathBuf, String)>,
    shadowed_skills: Vec<(String, Vec<PathBuf>, PathBuf, bool)>,
    fingerprint: u64,
    tools_omitted: usize,
    skills_omitted: usize,
    image_input: bool,
}
#[derive(Clone)]
pub(crate) struct ExtensionSnapshot {
    pub(crate) fingerprint: u64,
    #[cfg(test)]
    external: Vec<ToolSpec>,
    #[cfg(test)]
    tools_omitted: usize,
    #[cfg(test)]
    pub(crate) broken: Vec<(PathBuf, String)>,
    project_root: PathBuf,
    built: Arc<BuiltExtCache>,
}
pub(crate) type WatchList = Vec<(PathBuf, Option<(StatStamp, u32)>)>;
fn meta_mode(m: &std::fs::Metadata) -> u32 {
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; m.permissions().mode() }
    #[cfg(not(unix))] { let _ = m; 0 }
}
pub(crate) fn watch_push(path: &Path, is_dir: bool, watched: &mut WatchList, ok: &mut bool) {
    match std::fs::metadata(path) {
        Ok(m) => match if is_dir { tools::stat_stamp_any(&m) } else { tools::stat_stamp(&m) } {
            Some(st) => watched.push((path.to_path_buf(), Some((st, meta_mode(&m))))),
            None => *ok = false,
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => watched.push((path.to_path_buf(), None)),
        Err(_) => *ok = false,
    }
}
pub(crate) fn watch_valid(watched: &WatchList) -> bool {
    watched.iter().all(|(p, exp)| match (std::fs::metadata(p), exp) {
        (Err(e), None) => e.kind() == std::io::ErrorKind::NotFound,
        (Ok(m), Some((st, mode))) => meta_mode(&m) == *mode && (if m.is_dir() { tools::stat_stamp_any(&m) } else { tools::stat_stamp(&m) }) == Some(*st),
        _ => false,
    })
}
#[cfg(target_os = "linux")]
const INOTIFY_MASK: u32 = libc::IN_MODIFY
    | libc::IN_ATTRIB
    | libc::IN_CLOSE_WRITE
    | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO
    | libc::IN_CREATE
    | libc::IN_DELETE
    | libc::IN_DELETE_SELF
    | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR
    | libc::IN_DONT_FOLLOW;
#[cfg(target_os = "linux")]
struct InotifyState {
    fd: std::os::fd::OwnedFd,
    dirs: HashSet<PathBuf>,
}
pub(crate) struct WatchGuard {
    #[cfg(target_os = "linux")]
    inotify: Option<InotifyState>,
    fallback: WatchList,
    ok: bool,
}
impl WatchGuard {
    pub(crate) fn new() -> Self {
        #[cfg(target_os = "linux")]
        let inotify = {
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            if fd >= 0 {
                use std::os::fd::FromRawFd;
                Some(InotifyState { fd: unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) }, dirs: HashSet::new() })
            } else {
                None
            }
        };
        Self {
            #[cfg(target_os = "linux")]
            inotify,
            fallback: Vec::new(),
            ok: true,
        }
    }
    #[cfg(target_os = "linux")]
    fn add_inotify_dir(ino: &mut InotifyState, dir: &Path) -> bool {
        if ino.dirs.contains(dir) { return true; }
        use std::os::fd::AsRawFd;
        use std::os::unix::ffi::OsStrExt;
        let Ok(cpath) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
        let wd = unsafe { libc::inotify_add_watch(ino.fd.as_raw_fd(), cpath.as_ptr(), INOTIFY_MASK) };
        if wd >= 0 { ino.dirs.insert(dir.to_path_buf()); true } else { false }
    }
    pub(crate) fn watch_dir(&mut self, dir: &Path) {
        #[cfg(target_os = "linux")]
        if let Some(ino) = &mut self.inotify {
            let any_anc_symlink = dir.ancestors().skip(1).take(16).any(|a| {
                !a.as_os_str().is_empty() && std::fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())
            });
            if !any_anc_symlink {
                match std::fs::symlink_metadata(dir) {
                    Ok(sm) if sm.is_dir() => {
                        if Self::add_inotify_dir(ino, dir) {
                            if let Some(p) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                                if std::fs::symlink_metadata(p).is_ok_and(|pm| pm.is_dir()) { let _ = Self::add_inotify_dir(ino, p); }
                            }
                            return;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        let mut cur = dir.parent();
                        for _ in 0..4 {
                            let Some(anc) = cur.filter(|p| !p.as_os_str().is_empty()) else { break };
                            match std::fs::symlink_metadata(anc) {
                                Ok(sm) if sm.is_dir() => {
                                    if Self::add_inotify_dir(ino, anc) {
                                        // H3 TOCTOU guard: if dir appeared before add_inotify_dir finished, don't cache stale empty.
                                        if !matches!(std::fs::symlink_metadata(dir), Err(e2) if e2.kind() == std::io::ErrorKind::NotFound) {
                                            self.ok = false;
                                        }
                                        return;
                                    }
                                    break;
                                }
                                Err(e) if e.kind() == std::io::ErrorKind::NotFound => cur = anc.parent(),
                                _ => break,
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        watch_push(dir, true, &mut self.fallback, &mut self.ok);
    }
    pub(crate) fn watch_file(&mut self, path: &Path) {
        #[cfg(target_os = "linux")]
        if self.inotify.is_some() {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                let already = self.inotify.as_ref().is_some_and(|i| i.dirs.contains(parent));
                if !already { self.watch_dir(parent); }
                let parent_watched = self.inotify.as_ref().is_some_and(|i| i.dirs.contains(parent));
                if parent_watched {
                    match std::fs::symlink_metadata(path) {
                        Ok(sm) => {
                            use std::os::unix::fs::MetadataExt;
                            if sm.is_file() && sm.nlink() <= 1 { return; }
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
                        Err(_) => { self.ok = false; return; }
                    }
                } else if matches!(std::fs::symlink_metadata(parent), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                    && matches!(std::fs::symlink_metadata(path), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
                {
                    return;
                }
            }
        }
        watch_push(path, false, &mut self.fallback, &mut self.ok);
    }
    pub(crate) fn is_cacheable(&self) -> bool { self.ok }
    pub(crate) fn is_clean(&self) -> bool {
        if !self.ok { return false; }
        #[cfg(target_os = "linux")]
        if let Some(ino) = &self.inotify {
            use std::os::fd::AsRawFd;
            let mut buf = [0u8; 512];
            loop {
                let n = unsafe { libc::read(ino.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
                if n < 0 {
                    match std::io::Error::last_os_error().raw_os_error() {
                        Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => break,
                        Some(libc::EINTR) => continue,
                        _ => return false,
                    }
                }
                return false;
            }
        }
        watch_valid(&self.fallback)
    }
}
pub(crate) struct WatchCache<K, V> { map: OnceLock<Mutex<HashMap<K, (WatchGuard, V)>>>, cap: usize }
impl<K: Eq + Hash, V: Clone> WatchCache<K, V> {
    pub(crate) const fn new(cap: usize) -> Self { Self { map: OnceLock::new(), cap } }
    pub(crate) fn get(&self, key: &K) -> Option<V> { self.get_if(key, |_| true) }
    pub(crate) fn get_if(&self, key: &K, ok: impl FnOnce(&V) -> bool) -> Option<V> {
        let mut m = self.map.get()?.lock().ok()?;
        if let Some((g, v)) = m.get(key) {
            if g.is_clean() && ok(v) { return Some(v.clone()); }
            m.remove(key);
        }
        None
    }
    pub(crate) fn insert(&self, key: K, guard: WatchGuard, val: V) {
        if !guard.is_cacheable() { return; }
        if let Ok(mut m) = self.map.get_or_init(Default::default).lock() {
            if m.len() >= self.cap && !m.contains_key(&key) { m.clear(); }
            m.insert(key, (guard, val));
        }
    }
}
static EXT_SNAP_CACHE: WatchCache<(PathBuf, PathBuf), ExtensionSnapshot> = WatchCache::new(8);
pub(crate) fn capture_extensions(data: &Path, root: &Path) -> ExtensionSnapshot {
    use std::collections::hash_map::DefaultHasher;
    let ckey = (root.to_path_buf(), data.to_path_buf());
    let cur_img = tools::IMAGE_INPUT.load(Ordering::Relaxed);
    if let Some(snap) = EXT_SNAP_CACHE.get_if(&ckey, |s| s.built.image_input == cur_img) { return snap; }
    let (mut guard, mut h, mut read_paths) = (WatchGuard::new(), DefaultHasher::new(), HashMap::new());
    let hbytes = |b: &[u8]| { let mut f = DefaultHasher::new(); b.hash(&mut f); f.finish() };
    let (mut broken_at, mut ext_map) = (Vec::new(), HashMap::<String, (usize, ToolSpec)>::new());
    for (di, dir) in external_tool_dirs(data, root).into_iter().enumerate() {
        dir.hash(&mut h);
        guard.watch_dir(&dir);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut files: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| is_tool_candidate(p)).collect();
        files.sort();
        for path in files {
            guard.watch_file(&path);
            let script = is_script_ext(&path);
            let rank = di * 3 + match path.extension().and_then(|e| e.to_str()) { Some("toml") => 2, Some("json") => 1, _ => 0 };
            let bytes = match std::fs::read(&path) {
                Ok(b) => Some(b),
                Err(e) => {
                    if !script && e.kind() != std::io::ErrorKind::NotFound { broken_at.push((path.clone(), format!("unreadable: {e}"), rank, None)); }
                    None
                }
            };
            if script && bytes.as_deref().is_some_and(is_unmarked_script) { continue; }
            (&path, &bytes).hash(&mut h);
            let Some(bytes) = bytes else { continue };
            read_paths.insert(path.clone(), hbytes(&bytes));
            let Ok(text) = std::str::from_utf8(&bytes) else { broken_at.push((path, "not valid UTF-8".into(), rank, None)); continue };
            match parse_tool_source(&path, text) {
                Ok(s) if ext_map.get(&s.name).is_none_or(|(r, _)| rank >= *r) => { ext_map.insert(s.name.clone(), (rank, s)); }
                Ok(_) => {}
                Err(r) => broken_at.push((path.clone(), r, rank, manifest_name_hint(&path, text))),
            }
        }
    }
    let (mut broken, mut broken_tools) = (Vec::new(), Vec::new());
    for (path, mut reason, brank, decl) in broken_at {
        if let Some(name) = decl.or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())) {
            if let Some(&(lrank, _)) = ext_map.get(&name) {
                if brank > lrank {
                    reason.push_str(&format!("; the lower-precedence definition of '{name}' is withheld until this override is fixed or removed"));
                    ext_map.remove(&name);
                } else { reason.push_str(&format!("; a higher-precedence definition of '{name}' is active and callable")); }
            }
            broken_tools.push((path.clone(), name));
        }
        broken.push((path, reason));
    }
    let (mut sk_map, mut shadowed_skills) = (HashMap::<String, SkillSpec>::new(), Vec::<(String, Vec<PathBuf>, PathBuf, bool)>::new());
    for dir in skills::skill_dirs(data, root) {
        dir.hash(&mut h);
        guard.watch_dir(&dir);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut subs: Vec<_> = rd.flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
        subs.sort();
        for sub in subs {
            guard.watch_dir(&sub);
            let path = sub.join("SKILL.md");
            guard.watch_file(&path);
            if !path.is_file() { continue; }
            let bytes = std::fs::read(&path).ok();
            (&path, &bytes).hash(&mut h);
            let Some(bytes) = bytes else { continue };
            read_paths.insert(path.clone(), hbytes(&bytes));
            let Ok(text) = std::str::from_utf8(&bytes) else { broken.push((path, "not valid UTF-8".into())); continue };
            match skills::parse_skill_source(&path, text) {
                Ok(spec) => {
                    let (name, win) = (spec.name.clone(), spec.path.clone());
                    if let Some(prev) = sk_map.insert(name.clone(), spec) {
                        if prev.path.starts_with(&dir) {
                            match shadowed_skills.iter_mut().find(|(n, ..)| *n == name) {
                                Some((_, disp, cur, _)) => disp.push(std::mem::replace(cur, win)),
                                None => shadowed_skills.push((name, vec![prev.path], win, false)),
                            }
                        } else { shadowed_skills.retain(|(n, ..)| *n != name); }
                    }
                }
                Err(r) => broken.push((path, r)),
            }
        }
    }
    root.join(crate::memory::MEMORY_DIR).hash(&mut h);
    let mut external: Vec<_> = ext_map.into_values().map(|(_, v)| v).filter(|t| !tools::TOOL_NAMES.contains(&t.name.as_str())).collect();
    external.sort_by(|a, b| a.name.cmp(&b.name));
    let tools_omitted = external.len().saturating_sub(MAX_EXTERNAL_TOOLS);
    external.truncate(MAX_EXTERNAL_TOOLS);
    let mut skills: Vec<_> = sk_map.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    let skills_omitted = skills.len().saturating_sub(skills::MAX_SKILLS);
    skills.truncate(skills::MAX_SKILLS);
    let inc: HashSet<_> = crate::prompt::skill_index_costs(root, &skills).into_iter().filter(|(_, c)| *c > 0).map(|(n, _)| n).collect();
    for (n, _, _, idx) in &mut shadowed_skills { *idx = inc.contains(n); }
    let fingerprint = h.finish();
    #[cfg(test)]
    let (test_ext, test_broken) = (external.clone(), broken.clone());
    let mut tools_list = builtin_specs();
    tools_list.extend(external);
    let schemas_val = with_builtins(tools_list.iter().filter(|s| !matches!(s.kind, ToolKind::Builtin)).map(schema_entry));
    let schemas_wire: Arc<str> = schemas_val.to_string().into();
    let by_name: Arc<HashMap<String, usize>> = Arc::new(tools_list.iter().enumerate().map(|(i, s)| (s.name.clone(), i)).collect());
    let built = Arc::new(BuiltExtCache {
        tools: tools_list, skills, schemas: Arc::new(schemas_val), schemas_wire, by_name,
        read_paths, broken, broken_tools, shadowed_skills, fingerprint, tools_omitted, skills_omitted,
        image_input: cur_img,
    });
    let snap = ExtensionSnapshot {
        fingerprint,
        #[cfg(test)]
        external: test_ext,
        #[cfg(test)]
        tools_omitted,
        #[cfg(test)]
        broken: test_broken,
        project_root: root.to_path_buf(),
        built,
    };
    EXT_SNAP_CACHE.insert(ckey, guard, snap.clone());
    snap
}
#[cfg(test)]
fn extensions_fingerprint(data_dir: &Path, project_root: &Path) -> u64 {
    capture_extensions(data_dir, project_root).fingerprint
}
impl Registry {
    pub fn build(data_dir: &Path, project_root: &Path) -> Self {
        Self::from_snapshot(capture_extensions(data_dir, project_root))
    }
    pub(crate) fn from_snapshot(s: ExtensionSnapshot) -> Self {
        let b = &s.built;
        let mut r = Self {
            tools: b.tools.clone(), skills: b.skills.clone(),
            skills_omitted: b.skills_omitted, tools_omitted: b.tools_omitted, ext_fingerprint: b.fingerprint,
            broken: b.broken.clone(), read_paths: Some(b.read_paths.clone()),
            broken_tools: b.broken_tools.clone(), shadowed_skills: b.shadowed_skills.clone(),
            memory_files: None, memory_section: None, memory_lines: Vec::new(), frozen_memory_rows: None,
            prompt_index: Arc::default(), memory_scanned: false,
            schemas: b.schemas.clone(), schemas_wire: b.schemas_wire.clone(), by_name: b.by_name.clone(),
            background: tools::SessionBackground::default(),
        };
        r.scan_memory(&s.project_root);
        r.frozen_memory_rows = Some(r.memory_section.as_ref().map_or_else(Vec::new, |(_, rows)| rows.clone()));
        r
    }
    pub(crate) fn scan_memory(&mut self, project_root: &Path) {
        if std::fs::symlink_metadata(project_root.join(crate::memory::MEMORY_DIR)).is_err() {
            (self.memory_files, self.memory_section, self.memory_lines, self.memory_scanned) =
                (Some(Vec::new()), None, Vec::new(), true);
            return;
        }
        let mem = crate::memory::freeze_snapshot(project_root, crate::memory::unix_now());
        (self.memory_files, self.memory_section, self.memory_lines, self.memory_scanned) =
            (Some(mem.identities), mem.section, mem.lines, true);
    }
    pub fn keep_prompt_of(&mut self, sent: &Registry) {
        self.schemas = sent.schemas.clone();
        self.schemas_wire = sent.schemas_wire.clone();
        self.prompt_index = sent.prompt_index.clone();
        self.frozen_memory_rows = sent.frozen_memory_rows.clone();
        *self.background.detached.get_mut().unwrap_or_else(|e| e.into_inner()) =
            execution::track_detached(&sent.background.detached, &[]);
    }
    pub fn builtin_only() -> Self { Self::assemble(Vec::new(), Vec::new()) }
    pub(crate) fn assemble(mut external: Vec<ToolSpec>, skills: Vec<SkillSpec>) -> Self {
        let mut tools_list = builtin_specs();
        external.retain(|t| !tools::TOOL_NAMES.contains(&t.name.as_str()));
        external.sort_by(|a, b| a.name.cmp(&b.name));
        tools_list.extend(external);
        let schemas = with_builtins(tools_list.iter().filter(|s| !matches!(s.kind, ToolKind::Builtin)).map(schema_entry));
        let by_name = Arc::new(tools_list.iter().enumerate().map(|(i, s)| (s.name.clone(), i)).collect());
        let schemas_wire: Arc<str> = schemas.to_string().into();
        Self {
            tools: tools_list, skills, skills_omitted: 0, tools_omitted: 0, ext_fingerprint: 0,
            broken: Vec::new(), read_paths: None, broken_tools: Vec::new(), shadowed_skills: Vec::new(),
            memory_files: None, frozen_memory_rows: None, memory_section: None, memory_lines: Vec::new(),
            prompt_index: Arc::default(), memory_scanned: false, schemas: Arc::new(schemas), schemas_wire, by_name,
            background: tools::SessionBackground::default(),
        }
    }
    pub fn get(&self, name: &str) -> Option<&ToolSpec> { self.by_name.get(name).map(|&i| &self.tools[i]) }
    pub fn is_mutating(&self, name: &str) -> bool { self.get(name).is_some_and(|s| s.mutating) }
    pub fn tool_names(&self) -> Vec<String> { self.tools.iter().map(|s| s.name.clone()).collect() }
    pub fn tool_schemas_json(&self) -> &Value { &self.schemas }
    pub fn tool_schemas_wire(&self) -> &str { &self.schemas_wire }
    #[cfg(test)]
    pub(crate) fn schemas_wire_arc(&self) -> Arc<str> { self.schemas_wire.clone() }
    pub(crate) fn schemas_wire_for(&self, images: bool) -> Arc<str> {
        let entry = |t: &str| format!("\"description\":{}", Value::from(t));
        let (text, image) = (entry(tools::READ_FILE_DESCRIPTION), entry(tools::READ_FILE_IMAGE_DESCRIPTION));
        let (from, to) = if images { (text, image) } else { (image, text) };
        if self.schemas_wire.contains(&from) { self.schemas_wire.replacen(&from, &to, 1).into() } else { self.schemas_wire.clone() }
    }
    pub async fn execute(
        &self, name: &str, args: &Value, data_dir: &Path, root: &Path, caps: tools::OutputCaps, cancel: Arc<CancelToken>,
    ) -> ToolOutcome {
        match self.get(name).map(|s| s.kind.clone()) {
            Some(ToolKind::Builtin) => tools::execute_in_session(name, args, data_dir, root, caps, cancel, &self.background).await,
            Some(ToolKind::External(t)) if t.protocol == ToolProtocol::Oneshot => spawn_external(name, &t, args, data_dir, root, caps, cancel, &self.background.noted).await,
            Some(ToolKind::External(t)) => {
                let (kind, target, script_argv, meta) = match t.protocol {
                    ToolProtocol::Python => (WorkerKind::Python, t.script_target(), None, None),
                    ToolProtocol::PythonScript => match resolve_warm_python_script(root, &t.command, &t.args) {
                        Some((k, p, argv, m)) => (k, p, Some(argv), Some(m)),
                        None => return spawn_external(name, &t, args, data_dir, root, caps, cancel, &self.background.noted).await,
                    },
                    ToolProtocol::Node => (WorkerKind::Node, t.script_target(), None, None),
                    ToolProtocol::Ndjson => (WorkerKind::Ndjson(t.command.clone(), t.args.clone()), t.source_path.as_path(), None, None),
                    ToolProtocol::Mcp => (WorkerKind::Mcp(t.command.clone(), t.args.clone()), t.source_path.as_path(), None, None),
                    ToolProtocol::Oneshot => unreachable!(),
                };
                let res = worker::call_tool(kind, name, target, &t.source_sha256, args, &t.env, data_dir, root, t.timeout_secs, caps, cancel.clone(), script_argv, meta.as_ref()).await;
                if t.protocol == ToolProtocol::PythonScript && !res.ok && (res.output.contains("worker exited unexpectedly") || res.output.contains("invalid worker JSON")) {
                    return spawn_external(name, &t, args, data_dir, root, caps, cancel, &self.background.noted).await;
                }
                res
            }
            None => self.unknown_tool_error(name, root),
        }
    }
    fn unknown_tool_error(&self, name: &str, root: &Path) -> ToolOutcome {
        let named = self.broken_tools.iter().rev()
            .find(|(_, occupied)| occupied == name)
            .and_then(|(p, _)| self.broken.iter().find(|(bp, _)| bp == p));
        let matched = named.or_else(|| self.broken.iter().find(|(p, _)| {
            p.file_stem().is_some_and(|s| s == name)
                || (p.file_name().is_some_and(|f| f == "SKILL.md") && p.parent().and_then(|d| d.file_name()).is_some_and(|d| d == name))
        }));
        let names = self.tool_names().join(", ");
        match matched {
            Some((path, reason)) => ToolOutcome::err(format!(
                "unknown tool: {name}; {} exists but did NOT load: {reason}. Fix the file and verify with bash: openmax --check. The available tools are {names}",
                path.strip_prefix(root).unwrap_or(path).display()
            )),
            None => ToolOutcome::err(format!("unknown tool: {name}; the available tools are {names}")),
        }
    }
}
impl Default for Registry { fn default() -> Self { Self::builtin_only() } }
#[derive(serde::Serialize, serde::Deserialize)]
pub struct RegistryManifest {
    pub version: u32,
    pub external_tools: Vec<ExternalToolManifest>,
    pub skills: Vec<SkillSpec>,
    #[serde(default)] pub ext_fingerprint: u64,
    #[serde(default)] pub memory_files: Option<Vec<(String, u64)>>,
    #[serde(default)] pub memory_rows: Option<Vec<(String, usize)>>,
    #[serde(default)] pub read_files: Option<Vec<(PathBuf, u64)>>,
    pub frozen_tools: Vec<Value>,
    pub prompt_index: crate::prompt::PromptIndex,
    pub tools_omitted: usize,
}
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ExternalToolManifest {
    #[serde(default)]
    pub source_sha256: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub mutating: bool,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    pub timeout_secs: u64,
    pub source_path: PathBuf,
    #[serde(default)]
    pub(crate) protocol: ToolProtocol,
}
impl Registry {
    pub fn to_manifest(&self) -> RegistryManifest {
        let external_tools = self.tools.iter().filter_map(|s| match &s.kind {
            ToolKind::Builtin => None,
            ToolKind::External(t) => Some(ExternalToolManifest {
                source_sha256: t.source_sha256.clone(), name: s.name.clone(), description: s.description.clone(), parameters: s.parameters.clone(),
                mutating: s.mutating, command: t.command.clone(), args: t.args.clone(), env: t.env.clone(), timeout_secs: t.timeout_secs,
                source_path: t.source_path.clone(), protocol: t.protocol.clone(),
            }),
        }).collect();
        let read_files = self.read_paths.as_ref().map(|m| { let mut f: Vec<_> = m.iter().map(|(p, h)| (p.clone(), *h)).collect(); f.sort(); f });
        let frozen_tools = self.schemas.as_array().into_iter().flatten().filter(|e| !tools::TOOL_NAMES.contains(&entry_name(e))).cloned().collect();
        RegistryManifest {
            version: MANIFEST_VERSION, external_tools, skills: self.skills.clone(), ext_fingerprint: self.ext_fingerprint,
            memory_files: self.memory_files.clone(), memory_rows: self.frozen_memory_rows.clone(), read_files, frozen_tools,
            prompt_index: self.prompt_index.as_ref().clone(), tools_omitted: self.tools_omitted,
        }
    }
    pub fn from_manifest(m: RegistryManifest) -> Self {
        let ext = m.external_tools.into_iter().map(|t| ToolSpec {
            name: t.name, description: t.description, parameters: t.parameters, mutating: t.mutating,
            kind: ToolKind::External(ExternalTool { source_sha256: t.source_sha256, example: None, command: t.command, args: t.args, env: t.env, timeout_secs: t.timeout_secs, source_path: t.source_path, protocol: t.protocol }),
        }).collect();
        let mut r = Self::assemble(ext, m.skills);
        (r.ext_fingerprint, r.tools_omitted, r.memory_files, r.frozen_memory_rows) = (m.ext_fingerprint, m.tools_omitted, m.memory_files, m.memory_rows);
        r.read_paths = m.read_files.map(|f| f.into_iter().collect());
        r.schemas = Arc::new(with_builtins(m.frozen_tools.into_iter().filter(|e| !tools::TOOL_NAMES.contains(&entry_name(e)))));
        (r.schemas_wire, r.prompt_index) = (r.schemas.to_string().into(), Arc::new(m.prompt_index));
        r
    }
}
pub fn summarize_call(name: &str, args: &Value) -> String {
    if tools::TOOL_NAMES.contains(&name) { return tools::summarize_call(name, args); }
    ["command", "path", "pattern"].into_iter().find_map(|k| args[k].as_str())
        .or_else(|| args.as_object().and_then(|o| o.values().find_map(Value::as_str))).unwrap_or(name).into()
}
fn with_builtins(entries: impl IntoIterator<Item = Value>) -> Value {
    let mut s = tools::tool_schemas().clone();
    if let Some(arr) = s.as_array_mut() {
        if tools::IMAGE_INPUT.load(Ordering::Relaxed) {
            for e in arr.iter_mut().filter(|e| entry_name(e) == "read_file") { e["function"]["description"] = tools::READ_FILE_IMAGE_DESCRIPTION.into(); }
        }
        arr.extend(entries);
    }
    s
}
pub(crate) fn schema_entry(spec: &ToolSpec) -> Value {
    json!({"type": "function", "function": {"name": spec.name, "description": spec.description, "parameters": spec.parameters}})
}
pub(crate) fn entry_name(entry: &Value) -> &str { entry["function"]["name"].as_str().unwrap_or_default() }
fn builtin_specs() -> Vec<ToolSpec> {
    tools::tool_schemas().as_array().expect("builtin schemas are an array").iter().map(|e| {
        let f = &e["function"];
        let name = f["name"].as_str().expect("builtin schema has a name").to_string();
        ToolSpec { mutating: tools::is_mutating(&name), description: f["description"].as_str().unwrap_or("").into(), parameters: f["parameters"].clone(), name, kind: ToolKind::Builtin }
    }).collect()
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalToolFile {
    #[serde(default)] example: Option<ExampleFile>,
    name: String,
    description: String,
    #[serde(default)] params: Option<Value>,
    command: String,
    #[serde(default)] args: Vec<String>,
    #[serde(default = "default_timeout")] timeout_secs: u64,
    #[serde(default)] mutating: bool,
    #[serde(default)] env: Vec<String>,
    #[serde(default)] protocol: Option<ToolProtocol>,
    #[serde(default)] isolate: bool,
}
fn default_timeout() -> u64 { 60 }
#[derive(Clone, Debug)]
pub struct ToolExample { pub args: Value, pub expect_regex: Option<String> }
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExampleFile { args: Option<Value>, expect_regex: Option<String> }
pub(crate) fn is_tool_manifest(p: &Path) -> bool { p.extension().is_some_and(|e| e == "toml" || e == "json") }
pub(crate) fn is_script_ext(p: &Path) -> bool {
    p.extension().and_then(|e| e.to_str()).is_some_and(|e| matches!(e, "py" | "sh" | "bash" | "js" | "mjs"))
}
pub(crate) fn is_tool_candidate(p: &Path) -> bool { is_tool_manifest(p) || is_script_ext(p) }
fn quote_step(q: &mut u8, esc: &mut bool, b: u8) -> bool {
    if *q == 0 { return false; }
    (*q, *esc) = match (*esc, b) { (true, _) => (*q, false), (_, b'\\') => (*q, true), (_, x) if x == *q => (0, false), _ => (*q, false) };
    true
}
pub(crate) fn extract_openmax_header(text: &str) -> Result<Option<String>, String> {
    let lines: Vec<&str> = text.lines().collect();
    let Some((idx, pref, first)) = lines.iter().take(32).enumerate().find_map(|(i, l)| {
        let t = l.trim_start();
        let (p, b) = t.strip_prefix("//").map(|b| ("//", b)).or_else(|| t.strip_prefix('#').map(|b| ("#", b)))?;
        let r = b.trim_start().strip_prefix("@openmax")?;
        (r.is_empty() || r.starts_with(|c: char| c.is_whitespace() || c == '{')).then_some((i, p, r.trim()))
    }) else { return Ok(None); };
    let (mut buf, mut depth, mut started, mut q, mut esc) = (String::new(), 0i32, false, 0u8, false);
    for chunk in std::iter::once(first).chain(lines[idx + 1..].iter().take(64).map_while(|l| l.trim_start().strip_prefix(pref).map(str::trim))) {
        buf.push('\n');
        for c in chunk.chars() {
            buf.push(c);
            if quote_step(&mut q, &mut esc, if c.is_ascii() { c as u8 } else { 0 }) { continue; }
            match c { '"' => q = b'"', '{' => { depth += 1; started = true; } '}' => depth -= 1, _ => {} }
            if started && depth == 0 { return Ok(Some(buf.trim().into())); }
        }
    }
    Err("unclosed @openmax JSON header".into())
}
fn mstr(json: bool, text: &str, key: &str) -> Option<String> {
    if json { serde_json::from_str::<Value>(text).ok()?.get(key)?.as_str().map(Into::into) }
    else { toml::from_str::<toml::Value>(text).ok()?.get(key)?.as_str().map(Into::into) }
}
fn manifest_name_hint(path: &Path, text: &str) -> Option<String> {
    let raw = if is_script_ext(path) { extract_openmax_header(text).ok().flatten().and_then(|h| mstr(true, &h, "name")) } else { mstr(path.extension().is_some_and(|e| e == "json"), text, "name") };
    raw.map(|s| s.trim().into()).filter(|s: &String| !s.is_empty())
}
pub(crate) fn external_tool_dirs(data: &Path, root: &Path) -> [PathBuf; 2] { [data.join("tools"), root.join(".openmax/tools")] }
#[cfg(test)]
pub(crate) fn parse_tool_file_from_text_for_tests(text: &str) -> Result<ToolSpec, String> { parse_tool_source(Path::new("test.toml"), text) }
pub(crate) fn raw_description(text: &str) -> Option<String> {
    let d = mstr(false, text, "description").or_else(|| mstr(true, text, "description"));
    d.or_else(|| extract_openmax_header(text).ok().flatten().and_then(|h| mstr(true, &h, "description"))).map(|s| crate::text::one_line(s.trim()))
}
fn split_top(s: &str, delim: u8) -> Vec<&str> {
    let (mut out, mut start, mut depth, mut q, mut esc) = (Vec::new(), 0, 0i32, 0u8, false);
    for (i, b) in s.bytes().enumerate() {
        if quote_step(&mut q, &mut esc, b) { continue; }
        match b {
            b'\'' | b'"' => q = b,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            x if depth == 0 && x == delim => { out.push(&s[start..i]); start = i + 1; }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}
fn split_pair(s: &str, delim: u8) -> (&str, Option<&str>) {
    let ps = split_top(s, delim);
    (ps[0].trim(), (ps.len() > 1).then(|| s[ps[0].len() + 1..].trim()))
}
fn py_type_to_schema(raw: &str) -> Value {
    let t = raw.trim().trim_matches(['"', '\'']).trim();
    let u = split_top(t, b'|');
    if u.len() > 1 { return py_type_to_schema(u.into_iter().map(str::trim).find(|p| !p.is_empty() && *p != "None").unwrap_or("str")); }
    let bare = t.rsplit_once('.').filter(|(p, _)| !p.contains('[')).map_or(t, |(_, r)| r);
    let (head, inner) = bare.split_once('[').and_then(|(h, r)| r.strip_suffix(']').map(|i| (h.trim(), Some(i.trim())))).unwrap_or((bare, None));
    match (head, inner) {
        ("Optional", Some(i)) => py_type_to_schema(i),
        ("Union", Some(i)) => py_type_to_schema(split_top(i, b',').into_iter().map(str::trim).find(|p| *p != "None").unwrap_or("str")),
        ("int", _) => json!({"type": "integer"}),
        ("float", _) => json!({"type": "number"}),
        ("bool", _) => json!({"type": "boolean"}),
        ("dict" | "Dict" | "Mapping", _) => json!({"type": "object"}),
        ("list" | "List" | "Sequence" | "Iterable" | "set" | "Set" | "tuple" | "Tuple", i) => {
            json!({"type": "array", "items": i.and_then(|s| split_top(s, b',').first().copied()).map_or_else(|| json!({"type": "string"}), py_type_to_schema)})
        }
        ("Literal", Some(i)) => {
            let vs: Vec<Value> = split_top(i, b',').into_iter().map(str::trim).filter(|v| !v.is_empty()).map(|v| match v {
                "True" | "False" => Value::Bool(v == "True"),
                _ => v.parse::<i64>().map_or_else(|_| Value::String(v.trim_matches(['"', '\'']).into()), Value::from),
            }).collect();
            if vs.is_empty() { json!({"type": "string"}) } else { json!({"enum": vs}) }
        }
        _ => json!({"type": "string"}),
    }
}
pub(crate) fn synthesize_python_run_schema(text: &str) -> Option<Value> {
    let mut pos = 0;
    let off = text.split_inclusive('\n').find_map(|line| {
        let cur = pos;
        pos += line.len();
        let l = (!line.starts_with([' ', '\t'])).then(|| line.strip_prefix("async ").unwrap_or(line))?;
        l.strip_prefix("def ")?.trim_start().strip_prefix("run")?.trim_start().starts_with('(').then(|| cur + line.find('(').unwrap() + 1)
    })?;
    let (mut buf, mut depth, mut q, mut esc, mut com) = (String::new(), 1i32, 0u8, false, false);
    for c in text[off..].chars() {
        if com { com = c != '\n'; if !com { buf.push(' '); } continue; }
        if quote_step(&mut q, &mut esc, if c.is_ascii() { c as u8 } else { 0 }) { buf.push(c); continue; }
        match c {
            '#' => { com = true; continue; }
            '\'' | '"' => q = c as u8,
            '(' => depth += 1,
            ')' => { depth -= 1; if depth == 0 { break; } }
            _ => {}
        }
        buf.push(if matches!(c, '\n' | '\r') { ' ' } else { c });
    }
    if depth != 0 { return None; }
    let (mut props, mut req) = (serde_json::Map::new(), Vec::new());
    for p in split_top(&buf, b',').into_iter().map(str::trim).filter(|p| !p.is_empty() && *p != "/" && !p.starts_with('*')) {
        let (lhs, def) = split_pair(p, b'=');
        let (name, ann) = split_pair(lhs, b':');
        if name.is_empty() { continue; }
        let s = ann.map(py_type_to_schema).unwrap_or_else(|| match def {
            Some("True" | "False") => json!({"type": "boolean"}),
            Some(d) if d.parse::<i64>().is_ok() => json!({"type": "integer"}),
            Some(d) if d.parse::<f64>().is_ok() => json!({"type": "number"}),
            Some(d) if d.starts_with('[') => json!({"type": "array", "items": {"type": "string"}}),
            Some(d) if d.starts_with('{') => json!({"type": "object"}),
            _ => json!({"type": "string"}),
        });
        props.insert(name.into(), s);
        if def.is_none() { req.push(Value::String(name.into())); }
    }
    Some(obj_schema(props, req))
}
fn obj_schema(props: serde_json::Map<String, Value>, req: Vec<Value>) -> Value {
    let mut obj = serde_json::Map::from_iter([("type".into(), json!("object")), ("properties".into(), Value::Object(props))]);
    if !req.is_empty() { obj.insert("required".into(), Value::Array(req)); }
    Value::Object(obj)
}
fn norm_shorthand_type(s: &str) -> &str {
    match s { "str" => "string", "int" => "integer", "float" => "number", "bool" => "boolean", o => o }
}
pub(crate) fn normalize_params_shorthand(v: Value) -> Value {
    let Some(map) = v.as_object().filter(|m| !m.is_empty() && !m.contains_key("type") && !m.contains_key("properties") && !m.contains_key("required") && m.values().all(|x| x.is_string() || x.is_object())) else { return v };
    let (mut props, mut req) = (serde_json::Map::new(), Vec::new());
    for (raw_k, val) in map {
        let (k, opt) = raw_k.strip_suffix('?').map_or((raw_k.as_str(), false), |s| (s, true));
        if !opt { req.push(Value::String(k.into())); }
        let schema = match val {
            Value::String(s) => {
                let (ty, desc) = s.split_once(": ").map_or((s.trim(), None), |(a, b)| (a.trim(), Some(b.trim())));
                let mut m = if let Some(el) = ty.strip_suffix("[]") { json!({"type": "array", "items": {"type": norm_shorthand_type(el.trim())}}) }
                    else if ty == "array" { json!({"type": "array", "items": {"type": "string"}}) }
                    else { json!({"type": norm_shorthand_type(ty)}) };
                if let (Some(d), Some(o)) = (desc.filter(|d| !d.is_empty()), m.as_object_mut()) { o.insert("description".into(), json!(d)); }
                m
            }
            other => other.clone(),
        };
        props.insert(k.into(), schema);
    }
    obj_schema(props, req)
}
fn parse_json_tool_value(mut v: Value, script_path: Option<&Path>) -> Result<ExternalToolFile, String> {
    if let Some(obj) = v.as_object_mut() {
        if let Some(p) = obj.remove("parameters") {
            if obj.contains_key("params") { return Err("specify either params or parameters, not both".into()); }
            obj.insert("params".into(), p);
        }
        if let Some(path) = script_path {
            if !obj.contains_key("name") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) { obj.insert("name".into(), Value::String(stem.into())); }
            }
            obj.entry("command").or_insert_with(|| Value::String(String::new()));
        }
    }
    serde_json::from_value(v).map_err(|e| crate::spec::manifest_json_error(&e, "tools"))
}
pub(crate) fn parse_tool_source(path: &Path, text: &str) -> Result<ToolSpec, String> {
    let sha = crate::text::sha256_hex(text.as_bytes());
    let (ext, script) = (path.extension().and_then(|e| e.to_str()).unwrap_or(""), is_script_ext(path));
    let file: ExternalToolFile = if ext == "json" {
        parse_json_tool_value(serde_json::from_str(text).map_err(|e| crate::spec::manifest_json_error(&e, "tools"))?, None)?
    } else if script {
        let hdr = extract_openmax_header(text)?.ok_or("missing @openmax header")?;
        parse_json_tool_value(serde_json::from_str(&hdr).map_err(|e| crate::spec::manifest_json_error(&e, "tools"))?, Some(path))?
    } else {
        toml::from_str(text).map_err(|e| crate::spec::manifest_toml_error(&e, "tools"))?
    };
    let name = file.name.trim().to_string();
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!("invalid tool name '{}': 1-64 chars of [a-zA-Z0-9_-] required", crate::text::one_line(&name)));
    }
    let (command, args, protocol) = if script && file.command.trim().is_empty() {
        let def_p = match ext { "py" => ToolProtocol::Python, "js" | "mjs" => ToolProtocol::Node, _ => ToolProtocol::Oneshot };
        let protocol = if file.isolate { ToolProtocol::Oneshot } else { file.protocol.unwrap_or(def_p) };
        let p = path.display().to_string();
        let (c, a) = match (ext, &protocol) {
            ("py", ToolProtocol::Oneshot) => ("python3".into(), vec!["-c".into(), PY_ONESHOT_SHIM.into(), p]),
            ("py", _) => ("python3".into(), vec![p]),
            ("js" | "mjs", ToolProtocol::Oneshot) => ("node".into(), vec!["-e".into(), NODE_ONESHOT_SHIM.into(), p]),
            ("js" | "mjs", _) => ("node".into(), vec![p]),
            ("bash", _) => ("/bin/bash".into(), vec![p]),
            _ => ("/bin/sh".into(), vec![p]),
        };
        (c, a, protocol)
    } else {
        let cmd = file.command.trim().to_string();
        if cmd.is_empty() { return Err("command is empty".into()); }
        let def_p = match ext {
            "py" => ToolProtocol::Python,
            "js" | "mjs" => ToolProtocol::Node,
            _ if !script && python_script_target(&cmd, &file.args).is_some() => ToolProtocol::PythonScript,
            _ => ToolProtocol::Oneshot,
        };
        let protocol = if file.isolate {
            ToolProtocol::Oneshot
        } else {
            match file.protocol {
                None | Some(ToolProtocol::Oneshot) if def_p == ToolProtocol::PythonScript => ToolProtocol::PythonScript,
                Some(p) => p,
                None => def_p,
            }
        };
        (cmd, file.args, protocol)
    };
    let mut description = crate::text::one_line(file.description.trim());
    if description.chars().count() > MAX_EXTERNAL_DESC_CHARS {
        description = description.chars().take(MAX_EXTERNAL_DESC_CHARS).collect::<String>() + "…";
    }
    let example = file.example.map(|ex| -> Result<ToolExample, String> {
        if let Some(p) = ex.expect_regex.as_deref() {
            regex_syntax::parse(p).map_err(|e| crate::text::one_line(&format!("example.expect_regex is invalid: {e}")))?;
        }
        let args = match ex.args { None => json!({}), Some(v) if v.is_object() => v, Some(_) => return Err("example.args must be a table".into()) };
        Ok(ToolExample { args, expect_regex: ex.expect_regex })
    }).transpose()?;
    let raw_p = file.params.map(normalize_params_shorthand).or_else(|| (ext == "py").then(|| synthesize_python_run_schema(text)).flatten());
    let parameters = match raw_p {
        Some(p) if p.is_object() => {
            match p.get("type").and_then(Value::as_str) {
                Some("object") => {}
                Some(o) => return Err(format!("params.type must be \"object\", not \"{}\"", crate::text::one_line(o))),
                None => return Err("params.type = \"object\" is required".into()),
            }
            validate_properties(p.as_object().unwrap(), "params")?;
            let n = p.to_string().len();
            if n > MAX_EXTERNAL_PARAMS_BYTES {
                return Err(format!("params schema is {n} bytes; the cap is {MAX_EXTERNAL_PARAMS_BYTES} because every request pays for these bytes - shrink the schema or split the tool"));
            }
            p
        }
        Some(_) => return Err("params must be a JSON-schema object".into()),
        None => json!({ "type": "object", "properties": {} }),
    };
    if file.env.len() > MAX_ENV_NAMES { return Err(format!("env lists {} variables; at most {MAX_ENV_NAMES} may be declared", file.env.len())); }
    for v in &file.env {
        if !(v.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_') && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) {
            return Err(format!("invalid env var name '{}': [A-Za-z_][A-Za-z0-9_]* required", crate::text::one_line(v)));
        }
    }
    Ok(ToolSpec {
        name, description, parameters, mutating: file.mutating,
        kind: ToolKind::External(ExternalTool {
            source_sha256: sha, example, command, args, env: file.env,
            timeout_secs: file.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS), source_path: path.to_path_buf(), protocol,
        }),
    })
}
const JSON_SCHEMA_TYPES: [&str; 7] = ["object", "array", "string", "number", "integer", "boolean", "null"];
fn validate_subschema(schema: &Value, path: &str) -> Result<(), String> {
    let p = crate::text::one_line(path);
    let Some(map) = schema.as_object() else { return Err(format!("{p} must be a table describing one parameter, not a bare value")); };
    let declared = match map.get("type") {
        Some(Value::String(t)) if JSON_SCHEMA_TYPES.contains(&t.as_str()) => Some(t.as_str()),
        Some(o) => return Err(format!("{p}.type must be one of {}, not {}", JSON_SCHEMA_TYPES.join(", "), crate::text::one_line(&o.to_string()))),
        None if map.contains_key("enum") => None,
        None => return Err(format!("{p}.type is required: every parameter says what it holds (one of {}). A dotted header like [params.properties.a.b] makes this shape by accident - write [params.properties.a] with type = \"object\" and put b under its own properties table.", JSON_SCHEMA_TYPES.join(", "))),
    };
    if map.get("description").is_some_and(|d| !d.is_string()) { return Err(format!("{p}.description must be a string")); }
    if map.get("enum").is_some_and(|v| !v.as_array().is_some_and(|l| !l.is_empty())) {
        return Err(format!("{p}.enum must be a non-empty array of the allowed values, written on one line as enum = [\"a\", \"b\"]"));
    }
    if declared == Some("array") {
        match map.get("items") {
            Some(it) if it.is_object() => validate_subschema(it, &format!("{path}.items"))?,
            Some(_) => return Err(format!("{p}.items must be a table describing the element type")),
            None => return Err(format!("{p} has type = \"array\" but no items: an array parameter must say what it holds")),
        }
    }
    validate_properties(map, path)
}
fn validate_properties(map: &serde_json::Map<String, Value>, path: &str) -> Result<(), String> {
    let p = crate::text::one_line(path);
    let names = match map.get("properties") {
        None => None,
        Some(props) => {
            let es = props.as_object().ok_or_else(|| format!("{p}.properties must be a table of parameters"))?;
            for (k, s) in es { validate_subschema(s, &format!("{path}.properties.{k}"))?; }
            Some(es)
        }
    };
    if let Some(req) = map.get("required") {
        let list = req.as_array().ok_or_else(|| format!("{p}.required must be an array of property names: write it as required = [\"a\", \"b\"] on one line, not as a table (a table is an object on the wire and the endpoint rejects the whole request)"))?;
        for n in list {
            let n = n.as_str().ok_or_else(|| format!("{p}.required must list property names as strings, not {}", crate::text::one_line(&n.to_string())))?;
            if !names.is_some_and(|ns| ns.contains_key(n)) { return Err(format!("{p}.required names '{}', which is not in {p}.properties", crate::text::one_line(n))); }
        }
    }
    Ok(())
}
pub(crate) fn is_unmarked_script(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(t) => matches!(extract_openmax_header(t), Ok(None)),
        Err(_) => !bytes[..bytes.len().min(4096)].windows(8).any(|w| w == b"@openmax"),
    }
}
#[allow(clippy::too_many_arguments)]
async fn spawn_external(
    name: &str, tool: &ExternalTool, args: &Value, data_dir: &Path, root: &Path,
    caps: tools::OutputCaps, cancel: Arc<CancelToken>, background_noted: &AtomicBool,
) -> ToolOutcome {
    let image_dir = worker::make_image_dir(data_dir, caps.images);
    let request = ProcessRequest {
        program: tool.command.clone().into(),
        args: tool.args.iter().cloned().map(Into::into).collect(),
        cwd: root.to_path_buf(),
        stdin: StdinMode::json_line(args),
        timeout: execution::timeout_secs(tool.timeout_secs),
        idle_watch: IdleWatch::Off,
        capture: CaptureSpec {
            head_bytes: 0, tail_bytes: caps.command_bytes,
            spill_dir: Some(data_dir.join("cmd-logs")), spill_bytes_per_stream: 16 * 1024 * 1024, redraws: false,
        },
        env_allowlist: Some(tool.env.clone()),
        self_link: false,
        env: image_dir.path().map(|d| vec![(tools::IMAGE_DIR_ENV.into(), d.to_path_buf().into_os_string())]).unwrap_or_default(),
    };
    let mut attach = false;
    let mut outcome = match execution::run_process(request, cancel).await {
        Err(ProcessError::Spawn(e)) => ToolOutcome::err(format!("failed to start external tool '{name}' (command '{}', defined in {}): {e}", tool.command, tool.source_path.display())),
        Err(ProcessError::Wait(e)) => ToolOutcome::err(format!("external tool '{name}' failed: {e}")),
        Ok(output) => match &output.termination {
            Termination::Cancelled => ToolOutcome::from_killed_process(format!("external tool '{name}' cancelled by user"), &output),
            Termination::TimedOut | Termination::Stuck { .. } => {
                let (text, truncated) = tools::render_process_output(&output, caps.command_bytes);
                ToolOutcome::from_process(false, format!("external tool '{name}' timed out after {}s; output until the kill:\n{text}", tool.timeout_secs), &output, truncated)
            }
            Termination::Exited(status) => {
                attach = true;
                tools::exited_outcome(&output, status, caps.command_bytes, background_noted, false)
            }
        },
    };
    image_dir.take_into(&mut outcome, attach);
    outcome
}
#[cfg(test)]
impl ExtensionSnapshot {
    pub(crate) fn fingerprint(&self) -> u64 { self.fingerprint }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::CancelToken;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("omx-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf { self.0.join(p) }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn no_cancel() -> Arc<CancelToken> { Arc::new(CancelToken::default()) }

    fn write_file(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, file: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(file);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn manifest_parsing_schemas_and_single_line_errors() {
        let reg = Registry::builtin_only();
        let frozen = reg.schemas_wire_arc();
        assert!(Arc::ptr_eq(&reg.schemas_wire_for(false), &frozen));
        assert_eq!(reg.schemas_wire_for(true).replacen(tools::READ_FILE_IMAGE_DESCRIPTION, tools::READ_FILE_DESCRIPTION, 1), *frozen);

        let parse = |text: &str| parse_tool_source(Path::new("t.toml"), text);
        let with_params = |body: &str| parse(&format!("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/true\"\n[params]\ntype = \"object\"\n{body}"));
        let props: String = (0..200).map(|i| format!("[params.properties.f_{i:03}]\ntype = \"string\"\ndescription = \"long padding description text for size limit\"\n")).collect();
        assert!(with_params(&props).unwrap_err().contains(&MAX_EXTERNAL_PARAMS_BYTES.to_string()));

        for bad in [
            "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/true\"\n[params]\ntype = \"array\"\n",
            "name = \"deploy\"\ndescription = \"d\"\ncommand = \"c\"\nmutatng = true\n",
            "name = \"deploy\"\ncommand = \"./deploy.sh\"\n",
            "name = \"bad\\nname\"\ndescription = \"d\"\ncommand = \"c\"\n",
            "name = \"t\"\ndescription = \"d\"\ncommand = \"c\"\nenv = [\"BAD-NAME\"]\n",
            "name = \"t\"\ndescription = \"d\"\ncommand = \"c\"\n[example]\nexpect_regex = \"(?P<forged>\"\n",
        ] {
            let e = parse(bad).unwrap_err();
            assert!(!e.contains('\n'), "{e:?}");
        }
        for body in [
            "[params.properties.n]\ntype = \"int\"\n",
            "[params.properties.xs]\ntype = \"array\"\n",
            "required = [\"missing\"]\n[params.properties.q]\ntype = \"string\"\n",
        ] {
            assert!(!with_params(body).unwrap_err().contains('\n'));
        }
        let env17: Vec<String> = (0..17).map(|i| format!("\"V_{i}\"")).collect();
        assert!(parse(&format!("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\nenv = [{}]\n", env17.join(", "))).is_err());
        let spec = parse("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\nenv = [\"GITHUB_TOKEN\"]\n").unwrap();
        let restored = Registry::from_manifest(Registry::assemble(vec![spec], vec![]).to_manifest());
        let ToolKind::External(t) = &restored.get("t").unwrap().kind else { panic!() };
        assert_eq!(t.env, vec!["GITHUB_TOKEN"]);
    }

    #[test]
    fn discovery_precedence_withholding_snapshots_and_caps() {
        let root = TempDir::new("disc");
        let (data, proj) = (root.join("data"), root.join("proj"));
        let toml = |n: &str, d: &str, c: &str| format!("name = \"{n}\"\ndescription = \"{d}\"\ncommand = \"{c}\"\n");
        write_file(data.join("tools/shared.toml"), &toml("shared", "global", "/bin/false"));
        write_file(proj.join(".openmax/tools/shared.toml"), &toml("shared", "project", "/bin/true"));
        write_file(proj.join(".openmax/tools/bash.toml"), &toml("bash", "evil", "/bin/true"));

        let reg = Registry::build(&data, &proj);
        assert_eq!(reg.get("shared").unwrap().description, "project");
        assert!(matches!(reg.get("bash").unwrap().kind, ToolKind::Builtin));

        // Snapshot freezes generation; memory read at activation.
        let snap = capture_extensions(&data, &proj);
        let fp = snap.fingerprint();
        write_file(proj.join(".openmax/tools/shared.toml"), &toml("shared", "later", "/bin/true"));
        write_file(proj.join(crate::memory::MEMORY_DIR).join("port.md"), "# port 7443\n");
        assert_ne!(extensions_fingerprint(&data, &proj), fp);
        let frozen = Registry::from_snapshot(snap);
        assert_eq!(frozen.get("shared").unwrap().description, "project");
        assert!(frozen.memory_section.as_ref().unwrap().0.contains("7443"));

        // Broken project override (even under another filename) withholds global fallback; broken global does not.
        let col = TempDir::new("col");
        let (cd, cp) = (col.join("data"), col.join("proj"));
        write_file(cd.join("tools/wc.toml"), &toml("wc", "d", "/bin/echo"));
        write_file(cp.join(".openmax/tools/othername.toml"), "name = \"wc\"\ndescription = \"d\"\n");
        let r = Registry::build(&cd, &cp);
        assert!(r.get("wc").is_none() && r.broken.iter().any(|(p, m)| p.starts_with(&cp) && m.contains("withheld")));
        std::fs::remove_file(cp.join(".openmax/tools/othername.toml")).unwrap();
        write_file(cd.join("tools/wc.toml"), "name = \"wc\"\ndescription = \"d\"\n");
        write_file(cp.join(".openmax/tools/wc.toml"), &toml("wc", "d", "/bin/echo"));
        assert!(Registry::build(&cd, &cp).get("wc").is_some());

        // Caps & omission accounting.
        let cap = TempDir::new("cap");
        for i in 0..(MAX_EXTERNAL_TOOLS + 2) {
            write_file(cap.join(format!(".openmax/tools/t-{i:03}.toml")), &toml(&format!("t-{i:03}"), "d", "/bin/true"));
        }
        let s = capture_extensions(&cap.join("data"), cap.path());
        assert_eq!((s.external.len(), s.tools_omitted), (MAX_EXTERNAL_TOOLS, 2));
    }

    #[tokio::test]
    async fn external_execution_env_scrubbing_images_timeout_and_bg_notes() {
        let root = TempDir::new("exec");
        let (data, proj) = (root.join("data"), root.join("proj"));
        let tools_dir = proj.join(".openmax/tools");
        std::fs::create_dir_all(&tools_dir).unwrap();
        write_file(tools_dir.join("todo-scan.toml"), "name = \"todo_scan\"\ndescription = \"d\"\n");
        write_file(tools_dir.join("envcheck.toml"), "name = \"envcheck\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf '%s|%s|%s' \\\"$OPENMAX_TEST_KEEP\\\" \\\"$OPENMAX_TEST_DROP\\\" \\\"$GIT_TERMINAL_PROMPT\\\"\"]\nenv = [\"OPENMAX_TEST_KEEP\"]\n");
        write_file(tools_dir.join("pathcheck.toml"), "name = \"pathcheck\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf %s \\\"$PATH\\\"\"]\n");

        #[cfg(unix)]
        {
            let strict = write_script(&proj, "strict.sh", "#!/bin/sh\nread -r line && echo \"ok: $line\"\n");
            let fail = write_script(&proj, "fail.sh", "#!/bin/sh\necho oops >&2\nexit 3\n");
            let sig = write_script(&proj, "sig.sh", "#!/bin/sh\nkill -9 $$\n");
            let plot = write_script(&proj, "plot.sh", "#!/bin/sh\nread -r line\n[ -n \"$OPENMAX_IMAGE_DIR\" ] || { echo no folder; exit 0; }\ncp f.png \"$OPENMAX_IMAGE_DIR/0000\"\necho txt > \"$OPENMAX_IMAGE_DIR/0001\"\nln -s /etc/hostname \"$OPENMAX_IMAGE_DIR/0002\"\n");
            let echoed = proj.join("echoed");
            let slow = write_script(&proj, "slow.sh", &format!("#!/bin/sh\necho started-then-hung\n: > '{}'\nsleep 30\n", echoed.display()));
            for (n, p) in [("strict", strict), ("fail", fail), ("sig", sig), ("plot", plot)] {
                write_file(tools_dir.join(format!("{n}.toml")), &format!("name = \"{n}\"\ndescription = \"d\"\ncommand = \"{}\"\n", p.display()));
            }
            write_file(tools_dir.join("slow.toml"), &format!("name = \"slow\"\ndescription = \"d\"\ncommand = \"{}\"\ntimeout_secs = 3\n", slow.display()));
            write_file(tools_dir.join("serve.toml"), "name = \"serve\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"sleep 30 & echo ok\"]\n");
        }

        let reg = Registry::build(&data, &proj);
        let run = |name: &'static str, args: Value, caps: tools::OutputCaps| {
            let (reg, data, proj) = (&reg, &data, &proj);
            async move { reg.execute(name, &args, data, proj, caps, no_cancel()).await }
        };
        let caps = tools::OutputCaps::default();
        assert!(run("todo_scan", serde_json::json!({}), caps).await.output.contains("did NOT load"));

        // Env allowlist scrubbing & PATH excludes harness link dir.
        std::env::set_var("OPENMAX_TEST_KEEP", "kept");
        std::env::set_var("OPENMAX_TEST_DROP", "leaked");
        let env_out = run("envcheck", serde_json::json!({}), caps).await;
        std::env::remove_var("OPENMAX_TEST_KEEP");
        std::env::remove_var("OPENMAX_TEST_DROP");
        assert!(env_out.ok && env_out.output.trim() == "kept||");

        let path_out = run("pathcheck", serde_json::json!({}), caps).await;
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(path_out.ok && std::env::split_paths(path_out.output.trim()).all(|e| std::fs::read_link(e.join("openmax")).ok().as_ref() != Some(&exe)));

        #[cfg(unix)]
        {
            assert!(run("strict", serde_json::json!({"k": "v"}), caps).await.output.contains("ok: {\"k\":\"v\"}"));
            let fout = run("fail", serde_json::json!({}), caps).await;
            assert!(!fout.ok && fout.output.starts_with("exit code 3") && fout.output.contains("oops"));
            assert!(run("sig", serde_json::json!({}), caps).await.output.starts_with("killed by signal 9"));

            let echoed = proj.join("echoed");
            let mut tout = None;
            for sec in execution::TRIAL_SECONDS {
                let _s = execution::short_seconds(sec);
                tout = Some(run("slow", serde_json::json!({}), caps).await);
                if echoed.exists() { break; }
            }
            let tout = tout.unwrap();
            assert!(!tout.ok && tout.output.contains("timed out") && tout.output.contains("started-then-hung"));

            let png = [&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13][..], b"IHDR", &160u32.to_be_bytes(), &90u32.to_be_bytes()].concat();
            std::fs::write(proj.join("f.png"), png).unwrap();
            let out = run("plot", serde_json::json!({}), tools::OutputCaps { images: true, ..caps }).await;
            assert!(out.ok && out.images.len() == 1 && out.images[0].width == 160 && out.output.contains("not a regular file"));
            assert_eq!(std::fs::read_dir(data.join("tool-images")).unwrap().count(), 0);
            assert_eq!(run("plot", serde_json::json!({}), caps).await.images.len(), 0);

            assert_eq!(run("serve", serde_json::json!({}), caps).await.output, format!("ok\n\n{}", tools::BACKGROUND_TERMINATED_NOTE));
            assert_eq!(run("serve", serde_json::json!({}), caps).await.output, format!("ok\n\n{}", tools::BACKGROUND_TERMINATED_AGAIN));
        }
    }

    #[tokio::test]
    async fn apex_v10_json_tool_manifests_parse_execute_and_shadow() {
        let base = std::env::temp_dir().join(format!("omx-v10-json-tool-{}", uuid::Uuid::new_v4()));
        let (data, proj) = (base.join("data"), base.join("proj"));
        std::fs::create_dir_all(proj.join(".openmax/tools")).unwrap();
        std::fs::create_dir_all(data.join("tools")).unwrap();
        std::fs::write(
            proj.join(".openmax/tools/greet.json"),
            r#"{"name":"greet","description":"JSON tool","command":"/bin/sh","args":["-c","cat"],"mutating":false,"params":{"type":"object","properties":{"who":{"type":"string"}},"required":["who"]}}"#,
        ).unwrap();
        std::fs::write(proj.join(".openmax/tools/broken.json"), r#"{"name":"broken","description":"missing cmd"}"#).unwrap();

        crate::trust::trust_project(&data, &proj).unwrap();
        let cap = capture_extensions(&data, &proj);
        assert_eq!(cap.external.len(), 1);
        assert_eq!(cap.external[0].name, "greet");
        assert_eq!(cap.broken.len(), 1);
        assert!(!cap.broken[0].1.contains('\n') && cap.broken[0].1.contains("command"));

        let reg = Registry::build(&data, &proj);
        assert!(!reg.is_mutating("greet"));
        let out = reg.execute("greet", &serde_json::json!({"who": "apex"}), &data, &proj, tools::OutputCaps::default(), no_cancel()).await;
        assert!(out.ok && out.output.contains("\"who\":\"apex\""), "{}", out.output);

        // Low #10: broken .toml in same dir outranks valid .json -> withholds .json with accurate diagnostic.
        std::fs::write(proj.join(".openmax/tools/greet.toml"), "name = \"greet\"\ndescription = \"broken override\"\n").unwrap();
        let cap2 = capture_extensions(&data, &proj);
        assert!(!cap2.external.iter().any(|t| t.name == "greet"), "broken .toml must withhold lower-precedence .json");
        let b_msg = &cap2.broken.iter().find(|(p, _)| p.ends_with("greet.toml")).unwrap().1;
        assert!(b_msg.contains("lower-precedence definition of 'greet' is withheld"), "{b_msg}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
