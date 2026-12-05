use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use serde_json::{json, Map, Value};
use crate::execution::{self, CaptureSpec, IdleWatch, ProcessError, ProcessRequest, StdinMode, Termination};
use crate::notes::has_tok;
use crate::skills::{self, SkillSpec};
use crate::state::CancelToken;
use crate::text::{one_line, sha256_hex};
use crate::tools::{self, StatStamp, ToolOutcome};
use crate::worker::{self, WorkerKind};
pub const MAX_EXTERNAL_DESC_CHARS: usize = 200;
pub const MAX_EXTERNAL_PARAMS_BYTES: usize = 4_096;
pub const MAX_EXTERNAL_TOOLS: usize = 64;
pub(crate) const MIN_TIMEOUT_SECS: u64 = 1;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 300;
pub(crate) const MAX_ENV_NAMES: usize = 16;
pub const MANIFEST_VERSION: u32 = 6;
const PY_ONESHOT_SHIM: &str = r#"import ast,asyncio,inspect,io,json,os,sys,types;p=sys.argv[1];s=sys.stdin.read();b=open(p,"rb").read();co=compile(b,p,"exec");sys.path.insert(0,os.path.dirname(os.path.abspath(p)));hf=any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name=="run" for n in ast.parse(b).body);m=types.ModuleType("_t");m.__file__=p;exec(co,m.__dict__) if hf else None;r=getattr(m,"run")(**json.loads(s or "{}")) if hf else (setattr(sys,"argv",[p]),setattr(sys,"stdin",io.StringIO(s)),exec(co,{"__name__":"__main__","__file__":p}))[2];r=asyncio.run(r) if inspect.isawaitable(r) else r;None if r is None else print(r if isinstance(r,str) else json.dumps(r))"#;
const NODE_ONESHOT_SHIM: &str = r#"const f=require("fs"),p=require("path").resolve(process.argv[1]),u=require("url");(async()=>{const m=await import(u.pathToFileURL(p).href),fn=m.run||(m.default&&m.default.run),a=JSON.parse(f.readFileSync(0,"utf8")||"{}"),r=await fn(a);if(r!==undefined&&r!==null)console.log(typeof r==="string"?r:JSON.stringify(r));})()"#;
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolProtocol { #[default] Oneshot, Python, PythonScript, ShellScript, Node, Ndjson, Mcp }
pub(crate) fn script_interp(ext: &str) -> Option<&'static str> {
    Some(match ext { "py" => "python3", "js" | "mjs" => "node", "bash" => "bash", "sh" => "sh", "rb" => "ruby", "pl" => "perl", _ => return None })
}
pub(crate) fn script_interp_cmd(ext: &str) -> Option<String> {
    let ip = script_interp(ext)?;
    Some(if matches!(ip, "sh" | "bash") { format!("/bin/{ip}") } else { ip.into() })
}
pub(crate) fn ext_str(p: &Path) -> &str { p.extension().and_then(|e| e.to_str()).unwrap_or("") }
pub(crate) fn is_exec(m: &fs::Metadata) -> bool {
    #[cfg(unix)] { meta_mode(m) & 0o111 != 0 }
    #[cfg(not(unix))] { let _ = m; true }
}
fn hash_val(x: impl Hash) -> u64 { let mut h = DefaultHasher::new(); x.hash(&mut h); h.finish() }
pub(crate) fn python_script_target<'a>(command: &str, args: &'a [String]) -> Option<(&'a str, &'a [String])> {
    if !Path::new(command.trim()).file_name().is_some_and(|n| n == "python3" || n == "python") { return None; }
    let i = args.iter().position(|a| {
        let a = a.trim();
        !(a.len() >= 2 && a.starts_with('-') && a.as_bytes()[1..].iter().all(|b| matches!(b, b'u' | b'B')))
    })?;
    let t = args[i].trim();
    (!t.is_empty() && !t.starts_with('-') && ext_str(Path::new(t)) == "py").then_some((t, &args[i + 1..]))
}
fn is_os_unsafe(t: &str) -> bool {
    has_tok("system|popen|fork|read|write|fdopen|dup|dup2|forkpty|openpty|posix_spawn|posix_spawnp", t)
        || t.starts_with("exec") || t.starts_with("spawn")
}
pub(crate) fn python_src_is_warm_safe(src: &str) -> bool {
    let b = src.as_bytes();
    let is_id = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80;
    let (mut i, mut dot, mut os, mut imp, mut par, mut ias, mut cont, mut bi) = (0, false, 0u8, 0u8, 0u32, false, false, 0u8);
    let mut fstack: Vec<(u8, bool, bool, u32)> = Vec::new();
    let skip_str = |i: &mut usize, q: u8, tri: bool, raw: bool, is_f: bool, fs: &mut Vec<(u8, bool, bool, u32)>| {
        while *i < b.len() {
            match b[*i] {
                b'\\' if *i + 1 < b.len() => *i += 2 + usize::from(!raw && b[*i + 1] == b'\r' && b.get(*i + 2) == Some(&b'\n')),
                c @ (b'{' | b'}') if is_f && b.get(*i + 1) == Some(&c) => *i += 2,
                b'{' if is_f => { fs.push((q, tri, raw, 1)); *i += 1; return; }
                _ if tri && b[*i..].starts_with(&[q, q, q]) => { *i += 3; return; }
                c if !tri && (c == q || c == b'\n') => { *i += usize::from(c == q); return; }
                _ => *i += 1,
            }
        }
    };
    while i < b.len() {
        match b[i] {
            b'#' => { while i < b.len() && b[i] != b'\n' { i += 1; } continue; }
            b' ' | b'\t' | b'\r' => { i += 1; continue; }
            b'\\' => { (cont, i) = (true, i + 1); continue; }
            b'\n' => { if !cont && par == 0 { (imp, ias, bi) = (0, false, 0); } (cont, i) = (false, i + 1); continue; }
            _ => cont = false,
        }
        let str_kind = if is_id(b[i]) {
            let s = i;
            while i < b.len() && is_id(b[i]) { i += 1; }
            let (tok, tb) = (&src[s..i], &b[s..i]);
            let pfx = matches!(tb, [x] if matches!(x | 32, b'r' | b'u' | b'b' | b'f'))
                || matches!(tb, [x, y] if matches!((x | 32, y | 32), (b'r', b'f' | b'b') | (b'f' | b'b', b'r')));
            if pfx && matches!(b.get(i), Some(b'\'' | b'"')) {
                Some((tb.iter().any(|x| x | 32 == b'r'), tb.iter().any(|x| x | 32 == b'f')))
            } else {
                if has_tok("subprocess|multiprocessing|ctypes|pty", tok) || (os == 2 && is_os_unsafe(tok)) { return false; }
                os = u8::from(!dot && tok == "os");
                bi = match bi {
                    0 if imp == 0 && !dot && tok == "import" => 1,
                    1 if tok == "os" => 2,
                    2 if tok == "as" => return false,
                    1 | 2 => 1 + u8::from(tok == "os"),
                    _ => 0,
                };
                match imp {
                    0 if !dot && tok == "from" => imp = 1,
                    1 if tok == "os" => imp = 2,
                    2 if tok == "import" => (imp, ias) = (3, false),
                    3 if tok == "as" => ias = true,
                    3 if !ias && is_os_unsafe(tok) => return false,
                    3 => ias = false,
                    _ => (imp, ias) = (0, false),
                }
                dot = false;
                continue;
            }
        } else { matches!(b[i], b'\'' | b'"').then_some((false, false)) };
        if let Some((raw, is_f)) = str_kind {
            let (q, tri) = (b[i], b.get(i + 1) == Some(&b[i]) && b.get(i + 2) == Some(&b[i]));
            i += if tri { 3 } else { 1 };
            skip_str(&mut i, q, tri, raw, is_f, &mut fstack);
            (dot, os, bi) = (false, 0, 0);
            continue;
        }
        let c = b[i];
        i += 1;
        if c == b'.' { os = u8::from(os == 1) * 2; if imp == 1 || imp == 2 { imp = 0; } dot = true; continue; }
        (dot, os) = (false, 0);
        match c {
            b'{' if !fstack.is_empty() => { fstack.last_mut().unwrap().3 += 1; bi = 0; }
            b'}' if !fstack.is_empty() => {
                fstack.last_mut().unwrap().3 -= 1;
                if fstack.last().unwrap().3 == 0 { let (q, tri, raw, _) = fstack.pop().unwrap(); skip_str(&mut i, q, tri, raw, true, &mut fstack); }
                bi = 0;
            }
            b',' if bi > 0 => bi = 1,
            b'(' | b')' if imp == 3 => par = if c == b'(' { par + 1 } else { par.saturating_sub(1) },
            b'*' if imp == 3 => return false,
            b';' => (imp, par, ias, bi) = (0, 0, false, 0),
            _ => { bi = 0; if imp < 3 { imp = 0; } }
        }
    }
    true
}
pub(crate) fn shell_script_target<'a>(command: &str, args: &'a [String]) -> Option<&'a str> {
    let ok = Path::new(command.trim()).file_name().is_some_and(|n| n == "sh");
    let t = (ok && args.len() == 1).then(|| args[0].trim())?;
    (!t.is_empty() && !t.starts_with('-') && !t.contains(['\n', '\r']) && ext_str(Path::new(t)) == "sh").then_some(t)
}
fn param_exp_is_posix(b: &[u8], start: usize) -> bool {
    let mut j = start + 2;
    let has_len = b.get(j) == Some(&b'#');
    if has_len { j += 1; }
    let Some(&c) = b.get(j) else { return false };
    if c.is_ascii_alphabetic() || c == b'_' {
        let s = j;
        while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') { j += 1; }
        if b[s..j].starts_with(b"BASH_") { return false; }
    } else if matches!(c, b'1'..=b'9' | b'@' | b'*' | b'?' | b'-' | b'#') {
        j += 1;
    } else { return false; }
    if has_len { return b.get(j) == Some(&b'}'); }
    match b.get(j) {
        Some(b'}' | b'-' | b'=' | b'?' | b'+' | b'%' | b'#') => true,
        Some(b':') => matches!(b.get(j + 1), Some(b'-' | b'=' | b'?' | b'+')),
        _ => false,
    }
}
pub(crate) fn shell_src_is_warm_safe(src: &str) -> bool {
    const BAD_PFX: &str = "[[|((|<<<|<(|>(|${0|BASH_|/dev/fd/|>&3|>&4|<&3|<&4|3>|4>|3<|4<|+=|=(|$'|{..";
    const BAD_KW: &str = "exec|trap|eval|kill|return|source|declare|typeset|shopt|function|coproc|disown|jobs|fg|bg|suspend|wait|pipefail|mapfile|readarray|builtin";
    const CMD_PFX: &str = "if|then|else|elif|while|until|do|time|command";
    if let Some(sb) = src.lines().next().and_then(|l| l.strip_prefix("#!")) {
        let ts: Vec<&str> = sb.split_whitespace().collect();
        let ok = match ts.as_slice() {
            [p] => *p == "/bin/sh" || *p == "/usr/bin/sh",
            [e, a] => (*e == "/usr/bin/env" || *e == "/bin/env") && *a == "sh",
            _ => false,
        };
        if !ok { return false; }
    }
    let (b, mut i, mut q, mut cmd_pos, mut in_assign, mut cur_cmd) = (src.as_bytes(), 0, 0u8, true, false, 0u8);
    let bad_v = |j: usize| (b[j] == b'$' && matches!(b.get(j + 1), Some(b'$' | b'0'))) || b[j..].starts_with(b"${0") || b[j..].starts_with(b"BASH_");
    while i < b.len() {
        let c = b[i];
        match (q, c) {
            (b'\'', b'\'') => { q = 0; i += 1; }
            (b'\'', _) => i += 1,
            (b'"', b'\\') if i + 1 < b.len() => i += 2,
            (b'"', b'"') => { q = 0; i += 1; }
            (b'"', b'`') => return false,
            (b'"', b'$') if b.get(i + 1) == Some(&b'(') => return false,
            (b'"', b'$') if b.get(i + 1) == Some(&b'{') => {
                if !param_exp_is_posix(b, i) { return false; }
                i += 2;
            }
            (b'"', _) if bad_v(i) => return false,
            (b'"', _) => i += 1,
            (0, b'\\') => return false,
            (0, b'#') if i == 0 || matches!(b[i - 1], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b'(' | b')') => {
                while i < b.len() && b[i] != b'\n' { i += 1; }
            }
            (0, b' ' | b'\t' | b'\r') => { in_assign = false; i += 1; }
            (0, b'\n' | b';' | b'|' | b'(' | b')') => { cmd_pos = true; in_assign = false; cur_cmd = 0; i += 1; }
            (0, b'&') if b.get(i + 1) == Some(&b'&') => { cmd_pos = true; in_assign = false; cur_cmd = 0; i += 2; }
            (0, b'&') if matches!(i.checked_sub(1).and_then(|j| b.get(j)), Some(b'>' | b'<')) => {
                if b[i + 1..].iter().find(|x| !matches!(x, b' ' | b'\t')).is_some_and(|x| matches!(x, b'3' | b'4')) { return false; }
                i += 1;
            }
            (0, b'&') => return false,
            (0, b'\'' | b'"') => {
                if (cur_cmd == 1 && b.get(i + 1) == Some(&b'-')) || (cur_cmd == 2 && b[i + 1..].starts_with(b"-v")) { return false; }
                if !in_assign { cmd_pos = false; cur_cmd = 0; }
                q = c;
                i += 1;
            }
            (0, b'.') if cmd_pos && !in_assign && matches!(b.get(i + 1), Some(b' ' | b'\t')) => return false,
            (0, b'{') if i == 0 || b[i - 1] != b'$' => {
                let end = b[i + 1..].iter().position(|x| matches!(x, b'}' | b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&'));
                if end.is_some_and(|e| b[i + 1 + e] == b'}' && b[i + 1..i + 1 + e].windows(2).any(|w| w == b"..")) { return false; }
                if cmd_pos && !in_assign && matches!(b.get(i + 1), Some(b' ' | b'\t' | b'\n')) { cmd_pos = true; }
                else if !in_assign { cmd_pos = false; cur_cmd = 0; }
                i += 1;
            }
            (0, b'$') if b.get(i + 1) == Some(&b'{') => {
                if !param_exp_is_posix(b, i) { return false; }
                if !in_assign { cmd_pos = false; cur_cmd = 0; }
                i += 2;
            }
            (0, _) if bad_v(i) || BAD_PFX.split('|').any(|p| b[i..].starts_with(p.as_bytes())) => return false,
            (0, b'-') if cur_cmd != 0 && matches!(i.checked_sub(1).and_then(|j| b.get(j)), Some(b' ' | b'\t')) => {
                let s = i;
                while i < b.len() && !matches!(b[i], b' ' | b'\t' | b'\n' | b'\r' | b';' | b'|' | b'&' | b'(' | b')') { i += 1; }
                let flag = &src[s..i];
                if flag == "--" { cur_cmd = 0; }
                else if (cur_cmd == 1 && flag != "-r") || (cur_cmd == 2 && flag.starts_with("-v")) { return false; }
            }
            (0, _) if c.is_ascii_alphabetic() || c == b'_' => {
                let s = i;
                while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') { i += 1; }
                let tok = &src[s..i];
                if has_tok(BAD_KW, tok) || tok.ends_with("pipefail") { return false; }
                if cmd_pos && !in_assign {
                    if b.get(i) == Some(&b'=') { in_assign = true; }
                    else if tok == "read" { cmd_pos = false; cur_cmd = 1; }
                    else if tok == "printf" { cmd_pos = false; cur_cmd = 2; }
                    else if !has_tok(CMD_PFX, tok) { cmd_pos = false; cur_cmd = 0; }
                } else if !in_assign { cur_cmd = 0; }
            }
            (0, b'!') if cmd_pos && !in_assign && matches!(b.get(i + 1), Some(b' ' | b'\t')) => i += 1,
            _ => {
                if !in_assign && !matches!(c, b'<' | b'>') { cmd_pos = false; cur_cmd = 0; }
                i += 1;
            }
        }
    }
    q == 0
}
static WARM_SAFE_CACHE: OnceLock<Mutex<HashMap<PathBuf, (StatStamp, bool)>>> = OnceLock::new();
fn script_warm_safe_meta(cwd: &Path, target: &str, check: fn(&str) -> bool) -> Option<fs::Metadata> {
    let path = cwd.join(target);
    let lock = || WARM_SAFE_CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    let meta = fs::metadata(&path).ok()?;
    if let Some(cur) = tools::stat_stamp(&meta) {
        if let Some(&(_, ok)) = lock().get(&path).filter(|&&(st, _)| st == cur) { return ok.then_some(meta); }
    }
    let mut f = fs::File::open(&path).ok()?;
    let mut bytes = Vec::new();
    let pre = f.metadata().ok().as_ref().and_then(tools::stat_stamp);
    std::io::Read::read_to_end(&mut f, &mut bytes).ok()?;
    let safe = std::str::from_utf8(&bytes).is_ok_and(check);
    let mut g = lock();
    match pre.filter(|s| f.metadata().ok().as_ref().and_then(tools::stat_stamp) == Some(*s)) {
        Some(st) => {
            if g.len() >= 256 && !g.contains_key(&path) { g.clear(); }
            g.insert(path, (st, safe));
        }
        None => { g.remove(&path); }
    }
    safe.then_some(meta)
}
pub(crate) fn ext_script_target<'a>(source: &'a Path, command: &'a str, args: &'a [String]) -> &'a Path {
    if let Some(s) = crate::hooks::interpreter_script(command, args) { return Path::new(s); }
    if is_script_ext(source) && args.last().is_some_and(|a| Path::new(a) == source) { return source; }
    Path::new(command)
}
pub(crate) type WarmTarget<'a> = (WorkerKind, &'a Path, Option<&'a [String]>, Option<fs::Metadata>);
pub(crate) fn resolve_warm_worker<'a>(
    proto: &ToolProtocol, command: &'a str, args: &'a [String], source: &'a Path, cwd: &Path,
    payload_len: usize, is_tool: bool,
) -> Option<WarmTarget<'a>> {
    use ToolProtocol::*;
    let tgt = || ext_script_target(source, command, args);
    match proto {
        Python => Some((WorkerKind::Python, tgt(), None, None)),
        PythonScript => {
            let (p, argv) = python_script_target(command, args)?;
            let meta = script_warm_safe_meta(cwd, p, python_src_is_warm_safe)?;
            let k = if command == "python3" { WorkerKind::Python } else { WorkerKind::PythonBin(command.into()) };
            Some((k, Path::new(p), Some(argv), Some(meta)))
        }
        #[cfg(unix)]
        ShellScript if is_tool => {
            let p = (payload_len <= 32 * 1024).then(|| shell_script_target(command, args)).flatten()?;
            let meta = script_warm_safe_meta(cwd, p, shell_src_is_warm_safe)?;
            Some((WorkerKind::Shell, Path::new(p), None, Some(meta)))
        }
        Node => Some((WorkerKind::Node, tgt(), None, None)),
        Ndjson => Some((WorkerKind::Ndjson(command.into(), args.to_vec()), source, None, None)),
        Mcp if is_tool => Some((WorkerKind::Mcp(command.into(), args.to_vec()), source, None, None)),
        _ => { let _ = payload_len; None }
    }
}
#[cfg(not(unix))]
fn resolve_nonexec_local_script(_: &Path, _: &str) -> Option<(String, Vec<String>)> { None }
#[cfg(unix)]
fn resolve_nonexec_local_script(root: &Path, command: &str) -> Option<(String, Vec<String>)> {
    let abs = command.contains('/').then(|| tools::resolve(root, command).ok()).flatten()?;
    if !fs::metadata(&abs).ok().is_some_and(|m| m.is_file() && !is_exec(&m)) { return None; }
    let mut head = [0u8; 256];
    let n = std::io::Read::read(&mut fs::File::open(&abs).ok()?, &mut head).ok()?;
    let first = head[..n].split(|&b| b == b'\n').next().unwrap_or(&head[..n]);
    let first = first.strip_suffix(b"\r").unwrap_or(first);
    if let Some(rest) = std::str::from_utf8(first).ok().and_then(|s| s.strip_prefix("#!")) {
        let mut ts = rest.split_whitespace();
        let mut p0 = ts.next()?;
        if Path::new(p0).file_name().is_some_and(|f| f == "env") { p0 = ts.next()?; if p0 == "-S" { p0 = ts.next()?; } }
        return Some((p0.into(), ts.map(str::to_string).collect()));
    }
    Some((script_interp_cmd(ext_str(&abs))?, Vec::new()))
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
    pub(crate) isolate: bool,
}
impl ExternalTool {
    pub(crate) fn script_target(&self) -> &Path { ext_script_target(&self.source_path, &self.command, &self.args) }
    pub(crate) fn command_line(&self) -> String {
        let q = |a: &str| crate::doctor::shell_quote(Path::new(a));
        let join = || std::iter::once(&self.command).chain(&self.args).map(|a| q(a)).collect::<Vec<_>>().join(" ");
        let tq = || crate::doctor::shell_quote(self.script_target());
        match self.protocol {
            ToolProtocol::Python => format!("python3 -c '{PY_ONESHOT_SHIM}' {}", tq()),
            ToolProtocol::Node => format!("node -e '{NODE_ONESHOT_SHIM}' {}", tq()),
            ToolProtocol::Mcp => format!("openmax --mcp-call -- {}", join()),
            _ => join(),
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
    #[cfg(test)] external: Vec<ToolSpec>,
    #[cfg(test)] tools_omitted: usize,
    #[cfg(test)] pub(crate) broken: Vec<(PathBuf, String)>,
    project_root: PathBuf,
    built: Arc<BuiltExtCache>,
}
pub(crate) type WatchList = Vec<(PathBuf, Option<(StatStamp, u32)>)>;
fn is_nf(e: &std::io::Error) -> bool { e.kind() == std::io::ErrorKind::NotFound }
fn meta_mode(m: &fs::Metadata) -> u32 {
    #[cfg(unix)] { use std::os::unix::fs::PermissionsExt; m.permissions().mode() }
    #[cfg(not(unix))] { let _ = m; 0 }
}
pub(crate) fn watch_push(path: &Path, is_dir: bool, watched: &mut WatchList, ok: &mut bool) {
    match fs::metadata(path) {
        Ok(m) => match if is_dir { tools::stat_stamp_any(&m) } else { tools::stat_stamp(&m) } {
            Some(st) => watched.push((path.to_path_buf(), Some((st, meta_mode(&m))))),
            None => *ok = false,
        },
        Err(e) if is_nf(&e) => watched.push((path.to_path_buf(), None)),
        Err(_) => *ok = false,
    }
}
pub(crate) fn watch_valid(watched: &WatchList) -> bool {
    watched.iter().all(|(p, exp)| match (fs::metadata(p), exp) {
        (Err(e), None) => is_nf(&e),
        (Ok(m), Some((st, mode))) => meta_mode(&m) == *mode && (if m.is_dir() { tools::stat_stamp_any(&m) } else { tools::stat_stamp(&m) }) == Some(*st),
        _ => false,
    })
}
#[cfg(target_os = "linux")]
const INOTIFY_MASK: u32 = libc::IN_MODIFY | libc::IN_ATTRIB | libc::IN_CLOSE_WRITE | libc::IN_MOVED_FROM
    | libc::IN_MOVED_TO | libc::IN_CREATE | libc::IN_DELETE | libc::IN_DELETE_SELF | libc::IN_MOVE_SELF
    | libc::IN_ONLYDIR | libc::IN_DONT_FOLLOW;
#[cfg(target_os = "linux")]
struct InotifyState { fd: std::os::fd::OwnedFd, dirs: HashSet<PathBuf> }
pub(crate) struct WatchGuard {
    #[cfg(target_os = "linux")] inotify: Option<InotifyState>,
    fallback: WatchList,
    ok: bool,
}
impl WatchGuard {
    pub(crate) fn new() -> Self {
        #[cfg(target_os = "linux")]
        let inotify = {
            let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
            (fd >= 0).then(|| InotifyState { fd: unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) }, dirs: HashSet::new() })
        };
        Self { #[cfg(target_os = "linux")] inotify, fallback: Vec::new(), ok: true }
    }
    #[cfg(target_os = "linux")]
    fn add_dir(ino: &mut InotifyState, dir: &Path) -> bool {
        use std::os::{fd::AsRawFd, unix::ffi::OsStrExt};
        if ino.dirs.contains(dir) { return true; }
        let Ok(c) = std::ffi::CString::new(dir.as_os_str().as_bytes()) else { return false };
        let ok = unsafe { libc::inotify_add_watch(ino.fd.as_raw_fd(), c.as_ptr(), INOTIFY_MASK) >= 0 };
        if ok { ino.dirs.insert(dir.to_path_buf()); }
        ok
    }
    #[cfg(target_os = "linux")]
    fn try_watch_dir(&mut self, dir: &Path) -> bool {
        let Some(ino) = &mut self.inotify else { return false };
        if dir.ancestors().skip(1).take(16).any(|a| !a.as_os_str().is_empty() && fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())) {
            return false;
        }
        match fs::symlink_metadata(dir) {
            Ok(sm) if sm.is_dir() && Self::add_dir(ino, dir) => {
                if let Some(p) = dir.parent().filter(|p| !p.as_os_str().is_empty() && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())) {
                    Self::add_dir(ino, p);
                }
                true
            }
            Err(e) if is_nf(&e) => {
                for anc in dir.ancestors().skip(1).take(4).take_while(|p| !p.as_os_str().is_empty()) {
                    match fs::symlink_metadata(anc) {
                        Ok(sm) if sm.is_dir() && Self::add_dir(ino, anc) => {
                            if !fs::symlink_metadata(dir).is_err_and(|e2| is_nf(&e2)) { self.ok = false; }
                            return true;
                        }
                        Err(e2) if is_nf(&e2) => continue,
                        _ => break,
                    }
                }
                false
            }
            _ => false,
        }
    }
    pub(crate) fn watch_dir(&mut self, dir: &Path) {
        #[cfg(target_os = "linux")]
        if self.try_watch_dir(dir) { return; }
        watch_push(dir, true, &mut self.fallback, &mut self.ok);
    }
    pub(crate) fn watch_file(&mut self, path: &Path) {
        #[cfg(target_os = "linux")]
        if self.inotify.is_some() {
            if let Some(par) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
                if !self.inotify.as_ref().is_some_and(|i| i.dirs.contains(par)) { self.watch_dir(par); }
                if self.inotify.as_ref().is_some_and(|i| i.dirs.contains(par)) {
                    match fs::symlink_metadata(path) {
                        Ok(sm) if sm.is_file() && std::os::unix::fs::MetadataExt::nlink(&sm) <= 1 => return,
                        Err(e) if is_nf(&e) => return,
                        Err(_) => { self.ok = false; return; }
                        _ => {}
                    }
                } else if fs::symlink_metadata(par).is_err_and(|e| is_nf(&e)) && fs::symlink_metadata(path).is_err_and(|e| is_nf(&e)) { return; }
            }
        }
        watch_push(path, false, &mut self.fallback, &mut self.ok);
    }
    pub(crate) fn is_cacheable(&self) -> bool { self.ok }
    pub(crate) fn is_clean(&self) -> bool {
        if !self.ok { return false; }
        #[cfg(target_os = "linux")]
        if let Some(ino) = &self.inotify {
            let mut buf = [0u8; 512];
            loop {
                let n = unsafe { libc::read(std::os::fd::AsRawFd::as_raw_fd(&ino.fd), buf.as_mut_ptr().cast(), buf.len()) };
                if n >= 0 { return false; }
                match std::io::Error::last_os_error().raw_os_error() {
                    Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => break,
                    Some(libc::EINTR) => continue,
                    _ => return false,
                }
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
type ToolIndex = (Vec<ToolSpec>, Arc<Value>, Arc<str>, Arc<HashMap<String, usize>>);
fn build_tool_index(mut external: Vec<ToolSpec>) -> ToolIndex {
    let mut tools_list = builtin_specs();
    external.retain(|t| !tools::TOOL_NAMES.contains(&t.name.as_str()));
    external.sort_by(|a, b| a.name.cmp(&b.name));
    tools_list.extend(external);
    let schemas = with_builtins(tools_list.iter().filter(|s| !matches!(s.kind, ToolKind::Builtin)).map(schema_entry));
    let schemas_wire: Arc<str> = schemas.to_string().into();
    let by_name = Arc::new(tools_list.iter().enumerate().map(|(i, s)| (s.name.clone(), i)).collect());
    (tools_list, Arc::new(schemas), schemas_wire, by_name)
}
static EXT_SNAP_CACHE: WatchCache<(PathBuf, PathBuf), ExtensionSnapshot> = WatchCache::new(8);
pub(crate) fn capture_extensions(data: &Path, root: &Path) -> ExtensionSnapshot {
    let ckey = (root.to_path_buf(), data.to_path_buf());
    let cur_img = tools::IMAGE_INPUT.load(Ordering::Relaxed);
    if let Some(snap) = EXT_SNAP_CACHE.get_if(&ckey, |s| s.built.image_input == cur_img) { return snap; }
    let (mut guard, mut h, mut read_paths) = (WatchGuard::new(), DefaultHasher::new(), HashMap::new());
    let (mut broken_at, mut ext_map) = (Vec::new(), HashMap::<String, (usize, ToolSpec)>::new());
    for (di, dir) in external_tool_dirs(data, root).into_iter().enumerate() {
        dir.hash(&mut h);
        guard.watch_dir(&dir);
        for path in crate::doctor::sorted_dir_entries(&dir) {
            if !is_tool_candidate(&path) { continue; }
            guard.watch_file(&path);
            let script = is_script_ext(&path);
            let rank = di * 3 + match ext_str(&path) { "toml" => 2, "json" => 1, _ => 0 };
            let bytes = match fs::read(&path) {
                Ok(b) => Some(b),
                Err(e) => {
                    if !script && !is_nf(&e) { broken_at.push((path.clone(), format!("unreadable: {e}"), rank, None)); }
                    None
                }
            };
            if script && bytes.as_deref().is_some_and(is_unmarked_script) { continue; }
            (&path, &bytes).hash(&mut h);
            let Some(bytes) = bytes else { continue };
            read_paths.insert(path.clone(), hash_val(&bytes));
            let Ok(text) = std::str::from_utf8(&bytes) else {
                broken_at.push((path, "not valid UTF-8".into(), rank, None));
                continue;
            };
            match parse_tool_source(&path, text) {
                Ok(s) if ext_map.get(&s.name).is_none_or(|(r, _)| rank >= *r) => { ext_map.insert(s.name.clone(), (rank, s)); }
                Ok(_) => {}
                Err(r) => broken_at.push((path.clone(), r, rank, manifest_name_hint(text))),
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
                } else {
                    reason.push_str(&format!("; a higher-precedence definition of '{name}' is active and callable"));
                }
            }
            broken_tools.push((path.clone(), name));
        }
        broken.push((path, reason));
    }
    let mut sk_map = HashMap::<String, SkillSpec>::new();
    let mut shadowed_skills: Vec<(String, Vec<PathBuf>, PathBuf, bool)> = Vec::new();
    for dir in skills::skill_dirs(data, root) {
        dir.hash(&mut h);
        guard.watch_dir(&dir);
        for sub in crate::doctor::sorted_dir_entries(&dir) {
            if !sub.is_dir() { continue; }
            guard.watch_dir(&sub);
            let path = sub.join("SKILL.md");
            guard.watch_file(&path);
            if !path.is_file() { continue; }
            let bytes = fs::read(&path).ok();
            (&path, &bytes).hash(&mut h);
            let Some(bytes) = bytes else { continue };
            read_paths.insert(path.clone(), hash_val(&bytes));
            let Ok(text) = std::str::from_utf8(&bytes) else {
                broken.push((path, "not valid UTF-8".into()));
                continue;
            };
            match skills::parse_skill_source(&path, text) {
                Ok(spec) => {
                    let name = spec.name.clone();
                    let win = spec.path.clone();
                    if let Some(prev) = sk_map.insert(name.clone(), spec) {
                        if prev.path.starts_with(&dir) {
                            match shadowed_skills.iter_mut().find(|(n, ..)| *n == name) {
                                Some((_, disp, cur, _)) => disp.push(std::mem::replace(cur, win)),
                                None => shadowed_skills.push((name, vec![prev.path], win, false)),
                            }
                        } else {
                            shadowed_skills.retain(|(n, ..)| *n != name);
                        }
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
    let (tools_list, schemas, schemas_wire, by_name) = build_tool_index(external);
    let built = Arc::new(BuiltExtCache {
        tools: tools_list, skills, schemas, schemas_wire, by_name, read_paths, broken, broken_tools,
        shadowed_skills, fingerprint, tools_omitted, skills_omitted, image_input: cur_img,
    });
    let snap = ExtensionSnapshot {
        fingerprint, #[cfg(test)] external: test_ext, #[cfg(test)] tools_omitted, #[cfg(test)] broken: test_broken,
        project_root: root.to_path_buf(), built,
    };
    EXT_SNAP_CACHE.insert(ckey, guard, snap.clone());
    snap
}
#[cfg(test)]
fn extensions_fingerprint(data_dir: &Path, project_root: &Path) -> u64 { capture_extensions(data_dir, project_root).fingerprint }
impl Registry {
    pub fn build(data_dir: &Path, project_root: &Path) -> Self { Self::from_snapshot(capture_extensions(data_dir, project_root)) }
    fn from_parts(tools: Vec<ToolSpec>, skills: Vec<SkillSpec>, schemas: Arc<Value>, schemas_wire: Arc<str>, by_name: Arc<HashMap<String, usize>>) -> Self {
        Self {
            tools, skills, skills_omitted: 0, tools_omitted: 0, ext_fingerprint: 0, broken: Vec::new(),
            read_paths: None, broken_tools: Vec::new(), shadowed_skills: Vec::new(), memory_files: None,
            memory_section: None, memory_lines: Vec::new(), frozen_memory_rows: None,
            prompt_index: Arc::default(), memory_scanned: false, schemas, schemas_wire, by_name,
            background: tools::SessionBackground::default(),
        }
    }
    pub(crate) fn from_snapshot(s: ExtensionSnapshot) -> Self {
        let b = &s.built;
        let mut r = Self::from_parts(b.tools.clone(), b.skills.clone(), b.schemas.clone(), b.schemas_wire.clone(), b.by_name.clone());
        r.skills_omitted = b.skills_omitted;
        r.tools_omitted = b.tools_omitted;
        r.ext_fingerprint = b.fingerprint;
        r.broken = b.broken.clone();
        r.read_paths = Some(b.read_paths.clone());
        r.broken_tools = b.broken_tools.clone();
        r.shadowed_skills = b.shadowed_skills.clone();
        r.scan_memory(&s.project_root);
        r.frozen_memory_rows = Some(r.memory_section.as_ref().map_or_else(Vec::new, |(_, rows)| rows.clone()));
        r
    }
    pub(crate) fn scan_memory(&mut self, project_root: &Path) {
        self.memory_scanned = true;
        if fs::symlink_metadata(project_root.join(crate::memory::MEMORY_DIR)).is_err() {
            self.memory_files = Some(Vec::new());
            self.memory_section = None;
            self.memory_lines.clear();
            return;
        }
        let mem = crate::memory::freeze_snapshot(project_root, crate::memory::unix_now());
        self.memory_files = Some(mem.identities);
        self.memory_section = mem.section;
        self.memory_lines = mem.lines;
    }
    pub fn keep_prompt_of(&mut self, sent: &Registry) {
        self.schemas = sent.schemas.clone();
        self.schemas_wire = sent.schemas_wire.clone();
        self.prompt_index = sent.prompt_index.clone();
        self.frozen_memory_rows = sent.frozen_memory_rows.clone();
        *self.background.detached.get_mut().unwrap_or_else(|e| e.into_inner()) = execution::track_detached(&sent.background.detached, &[]);
    }
    pub fn builtin_only() -> Self { Self::assemble(Vec::new(), Vec::new()) }
    pub(crate) fn assemble(external: Vec<ToolSpec>, skills: Vec<SkillSpec>) -> Self {
        let (tools_list, schemas, schemas_wire, by_name) = build_tool_index(external);
        Self::from_parts(tools_list, skills, schemas, schemas_wire, by_name)
    }
    pub fn get(&self, name: &str) -> Option<&ToolSpec> { self.by_name.get(name).map(|&i| &self.tools[i]) }
    pub fn is_mutating(&self, name: &str) -> bool { self.get(name).is_some_and(|s| s.mutating) }
    pub fn tool_names(&self) -> Vec<String> { self.tools.iter().map(|s| s.name.clone()).collect() }
    pub fn tool_schemas_json(&self) -> &Value { &self.schemas }
    pub fn tool_schemas_wire(&self) -> &str { &self.schemas_wire }
    #[cfg(test)] pub(crate) fn schemas_wire_arc(&self) -> Arc<str> { self.schemas_wire.clone() }
    pub(crate) fn schemas_wire_for(&self, images: bool) -> Arc<str> {
        let e = |t: &str| format!("\"description\":{}", Value::from(t));
        let (a, b) = (tools::READ_FILE_DESCRIPTION, tools::READ_FILE_IMAGE_DESCRIPTION);
        let (from, to) = if images { (e(a), e(b)) } else { (e(b), e(a)) };
        if self.schemas_wire.contains(&from) { self.schemas_wire.replacen(&from, &to, 1).into() } else { self.schemas_wire.clone() }
    }
    pub async fn execute(&self, name: &str, args: &Value, data_dir: &Path, root: &Path, caps: tools::OutputCaps, cancel: Arc<CancelToken>) -> ToolOutcome {
        match self.get(name).map(|s| s.kind.clone()) {
            Some(ToolKind::Builtin) => tools::execute_in_session(name, args, data_dir, root, caps, cancel, &self.background).await,
            Some(ToolKind::External(mut t)) => {
                if t.protocol == ToolProtocol::Oneshot {
                    if let Some((interp, mut pfx)) = resolve_nonexec_local_script(root, &t.command) {
                        pfx.push(t.command);
                        pfx.extend(t.args);
                        t.command = interp;
                        t.args = pfx;
                        t.protocol = resolve_ext_protocol("", false, &t.command, &t.args, None, t.isolate);
                    }
                }
                let plen = if t.protocol == ToolProtocol::ShellScript { args.to_string().len() } else { 0 };
                if let Some((k, tgt, argv, meta)) = resolve_warm_worker(&t.protocol, &t.command, &t.args, &t.source_path, root, plen, true) {
                    if let Ok(res) = worker::call_tool(k, name, tgt, &t.source_sha256, args, &t.env, data_dir, root, t.timeout_secs, caps, cancel.clone(), argv, meta.as_ref()).await {
                        return res;
                    }
                }
                spawn_external(name, &t, args, data_dir, root, caps, cancel, &self.background.noted).await
            }
            None => self.unknown_tool_error(name, root),
        }
    }
    fn unknown_tool_error(&self, name: &str, root: &Path) -> ToolOutcome {
        let matched = self.broken_tools.iter().rev().find(|(_, o)| o == name)
            .and_then(|(p, _)| self.broken.iter().find(|(bp, _)| bp == p))
            .or_else(|| self.broken.iter().find(|(p, _)| {
                p.file_stem().is_some_and(|s| s == name)
                    || (p.file_name().is_some_and(|f| f == "SKILL.md") && p.parent().and_then(|d| d.file_name()).is_some_and(|d| d == name))
            }));
        let names = self.tool_names().join(", ");
        match matched {
            Some((p, r)) => {
                let d = p.strip_prefix(root).unwrap_or(p).display();
                ToolOutcome::err(format!("unknown tool: {name}; {d} exists but did NOT load: {r}. Fix the file and verify with bash: openmax --check. The available tools are {names}"))
            }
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
    #[serde(default)] pub source_sha256: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub mutating: bool,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default)] pub env: Vec<String>,
    pub timeout_secs: u64,
    pub source_path: PathBuf,
    #[serde(default)] pub(crate) protocol: ToolProtocol,
    #[serde(default)] pub(crate) isolate: bool,
}
impl Registry {
    pub fn to_manifest(&self) -> RegistryManifest {
        let external_tools = self.tools.iter().filter_map(|s| match &s.kind {
            ToolKind::Builtin => None,
            ToolKind::External(t) => Some(ExternalToolManifest {
                source_sha256: t.source_sha256.clone(), name: s.name.clone(), description: s.description.clone(), parameters: s.parameters.clone(),
                mutating: s.mutating, command: t.command.clone(), args: t.args.clone(), env: t.env.clone(), timeout_secs: t.timeout_secs,
                source_path: t.source_path.clone(), protocol: t.protocol.clone(), isolate: t.isolate,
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
            kind: ToolKind::External(ExternalTool { source_sha256: t.source_sha256, example: None, command: t.command, args: t.args, env: t.env, timeout_secs: t.timeout_secs, source_path: t.source_path, protocol: t.protocol, isolate: t.isolate }),
        }).collect();
        let mut r = Self::assemble(ext, m.skills);
        r.ext_fingerprint = m.ext_fingerprint;
        r.tools_omitted = m.tools_omitted;
        r.memory_files = m.memory_files;
        r.frozen_memory_rows = m.memory_rows;
        r.read_paths = m.read_files.map(|f| f.into_iter().collect());
        r.schemas = Arc::new(with_builtins(m.frozen_tools.into_iter().filter(|e| !tools::TOOL_NAMES.contains(&entry_name(e)))));
        r.schemas_wire = r.schemas.to_string().into();
        r.prompt_index = Arc::new(m.prompt_index);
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
pub(crate) fn is_tool_manifest(p: &Path) -> bool { matches!(ext_str(p), "toml" | "json") }
pub(crate) fn is_script_ext(p: &Path) -> bool { matches!(ext_str(p), "py" | "sh" | "bash" | "js" | "mjs") }
pub(crate) fn is_tool_candidate(p: &Path) -> bool { is_tool_manifest(p) || is_script_ext(p) }
fn quote_step(q: &mut u8, esc: &mut bool, b: u8) -> bool {
    if *q == 0 { return false; }
    if *esc { *esc = false; }
    else if b == b'\\' { *esc = true; }
    else if b == *q { *q = 0; }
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
    let mut buf = String::new();
    let (mut depth, mut started, mut q, mut esc) = (0i32, false, 0u8, false);
    let rest = lines[idx + 1..].iter().take(64).map_while(|l| l.trim_start().strip_prefix(pref).map(str::trim));
    for chunk in std::iter::once(first).chain(rest) {
        buf.push('\n');
        for c in chunk.chars() {
            buf.push(c);
            if quote_step(&mut q, &mut esc, if c.is_ascii() { c as u8 } else { 0 }) { continue; }
            match c {
                '"' => q = b'"',
                '{' => { depth += 1; started = true; }
                '}' => depth -= 1,
                _ => {}
            }
            if started && depth == 0 { return Ok(Some(buf.trim().into())); }
        }
    }
    Err("unclosed @openmax JSON header".into())
}
pub(crate) fn raw_manifest_value(text: &str) -> Option<Value> {
    toml::from_str::<toml::Value>(text).ok().and_then(|v| serde_json::to_value(v).ok())
        .or_else(|| serde_json::from_str::<Value>(text).ok())
        .or_else(|| extract_openmax_header(text).ok().flatten().and_then(|h| serde_json::from_str::<Value>(&h).ok()))
}
fn manifest_name_hint(text: &str) -> Option<String> {
    raw_manifest_value(text)?.get("name")?.as_str().map(|s| s.trim().into()).filter(|s: &String| !s.is_empty())
}
pub(crate) fn external_tool_dirs(data: &Path, root: &Path) -> [PathBuf; 2] { [data.join("tools"), root.join(".openmax/tools")] }
#[cfg(test)]
pub(crate) fn parse_tool_file_from_text_for_tests(text: &str) -> Result<ToolSpec, String> { parse_tool_source(Path::new("test.toml"), text) }
fn split_top(s: &str, delim: u8) -> Vec<&str> {
    let mut out = Vec::new();
    let (mut start, mut depth, mut q, mut esc) = (0, 0i32, 0u8, false);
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
fn jtype(t: &str) -> Value { json!({"type": t}) }
fn py_type_to_schema(raw: &str) -> Value {
    let t = raw.trim().trim_matches(['"', '\'']).trim();
    let u = split_top(t, b'|');
    if u.len() > 1 { return py_type_to_schema(u.into_iter().map(str::trim).find(|p| !p.is_empty() && *p != "None").unwrap_or("str")); }
    let bare = t.rsplit_once('.').filter(|(p, _)| !p.contains('[')).map_or(t, |(_, r)| r);
    let (head, inner) = bare.split_once('[').and_then(|(h, r)| r.strip_suffix(']').map(|i| (h.trim(), Some(i.trim())))).unwrap_or((bare, None));
    match (head, inner) {
        ("Optional", Some(i)) => py_type_to_schema(i),
        ("Union", Some(i)) => py_type_to_schema(split_top(i, b',').into_iter().map(str::trim).find(|p| *p != "None").unwrap_or("str")),
        ("int", _) => jtype("integer"),
        ("float", _) => jtype("number"),
        ("bool", _) => jtype("boolean"),
        ("dict" | "Dict" | "Mapping", _) => jtype("object"),
        ("list" | "List" | "Sequence" | "Iterable" | "set" | "Set" | "tuple" | "Tuple", i) => {
            let el = i.and_then(|s| split_top(s, b',').first().copied()).map_or_else(|| jtype("string"), py_type_to_schema);
            json!({"type": "array", "items": el})
        }
        ("Literal", Some(i)) => {
            let vs: Vec<Value> = split_top(i, b',').into_iter().map(str::trim).filter(|v| !v.is_empty()).map(|v| {
                if v == "True" || v == "False" { Value::Bool(v == "True") }
                else { v.parse::<i64>().map_or_else(|_| Value::String(v.trim_matches(['"', '\'']).into()), Value::from) }
            }).collect();
            if vs.is_empty() { jtype("string") } else { json!({"enum": vs}) }
        }
        _ => jtype("string"),
    }
}
pub(crate) fn synthesize_python_run_schema(text: &str) -> Option<Value> {
    let mut pos = 0;
    let off = text.split_inclusive('\n').find_map(|line| {
        let cur = pos;
        pos += line.len();
        let l = (!line.starts_with([' ', '\t'])).then(|| line.strip_prefix("async ").unwrap_or(line))?;
        let rest = l.strip_prefix("def ")?.trim_start().strip_prefix("run")?.trim_start();
        rest.starts_with('(').then(|| cur + line.find('(').unwrap() + 1)
    })?;
    let mut buf = String::new();
    let (mut depth, mut q, mut esc, mut com) = (1i32, 0u8, false, false);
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
    let mut props = Map::new();
    let mut req = Vec::new();
    for p in split_top(&buf, b',').into_iter().map(str::trim) {
        if p.is_empty() || p == "/" || p.starts_with('*') { continue; }
        let (lhs, def) = split_pair(p, b'=');
        let (name, ann) = split_pair(lhs, b':');
        if name.is_empty() { continue; }
        let s = ann.map(py_type_to_schema).unwrap_or_else(|| match def {
            Some("True" | "False") => jtype("boolean"),
            Some(d) if d.parse::<i64>().is_ok() => jtype("integer"),
            Some(d) if d.parse::<f64>().is_ok() => jtype("number"),
            Some(d) if d.starts_with('[') => json!({"type": "array", "items": {"type": "string"}}),
            Some(d) if d.starts_with('{') => jtype("object"),
            _ => jtype("string"),
        });
        props.insert(name.into(), s);
        if def.is_none() { req.push(Value::String(name.into())); }
    }
    Some(obj_schema(props, req))
}
fn obj_schema(props: Map<String, Value>, req: Vec<Value>) -> Value {
    let mut obj = Map::from_iter([("type".into(), json!("object")), ("properties".into(), Value::Object(props))]);
    if !req.is_empty() { obj.insert("required".into(), Value::Array(req)); }
    Value::Object(obj)
}
pub(crate) fn normalize_params_shorthand(v: Value) -> Value {
    let ok_map = |m: &Map<String, Value>| !m.is_empty() && !["type", "properties", "required"].iter().any(|k| m.contains_key(*k)) && m.values().all(|x| x.is_string() || x.is_object());
    let Some(map) = v.as_object().filter(|m| ok_map(m)) else { return v };
    fn norm(s: &str) -> &str { match s { "str" => "string", "int" => "integer", "float" => "number", "bool" => "boolean", o => o } }
    let mut props = Map::new();
    let mut req = Vec::new();
    for (raw_k, val) in map {
        let (k, opt) = raw_k.strip_suffix('?').map_or((raw_k.as_str(), false), |s| (s, true));
        if !opt { req.push(Value::String(k.into())); }
        let schema = match val {
            Value::String(s) => {
                let (ty, desc) = s.split_once(": ").map_or((s.trim(), None), |(a, b)| (a.trim(), Some(b.trim())));
                let mut m = if let Some(el) = ty.strip_suffix("[]") { json!({"type": "array", "items": {"type": norm(el.trim())}}) }
                    else if ty == "array" { json!({"type": "array", "items": {"type": "string"}}) }
                    else { jtype(norm(ty)) };
                if let Some(d) = desc.filter(|d| !d.is_empty()) { m["description"] = d.into(); }
                m
            }
            other => other.clone(),
        };
        props.insert(k.into(), schema);
    }
    obj_schema(props, req)
}
const TOOL_KEYS: &str = "name|description|command|args|params|timeout_secs|mutating|env|protocol|isolate|example";
const HOOK_KEYS: &str = "event|command|args|timeout_secs|tool|tools|blocking|max_refusals|match|deny|protocol|isolate";
fn edit_dist(a: &str, b: &str) -> usize {
    let bc: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=bc.len()).collect();
    let mut cur = vec![0; bc.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        cur[0] = i + 1;
        for (j, &cb) in bc.iter().enumerate() { cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + usize::from(ca != cb)); }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[bc.len()]
}
fn normalize_event_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    let mut prev = '_';
    for c in raw.trim().chars() {
        if matches!(c, '-' | ' ') { if prev != '_' { out.push('_'); prev = '_'; } }
        else if c.is_ascii_uppercase() {
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() { out.push('_'); }
            prev = c.to_ascii_lowercase();
            out.push(prev);
        } else { out.push(c); prev = c; }
    }
    out
}
fn ext_aliases(is_hook: bool) -> [(&'static str, &'static str); 3] {
    [if is_hook { ("matcher", "match") } else { ("parameters", "params") }, ("timeout", "timeout_secs"), ("cmd", "command")]
}
pub(crate) fn normalize_ext_manifest(val: &mut Value, is_hook: bool, stem: Option<&str>) {
    let Some(obj) = val.as_object_mut() else { return };
    for (from, to) in ext_aliases(is_hook) {
        if !obj.contains_key(to) { if let Some(v) = obj.remove(from) { obj.insert(to.into(), v); } }
    }
    if let Some(s) = obj.get("args").and_then(Value::as_str).map(str::to_string) { obj.insert("args".into(), json!([s])); }
    if is_hook {
        if !obj.contains_key("tools") && obj.get("tool").is_some_and(Value::is_array) {
            if let Some(v) = obj.remove("tool") { obj.insert("tools".into(), v); }
        } else if !obj.contains_key("tool") && obj.get("tools").is_some_and(Value::is_string) {
            if let Some(v) = obj.remove("tools") { obj.insert("tools".into(), Value::Array(vec![v])); }
        }
        if let Some(ev) = obj.get("event").and_then(Value::as_str).map(normalize_event_name) { obj.insert("event".into(), ev.into()); }
    } else if !obj.contains_key("name") {
        if let Some(s) = stem.filter(|s| !s.is_empty()) { obj.insert("name".into(), s.into()); }
    }
}
pub(crate) fn parse_ext_manifest<T: serde::de::DeserializeOwned>(path: &Path, text: &str, is_hook: bool) -> Result<T, String> {
    let (ext, script, surface) = (ext_str(path), is_script_ext(path), if is_hook { "hooks" } else { "tools" });
    let jerr = |e: serde_json::Error| crate::spec::manifest_json_error(&e, surface);
    let mut val: Value = match ext {
        "json" => serde_json::from_str(text).map_err(jerr)?,
        _ if script => serde_json::from_str(&extract_openmax_header(text)?.ok_or("missing @openmax header")?).map_err(jerr)?,
        _ => serde_json::to_value(toml::from_str::<toml::Value>(text).map_err(|e| crate::spec::manifest_toml_error(&e, surface))?).map_err(|e| format!("invalid TOML: {e}"))?,
    };
    normalize_ext_manifest(&mut val, is_hook, path.file_stem().and_then(|s| s.to_str()));
    if let Some(obj) = val.as_object_mut() {
        if !is_hook && script { obj.entry("command").or_insert_with(|| "".into()); }
        let allowed = if is_hook { HOOK_KEYS } else { TOOL_KEYS };
        if let Some(k) = obj.keys().find(|k| !has_tok(allowed, k)) {
            if let Some((f, t)) = ext_aliases(is_hook).into_iter().find(|(f, t)| k == f && obj.contains_key(*t)) {
                return Err(format!("specify either {t} or {f}, not both"));
            }
            let best = (k == "desc" && !is_hook).then_some("description").or_else(|| {
                allowed.split('|').filter_map(|c| { let d = edit_dist(k, c); (d <= 2 || (d == 3 && k.len() >= 6)).then_some((d, c)) }).min_by_key(|&(d, _)| d).map(|(_, c)| c)
            });
            let hint = best.map_or(String::new(), |b| format!("; did you mean '{b}'?"));
            return Err(one_line(&format!("unknown field '{k}'{hint}; allowed keys: {}", allowed.replace('|', ", "))));
        }
    }
    serde_json::from_value(val).map_err(|e| { let m = jerr(e); if ext != "json" && !script { m.replacen("invalid JSON: ", "invalid TOML: ", 1) } else { m } })
}
pub(crate) fn resolve_ext_protocol(ext: &str, implicit_cmd: bool, cmd: &str, args: &[String], explicit: Option<ToolProtocol>, isolate: bool) -> ToolProtocol {
    use ToolProtocol::*;
    if isolate { return Oneshot; }
    let def_p = if implicit_cmd {
        match ext {
            "py" => Python,
            "js" | "mjs" => Node,
            "sh" => ShellScript,
            _ => Oneshot,
        }
    } else if python_script_target(cmd, args).is_some() {
        PythonScript
    } else if shell_script_target(cmd, args).is_some() {
        ShellScript
    } else {
        Oneshot
    };
    match explicit {
        None | Some(Oneshot) if matches!(def_p, PythonScript | ShellScript) => def_p,
        Some(p) => p,
        None => def_p,
    }
}
pub(crate) fn parse_tool_source(path: &Path, text: &str) -> Result<ToolSpec, String> {
    let sha = sha256_hex(text.as_bytes());
    let ext = ext_str(path);
    let script = is_script_ext(path);
    let file: ExternalToolFile = parse_ext_manifest(path, text, false)?;
    let name = file.name.trim().to_string();
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        let n = one_line(&name);
        return Err(format!("invalid tool name '{n}': 1-64 chars of [a-zA-Z0-9_-] required"));
    }
    let (command, args, protocol) = if script && file.command.trim().is_empty() {
        let (p, proto) = (path.display().to_string(), resolve_ext_protocol(ext, true, "", &[], file.protocol, file.isolate));
        let (c, a) = match (ext, proto == ToolProtocol::Oneshot) {
            ("py", true) => ("python3".into(), vec!["-c".into(), PY_ONESHOT_SHIM.into(), p]),
            ("js" | "mjs", true) => ("node".into(), vec!["-e".into(), NODE_ONESHOT_SHIM.into(), p]),
            _ => (script_interp_cmd(ext).unwrap_or_else(|| "/bin/sh".into()), vec![p]),
        };
        (c, a, proto)
    } else {
        let cmd = file.command.trim().to_string();
        if cmd.is_empty() { return Err("command is empty".into()); }
        let proto = resolve_ext_protocol(ext, false, &cmd, &file.args, file.protocol, file.isolate);
        (cmd, file.args, proto)
    };
    let mut description = one_line(file.description.trim());
    if description.chars().count() > MAX_EXTERNAL_DESC_CHARS {
        description = description.chars().take(MAX_EXTERNAL_DESC_CHARS).collect::<String>() + "…";
    }
    let example = if let Some(ex) = file.example {
        if let Some(p) = ex.expect_regex.as_deref() {
            regex_syntax::parse(p).map_err(|e| one_line(&format!("example.expect_regex is invalid: {e}")))?;
        }
        let args = match ex.args {
            None => json!({}),
            Some(v) if v.is_object() => v,
            Some(_) => return Err("example.args must be a table".into()),
        };
        Some(ToolExample { args, expect_regex: ex.expect_regex })
    } else { None };
    let raw_p = file.params.map(normalize_params_shorthand).or_else(|| (ext == "py").then(|| synthesize_python_run_schema(text)).flatten());
    let parameters = match raw_p {
        Some(p) if p.is_object() => {
            match p.get("type").and_then(Value::as_str) {
                Some("object") => {}
                Some(o) => return Err(format!("params.type must be \"object\", not \"{}\"", one_line(o))),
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
        None => json!({"type": "object", "properties": {}}),
    };
    if file.env.len() > MAX_ENV_NAMES {
        let n = file.env.len();
        return Err(format!("env lists {n} variables; at most {MAX_ENV_NAMES} may be declared"));
    }
    for v in &file.env {
        let bs = v.as_bytes();
        if bs.is_empty() || !(bs[0].is_ascii_alphabetic() || bs[0] == b'_') || !bs.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_') {
            let clean = one_line(v);
            return Err(format!("invalid env var name '{clean}': [A-Za-z_][A-Za-z0-9_]* required"));
        }
    }
    let ext_t = ExternalTool {
        source_sha256: sha, example, command, args, env: file.env,
        timeout_secs: file.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS), source_path: path.to_path_buf(), protocol, isolate: file.isolate,
    };
    Ok(ToolSpec { name, description, parameters, mutating: file.mutating, kind: ToolKind::External(ext_t) })
}
const JSON_SCHEMA_TYPES: [&str; 7] = ["object", "array", "string", "number", "integer", "boolean", "null"];
fn validate_subschema(schema: &Value, path: &str) -> Result<(), String> {
    let p = one_line(path);
    let Some(map) = schema.as_object() else { return Err(format!("{p} must be a table describing one parameter, not a bare value")); };
    let ts = JSON_SCHEMA_TYPES.join(", ");
    let declared = match map.get("type") {
        Some(Value::String(t)) if JSON_SCHEMA_TYPES.contains(&t.as_str()) => Some(t.as_str()),
        Some(o) => { let s = one_line(&o.to_string()); return Err(format!("{p}.type must be one of {ts}, not {s}")); }
        None if map.contains_key("enum") => None,
        None => return Err(format!("{p}.type is required: every parameter says what it holds (one of {ts}). A dotted header like [params.properties.a.b] makes this shape by accident - write [params.properties.a] with type = \"object\" and put b under its own properties table.")),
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
fn validate_properties(map: &Map<String, Value>, path: &str) -> Result<(), String> {
    let p = one_line(path);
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
            let n = n.as_str().ok_or_else(|| format!("{p}.required must list property names as strings, not {}", one_line(&n.to_string())))?;
            if !names.is_some_and(|ns| ns.contains_key(n)) {
                let c = one_line(n);
                return Err(format!("{p}.required names '{c}', which is not in {p}.properties"));
            }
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
    let capture = CaptureSpec { head_bytes: 0, tail_bytes: caps.command_bytes, spill_dir: Some(data_dir.join("cmd-logs")), spill_bytes_per_stream: 16 * 1024 * 1024, redraws: false };
    let env = image_dir.path().map(|d| vec![(tools::IMAGE_DIR_ENV.into(), d.to_path_buf().into_os_string())]).unwrap_or_default();
    let request = ProcessRequest {
        program: tool.command.clone().into(), args: tool.args.iter().cloned().map(Into::into).collect(),
        cwd: root.to_path_buf(), stdin: StdinMode::json_line(args), timeout: execution::timeout_secs(tool.timeout_secs),
        idle_watch: IdleWatch::Off, capture, env_allowlist: Some(tool.env.clone()), self_link: false, env,
    };
    let mut attach = false;
    let mut outcome = match execution::run_process(request, cancel).await {
        Err(ProcessError::Spawn(e)) => ToolOutcome::err(format!("failed to start external tool '{name}' (command '{}', defined in {}): {e}", tool.command, tool.source_path.display())),
        Err(ProcessError::Wait(e)) => ToolOutcome::err(format!("external tool '{name}' failed: {e}")),
        Ok(o) => match &o.termination {
            Termination::Cancelled => ToolOutcome::from_killed_process(format!("external tool '{name}' cancelled by user"), &o),
            Termination::TimedOut | Termination::Stuck { .. } => {
                let (text, truncated) = tools::render_process_output(&o, caps.command_bytes);
                let msg = format!("external tool '{name}' timed out after {}s; output until the kill:\n{text}", tool.timeout_secs);
                ToolOutcome::from_process(false, msg, &o, truncated)
            }
            Termination::Exited(st) => { attach = true; tools::exited_outcome(&o, st, caps.command_bytes, background_noted, false) }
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

    #[test]
    fn h1_shell_warm_guard_blocks_bashisms_and_scanner_bypasses() {
        assert_eq!(shell_script_target("/bin/sh", &["a.sh".into()]), Some("a.sh"));
        assert_eq!(shell_script_target("sh", &["scripts/a.sh".into()]), Some("scripts/a.sh"));
        for (cmd, arg) in [
            ("bash", "a.sh"), ("/bin/bash", "a.sh"), ("/bin/sh", "a.bash"),
            ("bash", "a.bash"), ("/bin/sh", "a\nb.sh"), ("/bin/sh", "a\rb.sh"),
        ] {
            assert_eq!(shell_script_target(cmd, &[arg.into()]), None, "must reject ({cmd}, {arg})");
        }
        assert_eq!(resolve_ext_protocol("bash", true, "", &[], None, false), ToolProtocol::Oneshot);
        assert_eq!(resolve_ext_protocol("sh", true, "", &[], None, false), ToolProtocol::ShellScript);
        assert_eq!(resolve_ext_protocol("py", false, "/bin/echo", &["hi".into()], None, false), ToolProtocol::Oneshot);

        for safe in [
            "#!/bin/sh\nIFS= read -r line\nprintf 'v1:%s\\n' \"${line:-ok}\"\n",
            "#!/usr/bin/env sh\nx=${#y}\necho \"$x\" 2>&1\n",
            "case \"$ev\" in *FORBID*) echo blocked; exit 1 ;; esac\n",
            "find . -name '*.sh'\n",
        ] {
            assert!(shell_src_is_warm_safe(safe), "expected warm-safe:\n{safe}");
        }
        for unsafe_src in [
            "#!/bin/bash\necho ok\n",
            "#!/usr/bin/env bash\necho ok\n",
            "#!/bin/sh -e\necho ok\n",
            "set -o pipefail\necho ok\n",
            "set -euo pipefail\necho ok\n",
            "set -opipefail\necho ok\n",
            "x=${#y}; eval 'echo pwn'\n",
            "x=${y#a}; eval 'echo pwn'\n",
            "echo hi &> out.txt\n",
            "echo \"$(sleep 1 &)\"\n",
            "echo \"`sleep 1 &`\"\n",
            "\\eval \"echo pwn\"\n",
            "\\exec /bin/true\n",
            "t\\rap 'echo x' EXIT\n",
            ". ./helper.sh\n",
            "\t. ./helper.sh\n",
            "echo ok; . ./helper.sh\n",
            "FOO=1 . ./helper.sh\n",
            "echo ${x/a/b}\n",
            "echo \"${x/a/b}\"\n",
            "echo ${x:0:2}\n",
            "echo \"${x:0:2}\"\n",
            "echo ${x,,}\n",
            "echo \"${x,,}\"\n",
            "echo ${x^^}\n",
            "echo \"${x^^}\"\n",
            "read -p \"hi\" x\n",
            "IFS= read -t 1 x\n",
            "read -a arr\n",
            "read -n 1 x\n",
            "read -d '' x\n",
            "read -rp \"hi\" x\n",
            "mapfile -t xs\n",
            "readarray -t xs\n",
            "printf -v x '%s' hi\n",
            "printf -vx '%s' hi\n",
            "x=$'a\\nb'\n",
            "for i in {1..5}; do echo $i; done\n",
            "echo {..5}\n",
        ] {
            assert!(!shell_src_is_warm_safe(unsafe_src), "must reject:\n{unsafe_src}");
        }
    }
}
