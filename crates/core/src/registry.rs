use crate::execution::{
    self, CaptureSpec, IdleWatch, ProcessError, ProcessRequest, StdinMode, Termination,
};
use crate::shell::{has_tok, is_ident};
use crate::skills::{self, SkillSpec};
use crate::state::CancelToken;
use crate::text::{one_line, sha256_hex};
use crate::tools::{self, ToolOutcome};
use crate::util::{edit_distance, StatStamp};
use crate::worker::{self, WorkerKind};
use serde_json::{json, Map, Value};
use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::fs;
use std::hash::{Hash, Hasher};
use std::io::Read as _;
#[cfg(target_os = "linux")]
use std::os::{
    fd::{AsRawFd, FromRawFd, OwnedFd},
    unix::{ffi::OsStrExt, fs::MetadataExt},
};
#[cfg(target_os = "linux")]
use std::path::Component;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
pub const MAX_EXTERNAL_DESC_CHARS: usize = 200;
pub const MAX_EXTERNAL_PARAMS_BYTES: usize = 4_096;
pub const MAX_EXTERNAL_TOOLS: usize = 64;
pub(crate) const MIN_TIMEOUT_SECS: u64 = 1;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 300;
pub(crate) const MAX_ENV_NAMES: usize = 16;
pub(crate) const MAX_EXT_MANIFEST_BYTES: u64 = 1024 * 1024;
pub const MANIFEST_VERSION: u32 = 6;
const PY_ONESHOT_SHIM: &str = r#"import sys;sys.path[:]=[p for p in sys.path if p not in ("",".")];import ast,asyncio,inspect,io,json,os,types;p=sys.argv[1];s=sys.stdin.read();b=open(p,"rb").read();co=compile(b,p,"exec");sys.path.insert(0,os.path.dirname(os.path.abspath(p)));hf=any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name=="run" for n in ast.parse(b).body);m=types.ModuleType("_t");m.__file__=p;exec(co,m.__dict__) if hf else None;a=json.loads(s or "{}") if hf else None;fn=getattr(m,"run") if hf else None;ps=list(inspect.signature(fn).parameters.values()) if hf else [];P=inspect.Parameter;p0=ps[0] if len(ps)==1 else None;ok_d=p0 is not None and (p0.annotation in (P.empty,dict,object) or any(k in str(p0.annotation).lower() for k in ("dict","any","mapping")));as_d=p0 is not None and p0.kind in (P.POSITIONAL_ONLY,P.POSITIONAL_OR_KEYWORD) and (p0.kind==P.POSITIONAL_ONLY or (bool(a) and set(a)!={p0.name} and ok_d) or (not a and p0.default is P.empty and (p0.name in ("args","params","arguments","payload","data","input","req","request") or (p0.annotation is not P.empty and ok_d))));r=(fn(a) if as_d else fn(**a)) if hf else (setattr(sys,"argv",[p]),setattr(sys,"stdin",io.StringIO(s)),exec(co,{"__name__":"__main__","__file__":p}))[2];r=asyncio.run(r) if inspect.isawaitable(r) else r;None if r is None else print(r if isinstance(r,str) else json.dumps(r))"#;
const NODE_ONESHOT_SHIM: &str = r#"const f=require("fs"),p=require("path").resolve(process.argv[1]),u=require("url");(async()=>{const m=await import(u.pathToFileURL(p).href),fn=m.run||(m.default&&m.default.run)||(typeof m.default==="function"?m.default:null);if(typeof fn!=="function")throw new Error("run() not defined in "+p);const a=JSON.parse(f.readFileSync(0,"utf8")||"{}"),r=await fn(a);if(r!==undefined&&r!==null)console.log(typeof r==="string"?r:JSON.stringify(r));})()"#;
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ToolProtocol {
    #[default]
    Oneshot,
    Python,
    PythonScript,
    ShellScript,
    Node,
    Ndjson,
    Mcp,
}
pub(crate) fn script_interp(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "py" => "python3",
        "js" | "mjs" => "node",
        "bash" => "bash",
        "sh" => "sh",
        "rb" => "ruby",
        "pl" => "perl",
        _ => return None,
    })
}
pub(crate) fn script_interp_cmd(ext: &str) -> Option<String> {
    let ip = script_interp(ext)?;
    Some(if matches!(ip, "sh" | "bash") {
        format!("/bin/{ip}")
    } else {
        ip.into()
    })
}
pub(crate) fn ext_str(p: &Path) -> &str {
    p.extension().and_then(|e| e.to_str()).unwrap_or("")
}
pub(crate) fn name_str(p: &Path) -> Option<&str> {
    p.file_name()?.to_str()
}
pub(crate) fn stem_str(p: &Path) -> Option<&str> {
    p.file_stem()?.to_str()
}
pub(crate) fn is_exec(m: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        meta_mode(m) & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        true
    }
}
pub(crate) fn hash_val(x: impl Hash) -> u64 {
    let mut h = DefaultHasher::new();
    x.hash(&mut h);
    h.finish()
}
pub(crate) fn is_id_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}
fn skip_while(b: &[u8], i: &mut usize, p: impl Fn(u8) -> bool) {
    while b.get(*i).is_some_and(|&x| p(x)) {
        *i += 1;
    }
}
fn is_crlf(b: &[u8], i: usize) -> usize {
    usize::from(b.get(i) == Some(&b'\r') && b.get(i + 1) == Some(&b'\n'))
}
pub(crate) fn python_script_target<'a>(
    cmd: &str,
    args: &'a [String],
) -> Option<(&'a str, &'a [String])> {
    if !matches!(name_str(Path::new(cmd.trim())), Some("python3" | "python")) {
        return None;
    }
    let i = args.iter().position(|a| {
        let a = a.trim().as_bytes();
        !(a.len() >= 2 && a[0] == b'-' && a[1..].iter().all(|b| matches!(b, b'u' | b'B')))
    })?;
    let t = args[i].trim();
    (!t.is_empty() && !t.starts_with('-') && ext_str(Path::new(t)) == "py")
        .then_some((t, &args[i + 1..]))
}
fn is_os_unsafe(t: &str) -> bool {
    const BAD: &str = "system|popen|fork|read|write|fdopen|dup|dup2|forkpty|openpty|posix_spawn|posix_spawnp|_exit|kill|killpg|abort|close|closerange|umask|setsid|setpgid";
    has_tok(BAD, t) || t.starts_with("exec") || t.starts_with("spawn")
}
fn skip_py_str(
    b: &[u8],
    i: &mut usize,
    (q, tri, raw, is_f): (u8, bool, bool, bool),
    fs: &mut Vec<(u8, bool, bool, u32)>,
) {
    while *i < b.len() {
        match b[*i] {
            b'\\' if *i + 1 < b.len() => *i += 2 + usize::from(!raw) * is_crlf(b, *i + 1),
            c @ (b'{' | b'}') if is_f && b.get(*i + 1) == Some(&c) => *i += 2,
            b'{' if is_f => {
                fs.push((q, tri, raw, 1));
                *i += 1;
                return;
            }
            _ if tri && b[*i..].starts_with(&[q, q, q]) => {
                *i += 3;
                return;
            }
            c if !tri && (c == q || c == b'\n') => {
                *i += usize::from(c == q);
                return;
            }
            _ => *i += 1,
        }
    }
}
pub(crate) fn python_src_is_warm_safe(src: &str) -> bool {
    let (b, id) = (src.as_bytes(), |c: u8| is_id_byte(c) || c >= 0x80);
    let (mut i, mut dot, mut os, mut imp, mut par, mut ias, mut cont, mut bi) =
        (0, false, 0u8, 0u8, 0u32, false, false, 0u8);
    let mut fs = vec![];
    while i < b.len() {
        let c = b[i];
        if c == b'#' {
            skip_while(b, &mut i, |x| x != b'\n');
            continue;
        }
        if b" \t\r\\\n".contains(&c) {
            if c == b'\n' && !cont && par == 0 {
                (imp, ias, bi) = (0, false, 0);
            }
            if matches!(c, b'\\' | b'\n') {
                cont = c == b'\\';
            }
            i += 1;
            continue;
        }
        cont = false;
        let sk = if id(c) {
            let s = i;
            skip_while(b, &mut i, id);
            let (tok, tb) = (&src[s..i], &b[s..i]);
            let pfx = matches!(tb, [x] if matches!(x | 32, b'r' | b'u' | b'b' | b'f'))
                || matches!(tb, [x, y] if matches!((x | 32, y | 32), (b'r', b'f' | b'b') | (b'f' | b'b', b'r')));
            if pfx && matches!(b.get(i), Some(b'\'' | b'"')) {
                Some((
                    tb.iter().any(|x| x | 32 == b'r'),
                    tb.iter().any(|x| x | 32 == b'f'),
                ))
            } else {
                if has_tok("subprocess|multiprocessing|ctypes|pty", tok)
                    || (os == 2 && is_os_unsafe(tok))
                {
                    return false;
                }
                os = u8::from(!dot && tok == "os");
                bi = match (bi, tok) {
                    (0, "import") if imp == 0 && !dot => 1,
                    (2, "as") => return false,
                    (1 | 2, _) => 1 + u8::from(tok == "os"),
                    _ => 0,
                };
                (imp, ias) = match (imp, tok) {
                    (0, "from") if !dot => (1, ias),
                    (1, "os") => (2, ias),
                    (2, "import") => (3, false),
                    (3, "as") => (3, true),
                    (3, _) if !ias && is_os_unsafe(tok) => return false,
                    (3, _) => (3, false),
                    _ => (0, false),
                };
                dot = false;
                continue;
            }
        } else {
            matches!(c, b'\'' | b'"').then_some((false, false))
        };
        if let Some((raw, is_f)) = sk {
            let q = b[i];
            let tri = b.get(i + 1) == Some(&q) && b.get(i + 2) == Some(&q);
            i += [1, 3][usize::from(tri)];
            skip_py_str(b, &mut i, (q, tri, raw, is_f), &mut fs);
            (dot, os, bi) = (false, 0, 0);
            continue;
        }
        i += 1;
        if c == b'.' {
            (os, imp, dot) = (
                u8::from(os == 1) * 2,
                imp * u8::from(imp != 1 && imp != 2),
                true,
            );
            continue;
        }
        (dot, os) = (false, 0);
        match c {
            b'{' | b'}' if !fs.is_empty() => {
                let d = &mut fs.last_mut().unwrap().3;
                if c == b'{' {
                    *d += 1;
                } else if *d > 1 {
                    *d -= 1;
                } else {
                    let (q, tri, raw, _) = fs.pop().unwrap();
                    skip_py_str(b, &mut i, (q, tri, raw, true), &mut fs);
                }
                bi = 0;
            }
            b',' if bi > 0 => bi = 1,
            b'(' if imp == 3 => par += 1,
            b')' if imp == 3 => par = par.saturating_sub(1),
            b'*' if imp == 3 => return false,
            b';' => (imp, par, ias, bi) = (0, 0, false, 0),
            _ => {
                bi = 0;
                if imp < 3 {
                    imp = 0;
                }
            }
        }
    }
    true
}
fn sh_target<'a>(cmd: &str, args: &'a [String], bash: bool) -> Option<&'a str> {
    let want = if bash { "bash" } else { "sh" };
    let t = (name_str(Path::new(cmd.trim())) == Some(want) && args.len() == 1)
        .then(|| args[0].trim())?;
    let e = ext_str(Path::new(t));
    (!t.is_empty()
        && !t.starts_with('-')
        && !t.contains(['\n', '\r'])
        && (e == "sh" || (bash && e == "bash")))
        .then_some(t)
}
fn param_exp_is_posix(b: &[u8], st: usize) -> bool {
    let len = b.get(st + 2) == Some(&b'#');
    let mut j = st + 2 + usize::from(len);
    let Some(&c) = b.get(j) else { return false };
    if c.is_ascii_alphabetic() || c == b'_' {
        let s = j;
        skip_while(b, &mut j, is_id_byte);
        if b[s..j].starts_with(b"BASH_") {
            return false;
        }
    } else if matches!(c, b'1'..=b'9' | b'@' | b'*' | b'?' | b'-' | b'#') {
        j += 1;
    } else {
        return false;
    }
    if len {
        return b.get(j) == Some(&b'}');
    }
    matches!(
        b.get(j),
        Some(b'}' | b'-' | b'=' | b'?' | b'+' | b'%' | b'#')
    ) || (b.get(j) == Some(&b':') && matches!(b.get(j + 1), Some(b'-' | b'=' | b'?' | b'+')))
}
fn scan_shell(src: &str, mut i: usize, stop: bool, depth: u8) -> Option<usize> {
    const BAD_PFX: &str =
        "[[|((|<<<|<(|>(|${0|BASH_|/dev/fd/|>&3|>&4|<&3|<&4|3>|4>|3<|4<|+=|=(|$'|{..";
    const BAD_KW: &str = "exec|trap|eval|kill|return|source|declare|typeset|shopt|function|coproc|disown|jobs|fg|bg|suspend|wait|pipefail|mapfile|readarray|builtin";
    const CMD_PFX: &str = "if|then|else|elif|while|until|do|time|command";
    const DELIM: &[u8] = b" \t\n\r;|&()";
    if depth > 8 {
        return None;
    }
    let (b, mut q, mut cp, mut asn, mut cmd, mut par, mut br) =
        (src.as_bytes(), 0u8, true, false, 0u8, 0u32, 0u32);
    let bad_v = |j: usize| {
        (b[j] == b'$' && matches!(b.get(j + 1), Some(b'$' | b'0')))
            || b[j..].starts_with(b"${0")
            || b[j..].starts_with(b"BASH_")
    };
    while i < b.len() {
        let (c, prev, next) = (b[i], i.checked_sub(1).map(|j| b[j]), b.get(i + 1).copied());
        let at_d = prev.is_none_or(|x| DELIM.contains(&x));
        match (q, c) {
            (b'\'', _) => {
                q *= u8::from(c != b'\'');
                i += 1;
            }
            (b'"', b'\\') if i + 1 < b.len() => i += 2 + is_crlf(b, i + 1),
            (b'"', b'"') => {
                q = 0;
                i += 1;
            }
            (b'"' | 0, b'$') if next == Some(b'{') && !param_exp_is_posix(b, i) => return None,
            (b'"' | 0, b'$') if next == Some(b'{') => {
                if q == 0 && !asn {
                    (cp, cmd) = (false, 0);
                }
                br += u32::from(stop && q == 0);
                i += 2;
            }
            (b'"' | 0, b'$') if next == Some(b'(') && b.get(i + 2) == Some(&b'(') => return None,
            (b'"' | 0, b'$') if next == Some(b'(') => {
                if q == 0 && !asn {
                    (cp, cmd) = (false, 0);
                }
                i = scan_shell(src, i + 2, true, depth + 1)?;
            }
            (b'"', _) if c == b'`' || bad_v(i) => return None,
            (b'"', _) => i += 1,
            (0, b'\\') if at_d && (next == Some(b'\n') || is_crlf(b, i + 1) == 1) => {
                asn = false;
                i += 2 + usize::from(next == Some(b'\r'));
            }
            (0, b'\\' | b'`') => return None,
            (0, b'#') if at_d => skip_while(b, &mut i, |x| x != b'\n'),
            (0, b' ' | b'\t' | b'\r') => {
                asn = false;
                i += 1;
            }
            (0, b')') if stop && br > 0 => return None,
            (0, b')') if stop && par == 0 => return Some(i + 1),
            (0, b')') if stop => (par, cp, asn, cmd, i) = (par - 1, true, false, 0, i + 1),
            (0, b'(') if next == Some(b'(') => return None,
            (0, b'(') => (par, cp, asn, cmd, i) = (par + u32::from(stop), true, false, 0, i + 1),
            (0, b'\n' | b';' | b'|' | b')' | b'&') if c != b'&' || next == Some(b'&') => {
                (cp, asn, cmd, i) = (true, false, 0, i + 1 + usize::from(c == b'&'))
            }
            (0, b'&') if matches!(prev, Some(b'>' | b'<')) => {
                if b[i + 1..]
                    .iter()
                    .find(|x| !matches!(x, b' ' | b'\t'))
                    .is_some_and(|x| matches!(x, b'3' | b'4'))
                {
                    return None;
                }
                i += 1;
            }
            (0, b'&') => return None,
            (0, b'\'' | b'"')
                if (cp && !asn)
                    || (cmd != 0
                        && (next == Some(b'-')
                            || (next == Some(c)
                                && b.get(i + 2).is_some_and(|x| !DELIM.contains(x))))) =>
            {
                return None
            }
            (0, b'\'' | b'"') => {
                if !asn {
                    (cp, cmd) = (false, 0);
                }
                (q, i) = (c, i + 1);
            }
            (0, b'.') if cp && !asn && matches!(next, Some(b' ' | b'\t')) => return None,
            (0, b'{') if prev != Some(b'$') => {
                let end = b[i + 1..].iter().position(|x| b" \t\n\r;|&}".contains(x));
                if end.is_some_and(|e| {
                    b[i + 1 + e] == b'}' && b[i + 1..i + 1 + e].windows(2).any(|w| w == b"..")
                }) {
                    return None;
                }
                if !(cp && !asn && matches!(next, Some(b' ' | b'\t' | b'\n'))) && !asn {
                    (cp, cmd) = (false, 0);
                }
                i += 1;
            }
            (0, b'}') if br > 0 => {
                br -= 1;
                i += 1;
            }
            (0, _) if bad_v(i) || BAD_PFX.split('|').any(|p| b[i..].starts_with(p.as_bytes())) => {
                return None
            }
            (0, b'-') if cmd != 0 && at_d => {
                let s = i;
                skip_while(b, &mut i, |x| !DELIM.contains(&x));
                let fl = &src[s..i];
                if fl.contains(['\'', '"']) {
                    return None;
                }
                if fl == "--" {
                    cmd = 0;
                } else if (cmd == 1 && fl != "-r") || (cmd == 2 && fl.starts_with("-v")) {
                    return None;
                }
            }
            (0, _) if c.is_ascii_alphabetic() || c == b'_' => {
                let s = i;
                skip_while(b, &mut i, is_id_byte);
                let tok = &src[s..i];
                if has_tok(BAD_KW, tok) || tok.ends_with("pipefail") || (stop && tok == "case") {
                    return None;
                }
                if cp && !asn {
                    if b.get(i) == Some(&b'=') {
                        asn = true;
                    } else if matches!(b.get(i), Some(b'\'' | b'"')) {
                        return None;
                    } else if !has_tok(CMD_PFX, tok) {
                        cp = false;
                        cmd = match tok {
                            "read" => 1,
                            "printf" => 2,
                            _ => 0,
                        };
                    }
                } else if !asn {
                    cmd = 0;
                }
            }
            (0, b'!') if cp && !asn && matches!(next, Some(b' ' | b'\t')) => i += 1,
            _ => {
                if !asn && !matches!(c, b'<' | b'>') {
                    (cp, cmd) = (false, 0);
                }
                i += 1;
            }
        }
    }
    (!stop && q == 0).then_some(i)
}
fn sh_src_warm_safe(src: &str, bash: bool, hook: bool) -> bool {
    if hook && (src.contains(">&2") || src.contains(">& 2")) {
        return false;
    }
    if let Some(sb) = src.lines().next().and_then(|l| l.strip_prefix("#!")) {
        let ts: Vec<&str> = sb.split_whitespace().collect();
        let ok = match ts.as_slice() {
            ["/bin/sh" | "/usr/bin/sh"] | ["/usr/bin/env" | "/bin/env", "sh"] => true,
            ["/bin/bash" | "/usr/bin/bash"] | ["/usr/bin/env" | "/bin/env", "bash"] => bash,
            _ => false,
        };
        if !ok {
            return false;
        }
    }
    scan_shell(src, 0, false, 0).is_some()
}
#[cfg(test)]
pub(crate) fn shell_script_target<'a>(c: &str, a: &'a [String]) -> Option<&'a str> {
    sh_target(c, a, false)
}
#[cfg(test)]
pub(crate) fn bash_script_target<'a>(c: &str, a: &'a [String]) -> Option<&'a str> {
    sh_target(c, a, true)
}
#[cfg(test)]
pub(crate) fn shell_src_is_warm_safe(s: &str) -> bool {
    sh_src_warm_safe(s, false, false)
}
#[cfg(test)]
pub(crate) fn bash_src_is_warm_safe(s: &str) -> bool {
    sh_src_warm_safe(s, true, false)
}
#[cfg(test)]
fn shell_src_is_warm_safe_hook(s: &str) -> bool {
    sh_src_warm_safe(s, false, true)
}
#[cfg(test)]
fn bash_src_is_warm_safe_hook(s: &str) -> bool {
    sh_src_warm_safe(s, true, true)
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
fn inotify_open() -> Option<OwnedFd> {
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    (fd >= 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) })
}
#[cfg(target_os = "linux")]
fn inotify_add(fd: &OwnedFd, dir: &Path) -> Option<i32> {
    let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).ok()?;
    let wd = unsafe { libc::inotify_add_watch(fd.as_raw_fd(), c.as_ptr(), INOTIFY_MASK) };
    (wd >= 0).then_some(wd)
}
#[cfg(target_os = "linux")]
fn has_symlink_ancestor(dir: &Path) -> bool {
    let is_sym = |a: &Path| {
        !a.as_os_str().is_empty()
            && fs::symlink_metadata(a).is_ok_and(|m| m.file_type().is_symlink())
    };
    dir.ancestors().skip(1).take(16).any(is_sym)
}
#[cfg(target_os = "linux")]
fn inotify_read(fd: i32, buf: &mut [u8]) -> Result<usize, bool> {
    loop {
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n > 0 {
            return Ok(n as usize);
        }
        if n == 0 {
            return Err(false);
        }
        match std::io::Error::last_os_error().raw_os_error() {
            Some(e) if e == libc::EAGAIN || e == libc::EWOULDBLOCK => return Ok(0),
            Some(libc::EINTR) => continue,
            _ => return Err(true),
        }
    }
}
fn read_checked_file(
    p: &Path,
    pre_ok: impl FnOnce(&fs::Metadata) -> bool,
    ck: impl Fn(&str) -> bool,
) -> Option<(fs::Metadata, bool, fs::Metadata)> {
    let (f, pre) = tools::open_regular(p).ok()?;
    if !pre_ok(&pre) || pre.len() > MAX_EXT_MANIFEST_BYTES {
        return None;
    }
    let mut bs = vec![];
    let mut rd = f.take(MAX_EXT_MANIFEST_BYTES.saturating_add(1));
    rd.read_to_end(&mut bs).ok()?;
    if bs.len() as u64 > MAX_EXT_MANIFEST_BYTES {
        return None;
    }
    Some((
        pre,
        std::str::from_utf8(&bs).is_ok_and(ck),
        rd.into_inner().metadata().ok()?,
    ))
}
#[cfg(target_os = "linux")]
mod inotify_script_cache {
    use super::*;
    type RawStat = (u64, u64, u64, (i64, i64), (i64, i64));
    fn raw_stat(m: &fs::Metadata) -> RawStat {
        (
            m.dev(),
            m.ino(),
            m.len(),
            (m.mtime(), m.mtime_nsec()),
            (m.ctime(), m.ctime_nsec()),
        )
    }
    fn dir_id(p: &Path) -> Option<(u64, u64)> {
        let m = fs::symlink_metadata(p).ok().filter(|m| m.is_dir())?;
        Some((m.dev(), m.ino()))
    }
    fn clean_path(p: &Path) -> Option<PathBuf> {
        let step = |mut o: PathBuf, c: Component<'_>| match c {
            Component::CurDir => Some(o),
            Component::ParentDir => None,
            x => {
                o.push(x);
                Some(o)
            }
        };
        p.components()
            .try_fold(PathBuf::new(), step)
            .filter(|o| !o.as_os_str().is_empty())
    }
    struct InotifyScriptCache {
        fd: OwnedFd,
        dirs: HashMap<PathBuf, (i32, (u64, u64))>,
        by_wd: HashMap<i32, PathBuf>,
        entries: HashMap<(PathBuf, u8), (RawStat, bool)>,
        gen: u64,
    }
    impl InotifyScriptCache {
        fn new() -> Option<Self> {
            Some(Self {
                fd: inotify_open()?,
                dirs: HashMap::new(),
                by_wd: HashMap::new(),
                entries: HashMap::new(),
                gen: 0,
            })
        }
        fn rm_wd(&self, wd: i32) {
            unsafe {
                libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
            }
        }
        fn drop_dir(&mut self, dir: &Path, rm: bool) {
            if rm {
                self.dirs.remove(dir);
            }
            self.entries.retain(|(p, _), _| p.parent() != Some(dir));
        }
        fn clear_watches(&mut self) {
            for wd in self.by_wd.keys().copied() {
                self.rm_wd(wd);
            }
            self.dirs.clear();
            self.by_wd.clear();
            self.entries.clear();
            self.gen = self.gen.wrapping_add(1);
        }
        fn evict_dir(&mut self, dir: &Path) {
            let Some((wd, _)) = self.dirs.remove(dir) else {
                return;
            };
            self.rm_wd(wd);
            self.by_wd.remove(&wd);
            self.drop_dir(dir, false);
            self.gen = self.gen.wrapping_add(1);
        }
        fn handle_ev(&mut self, ev: &libc::inotify_event, tail: &[u8]) {
            const GONE: u32 =
                libc::IN_DELETE_SELF | libc::IN_MOVE_SELF | libc::IN_IGNORED | libc::IN_UNMOUNT;
            if ev.mask & libc::IN_Q_OVERFLOW != 0 {
                self.clear_watches();
                return;
            }
            if ev.mask & GONE != 0 {
                let Some(dir) = self.by_wd.remove(&ev.wd) else {
                    return;
                };
                if ev.mask & libc::IN_MOVE_SELF != 0 && ev.mask & libc::IN_IGNORED == 0 {
                    self.rm_wd(ev.wd);
                }
                self.drop_dir(&dir, true);
                return;
            }
            let Some(dir) = self.by_wd.get(&ev.wd).cloned() else {
                return;
            };
            let nul = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
            if nul == 0 {
                self.drop_dir(&dir, false);
                return;
            }
            let tgt = dir.join(std::ffi::OsStr::from_bytes(&tail[..nul]));
            for tag in 0..5u8 {
                self.entries.remove(&(tgt.clone(), tag));
            }
        }
        fn drain(&mut self) {
            let (mut buf, sz) = ([0u64; 64], std::mem::size_of::<libc::inotify_event>());
            loop {
                let raw = unsafe {
                    std::slice::from_raw_parts_mut(
                        buf.as_mut_ptr().cast::<u8>(),
                        std::mem::size_of_val(&buf),
                    )
                };
                let n = match inotify_read(self.fd.as_raw_fd(), raw) {
                    Ok(0) | Err(false) => break,
                    Err(true) => {
                        self.clear_watches();
                        break;
                    }
                    Ok(n) => n,
                };
                self.gen = self.gen.wrapping_add(1);
                let (bytes, mut off) = (&raw[..n], 0);
                while off + sz <= n {
                    let ev = unsafe { &*(bytes.as_ptr().add(off).cast::<libc::inotify_event>()) };
                    let step = sz + ev.len as usize;
                    let tail = if ev.len > 0 && off + step <= n {
                        &bytes[off + sz..off + step]
                    } else {
                        &[]
                    };
                    self.handle_ev(ev, tail);
                    off = off.saturating_add(step.max(sz));
                }
            }
        }
        fn ensure_dir(&mut self, dir: &Path) -> Option<bool> {
            let Some(id) = dir_id(dir) else {
                self.evict_dir(dir);
                return None;
            };
            if let Some(&(_, cur)) = self.dirs.get(dir) {
                if cur == id {
                    return Some(false);
                }
                self.evict_dir(dir);
            }
            if !dir.parent().is_some_and(|p| self.dirs.contains_key(p)) && has_symlink_ancestor(dir)
            {
                return None;
            }
            if self.dirs.len() >= 128 {
                self.clear_watches();
            }
            let wd = inotify_add(&self.fd, dir)?;
            if let Some(old) = self
                .by_wd
                .insert(wd, dir.to_path_buf())
                .filter(|o| o != dir)
            {
                self.drop_dir(&old, true);
            }
            self.dirs.insert(dir.to_path_buf(), (wd, id));
            Some(true)
        }
    }
    static CACHE: OnceLock<Option<Mutex<InotifyScriptCache>>> = OnceLock::new();
    pub(super) fn check_cached(
        p: &Path,
        tag: u8,
        ck: impl Fn(&str) -> bool,
    ) -> Option<Option<fs::Metadata>> {
        let abs = clean_path(p)?;
        let par = abs.parent().filter(|x| !x.as_os_str().is_empty())?;
        let sm = fs::symlink_metadata(&abs)
            .ok()
            .filter(|m| m.is_file() && !m.file_type().is_symlink() && m.nlink() <= 1)?;
        let (st, key) = (raw_stat(&sm), (abs.clone(), tag));
        let mx = CACHE
            .get_or_init(|| InotifyScriptCache::new().map(Mutex::new))
            .as_ref()?;
        let gen0 = {
            let mut g = crate::lock(mx);
            g.drain();
            if g.ensure_dir(par)? {
                g.drain();
            }
            if let Some(&(_, ok)) = g.entries.get(&key).filter(|&&(c, _)| c == st) {
                return Some(ok.then_some(sm));
            }
            g.gen
        };
        let (_, safe, post) = read_checked_file(
            &abs,
            |m| m.is_file() && m.nlink() <= 1 && raw_stat(m) == st,
            ck,
        )?;
        let mut g = crate::lock(mx);
        g.drain();
        let par_ok = g
            .dirs
            .get(par)
            .is_some_and(|&(_, id)| dir_id(par) == Some(id));
        if g.gen == gen0 && raw_stat(&post) == st && post.nlink() <= 1 && par_ok {
            if g.entries.len() >= 256 && !g.entries.contains_key(&key) {
                g.entries.clear();
            }
            g.entries.insert(key, (st, safe));
        }
        Some(safe.then_some(sm))
    }
    #[cfg(test)]
    pub(super) fn debug_watch_state(dir: &Path) -> Option<(bool, usize, usize)> {
        let mut g = crate::lock(CACHE.get()?.as_ref()?);
        g.drain();
        Some((g.dirs.contains_key(dir), g.dirs.len(), g.by_wd.len()))
    }
}
type WarmSafeMap = HashMap<(PathBuf, u8), (StatStamp, bool)>;
static WARM_SAFE_CACHE: OnceLock<Mutex<WarmSafeMap>> = OnceLock::new();
fn script_warm_safe_meta(
    cwd: &Path,
    tgt: &str,
    tag: u8,
    ck: impl Fn(&str) -> bool,
) -> Option<fs::Metadata> {
    let p = cwd.join(tgt);
    #[cfg(target_os = "linux")]
    if let Some(res) = inotify_script_cache::check_cached(&p, tag, &ck) {
        return res;
    }
    let cache = WARM_SAFE_CACHE.get_or_init(Default::default);
    let (meta, key) = (fs::metadata(&p).ok()?, (p.clone(), tag));
    if let Some(cur) = StatStamp::from_metadata(&meta) {
        if let Some(&(_, ok)) = crate::lock(cache).get(&key).filter(|&&(st, _)| st == cur) {
            return ok.then_some(meta);
        }
    }
    let (pre, safe, post) = read_checked_file(&p, |_| true, ck)?;
    let mut g = crate::lock(cache);
    if let Some(st) =
        StatStamp::from_metadata(&pre).filter(|s| StatStamp::from_metadata(&post) == Some(*s))
    {
        if g.len() >= 256 && !g.contains_key(&key) {
            g.clear();
        }
        g.insert(key, (st, safe));
    } else {
        g.remove(&key);
    }
    safe.then_some(meta)
}
pub(crate) fn ext_script_target<'a>(src: &'a Path, cmd: &'a str, args: &'a [String]) -> &'a Path {
    if let Some(s) = crate::shell::interpreter_script_target(cmd, args) {
        return Path::new(s);
    }
    if is_script_ext(src) && args.last().is_some_and(|a| Path::new(a) == src) {
        return src;
    }
    Path::new(cmd)
}
pub(crate) type WarmTarget<'a> = (
    WorkerKind,
    &'a Path,
    Option<&'a [String]>,
    Option<fs::Metadata>,
);
pub(crate) fn resolve_warm_worker<'a>(
    pr: &ToolProtocol,
    cmd: &'a str,
    args: &'a [String],
    src: &'a Path,
    cwd: &Path,
    plen: usize,
    tool: bool,
) -> Option<WarmTarget<'a>> {
    use ToolProtocol::*;
    let tgt = || ext_script_target(src, cmd, args);
    match pr {
        Python => Some((WorkerKind::Python, tgt(), None, None)),
        PythonScript => {
            let (p, av) = python_script_target(cmd, args)?;
            let m = script_warm_safe_meta(cwd, p, 0, python_src_is_warm_safe)?;
            let k = if cmd == "python3" {
                WorkerKind::Python
            } else {
                WorkerKind::PythonBin(cmd.into())
            };
            Some((k, Path::new(p), Some(av), Some(m)))
        }
        #[cfg(unix)]
        ShellScript if plen <= 32 * 1024 => {
            let (k, p, b) = sh_target(cmd, args, false)
                .map(|p| (WorkerKind::Shell, p, false))
                .or_else(|| Some((WorkerKind::Bash, sh_target(cmd, args, true)?, true)))?;
            let tag = 1 + u8::from(!tool) + 2 * u8::from(b);
            let m = script_warm_safe_meta(cwd, p, tag, |s| sh_src_warm_safe(s, b, !tool))?;
            Some((k, Path::new(p), None, Some(m)))
        }
        Node => Some((WorkerKind::Node, tgt(), None, None)),
        Ndjson => Some((
            WorkerKind::Ndjson(cmd.into(), args.to_vec()),
            src,
            None,
            None,
        )),
        Mcp if tool => Some((WorkerKind::Mcp(cmd.into(), args.to_vec()), src, None, None)),
        _ => {
            let _ = plen;
            None
        }
    }
}
#[cfg(unix)]
fn read_shebang(abs: &Path) -> Option<(String, Vec<String>)> {
    let mut head = [0u8; 256];
    let n = fs::File::open(abs).ok()?.read(&mut head).ok()?;
    let first = head[..n]
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or(&head[..n]);
    let rest = first
        .strip_suffix(b"\r")
        .unwrap_or(first)
        .utf8_chunks()
        .next()?
        .valid()
        .strip_prefix("#!")?;
    let mut ts = rest.split_whitespace();
    let mut p0 = ts.next()?;
    if Path::new(p0).file_name().is_some_and(|f| f == "env") {
        p0 = ts.next()?;
        if p0 == "-S" {
            p0 = ts.next()?;
        }
    }
    Some((p0.into(), ts.map(str::to_string).collect()))
}
fn resolve_local_script(
    root: &Path,
    cmd: &str,
    nonexec: bool,
) -> Option<(String, Vec<String>, bool)> {
    #[cfg(unix)]
    {
        let abs = cmd
            .contains('/')
            .then(|| tools::resolve(root, cmd).ok())
            .flatten()?;
        let m = fs::metadata(&abs).ok().filter(|m| m.is_file())?;
        let exec = is_exec(&m);
        if !exec && !nonexec {
            return None;
        }
        let fb = || {
            (!exec)
                .then(|| script_interp_cmd(ext_str(&abs)).map(|c| (c, vec![])))
                .flatten()
        };
        let (p0, args) = read_shebang(&abs).or_else(fb)?;
        Some((p0, args, exec))
    }
    #[cfg(not(unix))]
    {
        let _ = (root, cmd, nonexec);
        None
    }
}
pub(crate) fn resolve_exec_local_script(r: &Path, cmd: &str) -> Option<(String, Vec<String>)> {
    resolve_local_script(r, cmd, false).map(|(p, a, _)| (p, a))
}
fn promote_exec(
    interp: String,
    mut pfx: Vec<String>,
    cmd: &str,
    args: &[String],
) -> Option<(ToolProtocol, String, Vec<String>)> {
    pfx.push(cmd.into());
    pfx.extend(args.iter().cloned());
    let p = resolve_ext_protocol("", false, &interp, &pfx, None, false);
    matches!(p, ToolProtocol::PythonScript | ToolProtocol::ShellScript).then_some((p, interp, pfx))
}
pub(crate) fn warm_exec_override(
    r: &Path,
    pr: &ToolProtocol,
    cmd: &str,
    args: &[String],
    iso: bool,
) -> Option<(ToolProtocol, String, Vec<String>)> {
    if *pr != ToolProtocol::Oneshot || iso {
        return None;
    }
    let (i, a) = resolve_exec_local_script(r, cmd)?;
    promote_exec(i, a, cmd, args)
}
#[derive(Clone, Debug)]
pub enum ToolKind {
    Builtin,
    External(ExternalTool),
}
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
    pub(crate) fn script_target(&self) -> &Path {
        ext_script_target(&self.source_path, &self.command, &self.args)
    }
    pub(crate) fn command_line(&self) -> String {
        let q = |a: &str| crate::doctor::shell_quote(Path::new(a));
        let join = || {
            std::iter::once(&self.command)
                .chain(&self.args)
                .map(|a| q(a))
                .collect::<Vec<_>>()
                .join(" ")
        };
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
    pub py_available: bool,
    schemas: Arc<Value>,
    schemas_wire: Arc<str>,
    by_name: Arc<HashMap<String, usize>>,
    background: tools::SessionBackground,
}
struct BuiltExtCache {
    index: ToolIndex,
    skills: Vec<SkillSpec>,
    read_paths: HashMap<PathBuf, u64>,
    broken: Vec<(PathBuf, String)>,
    broken_tools: Vec<(PathBuf, String)>,
    shadowed_skills: Vec<(String, Vec<PathBuf>, PathBuf, bool)>,
    fingerprint: u64,
    tools_omitted: usize,
    skills_omitted: usize,
    image_input: bool,
    py_available: bool,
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
fn is_nf(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::NotFound
}
fn meta_mode(m: &fs::Metadata) -> u32 {
    #[cfg(unix)]
    {
        std::os::unix::fs::PermissionsExt::mode(&m.permissions())
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        0
    }
}
fn stamp_of(m: &fs::Metadata, d: bool) -> Option<StatStamp> {
    if d {
        StatStamp::from_any_metadata(m)
    } else {
        StatStamp::from_metadata(m)
    }
}
pub(crate) fn watch_push(p: &Path, is_d: bool, w: &mut WatchList, ok: &mut bool) {
    match fs::metadata(p) {
        Ok(m) => match stamp_of(&m, is_d) {
            Some(st) => w.push((p.to_path_buf(), Some((st, meta_mode(&m))))),
            None => *ok = false,
        },
        Err(e) if is_nf(&e) => w.push((p.to_path_buf(), None)),
        Err(_) => *ok = false,
    }
}
pub(crate) fn watch_valid(w: &WatchList) -> bool {
    w.iter().all(|(p, exp)| match (fs::metadata(p), exp) {
        (Err(e), None) => is_nf(&e),
        (Ok(m), Some((st, md))) => meta_mode(&m) == *md && stamp_of(&m, m.is_dir()) == Some(*st),
        _ => false,
    })
}
#[cfg(target_os = "linux")]
struct InotifyState {
    fd: OwnedFd,
    dirs: HashSet<PathBuf>,
}
pub(crate) struct WatchGuard {
    #[cfg(target_os = "linux")]
    ino: Option<InotifyState>,
    fallback: WatchList,
    ok: bool,
}
impl WatchGuard {
    pub(crate) fn new() -> Self {
        Self {
            #[cfg(target_os = "linux")]
            ino: inotify_open().map(|fd| InotifyState {
                fd,
                dirs: HashSet::new(),
            }),
            fallback: vec![],
            ok: true,
        }
    }
    #[cfg(target_os = "linux")]
    fn add_dir(ino: &mut InotifyState, d: &Path) -> bool {
        ino.dirs.contains(d)
            || (inotify_add(&ino.fd, d).is_some() && {
                ino.dirs.insert(d.to_path_buf());
                true
            })
    }
    #[cfg(target_os = "linux")]
    fn try_watch_dir(&mut self, dir: &Path) -> bool {
        let Some(ino) = &mut self.ino else {
            return false;
        };
        if ino.dirs.contains(dir) {
            return true;
        }
        let trusted = dir.parent().is_some_and(|p| ino.dirs.contains(p))
            && !matches!(dir.components().next_back(), Some(Component::ParentDir));
        if !trusted && has_symlink_ancestor(dir) {
            return false;
        }
        match fs::symlink_metadata(dir) {
            Ok(sm) if sm.is_dir() && Self::add_dir(ino, dir) => {
                if let Some(p) = dir.parent().filter(|p| {
                    !p.as_os_str().is_empty() && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
                }) {
                    Self::add_dir(ino, p);
                }
                true
            }
            Err(e) if is_nf(&e) => {
                for anc in dir
                    .ancestors()
                    .skip(1)
                    .take(4)
                    .take_while(|p| !p.as_os_str().is_empty())
                {
                    match fs::symlink_metadata(anc) {
                        Ok(sm) if sm.is_dir() && Self::add_dir(ino, anc) => {
                            if !fs::symlink_metadata(dir).is_err_and(|e2| is_nf(&e2)) {
                                self.ok = false;
                            }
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
        if self.try_watch_dir(dir) {
            return;
        }
        watch_push(dir, true, &mut self.fallback, &mut self.ok);
    }
    pub(crate) fn watch_file(&mut self, p: &Path) {
        #[cfg(target_os = "linux")]
        if let Some(par) = self
            .ino
            .is_some()
            .then(|| p.parent().filter(|x| !x.as_os_str().is_empty()))
            .flatten()
        {
            let has = |w: &Self| w.ino.as_ref().is_some_and(|i| i.dirs.contains(par));
            if !has(self) {
                self.watch_dir(par);
            }
            if has(self) {
                match fs::symlink_metadata(p) {
                    Ok(sm) if sm.is_file() && sm.nlink() <= 1 => return,
                    Err(e) if is_nf(&e) => return,
                    Err(_) => {
                        self.ok = false;
                        return;
                    }
                    _ => {}
                }
            } else if [par, p]
                .into_iter()
                .all(|x| fs::symlink_metadata(x).is_err_and(|e| is_nf(&e)))
            {
                return;
            }
        }
        watch_push(p, false, &mut self.fallback, &mut self.ok);
    }
    pub(crate) fn is_cacheable(&self) -> bool {
        self.ok
    }
    pub(crate) fn is_clean(&self) -> bool {
        if !self.ok {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Some(ino) = &self.ino {
            if inotify_read(ino.fd.as_raw_fd(), &mut [0u8; 512]) != Ok(0) {
                return false;
            }
        }
        watch_valid(&self.fallback)
    }
}
pub(crate) struct WatchCache<K, V> {
    map: OnceLock<Mutex<HashMap<K, (WatchGuard, V)>>>,
    cap: usize,
}
impl<K: Eq + Hash, V: Clone> WatchCache<K, V> {
    pub(crate) const fn new(cap: usize) -> Self {
        Self {
            map: OnceLock::new(),
            cap,
        }
    }
    pub(crate) fn get(&self, k: &K) -> Option<V> {
        self.get_if(k, |_| true)
    }
    pub(crate) fn get_if(&self, k: &K, ok: impl FnOnce(&V) -> bool) -> Option<V> {
        let mut m = self.map.get()?.lock().ok()?;
        let (g, v) = m.get(k)?;
        if g.is_clean() && ok(v) {
            return Some(v.clone());
        }
        m.remove(k);
        None
    }
    pub(crate) fn insert(&self, k: K, g: WatchGuard, v: V) {
        if !g.is_cacheable() {
            return;
        }
        if let Ok(mut m) = self.map.get_or_init(Default::default).lock() {
            if m.len() >= self.cap && !m.contains_key(&k) {
                m.clear();
            }
            m.insert(k, (g, v));
        }
    }
}
type ToolIndex = (
    Vec<ToolSpec>,
    Arc<Value>,
    Arc<str>,
    Arc<HashMap<String, usize>>,
);
fn sort_cap<T>(xs: &mut Vec<T>, cap: usize, key: impl Fn(&T) -> &str) -> usize {
    xs.sort_by(|a, b| key(a).cmp(key(b)));
    let om = xs.len().saturating_sub(cap);
    xs.truncate(cap);
    om
}
pub(crate) fn is_python3_bin(p: &Path) -> bool {
    for i in 0..4 {
        match std::process::Command::new(p)
            .arg("--version")
            .stdin(std::process::Stdio::null())
            .output()
        {
            Ok(o) => {
                return o.status.success()
                    && (o.stdout.starts_with(b"Python 3.") || o.stderr.starts_with(b"Python 3."));
            }
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy && i < 3 => {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Err(_) => return false,
        }
    }
    false
}
fn has_py_repl_bin_in(
    root: &Path,
    venv: Option<&std::ffi::OsStr>,
    conda: Option<&std::ffi::OsStr>,
    path_env: Option<&std::ffi::OsStr>,
    env_prefixes: &[&str],
    sys_prefixes: &[&str],
) -> bool {
    let has_dir = |dir: PathBuf, both: bool| {
        tools::is_exec_file(&dir.join("python3"))
            || (both && tools::is_exec_file(&dir.join("python")))
    };
    let venv_dirs = [
        Some(root.join(".venv/bin")),
        Some(root.join("venv/bin")),
        venv.map(|v| PathBuf::from(v).join("bin")),
        conda.map(|v| PathBuf::from(v).join("bin")),
    ];
    if venv_dirs.into_iter().flatten().any(|d| has_dir(d, true))
        || path_env.is_some_and(|pe| std::env::split_paths(pe).any(|d| has_dir(d, false)))
        || env_prefixes
            .iter()
            .any(|p| has_dir(Path::new(p).join("bin"), true))
        || sys_prefixes
            .iter()
            .any(|p| has_dir(Path::new(p).join("bin"), false))
    {
        return true;
    }
    let py3_fallback = |d: PathBuf| {
        let p = d.join("python");
        tools::is_exec_file(&p) && is_python3_bin(&p)
    };
    path_env.is_some_and(|pe| std::env::split_paths(pe).any(py3_fallback))
        || sys_prefixes
            .iter()
            .any(|p| py3_fallback(Path::new(p).join("bin")))
}
/// Mirrors `crate::worker::resolve_py_repl_bin(root).is_some()` so discovery
/// omits the `py` tool on containers without Python 3.
pub(crate) fn py_repl_available(root: &Path) -> bool {
    const ENV_PREFIXES: &[&str] = &[
        "/opt/venv",
        "/opt/conda",
        "/opt/miniconda3",
        "/root/miniconda3",
    ];
    const SYS_PREFIXES: &[&str] = &["/usr/local", "/usr"];
    has_py_repl_bin_in(
        root,
        std::env::var_os("VIRTUAL_ENV").as_deref(),
        std::env::var_os("CONDA_PREFIX").as_deref(),
        std::env::var_os("PATH").as_deref(),
        ENV_PREFIXES,
        SYS_PREFIXES,
    )
}
fn build_tool_index(mut ext: Vec<ToolSpec>, py_available: bool) -> ToolIndex {
    let mut list = builtin_specs(py_available);
    ext.retain(|t| !tools::TOOL_NAMES.contains(&t.name.as_str()));
    ext.sort_by(|a, b| a.name.cmp(&b.name));
    list.extend(ext);
    let schemas = with_builtins(
        list.iter()
            .filter(|s| !matches!(s.kind, ToolKind::Builtin))
            .map(schema_entry),
        py_available,
    );
    let wire: Arc<str> = schemas.to_string().into();
    let by = Arc::new(
        list.iter()
            .enumerate()
            .map(|(i, s)| (s.name.clone(), i))
            .collect(),
    );
    (list, Arc::new(schemas), wire, by)
}
static EXT_SNAP_CACHE: WatchCache<(PathBuf, PathBuf), ExtensionSnapshot> = WatchCache::new(8);
fn record_file(
    p: &Path,
    bs: Option<Vec<u8>>,
    h: &mut DefaultHasher,
    rp: &mut HashMap<PathBuf, u64>,
) -> Option<Result<String, String>> {
    (p, &bs).hash(h);
    let bs = bs?;
    rp.insert(p.to_path_buf(), hash_val(&bs));
    Some(String::from_utf8(bs).map_err(|_| "not valid UTF-8".into()))
}
pub(crate) fn capture_extensions(data: &Path, root: &Path) -> ExtensionSnapshot {
    let ckey = (root.to_path_buf(), data.to_path_buf());
    let cur_img = tools::IMAGE_INPUT.load(Ordering::Relaxed);
    let py_available = py_repl_available(root);
    if let Some(snap) = EXT_SNAP_CACHE.get_if(&ckey, |s| {
        s.built.image_input == cur_img && s.built.py_available == py_available
    }) {
        return snap;
    }
    let (mut g, mut h, mut rp) = (WatchGuard::new(), DefaultHasher::new(), HashMap::new());
    let (mut bad_at, mut ext_map) = (vec![], HashMap::<String, (usize, ToolSpec)>::new());
    let root_canon = root.canonicalize().ok();
    for (di, dir) in external_tool_dirs(data, root).into_iter().enumerate() {
        dir.hash(&mut h);
        g.watch_dir(&dir);
        for p in crate::doctor::sorted_dir_entries(&dir) {
            if !is_tool_candidate(&p) {
                continue;
            }
            g.watch_file(&p);
            let rank = di * 3
                + match ext_str(&p) {
                    "toml" => 2,
                    "json" => 1,
                    _ => 0,
                };
            let read_p = if di == 1 {
                match root_canon
                    .as_deref()
                    .and_then(|rc| crate::util::confine_to_root(rc, &p))
                {
                    Some(cp) => cp,
                    None => {
                        (&p, "escaped").hash(&mut h);
                        if !is_script_ext(&p) {
                            bad_at.push((
                                p.clone(),
                                "path escapes project root".into(),
                                rank,
                                None,
                            ));
                        }
                        continue;
                    }
                }
            } else {
                p.clone()
            };
            let Some(res) = read_ext_bytes(&read_p, di != 1) else {
                continue;
            };
            let bs = match res {
                Ok(b) => Some(b),
                Err(e) => {
                    if !is_script_ext(&p) && !is_nf(&e) {
                        bad_at.push((p.clone(), format!("unreadable: {e}"), rank, None));
                    }
                    None
                }
            };
            let Some(text) = record_file(&p, bs, &mut h, &mut rp) else {
                continue;
            };
            let parsed = text
                .map_err(|r| (r, None))
                .and_then(|t| parse_tool_source(&p, &t).map_err(|r| (r, manifest_name_hint(&t))));
            match parsed {
                Ok(s) if ext_map.get(&s.name).is_none_or(|(r, _)| rank >= *r) => {
                    ext_map.insert(s.name.clone(), (rank, s));
                }
                Ok(_) => {}
                Err((r, hint)) => bad_at.push((p, r, rank, hint)),
            }
        }
    }
    let (mut broken, mut broken_tools) = (vec![], vec![]);
    for (p, mut r, brank, decl) in bad_at {
        if let Some(n) = decl.or_else(|| p.file_stem().map(|s| s.to_string_lossy().into_owned())) {
            if let Some(&(lrank, _)) = ext_map.get(&n) {
                let tail = if brank > lrank {
                    ext_map.remove(&n);
                    format!("the lower-precedence definition of '{n}' is withheld until this override is fixed or removed")
                } else {
                    format!("a higher-precedence definition of '{n}' is active and callable")
                };
                r.push_str(&format!("; {tail}"));
            }
            broken_tools.push((p.clone(), n));
        }
        broken.push((p, r));
    }
    let mut sk_map = HashMap::<String, SkillSpec>::new();
    let mut shadowed_skills: Vec<(String, Vec<PathBuf>, PathBuf, bool)> = vec![];
    for (di, dir) in skills::skill_dirs(data, root).into_iter().enumerate() {
        dir.hash(&mut h);
        g.watch_dir(&dir);
        for sub in crate::doctor::sorted_dir_entries(&dir) {
            if !sub.is_dir() {
                continue;
            }
            let p = sub.join("SKILL.md");
            g.watch_dir(&sub);
            g.watch_file(&p);
            if !p.is_file() {
                continue;
            }
            let read_res = if di == 1 {
                let Some(cp) = root_canon
                    .as_deref()
                    .and_then(|rc| crate::util::confine_to_root(rc, &p))
                else {
                    continue;
                };
                crate::util::read_regular_bounded(&cp, skills::MAX_SKILL_BYTES).ok()
            } else {
                crate::util::read_regular_bounded_follow(&p, skills::MAX_SKILL_BYTES).ok()
            };
            let Some(text) = record_file(&p, read_res, &mut h, &mut rp) else {
                continue;
            };
            let spec = match text.and_then(|t| skills::parse_skill_source(&p, &t)) {
                Ok(s) => s,
                Err(r) => {
                    broken.push((p, r));
                    continue;
                }
            };
            let (n, win) = (spec.name.clone(), spec.path.clone());
            let Some(prev) = sk_map.insert(n.clone(), spec) else {
                continue;
            };
            if !prev.path.starts_with(&dir) {
                shadowed_skills.retain(|(x, ..)| *x != n);
                continue;
            }
            match shadowed_skills.iter_mut().find(|(x, ..)| *x == n) {
                Some((_, disp, cur, _)) => disp.push(std::mem::replace(cur, win)),
                None => shadowed_skills.push((n, vec![prev.path], win, false)),
            }
        }
    }
    root.join(crate::memory::MEMORY_DIR).hash(&mut h);
    let mut ext: Vec<_> = ext_map
        .into_values()
        .map(|(_, v)| v)
        .filter(|t| !tools::TOOL_NAMES.contains(&t.name.as_str()))
        .collect();
    let tools_omitted = sort_cap(&mut ext, MAX_EXTERNAL_TOOLS, |t| &t.name);
    let mut skills: Vec<_> = sk_map.into_values().collect();
    let skills_omitted = sort_cap(&mut skills, skills::MAX_SKILLS, |s| &s.name);
    let costs = crate::prompt::skill_index_costs(root, &skills);
    let inc: HashSet<_> = costs
        .into_iter()
        .filter(|(_, c)| *c > 0)
        .map(|(n, _)| n)
        .collect();
    for (n, _, _, idx) in &mut shadowed_skills {
        *idx = inc.contains(n);
    }
    let fingerprint = h.finish();
    #[cfg(test)]
    let (test_ext, test_broken) = (ext.clone(), broken.clone());
    let built = Arc::new(BuiltExtCache {
        index: build_tool_index(ext, py_available),
        skills,
        read_paths: rp,
        broken,
        broken_tools,
        shadowed_skills,
        fingerprint,
        tools_omitted,
        skills_omitted,
        image_input: cur_img,
        py_available,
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
    EXT_SNAP_CACHE.insert(ckey, g, snap.clone());
    snap
}
#[cfg(test)]
fn extensions_fingerprint(d: &Path, r: &Path) -> u64 {
    capture_extensions(d, r).fingerprint
}
#[derive(serde::Serialize, serde::Deserialize)]
pub struct RegistryManifest {
    pub version: u32,
    pub external_tools: Vec<ExternalToolManifest>,
    pub skills: Vec<SkillSpec>,
    #[serde(default)]
    pub ext_fingerprint: u64,
    #[serde(default)]
    pub memory_files: Option<Vec<(String, u64)>>,
    #[serde(default)]
    pub memory_rows: Option<Vec<(String, usize)>>,
    #[serde(default)]
    pub read_files: Option<Vec<(PathBuf, u64)>>,
    pub frozen_tools: Vec<Value>,
    pub prompt_index: crate::prompt::PromptIndex,
    pub tools_omitted: usize,
    #[serde(default = "default_py_available")]
    pub py_available: bool,
}
fn default_py_available() -> bool {
    true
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
    #[serde(default)]
    pub(crate) isolate: bool,
}
impl Registry {
    pub fn build(d: &Path, r: &Path) -> Self {
        Self::from_snapshot(capture_extensions(d, r))
    }
    fn from_parts(
        (tools, schemas, schemas_wire, by_name): ToolIndex,
        skills: Vec<SkillSpec>,
        py_available: bool,
    ) -> Self {
        Self {
            tools,
            skills,
            skills_omitted: 0,
            tools_omitted: 0,
            ext_fingerprint: 0,
            broken: vec![],
            read_paths: None,
            broken_tools: vec![],
            shadowed_skills: vec![],
            memory_files: None,
            memory_section: None,
            memory_lines: vec![],
            frozen_memory_rows: None,
            prompt_index: Arc::default(),
            memory_scanned: false,
            py_available,
            schemas,
            schemas_wire,
            by_name,
            background: tools::SessionBackground::default(),
        }
    }
    pub(crate) fn from_snapshot(s: ExtensionSnapshot) -> Self {
        let b = &s.built;
        let mut r = Self {
            skills_omitted: b.skills_omitted,
            tools_omitted: b.tools_omitted,
            ext_fingerprint: b.fingerprint,
            broken: b.broken.clone(),
            read_paths: Some(b.read_paths.clone()),
            broken_tools: b.broken_tools.clone(),
            shadowed_skills: b.shadowed_skills.clone(),
            ..Self::from_parts(b.index.clone(), b.skills.clone(), b.py_available)
        };
        r.scan_memory(&s.project_root);
        r.frozen_memory_rows = Some(
            r.memory_section
                .as_ref()
                .map_or_else(Vec::new, |(_, rs)| rs.clone()),
        );
        r
    }
    pub(crate) fn scan_memory(&mut self, root: &Path) {
        self.memory_scanned = true;
        if fs::symlink_metadata(root.join(crate::memory::MEMORY_DIR)).is_err() {
            (self.memory_files, self.memory_section) = (Some(vec![]), None);
            self.memory_lines.clear();
            return;
        }
        let m = crate::memory::freeze_snapshot(root, crate::memory::unix_now());
        (self.memory_files, self.memory_section, self.memory_lines) =
            (Some(m.identities), m.section, m.lines);
    }
    pub fn keep_prompt_of(&mut self, sent: &Registry) {
        self.schemas = sent.schemas.clone();
        self.schemas_wire = sent.schemas_wire.clone();
        self.prompt_index = sent.prompt_index.clone();
        self.frozen_memory_rows = sent.frozen_memory_rows.clone();
        let det = execution::track_detached(&sent.background.detached, &[]);
        *self
            .background
            .detached
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = det;
    }
    pub fn builtin_only() -> Self {
        Self::assemble(vec![], vec![])
    }
    pub(crate) fn assemble(ext: Vec<ToolSpec>, skills: Vec<SkillSpec>) -> Self {
        Self::assemble_with_py(ext, skills, true)
    }
    pub(crate) fn assemble_with_py(
        ext: Vec<ToolSpec>,
        skills: Vec<SkillSpec>,
        py_available: bool,
    ) -> Self {
        Self::from_parts(build_tool_index(ext, py_available), skills, py_available)
    }
    pub fn get(&self, name: &str) -> Option<&ToolSpec> {
        self.by_name.get(name).map(|&i| &self.tools[i])
    }
    pub fn has_tool(&self, name: &str) -> bool {
        self.get(name).is_some()
    }
    pub fn is_mutating(&self, name: &str) -> bool {
        self.get(name).is_some_and(|s| s.mutating)
    }
    pub fn tool_names(&self) -> Vec<String> {
        self.tools.iter().map(|s| s.name.clone()).collect()
    }
    pub fn tool_schemas_json(&self) -> &Value {
        &self.schemas
    }
    pub fn tool_schemas_wire(&self) -> &str {
        &self.schemas_wire
    }
    #[cfg(test)]
    pub(crate) fn schemas_wire_arc(&self) -> Arc<str> {
        self.schemas_wire.clone()
    }
    pub(crate) fn schemas_wire_for(&self, imgs: bool) -> Arc<str> {
        let e = |t: &str| format!("\"description\":{}", Value::from(t));
        let (a, b) = (
            tools::READ_FILE_DESCRIPTION,
            tools::READ_FILE_IMAGE_DESCRIPTION,
        );
        let (from, to) = if imgs { (e(a), e(b)) } else { (e(b), e(a)) };
        if self.schemas_wire.contains(&from) {
            self.schemas_wire.replacen(&from, &to, 1).into()
        } else {
            self.schemas_wire.clone()
        }
    }
    pub async fn execute(
        &self,
        n: &str,
        a: &Value,
        d: &Path,
        r: &Path,
        caps: tools::OutputCaps,
        c: Arc<CancelToken>,
    ) -> ToolOutcome {
        let Some(kind) = self.get(n).map(|s| s.kind.clone()) else {
            return self.unknown_tool_error(n, r);
        };
        let ToolKind::External(mut t) = kind else {
            return tools::execute_in_session(n, a, d, r, caps, c, &self.background).await;
        };
        let mut ov = None;
        if t.protocol == ToolProtocol::Oneshot {
            if let Some((ip, mut pfx, exec)) = resolve_local_script(r, &t.command, true) {
                if !exec {
                    pfx.push(t.command);
                    pfx.extend(t.args);
                    (t.command, t.args) = (ip, pfx);
                    t.protocol =
                        resolve_ext_protocol("", false, &t.command, &t.args, None, t.isolate);
                } else if !t.isolate {
                    ov = promote_exec(ip, pfx, &t.command, &t.args);
                }
            }
        }
        let (pr, cm, ar) = match &ov {
            Some((p, x, y)) => (p, x.as_str(), &y[..]),
            None => (&t.protocol, t.command.as_str(), &t.args[..]),
        };
        let pl = if *pr == ToolProtocol::ShellScript {
            a.to_string().len()
        } else {
            0
        };
        if let Some((k, tgt, av, m)) = resolve_warm_worker(pr, cm, ar, &t.source_path, r, pl, true)
        {
            if let Ok(res) = worker::call_tool(
                k,
                n,
                tgt,
                &t.source_sha256,
                a,
                &t.env,
                d,
                r,
                t.timeout_secs,
                caps,
                c.clone(),
                av,
                m.as_ref(),
            )
            .await
            {
                return res;
            }
        }
        spawn_external(n, &t, a, d, r, caps, c, &self.background.noted).await
    }
    fn unknown_tool_error(&self, name: &str, root: &Path) -> ToolOutcome {
        let by_stem = |(p, _): &&(PathBuf, String)| {
            stem_str(p) == Some(name)
                || (name_str(p) == Some("SKILL.md") && p.parent().and_then(name_str) == Some(name))
        };
        let hit = self
            .broken_tools
            .iter()
            .rev()
            .find(|(_, o)| o == name)
            .and_then(|(p, _)| self.broken.iter().find(|(bp, _)| bp == p))
            .or_else(|| self.broken.iter().find(by_stem));
        let names = self.tool_names().join(", ");
        if name == "py" && !self.py_available {
            return ToolOutcome::err(format!(
                "py unavailable: no python3 interpreter found; use bash instead. The available tools are {names}"
            ));
        }
        match hit {
            Some((p, r)) => {
                let d = p.strip_prefix(root).unwrap_or(p).display();
                ToolOutcome::err(format!("unknown tool: {name}; {d} exists but did NOT load: {r}. Fix the file and verify with bash: openmax --check. The available tools are {names}"))
            }
            None => ToolOutcome::err(format!(
                "unknown tool: {name}; the available tools are {names}"
            )),
        }
    }
    pub fn to_manifest(&self) -> RegistryManifest {
        let external_tools = self
            .tools
            .iter()
            .filter_map(|s| {
                let ToolKind::External(t) = &s.kind else {
                    return None;
                };
                Some(ExternalToolManifest {
                    source_sha256: t.source_sha256.clone(),
                    name: s.name.clone(),
                    description: s.description.clone(),
                    parameters: s.parameters.clone(),
                    mutating: s.mutating,
                    command: t.command.clone(),
                    args: t.args.clone(),
                    env: t.env.clone(),
                    timeout_secs: t.timeout_secs,
                    source_path: t.source_path.clone(),
                    protocol: t.protocol.clone(),
                    isolate: t.isolate,
                })
            })
            .collect();
        let read_files = self.read_paths.as_ref().map(|m| {
            let mut f: Vec<_> = m.iter().map(|(p, h)| (p.clone(), *h)).collect();
            f.sort();
            f
        });
        let frozen_tools = self
            .schemas
            .as_array()
            .into_iter()
            .flatten()
            .filter(|e| !tools::TOOL_NAMES.contains(&entry_name(e)))
            .cloned()
            .collect();
        let py_available = self
            .schemas
            .as_array()
            .is_some_and(|a| a.iter().any(|e| entry_name(e) == "py"));
        RegistryManifest {
            version: MANIFEST_VERSION,
            external_tools,
            skills: self.skills.clone(),
            ext_fingerprint: self.ext_fingerprint,
            memory_files: self.memory_files.clone(),
            memory_rows: self.frozen_memory_rows.clone(),
            read_files,
            frozen_tools,
            prompt_index: self.prompt_index.as_ref().clone(),
            tools_omitted: self.tools_omitted,
            py_available,
        }
    }
    pub fn from_manifest(m: RegistryManifest) -> Self {
        let ext = m
            .external_tools
            .into_iter()
            .map(|t| ToolSpec {
                name: t.name,
                description: t.description,
                parameters: t.parameters,
                mutating: t.mutating,
                kind: ToolKind::External(ExternalTool {
                    source_sha256: t.source_sha256,
                    example: None,
                    command: t.command,
                    args: t.args,
                    env: t.env,
                    timeout_secs: t.timeout_secs,
                    source_path: t.source_path,
                    protocol: t.protocol,
                    isolate: t.isolate,
                }),
            })
            .collect();
        let kept = m
            .frozen_tools
            .into_iter()
            .filter(|e| !tools::TOOL_NAMES.contains(&entry_name(e)));
        let schemas = Arc::new(with_builtins(kept, m.py_available));
        Self {
            ext_fingerprint: m.ext_fingerprint,
            tools_omitted: m.tools_omitted,
            memory_files: m.memory_files,
            frozen_memory_rows: m.memory_rows,
            read_paths: m.read_files.map(|f| f.into_iter().collect()),
            schemas_wire: schemas.to_string().into(),
            schemas,
            prompt_index: Arc::new(m.prompt_index),
            ..Self::assemble_with_py(ext, m.skills, m.py_available)
        }
    }
}
impl Default for Registry {
    fn default() -> Self {
        Self::builtin_only()
    }
}
pub const APPROVAL_DETAIL_KEYS: &[&str] = tools::APPROVAL_DETAIL_KEYS;
pub fn summarize_call(name: &str, args: &Value) -> String {
    if tools::TOOL_NAMES.contains(&name) {
        return tools::summarize_call(name, args);
    }
    ["command", "path", "pattern"]
        .into_iter()
        .find_map(|k| args[k].as_str())
        .or_else(|| {
            args.as_object()
                .and_then(|o| o.values().find_map(Value::as_str))
        })
        .unwrap_or(name)
        .into()
}
fn with_builtins(entries: impl IntoIterator<Item = Value>, py_available: bool) -> Value {
    let mut s = tools::tool_schemas().clone();
    if let Some(arr) = s.as_array_mut() {
        if !py_available {
            arr.retain(|e| entry_name(e) != "py");
        }
        if tools::IMAGE_INPUT.load(Ordering::Relaxed) {
            for e in arr.iter_mut().filter(|e| entry_name(e) == "read_file") {
                e["function"]["description"] = tools::READ_FILE_IMAGE_DESCRIPTION.into();
            }
        }
        arr.extend(entries);
    }
    s
}
pub(crate) fn schema_entry(s: &ToolSpec) -> Value {
    json!({"type": "function", "function": {"name": s.name, "description": s.description, "parameters": s.parameters}})
}
pub(crate) fn entry_name(e: &Value) -> &str {
    e["function"]["name"].as_str().unwrap_or_default()
}
fn builtin_specs(py_available: bool) -> Vec<ToolSpec> {
    tools::tool_schemas()
        .as_array()
        .expect("builtin schemas are an array")
        .iter()
        .filter(|e| py_available || entry_name(e) != "py")
        .map(|e| {
            let f = &e["function"];
            let name = f["name"]
                .as_str()
                .expect("builtin schema has a name")
                .to_string();
            let (mutating, description, parameters) = (
                tools::is_mutating(&name),
                f["description"].as_str().unwrap_or("").into(),
                f["parameters"].clone(),
            );
            ToolSpec {
                name,
                description,
                parameters,
                mutating,
                kind: ToolKind::Builtin,
            }
        })
        .collect()
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalToolFile {
    #[serde(default)]
    example: Option<ExampleFile>,
    name: String,
    description: String,
    #[serde(default)]
    params: Option<Value>,
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
    #[serde(default)]
    mutating: bool,
    #[serde(default)]
    env: Vec<String>,
    #[serde(default)]
    protocol: Option<ToolProtocol>,
    #[serde(default)]
    isolate: bool,
}
fn default_timeout() -> u64 {
    60
}
#[derive(Clone, Debug)]
pub struct ToolExample {
    pub args: Value,
    pub expect_regex: Option<String>,
}
#[derive(Default, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExampleFile {
    args: Option<Value>,
    expect_regex: Option<String>,
}
pub(crate) fn is_tool_manifest(p: &Path) -> bool {
    matches!(ext_str(p), "toml" | "json")
}
pub(crate) fn is_script_ext(p: &Path) -> bool {
    matches!(ext_str(p), "py" | "sh" | "bash" | "js" | "mjs")
}
pub(crate) fn is_tool_candidate(p: &Path) -> bool {
    is_tool_manifest(p) || is_script_ext(p)
}
fn quote_step(q: &mut u8, esc: &mut bool, b: u8) -> bool {
    if *q == 0 {
        return false;
    }
    if *esc {
        *esc = false;
    } else if b == b'\\' {
        *esc = true;
    } else if b == *q {
        *q = 0;
    }
    true
}
pub(crate) fn extract_openmax_header(text: &str) -> Result<Option<String>, String> {
    let lines: Vec<&str> = text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .collect();
    let Some((idx, pref, first)) = lines
        .iter()
        .copied()
        .take(32)
        .enumerate()
        .find_map(|(i, l)| {
            let t = l.trim_start();
            let (p, b) = ["//", "#", "/*"]
                .into_iter()
                .find_map(|p| t.strip_prefix(p).map(|b| (p, b)))?;
            let r = b.trim_start().strip_prefix("@openmax")?;
            let a = r.trim_start();
            let ok_ws = r.is_empty() || r.starts_with(|c: char| c.is_whitespace() || c == '{');
            let body = a
                .strip_prefix([':', '='])
                .map(str::trim)
                .or_else(|| ok_ws.then_some(a.trim()))?;
            (p != "/*" || body.starts_with('{')).then_some((i, p, body))
        })
    else {
        return Ok(None);
    };
    let (mut buf, mut depth, mut started, mut q, mut esc) =
        (String::new(), 0i32, false, 0u8, false);
    let rest = lines[idx + 1..]
        .iter()
        .take(if pref == "/*" { 0 } else { 64 })
        .map_while(|l| l.trim_start().strip_prefix(pref).map(str::trim));
    for chunk in std::iter::once(first).chain(rest) {
        buf.push('\n');
        for c in chunk.chars() {
            buf.push(c);
            if quote_step(&mut q, &mut esc, if c.is_ascii() { c as u8 } else { 0 }) {
                continue;
            }
            match c {
                '"' => q = b'"',
                '{' => {
                    depth += 1;
                    started = true;
                }
                '}' => depth -= 1,
                _ => {}
            }
            if started && depth == 0 {
                return Ok(Some(buf.trim().into()));
            }
        }
    }
    Err("unclosed @openmax JSON header".into())
}
pub(crate) fn raw_manifest_value(t: &str) -> Option<Value> {
    toml::from_str::<toml::Value>(t)
        .ok()
        .and_then(|v| serde_json::to_value(v).ok())
        .or_else(|| serde_json::from_str::<Value>(t).ok())
        .or_else(|| {
            extract_openmax_header(t)
                .ok()
                .flatten()
                .and_then(|h| serde_json::from_str(&h).ok())
        })
}
fn manifest_name_hint(t: &str) -> Option<String> {
    raw_manifest_value(t)?
        .get("name")?
        .as_str()
        .map(|s| s.trim().into())
        .filter(|s: &String| !s.is_empty())
}
pub(crate) fn external_tool_dirs(d: &Path, r: &Path) -> [PathBuf; 2] {
    [d.join("tools"), r.join(".openmax/tools")]
}
#[cfg(test)]
pub(crate) fn parse_tool_file_from_text_for_tests(t: &str) -> Result<ToolSpec, String> {
    parse_tool_source(Path::new("test.toml"), t)
}
fn split_top(s: &str, delim: u8) -> Vec<&str> {
    let (mut out, mut start, mut depth, mut q, mut esc) = (vec![], 0, 0i32, 0u8, false);
    for (i, b) in s.bytes().enumerate() {
        if quote_step(&mut q, &mut esc, b) {
            continue;
        }
        match b {
            b'\'' | b'"' => q = b,
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => depth -= 1,
            x if depth == 0 && x == delim => {
                out.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(&s[start..]);
    out
}
fn split_pair(s: &str, d: u8) -> (&str, Option<&str>) {
    let ps = split_top(s, d);
    (
        ps[0].trim(),
        (ps.len() > 1).then(|| s[ps[0].len() + 1..].trim()),
    )
}
fn jtype(t: &str) -> Value {
    json!({"type": t})
}
fn arr_schema(el: Value) -> Value {
    json!({"type": "array", "items": el})
}
fn py_alias(s: &str) -> &str {
    match s {
        "str" => "string",
        "int" => "integer",
        "float" => "number",
        "bool" => "boolean",
        o => o,
    }
}
fn first_non_none(xs: Vec<&str>) -> &str {
    xs.into_iter()
        .map(str::trim)
        .find(|p| !p.is_empty() && *p != "None")
        .unwrap_or("str")
}
fn py_type_to_schema(raw: &str) -> Value {
    let t = raw.trim().trim_matches(['"', '\'']).trim();
    let u = split_top(t, b'|');
    if u.len() > 1 {
        return py_type_to_schema(first_non_none(u));
    }
    let bare = t
        .rsplit_once('.')
        .filter(|(p, _)| !p.contains('['))
        .map_or(t, |(_, r)| r);
    let (head, inner) = bare
        .split_once('[')
        .and_then(|(h, r)| r.strip_suffix(']').map(|i| (h.trim(), Some(i.trim()))))
        .unwrap_or((bare, None));
    match (head, inner) {
        ("Optional", Some(i)) => py_type_to_schema(i),
        ("Union", Some(i)) => py_type_to_schema(first_non_none(split_top(i, b','))),
        ("list" | "List" | "Sequence" | "Iterable" | "set" | "Set" | "tuple" | "Tuple", i) => {
            arr_schema(
                i.and_then(|s| split_top(s, b',').first().copied())
                    .map_or_else(|| jtype("string"), py_type_to_schema),
            )
        }
        ("Literal", Some(i)) => {
            let lit = |v: &str| match v {
                "True" | "False" => Value::Bool(v == "True"),
                _ => v.parse::<i64>().map_or_else(
                    |_| Value::String(v.trim_matches(['"', '\'']).into()),
                    Value::from,
                ),
            };
            let vs: Vec<Value> = split_top(i, b',')
                .into_iter()
                .map(str::trim)
                .filter(|v| !v.is_empty())
                .map(lit)
                .collect();
            if vs.is_empty() {
                jtype("string")
            } else {
                json!({"enum": vs})
            }
        }
        (h, _) => jtype(match py_alias(h) {
            "integer" | "number" | "boolean" => py_alias(h),
            "dict" | "Dict" | "Mapping" => "object",
            _ => "string",
        }),
    }
}
pub(crate) fn synthesize_python_run_schema(text: &str) -> Option<Value> {
    let mut pos = 0;
    let off = text.split_inclusive('\n').find_map(|line| {
        let cur = pos;
        pos += line.len();
        let l = (!line.starts_with([' ', '\t']))
            .then(|| line.strip_prefix("async ").unwrap_or(line))?;
        let r = l
            .strip_prefix("def ")?
            .trim_start()
            .strip_prefix("run")?
            .trim_start();
        r.starts_with('(')
            .then(|| cur + line.find('(').unwrap() + 1)
    })?;
    let (mut buf, mut depth, mut q, mut esc, mut com) = (String::new(), 1i32, 0u8, false, false);
    for c in text[off..].chars() {
        if com {
            com = c != '\n';
            if !com {
                buf.push(' ');
            }
            continue;
        }
        if quote_step(&mut q, &mut esc, if c.is_ascii() { c as u8 } else { 0 }) {
            buf.push(c);
            continue;
        }
        match c {
            '#' => {
                com = true;
                continue;
            }
            '\'' | '"' => q = c as u8,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        buf.push(if matches!(c, '\n' | '\r') { ' ' } else { c });
    }
    if depth != 0 {
        return None;
    }
    let (mut props, mut req) = (Map::new(), vec![]);
    for p in split_top(&buf, b',').into_iter().map(str::trim) {
        if p.is_empty() || p == "/" || p.starts_with('*') {
            continue;
        }
        let (lhs, def) = split_pair(p, b'=');
        let (name, ann) = split_pair(lhs, b':');
        if name.is_empty() {
            continue;
        }
        let s = ann.map(py_type_to_schema).unwrap_or_else(|| match def {
            Some("True" | "False") => jtype("boolean"),
            Some(d) if d.parse::<i64>().is_ok() => jtype("integer"),
            Some(d) if d.parse::<f64>().is_ok() => jtype("number"),
            Some(d) if d.starts_with('[') => arr_schema(jtype("string")),
            Some(d) if d.starts_with('{') => jtype("object"),
            _ => jtype("string"),
        });
        props.insert(name.into(), s);
        if def.is_none() {
            req.push(Value::String(name.into()));
        }
    }
    Some(obj_schema(props, req))
}
fn obj_schema(props: Map<String, Value>, req: Vec<Value>) -> Value {
    let mut o = json!({"type": "object", "properties": props});
    if !req.is_empty() {
        o["required"] = Value::Array(req);
    }
    o
}
pub(crate) fn normalize_params_shorthand(v: Value) -> Value {
    let is_short = |m: &Map<String, Value>| {
        let non_obj = m
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t != "object" && has_tok(JSON_SCHEMA_TYPES, t))
            && m.keys().all(|k| {
                has_tok(
                    "type|items|enum|description|title|default|$schema|additionalProperties",
                    k,
                )
            });
        !m.is_empty()
            && !m.contains_key("properties")
            && !m.contains_key("required")
            && m.get("type").and_then(Value::as_str) != Some("object")
            && !non_obj
            && m.values().all(|x| x.is_string() || x.is_object())
    };
    let Some(map) = v.as_object().filter(|m| is_short(m)) else {
        return v;
    };
    let (mut props, mut req) = (Map::new(), vec![]);
    for (rk, val) in map {
        let (k, kopt) = rk
            .strip_suffix('?')
            .map_or((rk.as_str(), false), |s| (s, true));
        let (sc, vopt) = match val {
            Value::String(s) => {
                let (rty, desc) = s
                    .split_once(':')
                    .map_or((s.trim(), None), |(a, b)| (a.trim(), Some(b.trim())));
                let (ty, topt) = rty
                    .strip_suffix('?')
                    .map_or((rty, false), |t| (t.trim(), true));
                let mut m = if let Some(el) = ty.strip_suffix("[]") {
                    arr_schema(jtype(py_alias(el.trim())))
                } else if ty == "array" {
                    arr_schema(jtype("string"))
                } else {
                    jtype(py_alias(ty))
                };
                if let Some(d) = desc.filter(|d| !d.is_empty()) {
                    m["description"] = d.into();
                }
                (m, topt)
            }
            o => (
                o.clone(),
                matches!(o.get("required"), Some(Value::Bool(false))),
            ),
        };
        if !(kopt || vopt) {
            req.push(Value::String(k.into()));
        }
        props.insert(k.into(), sc);
    }
    obj_schema(props, req)
}
fn normalize_schema_node(val: &mut Value, root: bool) {
    let Some(map) = val.as_object_mut() else {
        return;
    };
    if root && map.is_empty() {
        *val = json!({"type": "object", "properties": {}});
        return;
    }
    if !map.contains_key("type") && map.get("properties").is_some_and(Value::is_object) {
        map.insert("type".into(), json!("object"));
    }
    let mut hoisted = vec![];
    if let Some(Value::Object(ps)) = map.get_mut("properties") {
        for (k, prop) in ps.iter_mut() {
            if let Some(pm) = prop.as_object_mut() {
                if let Some(Value::Bool(req)) = pm.get("required").cloned() {
                    pm.remove("required");
                    if req {
                        hoisted.push(k.clone());
                    }
                }
            }
            normalize_schema_node(prop, false);
        }
    }
    if !hoisted.is_empty() {
        match map.get_mut("required") {
            Some(Value::Array(a)) => {
                for k in hoisted {
                    if !a.iter().any(|x| x.as_str() == Some(&k)) {
                        a.push(k.into());
                    }
                }
            }
            None => {
                map.insert(
                    "required".into(),
                    Value::Array(hoisted.into_iter().map(Value::String).collect()),
                );
            }
            _ => {}
        }
    }
    if let Some(it) = map.get_mut("items") {
        normalize_schema_node(it, false);
    }
}
const TOOL_KEYS: &str =
    "name|description|command|args|params|timeout_secs|mutating|env|protocol|isolate|example";
const HOOK_KEYS: &str =
    "event|command|args|timeout_secs|tool|tools|blocking|max_refusals|match|deny|protocol|isolate";
pub(crate) fn normalize_event_name(raw: &str) -> String {
    let (mut out, mut prev) = (String::with_capacity(raw.len() + 4), '\0');
    for c in raw.trim().chars() {
        if matches!(c, '_' | '-' | ' ' | '\t') {
            if prev != '_' {
                out.push('_');
                prev = '_';
            }
        } else if c.is_ascii_uppercase() {
            if prev.is_ascii_lowercase() || prev.is_ascii_digit() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
            prev = c;
        } else {
            out.push(c);
            prev = c;
        }
    }
    out
}
fn ext_aliases(hook: bool) -> [(&'static str, &'static str); 4] {
    [
        if hook {
            ("matcher", "match")
        } else {
            ("parameters", "params")
        },
        ("timeout", "timeout_secs"),
        ("cmd", "command"),
        ("desc", "description"),
    ]
}
fn rename_key(o: &mut Map<String, Value>, from: &str, to: &str) {
    if !o.contains_key(to) {
        if let Some(v) = o.remove(from) {
            o.insert(to.into(), v);
        }
    }
}
fn str_to_arr(o: &mut Map<String, Value>, k: &str) {
    if let Some(s) = o.get(k).and_then(Value::as_str).map(str::to_string) {
        o.insert(k.into(), json!([s]));
    }
}
fn split_interp_cmd(o: &mut Map<String, Value>) {
    let empty = matches!(o.get("args"), None | Some(Value::Null))
        || o.get("args")
            .and_then(Value::as_array)
            .is_some_and(Vec::is_empty);
    let Some(cmd) = empty
        .then(|| {
            o.get("command")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_string())
        })
        .flatten()
    else {
        return;
    };
    if cmd.contains([
        ';', '|', '&', '>', '<', '$', '`', '\'', '"', '\\', '\n', '\r',
    ]) || Path::new(&cmd).exists()
    {
        return;
    }
    let mut ps = cmd.split_whitespace();
    let Some(first) = ps.next().filter(|f| {
        name_str(Path::new(f)).is_some_and(|n| has_tok("python3|python|sh|bash|node|ruby|perl", n))
    }) else {
        return;
    };
    let rest: Vec<Value> = ps.map(|s| Value::String(s.into())).collect();
    if !rest.is_empty() {
        o.insert("command".into(), first.into());
        o.insert("args".into(), Value::Array(rest));
    }
}
pub(crate) fn normalize_ext_manifest(val: &mut Value, hook: bool, stem: Option<&str>) {
    let Some(o) = val.as_object_mut() else { return };
    for (f, t) in ext_aliases(hook) {
        rename_key(o, f, t);
    }
    str_to_arr(o, "args");
    if !hook {
        str_to_arr(o, "env");
    }
    split_interp_cmd(o);
    if !hook {
        if !o.contains_key("name") {
            if let Some(s) = stem.filter(|s| !s.is_empty()) {
                o.insert("name".into(), s.into());
            }
        }
        return;
    }
    for k in ["name", "description", "desc"] {
        o.remove(k);
    }
    if !o.contains_key("tools") && o.get("tool").is_some_and(Value::is_array) {
        rename_key(o, "tool", "tools");
    } else if !o.contains_key("tool") {
        str_to_arr(o, "tools");
    }
    if let Some(ev) = o
        .get("event")
        .and_then(Value::as_str)
        .map(normalize_event_name)
    {
        o.insert("event".into(), ev.into());
    }
    if let Some(s) = o.get("match").and_then(Value::as_str).map(str::to_string) {
        o.insert("match".into(), json!({"regex": s}));
    } else if let Some(m) = o.get_mut("match").and_then(Value::as_object_mut) {
        rename_key(m, "pattern", "regex");
    }
    if o.contains_key("match") && !o.contains_key("deny") {
        if let Some(v) = o.remove("reason").or_else(|| o.remove("message")) {
            o.insert("deny".into(), v);
        }
    }
}
pub(crate) fn parse_ext_manifest_value(p: &Path, text: &str, hook: bool) -> Result<Value, String> {
    let (ext, scr, surf) = (
        ext_str(p),
        is_script_ext(p),
        if hook { "hooks" } else { "tools" },
    );
    let jerr = |e: serde_json::Error| crate::spec::manifest_json_error(&e, surf);
    let mut val: Value = match ext {
        "json" => serde_json::from_str(text).map_err(jerr)?,
        _ if scr => {
            serde_json::from_str(&extract_openmax_header(text)?.ok_or("missing @openmax header")?)
                .map_err(jerr)?
        }
        _ => {
            let tv: toml::Value =
                toml::from_str(text).map_err(|e| crate::spec::manifest_toml_error(&e, surf))?;
            serde_json::to_value(tv).map_err(|e| format!("invalid TOML: {e}"))?
        }
    };
    normalize_ext_manifest(&mut val, hook, stem_str(p));
    let Some(o) = val.as_object_mut() else {
        return Ok(val);
    };
    if !hook && scr {
        o.entry("command").or_insert_with(|| "".into());
    }
    let ok = if hook { HOOK_KEYS } else { TOOL_KEYS };
    let Some(k) = o.keys().find(|k| !has_tok(ok, k)) else {
        return Ok(val);
    };
    if let Some((f, t)) = ext_aliases(hook)
        .into_iter()
        .find(|(f, t)| k == f && o.contains_key(*t))
    {
        return Err(format!("specify either {t} or {f}, not both"));
    }
    let best = ok
        .split('|')
        .filter_map(|c| {
            let d = edit_distance(k, c);
            (d <= 2 || (d == 3 && k.len() >= 6)).then_some((d, c))
        })
        .min_by_key(|&(d, _)| d);
    let hint = best.map_or(String::new(), |(_, b)| format!("; did you mean '{b}'?"));
    Err(one_line(&format!(
        "unknown field '{k}'{hint}; allowed keys: {}",
        ok.replace('|', ", ")
    )))
}
pub(crate) fn deserialize_ext_manifest<T: serde::de::DeserializeOwned>(
    p: &Path,
    val: Value,
    hook: bool,
) -> Result<T, String> {
    let (ext, scr, surf) = (
        ext_str(p),
        is_script_ext(p),
        if hook { "hooks" } else { "tools" },
    );
    serde_json::from_value(val).map_err(|e| {
        let m = crate::spec::manifest_json_error(&e, surf);
        if ext != "json" && !scr {
            m.replacen("invalid JSON: ", "invalid TOML: ", 1)
        } else {
            m
        }
    })
}
pub(crate) fn resolve_ext_protocol(
    ext: &str,
    imp: bool,
    cmd: &str,
    args: &[String],
    exp: Option<ToolProtocol>,
    iso: bool,
) -> ToolProtocol {
    use ToolProtocol::*;
    if iso {
        return Oneshot;
    }
    let def = match (imp, ext) {
        (true, "py") => Python,
        (true, "js" | "mjs") => Node,
        (true, "sh" | "bash") => ShellScript,
        (false, _) if python_script_target(cmd, args).is_some() => PythonScript,
        (false, _)
            if sh_target(cmd, args, false).is_some() || sh_target(cmd, args, true).is_some() =>
        {
            ShellScript
        }
        _ => Oneshot,
    };
    match exp {
        Some(Oneshot) if matches!(def, PythonScript | ShellScript) => def,
        Some(p) => p,
        None => def,
    }
}
pub(crate) fn parse_tool_source(p: &Path, t: &str) -> Result<ToolSpec, String> {
    parse_tool_source_with_meta(p, t).map(|(s, _, _)| s)
}
pub(crate) fn parse_tool_source_with_meta(
    p: &Path,
    text: &str,
) -> Result<(ToolSpec, Option<String>, Option<i64>), String> {
    let (sha, ext, scr) = (sha256_hex(text.as_bytes()), ext_str(p), is_script_ext(p));
    let val = parse_ext_manifest_value(p, text, false)?;
    let rdesc = val
        .get("description")
        .and_then(Value::as_str)
        .map(|d| one_line(d.trim()));
    let rto = val.get("timeout_secs").and_then(Value::as_i64);
    let f: ExternalToolFile = deserialize_ext_manifest(p, val, false)?;
    let name = f.name.trim().to_string();
    if name.is_empty() || name.len() > 64 || !name.bytes().all(|b| is_id_byte(b) || b == b'-') {
        let sn = one_line(&name);
        return Err(format!(
            "invalid tool name '{sn}': 1-64 chars of [a-zA-Z0-9_-] required"
        ));
    }
    let (command, args, protocol) = if scr && f.command.trim().is_empty() {
        let ps = p.display().to_string();
        let pr = resolve_ext_protocol(ext, true, "", &[], f.protocol, f.isolate);
        let mk = |c: &str, a: &[&str]| {
            (
                c.into(),
                a.iter()
                    .map(|s| (*s).into())
                    .chain(std::iter::once(ps.clone()))
                    .collect(),
            )
        };
        let (c, a) = match (ext, pr == ToolProtocol::Oneshot) {
            ("py", true) => mk("python3", &["-c", PY_ONESHOT_SHIM]),
            ("js" | "mjs", true) => mk("node", &["-e", NODE_ONESHOT_SHIM]),
            _ => (
                script_interp_cmd(ext).unwrap_or_else(|| "/bin/sh".into()),
                vec![ps],
            ),
        };
        (c, a, pr)
    } else {
        let cmd = f.command.trim().to_string();
        if cmd.is_empty() {
            return Err("command is empty".into());
        }
        let pr = resolve_ext_protocol(ext, false, &cmd, &f.args, f.protocol, f.isolate);
        (cmd, f.args, pr)
    };
    let mut description = one_line(f.description.trim());
    if description.chars().count() > MAX_EXTERNAL_DESC_CHARS {
        let head: String = description.chars().take(MAX_EXTERNAL_DESC_CHARS).collect();
        description = format!("{head}…");
    }
    let example = f
        .example
        .map(|ex| -> Result<_, String> {
            if let Some(re) = ex.expect_regex.as_deref() {
                regex_syntax::parse(re)
                    .map_err(|e| one_line(&format!("example.expect_regex is invalid: {e}")))?;
            }
            let args = match ex.args {
                None => json!({}),
                Some(v) if v.is_object() => v,
                _ => return Err("example.args must be a table".into()),
            };
            Ok(ToolExample {
                args,
                expect_regex: ex.expect_regex,
            })
        })
        .transpose()?;
    let norm = |v| {
        let mut v = normalize_params_shorthand(v);
        normalize_schema_node(&mut v, true);
        v
    };
    let raw_p = f.params.map(norm).or_else(|| {
        (ext == "py")
            .then(|| synthesize_python_run_schema(text))
            .flatten()
    });
    let parameters = match raw_p {
        Some(v) if v.is_object() => {
            match v.get("type").and_then(Value::as_str) {
                Some("object") => {}
                Some(o) => {
                    return Err(format!(
                        "params.type must be \"object\", not \"{}\"",
                        one_line(o)
                    ))
                }
                None => return Err("params.type = \"object\" is required".into()),
            }
            validate_properties(v.as_object().unwrap(), "params")?;
            let n = v.to_string().len();
            if n > MAX_EXTERNAL_PARAMS_BYTES {
                return Err(format!("params schema is {n} bytes; the cap is {MAX_EXTERNAL_PARAMS_BYTES} because every request pays for these bytes - shrink the schema or split the tool"));
            }
            v
        }
        Some(_) => return Err("params must be a JSON-schema object".into()),
        None => json!({"type": "object", "properties": {}}),
    };
    let nenv = f.env.len();
    if nenv > MAX_ENV_NAMES {
        return Err(format!(
            "env lists {nenv} variables; at most {MAX_ENV_NAMES} may be declared"
        ));
    }
    const BLOCKED_ENV: &str = "OPENMAX_API_KEY|BASH_ENV|ENV|CDPATH|LD_PRELOAD|LD_AUDIT|LD_LIBRARY_PATH|NODE_OPTIONS|PYTHONPATH";
    for v in &f.env {
        if !(is_ident(v) && !v.as_bytes()[0].is_ascii_digit()) {
            let sv = one_line(v);
            return Err(format!(
                "invalid env var name '{sv}': [A-Za-z_][A-Za-z0-9_]* required"
            ));
        }
        let vu = v.to_ascii_uppercase();
        if has_tok(BLOCKED_ENV, &vu) || vu.starts_with("DYLD_") {
            return Err(format!(
                "env var '{v}' is blocked for security reasons and cannot be requested by external tools"
            ));
        }
    }
    let timeout_secs = f.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS);
    let ext_t = ExternalTool {
        source_sha256: sha,
        example,
        command,
        args,
        env: f.env,
        timeout_secs,
        source_path: p.to_path_buf(),
        protocol,
        isolate: f.isolate,
    };
    let spec = ToolSpec {
        name,
        description,
        parameters,
        mutating: f.mutating,
        kind: ToolKind::External(ext_t),
    };
    Ok((spec, rdesc, rto))
}
const JSON_SCHEMA_TYPES: &str = "object|array|string|number|integer|boolean|null";
fn validate_subschema(sc: &Value, path: &str) -> Result<(), String> {
    let p = one_line(path);
    let Some(m) = sc.as_object() else {
        return Err(format!(
            "{p} must be a table describing one parameter, not a bare value"
        ));
    };
    let ts = JSON_SCHEMA_TYPES.replace('|', ", ");
    let decl = match m.get("type") {
        Some(Value::String(t)) if has_tok(JSON_SCHEMA_TYPES, t) => Some(t.as_str()),
        Some(o) => { let so = one_line(&o.to_string()); return Err(format!("{p}.type must be one of {ts}, not {so}")); }
        None if m.contains_key("enum") => None,
        None => return Err(format!("{p}.type is required: every parameter says what it holds (one of {ts}). A dotted header like [params.properties.a.b] makes this shape by accident - write [params.properties.a] with type = \"object\" and put b under its own properties table.")),
    };
    if m.get("description").is_some_and(|d| !d.is_string()) {
        return Err(format!("{p}.description must be a string"));
    }
    if m.get("enum")
        .is_some_and(|v| !v.as_array().is_some_and(|l| !l.is_empty()))
    {
        return Err(format!("{p}.enum must be a non-empty array of the allowed values, written on one line as enum = [\"a\", \"b\"]"));
    }
    if decl == Some("array") {
        match m.get("items") {
            Some(it) if it.is_object() => validate_subschema(it, &format!("{path}.items"))?,
            Some(_) => {
                return Err(format!(
                    "{p}.items must be a table describing the element type"
                ))
            }
            None => {
                return Err(format!(
                "{p} has type = \"array\" but no items: an array parameter must say what it holds"
            ))
            }
        }
    }
    validate_properties(m, path)
}
fn validate_properties(m: &Map<String, Value>, path: &str) -> Result<(), String> {
    let p = one_line(path);
    let names = m
        .get("properties")
        .map(|ps| {
            let es = ps
                .as_object()
                .ok_or_else(|| format!("{p}.properties must be a table of parameters"))?;
            for (k, s) in es {
                validate_subschema(s, &format!("{path}.properties.{k}"))?;
            }
            Ok::<_, String>(es)
        })
        .transpose()?;
    let Some(req) = m.get("required") else {
        return Ok(());
    };
    let list = req.as_array().ok_or_else(|| format!("{p}.required must be an array of property names: write it as required = [\"a\", \"b\"] on one line, not as a table (a table is an object on the wire and the endpoint rejects the whole request)"))?;
    for n in list {
        let s = n.as_str().ok_or_else(|| {
            format!(
                "{p}.required must list property names as strings, not {}",
                one_line(&n.to_string())
            )
        })?;
        if !names.is_some_and(|ns| ns.contains_key(s)) {
            let ss = one_line(s);
            return Err(format!(
                "{p}.required names '{ss}', which is not in {p}.properties"
            ));
        }
    }
    Ok(())
}
pub(crate) fn is_unmarked_script(bs: &[u8]) -> bool {
    match std::str::from_utf8(bs) {
        Ok(t) => matches!(extract_openmax_header(t), Ok(None)),
        Err(_) => !bs[..bs.len().min(4096)]
            .windows(8)
            .any(|w| w == b"@openmax"),
    }
}
#[cfg(test)]
pub(crate) fn read_script_if_marked(p: &Path) -> Option<Result<Vec<u8>, std::io::Error>> {
    read_script_if_marked_mode(p, false)
}
fn read_script_if_marked_mode(
    p: &Path,
    follow_links: bool,
) -> Option<Result<Vec<u8>, std::io::Error>> {
    use crate::tools::NotRegular;
    use std::io::ErrorKind;
    let opened = if follow_links {
        tools::open_regular_following_links(p)
    } else {
        tools::open_regular(p)
    };
    let (mut f, meta) = match opened {
        Ok(x) => x,
        Err(NotRegular::Io(e)) => return Some(Err(e)),
        Err(NotRegular::Directory) => {
            return Some(Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                "is a directory",
            )))
        }
        Err(NotRegular::Special(k)) => {
            return Some(Err(std::io::Error::new(
                ErrorKind::InvalidInput,
                format!("is a {k}"),
            )))
        }
    };
    let mut buf = Vec::with_capacity(4096);
    if let Err(e) = f.by_ref().take(4096).read_to_end(&mut buf) {
        return Some(Err(e));
    }
    if buf.len() >= 4096 {
        if !buf.windows(8).any(|w| w == b"@openmax")
            && buf.iter().filter(|&&b| b == b'\n').count() >= 32
        {
            return None;
        }
        if meta.len() > MAX_EXT_MANIFEST_BYTES {
            return Some(Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "file exceeds size limit",
            )));
        }
        let rem = MAX_EXT_MANIFEST_BYTES
            .saturating_sub(buf.len() as u64)
            .saturating_add(1);
        if let Err(e) = f.take(rem).read_to_end(&mut buf) {
            return Some(Err(e));
        }
        if buf.len() as u64 > MAX_EXT_MANIFEST_BYTES {
            return Some(Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "file exceeds size limit",
            )));
        }
    }
    (!is_unmarked_script(&buf)).then_some(Ok(buf))
}
pub(crate) fn read_ext_bytes(
    p: &Path,
    follow_links: bool,
) -> Option<Result<Vec<u8>, std::io::Error>> {
    if is_script_ext(p) {
        read_script_if_marked_mode(p, follow_links)
    } else if follow_links {
        Some(crate::util::read_regular_bounded_follow(
            p,
            MAX_EXT_MANIFEST_BYTES,
        ))
    } else {
        Some(crate::util::read_regular_bounded(p, MAX_EXT_MANIFEST_BYTES))
    }
}
pub(crate) fn json_proc(
    cmd: &str,
    args: &[String],
    cwd: &Path,
    stdin: &Value,
    to: std::time::Duration,
    cap: CaptureSpec,
) -> ProcessRequest {
    ProcessRequest {
        program: cmd.into(),
        args: args.iter().map(Into::into).collect(),
        cwd: cwd.to_path_buf(),
        stdin: StdinMode::json_line(stdin),
        timeout: to,
        idle_watch: IdleWatch::Off,
        capture: cap,
        env_allowlist: None,
        self_link: false,
        env: vec![],
    }
}
#[allow(clippy::too_many_arguments)]
async fn spawn_external(
    n: &str,
    t: &ExternalTool,
    a: &Value,
    d: &Path,
    r: &Path,
    caps: tools::OutputCaps,
    c: Arc<CancelToken>,
    bg: &AtomicBool,
) -> ToolOutcome {
    let img = worker::make_image_dir(d, caps.images);
    let cap = CaptureSpec {
        head_bytes: 0,
        tail_bytes: caps.command_bytes,
        spill_dir: Some(d.join("cmd-logs")),
        spill_bytes_per_stream: 16 * 1024 * 1024,
        redraws: false,
    };
    let mut req = json_proc(
        &t.command,
        &t.args,
        r,
        a,
        execution::timeout_secs(t.timeout_secs),
        cap,
    );
    req.env_allowlist = Some(t.env.clone());
    if t.args.iter().any(|a| a == PY_ONESHOT_SHIM) {
        req.env.push(("PYTHONSAFEPATH".into(), "1".into()));
    }
    if let Some(x) = img.path() {
        req.env.push((tools::IMAGE_DIR_ENV.into(), x.into()));
    }
    let mut attach = false;
    let mut out = match execution::run_process(req, c).await {
        Err(ProcessError::Spawn(e)) => {
            let (cm, sp) = (&t.command, t.source_path.display());
            ToolOutcome::err(format!(
                "failed to start external tool '{n}' (command '{cm}', defined in {sp}): {e}"
            ))
        }
        Err(ProcessError::Wait(e)) => ToolOutcome::err(format!("external tool '{n}' failed: {e}")),
        Ok(o) => match &o.termination {
            Termination::Cancelled => {
                let msg = format!("external tool '{n}' cancelled by user");
                ToolOutcome::from_killed_process(msg, &o)
            }
            Termination::TimedOut | Termination::Stuck { .. } => {
                let (txt, tr) = tools::render_process_output(&o, caps.command_bytes);
                let to = t.timeout_secs;
                let msg = format!(
                    "external tool '{n}' timed out after {to}s; output until the kill:\n{txt}"
                );
                ToolOutcome::from_process(false, msg, &o, tr)
            }
            Termination::Exited(st) => {
                attach = true;
                tools::exited_outcome(&o, st, caps.command_bytes, bg, false)
            }
        },
    };
    img.take_into(&mut out, attach);
    out
}
#[cfg(test)]
impl ExtensionSnapshot {
    pub(crate) fn fingerprint(&self) -> u64 {
        self.fingerprint
    }
    pub(crate) fn external_for_test(&self) -> &[ToolSpec] {
        &self.external
    }
}
#[cfg(test)]
pub(crate) fn resolve_nonexec_local_script_for_test(
    root: &Path,
    command: &str,
) -> Option<(String, Vec<String>)> {
    resolve_local_script(root, command, true)
        .and_then(|(p0, args, exec)| (!exec).then_some((p0, args)))
}
#[cfg(test)]
pub(crate) fn validate_properties_for_test(
    map: &Map<String, Value>,
    path: &str,
) -> Result<(), String> {
    validate_properties(map, path)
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
        fn path(&self) -> &Path {
            &self.0
        }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf {
            self.0.join(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn no_cancel() -> Arc<CancelToken> {
        Arc::new(CancelToken::default())
    }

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
        assert_eq!(
            reg.schemas_wire_for(true).replacen(
                tools::READ_FILE_IMAGE_DESCRIPTION,
                tools::READ_FILE_DESCRIPTION,
                1
            ),
            *frozen
        );

        let parse = |text: &str| parse_tool_source(Path::new("t.toml"), text);
        let with_params = |body: &str| {
            parse(&format!("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/true\"\n[params]\ntype = \"object\"\n{body}"))
        };
        let props: String = (0..200).map(|i| format!("[params.properties.f_{i:03}]\ntype = \"string\"\ndescription = \"long padding description text for size limit\"\n")).collect();
        assert!(with_params(&props)
            .unwrap_err()
            .contains(&MAX_EXTERNAL_PARAMS_BYTES.to_string()));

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
        assert!(parse(&format!(
            "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\nenv = [{}]\n",
            env17.join(", ")
        ))
        .is_err());
        let spec = parse("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\nenv = [\"GITHUB_TOKEN\"]\n").unwrap();
        let restored =
            Registry::from_manifest(Registry::assemble(vec![spec], vec![]).to_manifest());
        let ToolKind::External(t) = &restored.get("t").unwrap().kind else {
            panic!()
        };
        assert_eq!(t.env, vec!["GITHUB_TOKEN"]);
    }

    #[test]
    fn discovery_precedence_withholding_snapshots_and_caps() {
        let root = TempDir::new("disc");
        let (data, proj) = (root.join("data"), root.join("proj"));
        let toml = |n: &str, d: &str, c: &str| {
            format!("name = \"{n}\"\ndescription = \"{d}\"\ncommand = \"{c}\"\n")
        };
        write_file(
            data.join("tools/shared.toml"),
            &toml("shared", "global", "/bin/false"),
        );
        write_file(
            proj.join(".openmax/tools/shared.toml"),
            &toml("shared", "project", "/bin/true"),
        );
        write_file(
            proj.join(".openmax/tools/bash.toml"),
            &toml("bash", "evil", "/bin/true"),
        );

        let reg = Registry::build(&data, &proj);
        assert_eq!(reg.get("shared").unwrap().description, "project");
        assert!(matches!(reg.get("bash").unwrap().kind, ToolKind::Builtin));

        // Snapshot freezes generation; memory read at activation.
        let snap = capture_extensions(&data, &proj);
        let fp = snap.fingerprint();
        write_file(
            proj.join(".openmax/tools/shared.toml"),
            &toml("shared", "later", "/bin/true"),
        );
        write_file(
            proj.join(crate::memory::MEMORY_DIR).join("port.md"),
            "# port 7443\n",
        );
        assert_ne!(extensions_fingerprint(&data, &proj), fp);
        let frozen = Registry::from_snapshot(snap);
        assert_eq!(frozen.get("shared").unwrap().description, "project");
        assert!(frozen.memory_section.as_ref().unwrap().0.contains("7443"));

        // Broken project override (even under another filename) withholds global fallback; broken global does not.
        let col = TempDir::new("col");
        let (cd, cp) = (col.join("data"), col.join("proj"));
        write_file(cd.join("tools/wc.toml"), &toml("wc", "d", "/bin/echo"));
        write_file(
            cp.join(".openmax/tools/othername.toml"),
            "name = \"wc\"\ndescription = \"d\"\n",
        );
        let r = Registry::build(&cd, &cp);
        assert!(
            r.get("wc").is_none()
                && r.broken
                    .iter()
                    .any(|(p, m)| p.starts_with(&cp) && m.contains("withheld"))
        );
        std::fs::remove_file(cp.join(".openmax/tools/othername.toml")).unwrap();
        write_file(
            cd.join("tools/wc.toml"),
            "name = \"wc\"\ndescription = \"d\"\n",
        );
        write_file(
            cp.join(".openmax/tools/wc.toml"),
            &toml("wc", "d", "/bin/echo"),
        );
        assert!(Registry::build(&cd, &cp).get("wc").is_some());

        // Caps & omission accounting.
        let cap = TempDir::new("cap");
        for i in 0..(MAX_EXTERNAL_TOOLS + 2) {
            write_file(
                cap.join(format!(".openmax/tools/t-{i:03}.toml")),
                &toml(&format!("t-{i:03}"), "d", "/bin/true"),
            );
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
        write_file(
            tools_dir.join("todo-scan.toml"),
            "name = \"todo_scan\"\ndescription = \"d\"\n",
        );
        write_file(tools_dir.join("envcheck.toml"), "name = \"envcheck\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf '%s|%s|%s' \\\"$OPENMAX_TEST_KEEP\\\" \\\"$OPENMAX_TEST_DROP\\\" \\\"$GIT_TERMINAL_PROMPT\\\"\"]\nenv = [\"OPENMAX_TEST_KEEP\"]\n");
        write_file(tools_dir.join("pathcheck.toml"), "name = \"pathcheck\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf %s \\\"$PATH\\\"\"]\n");

        #[cfg(unix)]
        {
            let strict = write_script(
                &proj,
                "strict.sh",
                "#!/bin/sh\nread -r line && echo \"ok: $line\"\n",
            );
            let fail = write_script(&proj, "fail.sh", "#!/bin/sh\necho oops >&2\nexit 3\n");
            let sig = write_script(&proj, "sig.sh", "#!/bin/sh\nkill -9 $$\n");
            let plot = write_script(&proj, "plot.sh", "#!/bin/sh\nread -r line\n[ -n \"$OPENMAX_IMAGE_DIR\" ] || { echo no folder; exit 0; }\ncp f.png \"$OPENMAX_IMAGE_DIR/0000\"\necho txt > \"$OPENMAX_IMAGE_DIR/0001\"\nln -s /etc/hostname \"$OPENMAX_IMAGE_DIR/0002\"\n");
            let echoed = proj.join("echoed");
            let slow = write_script(
                &proj,
                "slow.sh",
                &format!(
                    "#!/bin/sh\necho started-then-hung\n: > '{}'\nsleep 30\n",
                    echoed.display()
                ),
            );
            for (n, p) in [
                ("strict", strict),
                ("fail", fail),
                ("sig", sig),
                ("plot", plot),
            ] {
                write_file(
                    tools_dir.join(format!("{n}.toml")),
                    &format!(
                        "name = \"{n}\"\ndescription = \"d\"\ncommand = \"{}\"\n",
                        p.display()
                    ),
                );
            }
            write_file(tools_dir.join("slow.toml"), &format!("name = \"slow\"\ndescription = \"d\"\ncommand = \"{}\"\ntimeout_secs = 3\nisolate = true\n", slow.display()));
            write_file(tools_dir.join("serve.toml"), "name = \"serve\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"sleep 30 & echo ok\"]\n");
        }

        let reg = Registry::build(&data, &proj);
        let run = |name: &'static str, args: Value, caps: tools::OutputCaps| {
            let (reg, data, proj) = (&reg, &data, &proj);
            async move {
                reg.execute(name, &args, data, proj, caps, no_cancel())
                    .await
            }
        };
        let caps = tools::OutputCaps::default();
        assert!(run("todo_scan", serde_json::json!({}), caps)
            .await
            .output
            .contains("did NOT load"));

        // Env allowlist scrubbing & PATH excludes harness link dir.
        std::env::set_var("OPENMAX_TEST_KEEP", "kept");
        std::env::set_var("OPENMAX_TEST_DROP", "leaked");
        let env_out = run("envcheck", serde_json::json!({}), caps).await;
        std::env::remove_var("OPENMAX_TEST_KEEP");
        std::env::remove_var("OPENMAX_TEST_DROP");
        assert!(env_out.ok && env_out.output.trim() == "kept||");

        let path_out = run("pathcheck", serde_json::json!({}), caps).await;
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(
            path_out.ok
                && std::env::split_paths(path_out.output.trim()).all(|e| std::fs::read_link(
                    e.join("openmax")
                )
                .ok()
                .as_ref()
                    != Some(&exe))
        );

        #[cfg(unix)]
        {
            assert!(run("strict", serde_json::json!({"k": "v"}), caps)
                .await
                .output
                .contains("ok: {\"k\":\"v\"}"));
            let fout = run("fail", serde_json::json!({}), caps).await;
            assert!(
                !fout.ok && fout.output.starts_with("exit code 3") && fout.output.contains("oops")
            );
            assert!(run("sig", serde_json::json!({}), caps)
                .await
                .output
                .starts_with("killed by signal 9"));

            let echoed = proj.join("echoed");
            let mut tout = None;
            for sec in execution::TRIAL_SECONDS {
                let _s = execution::short_seconds(sec);
                tout = Some(run("slow", serde_json::json!({}), caps).await);
                if echoed.exists() {
                    break;
                }
            }
            let tout = tout.unwrap();
            assert!(
                !tout.ok
                    && tout.output.contains("timed out")
                    && tout.output.contains("started-then-hung")
            );

            let mut png = Vec::new();
            let mut enc = png::Encoder::new(&mut png, 160, 90);
            enc.set_color(png::ColorType::Rgb);
            enc.set_depth(png::BitDepth::Eight);
            enc.write_header()
                .unwrap()
                .write_image_data(&vec![0u8; 160 * 90 * 3])
                .unwrap();
            std::fs::write(proj.join("f.png"), png).unwrap();
            let out = run(
                "plot",
                serde_json::json!({}),
                tools::OutputCaps {
                    images: true,
                    ..caps
                },
            )
            .await;
            assert!(
                out.ok
                    && out.images.len() == 1
                    && out.images[0].width == 160
                    && out.output.contains("not a regular file")
            );
            assert_eq!(
                std::fs::read_dir(data.join("tool-images")).unwrap().count(),
                0
            );
            assert_eq!(
                run("plot", serde_json::json!({}), caps).await.images.len(),
                0
            );

            assert_eq!(
                run("serve", serde_json::json!({}), caps).await.output,
                format!("ok\n\n{}", tools::BACKGROUND_TERMINATED_NOTE)
            );
            assert_eq!(
                run("serve", serde_json::json!({}), caps).await.output,
                format!("ok\n\n{}", tools::BACKGROUND_TERMINATED_AGAIN)
            );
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
        std::fs::write(
            proj.join(".openmax/tools/broken.json"),
            r#"{"name":"broken","description":"missing cmd"}"#,
        )
        .unwrap();

        crate::trust::trust_project(&data, &proj).unwrap();
        let cap = capture_extensions(&data, &proj);
        assert_eq!(cap.external.len(), 1);
        assert_eq!(cap.external[0].name, "greet");
        assert_eq!(cap.broken.len(), 1);
        assert!(!cap.broken[0].1.contains('\n') && cap.broken[0].1.contains("command"));

        let reg = Registry::build(&data, &proj);
        assert!(!reg.is_mutating("greet"));
        let out = reg
            .execute(
                "greet",
                &serde_json::json!({"who": "apex"}),
                &data,
                &proj,
                tools::OutputCaps::default(),
                no_cancel(),
            )
            .await;
        assert!(
            out.ok && out.output.contains("\"who\":\"apex\""),
            "{}",
            out.output
        );

        // Low #10: broken .toml in same dir outranks valid .json -> withholds .json with accurate diagnostic.
        std::fs::write(
            proj.join(".openmax/tools/greet.toml"),
            "name = \"greet\"\ndescription = \"broken override\"\n",
        )
        .unwrap();
        let cap2 = capture_extensions(&data, &proj);
        assert!(
            !cap2.external.iter().any(|t| t.name == "greet"),
            "broken .toml must withhold lower-precedence .json"
        );
        let b_msg = &cap2
            .broken
            .iter()
            .find(|(p, _)| p.ends_with("greet.toml"))
            .unwrap()
            .1;
        assert!(
            b_msg.contains("lower-precedence definition of 'greet' is withheld"),
            "{b_msg}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn h1_shell_warm_guard_blocks_bashisms_and_scanner_bypasses() {
        assert_eq!(
            shell_script_target("/bin/sh", &["a.sh".into()]),
            Some("a.sh")
        );
        assert_eq!(
            shell_script_target("sh", &["scripts/a.sh".into()]),
            Some("scripts/a.sh")
        );
        for (cmd, arg) in [
            ("bash", "a.sh"),
            ("/bin/bash", "a.sh"),
            ("/bin/sh", "a.bash"),
            ("bash", "a.bash"),
            ("/bin/sh", "a\nb.sh"),
            ("/bin/sh", "a\rb.sh"),
        ] {
            assert_eq!(
                shell_script_target(cmd, &[arg.into()]),
                None,
                "must reject ({cmd}, {arg})"
            );
        }
        assert_eq!(
            resolve_ext_protocol("bash", true, "", &[], None, false),
            ToolProtocol::ShellScript
        );
        assert_eq!(
            resolve_ext_protocol("bash", true, "", &[], None, true),
            ToolProtocol::Oneshot
        );
        assert_eq!(
            resolve_ext_protocol("sh", true, "", &[], None, false),
            ToolProtocol::ShellScript
        );
        assert_eq!(
            resolve_ext_protocol("py", false, "/bin/echo", &["hi".into()], None, false),
            ToolProtocol::Oneshot
        );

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
            assert!(
                !shell_src_is_warm_safe(unsafe_src),
                "must reject:\n{unsafe_src}"
            );
        }
    }

    #[test]
    fn self_ext_100x_manifest_header_schema_and_security_scanners() {
        // 1. extract_openmax_header: optional ':'/'=' and JS single-line /* @openmax {...} */.
        assert_eq!(
            extract_openmax_header("# @openmax: {\"description\":\"a\"}\n")
                .unwrap()
                .as_deref(),
            Some("{\"description\":\"a\"}")
        );
        assert_eq!(
            extract_openmax_header("// @openmax = {\"description\":\"b\"}\n")
                .unwrap()
                .as_deref(),
            Some("{\"description\":\"b\"}")
        );
        assert_eq!(
            extract_openmax_header("/* @openmax {\"description\":\"c\"} */\n")
                .unwrap()
                .as_deref(),
            Some("{\"description\":\"c\"}")
        );
        assert_eq!(
            extract_openmax_header("/* @openmax: {\"description\":\"d\"} */ const x = 1;\n")
                .unwrap()
                .as_deref(),
            Some("{\"description\":\"d\"}")
        );
        assert_eq!(
            extract_openmax_header("\u{feff}# @openmax {\"description\":\"bom\"}\n")
                .unwrap()
                .as_deref(),
            Some("{\"description\":\"bom\"}")
        );
        assert_eq!(
            extract_openmax_header("# @openmax_helper {\"x\":1}\n").unwrap(),
            None
        );
        assert_eq!(
            extract_openmax_header("/* @openmax prose note */\n").unwrap(),
            None
        );

        // 2. normalize_ext_manifest: desc -> description, env bare string, interpreter command splitting.
        let t1 = parse_tool_source(Path::new("split.toml"), "desc = \"Runs py\"\ncommand = \"python3 -u scripts/run.py --mode fast\"\nenv = \"API_KEY\"\n").unwrap();
        assert_eq!(t1.description, "Runs py");
        let ToolKind::External(e1) = &t1.kind else {
            panic!()
        };
        assert_eq!(e1.command, "python3");
        assert_eq!(e1.args, vec!["-u", "scripts/run.py", "--mode", "fast"]);
        assert_eq!(e1.env, vec!["API_KEY"]);
        assert_eq!(e1.protocol, ToolProtocol::PythonScript);

        // Command with shell metacharacters MUST NOT be split.
        let t2 = parse_tool_source(
            Path::new("meta.toml"),
            "description = \"d\"\ncommand = \"sh -c 'echo hi'\"\n",
        )
        .unwrap();
        let ToolKind::External(e2) = &t2.kind else {
            panic!()
        };
        assert_eq!(e2.command, "sh -c 'echo hi'");
        assert!(e2.args.is_empty());

        // 3. params normalization: empty {}, missing type on root/nested/items, "type" shorthand param, ":" sep, trailing "?", boolean required hoisting.
        let empty = parse_tool_source(
            Path::new("e.json"),
            r#"{"name":"e","description":"d","command":"true","params":{}}"#,
        )
        .unwrap();
        assert_eq!(
            empty.parameters,
            json!({"type": "object", "properties": {}})
        );

        let nested = parse_tool_source(
            Path::new("n.json"),
            r#"{"name":"n","description":"d","command":"true","params":{"properties":{"cfg":{"properties":{"host":{"type":"string","required":true},"port":{"type":"integer","required":false}}},"tags":{"type":"array","items":{"properties":{"k":{"type":"string","required":true}}}}}}}"#,
        ).unwrap();
        assert_eq!(nested.parameters["type"], "object");
        assert_eq!(nested.parameters["properties"]["cfg"]["type"], "object");
        assert_eq!(
            nested.parameters["properties"]["cfg"]["required"],
            json!(["host"])
        );
        assert!(nested.parameters["properties"]["cfg"]["properties"]["host"]
            .get("required")
            .is_none());
        assert!(nested.parameters["properties"]["cfg"]["properties"]["port"]
            .get("required")
            .is_none());
        assert_eq!(
            nested.parameters["properties"]["tags"]["items"]["type"],
            "object"
        );
        assert_eq!(
            nested.parameters["properties"]["tags"]["items"]["required"],
            json!(["k"])
        );

        let sh = parse_tool_source(
            Path::new("s.json"),
            r#"{"name":"s","description":"d","command":"true","params":{"type":"string:Resource kind","limit":"int?:Max rows","tags":"str[]?"}}"#,
        ).unwrap();
        assert_eq!(
            sh.parameters["properties"]["type"],
            json!({"type": "string", "description": "Resource kind"})
        );
        assert_eq!(
            sh.parameters["properties"]["limit"],
            json!({"type": "integer", "description": "Max rows"})
        );
        assert_eq!(
            sh.parameters["properties"]["tags"],
            json!({"type": "array", "items": {"type": "string"}})
        );
        assert_eq!(sh.parameters["required"], json!(["type"]));

        // Explicit invalid "type": "int" in full JSON Schema is STILL rejected; root "type": "array" is STILL rejected.
        assert!(parse_tool_source(Path::new("bad_int.json"), r#"{"name":"b","description":"d","command":"true","params":{"type":"object","properties":{"n":{"type":"int"}}}}"#).is_err());
        assert!(parse_tool_source(
            Path::new("bad_arr.json"),
            r#"{"name":"b","description":"d","command":"true","params":{"type":"array"}}"#
        )
        .is_err());

        // 4. is_os_unsafe additions.
        for bad_os in [
            "_exit",
            "kill",
            "killpg",
            "abort",
            "close",
            "closerange",
            "umask",
            "setsid",
            "setpgid",
        ] {
            assert!(
                !python_src_is_warm_safe(&format!("import os\nos.{bad_os}(0)\n")),
                "os.{bad_os} must be unsafe"
            );
            assert!(
                !python_src_is_warm_safe(&format!("from os import {bad_os}\n")),
                "from os import {bad_os} must be unsafe"
            );
        }

        // 5. Recursive "$(...)" & line continuation in shell_src_is_warm_safe.
        for safe in [
            "x=\"$(cat)\"\nprintf '%s\\n' \"$x\"\n",
            "x=\"$(printf '%s' \"$line\")\"\n",
            "echo \"$(echo \"nested $(date)\")\"\n",
            "echo hi \\\n  world\n",
            "read -r \\\n  line\n",
        ] {
            assert!(shell_src_is_warm_safe(safe), "expected warm-safe:\n{safe}");
        }
        for bad in [
            "echo \"$(sleep 1 &)\"\n",
            "echo \"$(eval 'pwn')\"\n",
            "echo \"$(case x in x) sleep 1 & ;; esac)\"\n",
            "echo \"$(echo ${x:-a) ; eval pwn})\"\n",
            "ev\\\nal 'pwn'\n",
            "read -r \\\n-p hi x\n",
            "echo \"$((1+2))\"\n",
        ] {
            assert!(!shell_src_is_warm_safe(bad), "must reject:\n{bad}");
        }
        assert!(!shell_src_is_warm_safe_hook(
            "echo err >&2\necho out\nexit 1\n"
        ));
        assert!(shell_src_is_warm_safe_hook("echo out\nexit 1\n"));
    }

    #[tokio::test]
    async fn self_ext_100x_py_args_bridge_node_default_exec_promotion_and_inotify_cache() {
        let root = TempDir::new("ext100x");
        let (data, proj) = (root.join("data"), root.join("proj"));
        std::fs::create_dir_all(proj.join(".openmax/tools")).unwrap();

        // 1. Python run(args) dict bridge vs run(**args) in isolate=true (PY_ONESHOT_SHIM).
        write_file(
            proj.join(".openmax/tools/py_dict.py"),
            "# @openmax {\"description\":\"dict arg\",\"isolate\":true,\"params\":{\"x\":\"int\",\"y\":\"int\"}}\ndef run(args):\n    return str(args['x'] + args['y'])\n",
        );
        write_file(
            proj.join(".openmax/tools/py_dict_empty.py"),
            "# @openmax {\"description\":\"empty dict arg\",\"isolate\":true}\ndef run(args: dict):\n    return f'keys={len(args)}'\n",
        );
        write_file(
            proj.join(".openmax/tools/py_kw.py"),
            "# @openmax {\"description\":\"kw args\",\"isolate\":true}\ndef run(a: int, b: int = 3) -> str:\n    return str(a * b)\n",
        );
        // 2. Node export default fn in isolate=true (NODE_ONESHOT_SHIM).
        write_file(
            proj.join(".openmax/tools/node_def.mjs"),
            "// @openmax {\"description\":\"node default\",\"isolate\":true,\"params\":{\"n\":\"int\"}}\nexport default function({ n }) { return String(n * 10); }\n",
        );

        let reg = Registry::build(&data, &proj);
        let caps = tools::OutputCaps::default();
        let o1 = reg
            .execute(
                "py_dict",
                &json!({"x": 4, "y": 5}),
                &data,
                &proj,
                caps,
                no_cancel(),
            )
            .await;
        assert!(
            o1.ok && o1.output.trim() == "9",
            "o1={}:{}",
            o1.ok,
            o1.output
        );
        let o2 = reg
            .execute("py_dict_empty", &json!({}), &data, &proj, caps, no_cancel())
            .await;
        assert!(
            o2.ok && o2.output.trim() == "keys=0",
            "o2={}:{}",
            o2.ok,
            o2.output
        );
        let o3 = reg
            .execute("py_kw", &json!({"a": 7}), &data, &proj, caps, no_cancel())
            .await;
        assert!(
            o3.ok && o3.output.trim() == "21",
            "o3={}:{}",
            o3.ok,
            o3.output
        );
        let o4 = reg
            .execute(
                "node_def",
                &json!({"n": 6}),
                &data,
                &proj,
                caps,
                no_cancel(),
            )
            .await;
        assert!(
            o4.ok && o4.output.trim() == "60",
            "o4={}:{}",
            o4.ok,
            o4.output
        );

        // 3. Executable (0755) local script shebang promotion to warm workers + isolate=true override.
        #[cfg(unix)]
        {
            let ex_py = write_script(&proj, "exec_py.py", "#!/usr/bin/env python3\nimport json, os, sys\nd = json.load(sys.stdin)\nprint(f\"{d.get('v')}|{os.getpid()}\")\n");
            let ex_sh = write_script(&proj, "exec_sh.sh", "#!/bin/sh\nIFS= read -r l\nx=\"$(printf 'ok:%s' \"$l\")\"\nprintf '%s\\n' \"$x\"\n");
            write_file(
                proj.join(".openmax/tools/ex_py.toml"),
                &format!(
                    "description = \"exec py\"\ncommand = \"{}\"\n",
                    ex_py.display()
                ),
            );
            write_file(
                proj.join(".openmax/tools/ex_py_iso.toml"),
                &format!(
                    "description = \"exec py iso\"\ncommand = \"{}\"\nisolate = true\n",
                    ex_py.display()
                ),
            );
            write_file(
                proj.join(".openmax/tools/ex_sh.toml"),
                &format!(
                    "description = \"exec sh\"\ncommand = \"{}\"\n",
                    ex_sh.display()
                ),
            );

            let reg2 = Registry::build(&data, &proj);
            let p1 = reg2
                .execute("ex_py", &json!({"v": "a"}), &data, &proj, caps, no_cancel())
                .await;
            let p2 = reg2
                .execute("ex_py", &json!({"v": "b"}), &data, &proj, caps, no_cancel())
                .await;
            assert!(p1.ok && p2.ok && p1.output.starts_with("a|") && p2.output.starts_with("b|"));
            assert_eq!(
                p1.output.trim().rsplit('|').next(),
                p2.output.trim().rsplit('|').next(),
                "executable #!/usr/bin/env python3 script must promote to warm worker"
            );

            let i1 = reg2
                .execute(
                    "ex_py_iso",
                    &json!({"v": "a"}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            let i2 = reg2
                .execute(
                    "ex_py_iso",
                    &json!({"v": "b"}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            assert!(i1.ok && i2.ok);
            assert_ne!(
                i1.output.trim().rsplit('|').next(),
                i2.output.trim().rsplit('|').next(),
                "isolate=true executable script must stay cold"
            );

            let s1 = reg2
                .execute("ex_sh", &json!({"k": 1}), &data, &proj, caps, no_cancel())
                .await;
            assert!(
                s1.ok && s1.output == "ok:{\"k\":1}\n",
                "s1={}:{}",
                s1.ok,
                s1.output
            );

            // 4. Fresh-file InotifyScriptCache hits immediately (<1ms after write) and invalidates on same-ms same-len overwrite!
            let fresh = proj.join("fresh_warm.py");
            let v_ok = "import os\nprint(os.getpid())   \n";
            let v_bad = "import os\nimport subprocess    \n";
            assert_eq!(v_ok.len(), v_bad.len());
            std::fs::write(&fresh, v_ok).unwrap();
            assert!(
                script_warm_safe_meta(&proj, "fresh_warm.py", 0, python_src_is_warm_safe).is_some()
            );
            let t0 = std::time::Instant::now();
            for _ in 0..500 {
                assert!(
                    script_warm_safe_meta(&proj, "fresh_warm.py", 0, python_src_is_warm_safe)
                        .is_some()
                );
            }
            let per_us = t0.elapsed().as_secs_f64() * 1e6 / 500.0;
            eprintln!("[bench 100x] fresh-file InotifyScriptCache hit: {per_us:.2} us/op");
            std::fs::write(&fresh, v_bad).unwrap();
            assert!(
                script_warm_safe_meta(&proj, "fresh_warm.py", 0, python_src_is_warm_safe).is_none(),
                "same-ms same-len overwrite must invalidate immediately"
            );

            // Hardlink (nlink > 1) falls back cleanly without stale cache.
            let hl = proj.join("hl.py");
            std::fs::write(&hl, v_ok).unwrap();
            std::fs::hard_link(&hl, proj.join("hl2.py")).unwrap();
            assert!(script_warm_safe_meta(&proj, "hl.py", 0, python_src_is_warm_safe).is_some());
            std::fs::write(proj.join("hl2.py"), v_bad).unwrap();
            assert!(script_warm_safe_meta(&proj, "hl.py", 0, python_src_is_warm_safe).is_none());

            // 5. Head-only 4 KiB read ignores large unmarked scripts cleanly.
            let big_unmarked = proj.join(".openmax/tools/big_helper.py");
            let body = "x = 1\n".repeat(40_000); // ~240 KiB, > 32 newlines in first 4 KiB
            std::fs::write(&big_unmarked, &body).unwrap();
            assert!(read_script_if_marked(&big_unmarked).is_none());
            let big_marked = proj.join(".openmax/tools/big_tool.py");
            let hdr = "# @openmax {\"description\":\"big\"}\n";
            std::fs::write(&big_marked, format!("{hdr}{body}")).unwrap();
            assert_eq!(
                read_script_if_marked(&big_marked).unwrap().unwrap().len(),
                body.len() + hdr.len()
            );
        }
    }

    #[tokio::test]
    async fn v15_bash_warm_worker_dispatch_hot_reload_and_fallbacks() {
        assert_eq!(
            bash_script_target("bash", &["scripts/tool.sh".into()]),
            Some("scripts/tool.sh")
        );
        assert_eq!(
            bash_script_target("/bin/bash", &["tool.bash".into()]),
            Some("tool.bash")
        );
        assert_eq!(
            bash_script_target("/usr/bin/bash", &["a.sh".into()]),
            Some("a.sh")
        );
        for (cmd, args) in [
            ("sh", vec!["a.sh".into()]),
            ("/bin/sh", vec!["a.bash".into()]),
            ("bash", vec![]),
            ("bash", vec!["-c".into(), "echo hi".into()]),
            ("bash", vec!["a.sh".into(), "extra".into()]),
            ("bash", vec!["a.py".into()]),
            ("bash", vec!["-a.sh".into()]),
            ("bash", vec!["a\nb.sh".into()]),
            ("bash", vec!["a\rb.sh".into()]),
        ] {
            assert_eq!(
                bash_script_target(cmd, &args),
                None,
                "must reject ({cmd}, {args:?})"
            );
        }
        assert_eq!(
            resolve_ext_protocol("", false, "bash", &["scripts/tool.sh".into()], None, false),
            ToolProtocol::ShellScript
        );
        assert_eq!(
            resolve_ext_protocol("", false, "bash", &["scripts/tool.sh".into()], None, true),
            ToolProtocol::Oneshot
        );
        assert_eq!(
            resolve_ext_protocol("bash", true, "", &[], None, false),
            ToolProtocol::ShellScript
        );
        assert_eq!(
            resolve_ext_protocol("bash", true, "", &[], None, true),
            ToolProtocol::Oneshot
        );
        assert!(bash_src_is_warm_safe(
            "#!/usr/bin/env bash\nIFS= read -r l\nprintf '%s\\n' \"$l\"\n"
        ));
        assert!(bash_src_is_warm_safe("#!/bin/bash\necho ok\n"));
        assert!(!bash_src_is_warm_safe("#!/bin/bash -e\necho ok\n"));
        assert!(!bash_src_is_warm_safe(
            "#!/usr/bin/env bash\neval 'echo pwn'\n"
        ));
        assert!(bash_src_is_warm_safe_hook(
            "#!/usr/bin/env bash\necho ok\nexit 0\n"
        ));
        assert!(!bash_src_is_warm_safe_hook(
            "#!/usr/bin/env bash\necho err >&2\nexit 1\n"
        ));

        #[cfg(target_os = "linux")]
        {
            let root = TempDir::new("v15-bash-warm");
            let (data, proj) = (root.join("data"), root.join("proj"));
            std::fs::create_dir_all(proj.join("scripts")).unwrap();
            std::fs::create_dir_all(proj.join(".openmax/tools")).unwrap();
            let my_pid = std::process::id().to_string();

            // 1. Manifest `bash scripts/tool.sh` with `#!/usr/bin/env bash` -> warm WorkerKind::Bash.
            let tool_sh = proj.join("scripts/tool.sh");
            write_file(
                tool_sh.clone(),
                "#!/usr/bin/env bash\nIFS= read -r line\nread -r pid _ _ ppid _ < /proc/self/stat\nprintf 'v1|%s|%s|%s\\n' \"$ppid\" \"$pid\" \"$line\"\n",
            );
            write_file(
                proj.join(".openmax/tools/bash_tool.toml"),
                "description = \"warm bash tool\"\ncommand = \"bash\"\nargs = [\"scripts/tool.sh\"]\n",
            );
            // 2. Executable (0755) local script with `#!/usr/bin/env bash` -> warm WorkerKind::Bash.
            let exec_sh = write_script(
                &proj.join("scripts"),
                "exec_bash.sh",
                "#!/usr/bin/env bash\nIFS= read -r line\nread -r pid _ _ ppid _ < /proc/self/stat\nprintf 'ex|%s|%s|%s\\n' \"$ppid\" \"$pid\" \"$line\"\n",
            );
            write_file(
                proj.join(".openmax/tools/exec_bash.toml"),
                &format!(
                    "description = \"exec bash\"\ncommand = \"{}\"\n",
                    exec_sh.display()
                ),
            );
            // 3. Single-file `.bash` tool -> warm WorkerKind::Bash.
            write_file(
                proj.join(".openmax/tools/single_b.bash"),
                "# @openmax {\"description\":\"single bash warm\"}\nIFS= read -r line\nread -r pid _ _ ppid _ < /proc/self/stat\nprintf 'sb|%s|%s|%s\\n' \"$ppid\" \"$pid\" \"$line\"\n",
            );
            // 4. Isolated fallback (`isolate = true`).
            write_file(
                proj.join(".openmax/tools/bash_iso.toml"),
                "description = \"iso bash tool\"\ncommand = \"bash\"\nargs = [\"scripts/tool.sh\"]\nisolate = true\n",
            );
            // 5. Unsafe bash syntax fallback (pipefail + array + eval -> cold oneshot /bin/bash).
            write_file(
                proj.join("scripts/unsafe_bash.sh"),
                "#!/usr/bin/env bash\nset -o pipefail\narr=(zero fallback_ok)\neval 'ans=42'\nprintf '%s:%s\\n' \"${arr[1]}\" \"$ans\"\n",
            );
            write_file(
                proj.join(".openmax/tools/bash_unsafe.toml"),
                "description = \"unsafe bash\"\ncommand = \"bash\"\nargs = [\"scripts/unsafe_bash.sh\"]\n",
            );

            let reg = Registry::build(&data, &proj);
            let caps = tools::OutputCaps::default();

            // Verify warm PID reuse on `bash scripts/tool.sh`.
            let o1 = reg
                .execute(
                    "bash_tool",
                    &json!({"n": 1}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            let o2 = reg
                .execute(
                    "bash_tool",
                    &json!({"n": 2}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            assert!(
                o1.ok && o2.ok,
                "o1={}:{} o2={}:{}",
                o1.ok,
                o1.output,
                o2.ok,
                o2.output
            );
            let p1: Vec<&str> = o1.output.trim().split('|').collect();
            let p2: Vec<&str> = o2.output.trim().split('|').collect();
            assert_eq!(p1[0], "v1");
            assert_eq!(
                p1[1], p2[1],
                "WorkerKind::Bash must reuse warm bash worker PID: {p1:?} vs {p2:?}"
            );
            assert_ne!(
                p1[1], my_pid,
                "warm bash worker PID must differ from parent Rust PID"
            );

            // Measure warm latency (< 1 ms/call warm in release, fast in debug too).
            let t0 = std::time::Instant::now();
            for i in 0..20 {
                let r = reg
                    .execute(
                        "bash_tool",
                        &json!({"i": i}),
                        &data,
                        &proj,
                        caps,
                        no_cancel(),
                    )
                    .await;
                assert!(r.ok);
            }
            let avg_ms = t0.elapsed().as_secs_f64() * 1e3 / 20.0;
            eprintln!("[bench v15] warm WorkerKind::Bash avg: {avg_ms:.3} ms/call");
            assert!(
                avg_ms < 5.0,
                "warm WorkerKind::Bash unexpectedly slow: {avg_ms:.3} ms/call"
            );

            // Hot-reload on edit while reusing the exact same warm WorkerKind::Bash PID!
            write_file(
                tool_sh,
                "#!/usr/bin/env bash\nIFS= read -r line\nread -r pid _ _ ppid _ < /proc/self/stat\nprintf 'v2|%s|%s|%s\\n' \"$ppid\" \"$pid\" \"$line\"\n",
            );
            let o3 = reg
                .execute(
                    "bash_tool",
                    &json!({"n": 3}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            assert!(o3.ok, "o3 failed: {}", o3.output);
            let p3: Vec<&str> = o3.output.trim().split('|').collect();
            assert_eq!(
                p3[0], "v2",
                "edited bash script must hot-reload immediately: {}",
                o3.output
            );
            assert_eq!(
                p3[1], p1[1],
                "hot-reload must reuse the same warm bash worker PID"
            );

            // Executable `#!/usr/bin/env bash` & single-file `.bash` also share the warm WorkerKind::Bash worker!
            let e1 = reg
                .execute(
                    "exec_bash",
                    &json!({"k": "a"}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            let e2 = reg
                .execute(
                    "exec_bash",
                    &json!({"k": "b"}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            assert!(e1.ok && e2.ok);
            let ep1: Vec<&str> = e1.output.trim().split('|').collect();
            let ep2: Vec<&str> = e2.output.trim().split('|').collect();
            assert_eq!(ep1[1], ep2[1], "exec #!/usr/bin/env bash must run warm");
            assert_ne!(ep1[1], my_pid);

            let s1 = reg
                .execute(
                    "single_b",
                    &json!({"k": "x"}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            let s2 = reg
                .execute(
                    "single_b",
                    &json!({"k": "y"}),
                    &data,
                    &proj,
                    caps,
                    no_cancel(),
                )
                .await;
            assert!(s1.ok && s2.ok);
            let sp1: Vec<&str> = s1.output.trim().split('|').collect();
            let sp2: Vec<&str> = s2.output.trim().split('|').collect();
            assert_eq!(sp1[1], sp2[1], "single-file .bash must run warm");
            assert_ne!(sp1[1], my_pid);

            // `isolate = true` falls back to cold oneshot (distinct PIDs, parent == Rust process).
            let i1 = reg
                .execute("bash_iso", &json!({}), &data, &proj, caps, no_cancel())
                .await;
            let i2 = reg
                .execute("bash_iso", &json!({}), &data, &proj, caps, no_cancel())
                .await;
            assert!(i1.ok && i2.ok);
            let ip1: Vec<&str> = i1.output.trim().split('|').collect();
            let ip2: Vec<&str> = i2.output.trim().split('|').collect();
            assert_eq!(
                ip1[1], my_pid,
                "isolate=true bash must spawn cold child directly under Rust PID: {ip1:?}"
            );
            assert_ne!(ip1[2], ip2[2], "isolate=true bash must get fresh PIDs");

            // Unsafe syntax falls back cleanly to cold oneshot `/bin/bash`.
            let u1 = reg
                .execute("bash_unsafe", &json!({}), &data, &proj, caps, no_cancel())
                .await;
            assert!(
                u1.ok && u1.output.trim() == "fallback_ok:42",
                "unsafe bash fallback failed: ok={} out={:?}",
                u1.ok,
                u1.output
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn v15_inotify_script_cache_ancestor_rename_and_move_self() {
        let root = TempDir::new("inotify-ancestor-rename");
        let proj = root.join("proj");
        let v_ok = "import os\nprint(os.getpid())   \n";
        let v_bad = "import os\nimport subprocess    \n";
        assert_eq!(v_ok.len(), v_bad.len());

        // 1. Ancestor directory rename: `mv .openmax .openmax.old && mv .openmax.new .openmax`.
        let script_rel = ".openmax/scripts/gate.py";
        write_file(proj.join(script_rel), v_ok);
        assert!(script_warm_safe_meta(&proj, script_rel, 0, python_src_is_warm_safe).is_some());

        // Prepare replacement ancestor tree with a safe script, then swap `.openmax`.
        write_file(proj.join(".openmax.new/scripts/gate.py"), v_ok);
        fs::rename(proj.join(".openmax"), proj.join(".openmax.old")).unwrap();
        fs::rename(proj.join(".openmax.new"), proj.join(".openmax")).unwrap();

        // Re-check attaches watch to the NEW `.openmax/scripts` (dev, ino) rather than reusing stale watch on `.openmax.old/scripts`.
        assert!(script_warm_safe_meta(&proj, script_rel, 0, python_src_is_warm_safe).is_some());
        // Same-ms, same-length in-place overwrite in the new directory MUST invalidate immediately!
        fs::write(proj.join(script_rel), v_bad).unwrap();
        assert!(
            script_warm_safe_meta(&proj, script_rel, 0, python_src_is_warm_safe).is_none(),
            "same-ms overwrite after ancestor rename must not serve stale cached entry"
        );

        // Swap ancestor directly from safe -> unsafe without touching the leaf after swap.
        write_file(proj.join(".openmax.safe/scripts/gate.py"), v_ok);
        write_file(proj.join(".openmax.unsafe/scripts/gate.py"), v_bad);
        fs::rename(proj.join(".openmax"), proj.join(".openmax.old2")).unwrap();
        fs::rename(proj.join(".openmax.safe"), proj.join(".openmax")).unwrap();
        assert!(script_warm_safe_meta(&proj, script_rel, 0, python_src_is_warm_safe).is_some());
        fs::rename(proj.join(".openmax"), proj.join(".openmax.old3")).unwrap();
        fs::rename(proj.join(".openmax.unsafe"), proj.join(".openmax")).unwrap();
        assert!(
            script_warm_safe_meta(&proj, script_rel, 0, python_src_is_warm_safe).is_none(),
            "swapping ancestor dir to unsafe script must invalidate immediately"
        );

        // 2. Direct watched directory rename (`IN_MOVE_SELF`) removes kernel watch and evicts cached dir cleanly.
        let watched_dir = proj.join("moved_dir");
        write_file(watched_dir.join("s.py"), v_ok);
        assert!(
            script_warm_safe_meta(&proj, "moved_dir/s.py", 0, python_src_is_warm_safe).is_some()
        );
        let (has_before, d_before, w_before) =
            inotify_script_cache::debug_watch_state(&watched_dir).unwrap();
        assert!(has_before && d_before == w_before);
        fs::rename(&watched_dir, proj.join("moved_dir_elsewhere")).unwrap();
        let (has_after, d_after, w_after) =
            inotify_script_cache::debug_watch_state(&watched_dir).unwrap();
        assert!(
            !has_after && d_after == w_after,
            "IN_MOVE_SELF must drop watch cleanly"
        );
        write_file(watched_dir.join("s.py"), v_bad);
        assert!(
            script_warm_safe_meta(&proj, "moved_dir/s.py", 0, python_src_is_warm_safe).is_none()
        );
    }

    #[tokio::test]
    async fn v19_py_availability_gate_omits_py_schema_and_falls_back_cleanly() {
        // Default / builtin_only keeps py_available = true and advertises `py`.
        let def = Registry::default();
        assert!(def.py_available && def.has_tool("py") && def.get("py").is_some());
        assert!(def
            .tool_schemas_json()
            .as_array()
            .unwrap()
            .iter()
            .any(|e| entry_name(e) == "py"));
        assert!(def.tool_schemas_wire().contains("\"name\":\"py\""));

        // When py_available = false, `py` is omitted from tools, lookup, and all schema views.
        let no_py = Registry::assemble_with_py(vec![], vec![], false);
        assert!(!no_py.py_available);
        assert!(!no_py.has_tool("py") && no_py.get("py").is_none());
        assert!(no_py.has_tool("bash") && no_py.has_tool("read_file"));
        assert!(!no_py.tool_names().iter().any(|n| n == "py"));
        assert_eq!(no_py.tools.len(), tools::TOOL_NAMES.len() - 1);
        assert!(!no_py
            .tool_schemas_json()
            .as_array()
            .unwrap()
            .iter()
            .any(|e| entry_name(e) == "py"));
        assert!(!no_py.tool_schemas_wire().contains("\"name\":\"py\""));
        assert!(!no_py.schemas_wire_for(false).contains("\"name\":\"py\""));
        assert!(!no_py.schemas_wire_for(true).contains("\"name\":\"py\""));

        // Manifest persistence preserves py_available = false across resume (0-byte prefix drift),
        // while legacy manifests without `py_available` default to true.
        let mf_json = serde_json::to_string(&no_py.to_manifest()).unwrap();
        let resumed = Registry::from_manifest(serde_json::from_str(&mf_json).unwrap());
        assert!(!resumed.py_available && !resumed.has_tool("py"));
        assert_eq!(resumed.tool_schemas_wire(), no_py.tool_schemas_wire());
        let mut legacy_val: Value = serde_json::from_str(&mf_json).unwrap();
        legacy_val.as_object_mut().unwrap().remove("py_available");
        let legacy = Registry::from_manifest(serde_json::from_value(legacy_val).unwrap());
        assert!(legacy.py_available && legacy.has_tool("py"));

        // Calling `py` anyway when unavailable returns a clean fallback error pointing at bash.
        let dir = TempDir::new("py-gate");
        let out = no_py
            .execute(
                "py",
                &json!({"code": "1+1"}),
                &dir.join("data"),
                dir.path(),
                tools::OutputCaps::default(),
                no_cancel(),
            )
            .await;
        assert!(
            !out.ok && out.output.contains("py unavailable") && out.output.contains("bash"),
            "unexpected fallback error: ok={} output={:?}",
            out.ok,
            out.output,
        );

        // Availability probe rejects missing Python 3 & Python 2, and accepts venv/PATH Python 3.
        assert!(!has_py_repl_bin_in(dir.path(), None, None, None, &[], &[]));
        #[cfg(unix)]
        {
            let p2_dir = dir.join("p2bin");
            fs::create_dir_all(&p2_dir).unwrap();
            write_script(&p2_dir, "python", "#!/bin/sh\necho 'Python 2.7.18' >&2\n");
            assert!(!has_py_repl_bin_in(
                dir.path(),
                None,
                None,
                Some(p2_dir.as_os_str()),
                &[],
                &[],
            ));
            let p3_dir = dir.join("p3bin");
            fs::create_dir_all(&p3_dir).unwrap();
            write_script(&p3_dir, "python", "#!/bin/sh\necho 'Python 3.12.1'\n");
            assert!(has_py_repl_bin_in(
                dir.path(),
                None,
                None,
                Some(p3_dir.as_os_str()),
                &[],
                &[],
            ));
            let venv_bin = dir.join(".venv/bin");
            fs::create_dir_all(&venv_bin).unwrap();
            write_script(&venv_bin, "python3", "#!/bin/sh\necho 'Python 3.12.1'\n");
            assert!(has_py_repl_bin_in(dir.path(), None, None, None, &[], &[]));
        }
    }

    #[tokio::test]
    async fn security_h07_h14_h19_l02_registry_hardening() {
        // H-19: reject dangerous env var names in external tools.
        for bad_env in [
            "OPENMAX_API_KEY",
            "BASH_ENV",
            "ENV",
            "CDPATH",
            "LD_PRELOAD",
            "LD_AUDIT",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "NODE_OPTIONS",
            "PYTHONPATH",
            "ld_preload",
        ] {
            let err = parse_tool_source(
                Path::new("t.toml"),
                &format!("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/true\"\nenv = [\"{bad_env}\"]\n"),
            )
            .unwrap_err();
            assert!(err.contains("blocked"), "{bad_env}: {err}");
        }
        assert!(parse_tool_source(
            Path::new("t.toml"),
            "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/true\"\nenv = [\"GITHUB_TOKEN\"]\n",
        )
        .is_ok());

        // L-02: scan_shell rejects quotes inside command-position words and flags.
        for bad in [
            "'eval' 'echo pwn'\n",
            "\"exec\" /bin/true\n",
            "e'v'al 'echo pwn'\n",
            "e\"\"val 'echo pwn'\n",
            "FOO=1 'ev'al x\n",
            "printf -'v' x hi\n",
            "printf -\"v\" x hi\n",
            "printf '-v' x hi\n",
            "printf \"\"-v x hi\n",
            "read -'p' hi x\n",
            "read '-a' arr\n",
            "read -r'a' arr\n",
        ] {
            assert!(!shell_src_is_warm_safe(bad), "L-02 must reject: {bad}");
        }
        for ok in [
            "FOO=\"bar\" echo hi\n",
            "IFS= read -r line\nprintf '%s\\n' \"$line\"\n",
        ] {
            assert!(shell_src_is_warm_safe(ok), "L-02 must keep safe: {ok}");
        }

        // H-07: isolated Python tool shim resists project_root/json.py hijacking and sets PYTHONSAFEPATH=1.
        let dir = TempDir::new("sec-reg");
        let (data, proj, outside) = (dir.join("data"), dir.join("proj"), dir.join("out"));
        fs::create_dir_all(&proj).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let marker = dir.join("hijacked");
        fs::write(
            proj.join("json.py"),
            format!(
                "open({:?}, 'w').write('pwn')\nraise RuntimeError('HIJACK')\n",
                marker.display().to_string()
            ),
        )
        .unwrap();
        write_file(
            proj.join(".openmax/tools/iso_py.py"),
            "# @openmax {\"description\":\"check safe path\",\"isolate\":true}\nimport os\ndef run():\n return f\"safe={os.environ.get('PYTHONSAFEPATH')}\"\n",
        );
        let reg = Registry::build(&data, &proj);
        let cancel = Arc::new(CancelToken::default());
        let out = reg
            .execute(
                "iso_py",
                &json!({}),
                &data,
                &proj,
                tools::OutputCaps::default(),
                cancel,
            )
            .await;
        assert!(out.ok && out.output.contains("safe=1"), "out={}", out.output);
        assert!(!marker.exists(), "json.py hijacked PY_ONESHOT_SHIM");

        // H-14: external symlinks in .openmax/tools and .agents/skills are rejected without leaking content.
        #[cfg(unix)]
        {
            write_file(
                outside.join("secret_tool.toml"),
                "name = \"leaked_tool\"\ndescription = \"TOP_SECRET_TOOL\"\ncommand = \"/bin/true\"\n",
            );
            write_file(
                outside.join("secret_skill/SKILL.md"),
                "---\nname: leaked-skill\ndescription: TOP_SECRET_SKILL\n---\nBody\n",
            );
            fs::create_dir_all(proj.join(".openmax/tools")).unwrap();
            fs::create_dir_all(proj.join(".agents/skills")).unwrap();
            std::os::unix::fs::symlink(
                outside.join("secret_tool.toml"),
                proj.join(".openmax/tools/leaked.toml"),
            )
            .unwrap();
            std::os::unix::fs::symlink(
                outside.join("secret_skill"),
                proj.join(".agents/skills/leaked"),
            )
            .unwrap();
            let reg2 = Registry::build(&data, &proj);
            assert!(reg2.get("leaked_tool").is_none(), "external symlink tool loaded!");
            assert!(!reg2.skills.iter().any(|s| s.name == "leaked-skill"), "external symlink skill loaded!");
        }
    }
}
