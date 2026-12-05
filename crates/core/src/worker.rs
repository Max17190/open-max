use std::{
    borrow::Cow,
    collections::{hash_map::DefaultHasher, HashMap},
    env, fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{atomic::{AtomicU64, Ordering}, Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use base64::Engine as _;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use crate::state::CancelToken;
use crate::text::{ceil_char_boundary, one_line, sha256_hex};
use crate::tools::{self, OutputCaps, ToolOutcome};
const MAX_RESP: usize = 16 * 1024 * 1024;
const MCP_VERS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const BASE_ENV: [&str; 4] = ["PATH", "HOME", "LANG", "TERM"];
const PY_RUNNER: &str = "\
import contextlib,inspect,io,json,os,sys,traceback,types
pfd=os.dup(1); os.set_inheritable(pfd,False)
ifd=os.dup(0); os.set_inheritable(ifd,False)
dn=os.open(os.devnull,os.O_RDONLY); os.dup2(dn,0); os.close(dn); os.dup2(2,1)
proto=os.fdopen(pfd,'w',encoding='utf-8',buffering=1); pin=os.fdopen(ifd,'r',encoding='utf-8')
bc=os.getcwd(); be=dict(os.environ); mods={}; codes={}
class _Stdin(io.StringIO):
 encoding='utf-8'
 def __init__(self,s):
  super().__init__(s); self.buffer=io.BytesIO(s.encode('utf-8'))
def _hi(d):
 if not d: return False
 try: return bool(os.listdir(d))
 except OSError: return True
def _get(s,b):
 if b is None:
  try: return s.getvalue()
  except ValueError: return ''
 try: s.flush()
 except Exception: pass
 try: return b.getvalue().decode('utf-8','replace')
 except ValueError: return ''
class _NoClose(io.TextIOWrapper):
 def close(self):
  try: self.flush()
  except Exception: pass
def _restore(img):
 if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)
 try:
  if os.getcwd()!=bc: os.chdir(bc)
 except OSError:
  try: os.chdir(bc)
  except OSError: pass
 if len(os.environ)!=len(be) or any(os.environ.get(k)!=v for k,v in be.items()): os.environ.clear(); os.environ.update(be)
for raw in pin:
 raw=raw.strip()
 if not raw: continue
 ob=eb=None; out,err=io.StringIO(),io.StringIO(); code=0; img=None; ih=False
 try:
  req=json.loads(raw); p=req['path']; sha=req.get('sha',''); ih=req.get('kind')=='hook'
  if req.get('syntax_only'):
   try:
    with open(p,'rb') as f: compile(f.read(),p,'exec')
    proto.write('{\"ok\":true,\"exit_code\":0,\"stdout\":\"\",\"stderr\":\"\",\"has_images\":false}\\n')
   except SyntaxError as e:
    proto.write(json.dumps({'ok':False,'exit_code':1,'stdout':'','stderr':f'{type(e).__name__}: {e}','has_images':False})+'\\n')
   continue
  img=req.get('image_dir')
  if img:
   if not os.path.isdir(img): os.makedirs(img,exist_ok=True)
   os.environ['OPENMAX_IMAGE_DIR']=img
  else: os.environ.pop('OPENMAX_IMAGE_DIR',None)
  k=(p,sha)
  if req.get('mode')=='script':
   ob,eb=io.BytesIO(),io.BytesIO()
   out=_NoClose(ob,encoding='utf-8',write_through=True)
   err=_NoClose(eb,encoding='utf-8',write_through=True)
   oi,oa,op,om=sys.stdin,sys.argv,sys.path[:],sys.modules.get('__main__')
   ap=os.path.abspath(p); sdir=os.path.dirname(ap); pre_m=set(sys.modules)
   try:
    co=codes.get(k)
    if co is None:
     if len(codes)>=128: codes.clear()
     with open(p,'rb') as f: co=compile(f.read(),p,'exec')
     codes[k]=co
    sm=types.ModuleType('__main__'); sm.__file__=ap
    sys.modules['__main__']=sm
    sys.stdin=_Stdin(req.get('stdin',''))
    sys.argv=[p]+(req.get('argv') or [])
    sys.path.insert(0,sdir)
    with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err):
     exec(co,sm.__dict__)
   except SystemExit as e:
    c=e.code
    if c is None: code=0
    elif isinstance(c,int): code=int(c)
    else: err.write(str(c)+'\\n'); code=1
   finally:
    sys.stdin,sys.argv,sys.path[:]=oi,oa,op
    if om is None: sys.modules.pop('__main__',None)
    else: sys.modules['__main__']=om
    for mn in list(sys.modules):
     if mn not in pre_m:
      mf=getattr(sys.modules.get(mn),'__file__',None) or ''
      if mf and (mf.startswith(sdir) or mf.startswith(bc)): sys.modules.pop(mn,None)
    _restore(img)
   so,se=_get(out,ob),_get(err,eb)
   proto.write(json.dumps({'ok':code==0,'exit_code':code,'stdout':so,'stderr':se,'has_images':_hi(img)})+'\\n')
  else:
   mod=mods.get(k); res=None
   try:
    with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err):
     if mod is None:
      if len(mods)>=128: mods.clear()
      with open(p,'rb') as f: code_obj=compile(f.read(),p,'exec')
      mod=types.ModuleType('_omx_'+sha[:16]); mod.__file__=p; exec(code_obj,mod.__dict__); mods[k]=mod
     fn=getattr(mod,'check' if ih else 'run',None)
     if fn is None: raise AttributeError(('check' if ih else 'run')+'() not defined in '+p)
     res=fn(req.get('event')) if ih else fn(**(req.get('args') or {}))
     if inspect.isawaitable(res):
      import asyncio; res=asyncio.run(res)
   except SystemExit as e:
    c=e.code
    if c is None: code=0
    elif isinstance(c,int): code=int(c)
    else: err.write(str(c)); code=1
   finally:
    _restore(img)
   so,se=out.getvalue(),err.getvalue()
   if ih:
    if code==0 and res is not None:
     if isinstance(res,bool): code=0 if res else 1
     elif isinstance(res,int): code=res
     elif isinstance(res,str) and res: code=1; so=(so+('\\n' if so and not so.endswith('\\n') else '')+res)
   elif res is not None:
    r=res if isinstance(res,str) else json.dumps(res)
    so=(so+('\\n' if so and not so.endswith('\\n') else '')+r) if so else r
   proto.write(json.dumps({'ok':code==0,'exit_code':code,'stdout':so,'stderr':se,'has_images':_hi(img)})+'\\n')
 except BaseException:
  proto.write(json.dumps({'ok':False,'exit_code':1,'stdout':_get(out,ob),'stderr':_get(err,eb)+traceback.format_exc(),'has_images':_hi(img)})+'\\n')
";
const NODE_RUNNER: &str = "\
const fs=require('fs'),path=require('path'),rl=require('readline'),url=require('url'),vm=require('vm'),cp=require('child_process');\
let pfd=Number(process.env.OPENMAX_PROTO_FD||1),ifd=Number(process.env.OPENMAX_IN_FD||0);\
delete process.env.OPENMAX_PROTO_FD;delete process.env.OPENMAX_IN_FD;\
if(pfd>2){try{const n=fs.openSync('/dev/fd/'+pfd,'w');fs.closeSync(pfd);pfd=n;}catch{}}\
if(ifd>2){try{const n=fs.openSync('/dev/fd/'+ifd,'r');fs.closeSync(ifd);ifd=n;}catch{}}\
const send=o=>{const b=Buffer.from(JSON.stringify(o)+'\\n');for(let i=0;i<b.length;)i+=fs.writeSync(pfd,b,i,b.length-i);};\
const hi=d=>{if(!d)return false;try{return fs.readdirSync(d).length>0;}catch{return true;}};\
const bc=process.cwd(),be={...process.env},bk=Object.keys(be),mods=new Map(),oo=process.stdout.write.bind(process.stdout),oe=process.stderr.write.bind(process.stderr),ox=process.exit.bind(process);\
class Ex extends Error{constructor(c){super();this.c=c===undefined?0:Number(c)||0;}}\
const inp=ifd?fs.createReadStream(null,{fd:ifd,encoding:'utf8'}):process.stdin;\
(async()=>{for await(const raw of rl.createInterface({input:inp,crlfDelay:Infinity})){const l=raw.trim();if(!l)continue;let out='',err='',img=null;try{\
const req=JSON.parse(l),ap=path.resolve(req.path),sha=req.sha||'';\
if(req.syntax_only){const s=fs.readFileSync(ap,'utf8');try{new vm.Script(s,{filename:ap});}catch(e){const m=String(e&&e.message||e),def=`${e&&e.name?e.name:'SyntaxError'}: ${m}`;const r=cp.spawnSync(process.execPath,['--check',ap],{encoding:'utf8'});if(r.status!==0){const sl=(r.stderr||'').split('\\n').map(x=>x.trim()).find(x=>/^(SyntaxError|Error):/.test(x));send({ok:false,exit_code:1,stdout:'',stderr:sl||def,has_images:false});continue;}}send({ok:true,exit_code:0,stdout:'',stderr:'',has_images:false});continue;}\
const k=ap+'\\0'+sha;let mod=mods.get(k);if(!mod){if(mods.size>=128)mods.clear();try{delete require.cache[require.resolve(ap)];}catch{}mod=await import(url.pathToFileURL(ap).href+'?v='+sha);mods.set(k,mod);}\
const ih=req.kind==='hook',fn=mod[ih?'check':'run']||(mod.default&&mod.default[ih?'check':'run']);if(typeof fn!=='function')throw new Error((ih?'check':'run')+'() not defined in '+ap);\
img=req.image_dir||null;\
if(img){if(!fs.existsSync(img))fs.mkdirSync(img,{recursive:true});process.env.OPENMAX_IMAGE_DIR=img;}else delete process.env.OPENMAX_IMAGE_DIR;\
const cap=(dst)=>(c,enc,cb)=>{dst(String(c));const f=typeof enc==='function'?enc:cb;if(typeof f==='function')f();return true;};\
process.stdout.write=cap(s=>{out+=s;});process.stderr.write=cap(s=>{err+=s;});process.exit=c=>{throw new Ex(c);};\
let res,code=0;\
try{res=await fn(ih?req.event:(req.args||{}));}\
catch(e){if(e instanceof Ex)code=e.c;else throw e;}\
finally{\
process.stdout.write=oo;process.stderr.write=oe;process.exit=ox;\
if(img)delete process.env.OPENMAX_IMAGE_DIR;\
try{if(process.cwd()!==bc)process.chdir(bc);}catch{try{process.chdir(bc);}catch{}}\
const ck=Object.keys(process.env);let ed=ck.length!==bk.length;\
if(!ed)for(let i=0;i<ck.length;i++){const x=ck[i];if(process.env[x]!==be[x]){ed=true;break;}}\
if(ed){for(const kk of ck)if(!(kk in be))delete process.env[kk];Object.assign(process.env,be);}\
}\
if(ih){if(code===0){if(res===false)code=1;else if(typeof res==='number')code=res;else if(typeof res==='string'&&res){code=1;out=out?(out.endsWith('\\n')?out+res:out+'\\n'+res):res;}}}\
else if(res!==undefined&&res!==null){const r=typeof res==='string'?res:JSON.stringify(res);out=out?(out.endsWith('\\n')?out+r:out+'\\n'+r):r;}\
send({ok:code===0,exit_code:code,stdout:out,stderr:err,has_images:hi(img)});\
}catch(e){send({ok:false,exit_code:1,stdout:out,stderr:err+(e&&e.stack?e.stack:String(e)),has_images:hi(img)});}}})();\
";
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WorkerKind { Python, PythonBin(String), Node, Ndjson(String, Vec<String>), Mcp(String, Vec<String>) }
#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey(WorkerKind, PathBuf, Option<Vec<String>>, u64, tokio::runtime::Id);
struct Worker { child: Child, pid: Option<u32>, stdin: ChildStdin, stdout: BufReader<ChildStdout>, next_id: u64, image_dir: Option<PathBuf> }
static PGIDS: LazyLock<Mutex<Vec<u32>>> = LazyLock::new(Default::default);
static POOL: LazyLock<Mutex<HashMap<PoolKey, Vec<Worker>>>> = LazyLock::new(Default::default);
fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }
fn kill_pgid(pid: u32) {
    #[cfg(unix)]
    if let Ok(pg) = libc::pid_t::try_from(pid) { unsafe { libc::kill(-pg, libc::SIGKILL) }; }
    #[cfg(not(unix))]
    let _ = pid;
}
impl Worker {
    fn kill_now(&mut self) {
        if let Some(p) = self.pid.take() { kill_pgid(p); lk(&PGIDS).retain(|&x| x != p); }
        let _ = self.child.start_kill();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.kill_now();
        if let Some(d) = self.image_dir.take() { let _ = fs::remove_dir_all(&d); }
    }
}
pub(crate) fn shutdown_pool() {
    drop(lk(&POOL).drain().collect::<Vec<_>>());
    for pid in std::mem::take(&mut *lk(&PGIDS)) { kill_pgid(pid); }
}
fn hash_val(x: impl Hash) -> u64 { let mut h = DefaultHasher::new(); x.hash(&mut h); h.finish() }
fn file_version(path: &Path, cwd: &Path, fallback: &str, meta: Option<&fs::Metadata>) -> String {
    let abs = || if path.is_absolute() { Cow::Borrowed(path) } else { Cow::Owned(cwd.join(path)) };
    let owned = if meta.is_none() { fs::metadata(abs().as_ref()).ok() } else { None };
    let Some(m) = meta.or(owned.as_ref()) else { return fallback.into() };
    #[cfg(unix)]
    if m.file_type().is_file() {
        use std::os::unix::fs::MetadataExt;
        let (mt, mn, ct, cn) = (m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec());
        let now = || SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
        if mn != 0 || cn != 0 || (mt < now().saturating_sub(1) && ct < now().saturating_sub(1)) {
            return format!("s{:x}", hash_val((m.dev(), m.ino(), m.len(), (mt, mn), (ct, cn))));
        }
    }
    fs::read(abs().as_ref()).ok().map_or_else(|| fallback.into(), |b| sha256_hex(&b))
}
fn create_image_dir(data: &Path) -> Option<PathBuf> {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let ns = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let d = data.join("tool-images").join(format!("w-{}-{ns}-{}", std::process::id(), CALLS.fetch_add(1, Ordering::Relaxed)));
    (fs::create_dir_all(d.parent()?).is_ok() && fs::create_dir(&d).is_ok()).then_some(d)
}
pub(crate) struct ImageDirGuard(Option<PathBuf>);
impl ImageDirGuard {
    pub(crate) fn path(&self) -> Option<&Path> { self.0.as_deref() }
    pub(crate) fn take_into(mut self, out: &mut ToolOutcome, attach: bool) {
        let Some(d) = self.0.take() else { return };
        if attach { drain_image_dir(&d, out); } else { let _ = fs::remove_dir_all(&d); }
    }
}
fn drain_image_dir(d: &Path, out: &mut ToolOutcome) {
    let (imgs, omitted) = tools::take_tool_images(d);
    out.images = imgs;
    for l in omitted { out.output = format!("{}\n{l}", out.output.trim_end()); }
}
impl Drop for ImageDirGuard {
    fn drop(&mut self) { if let Some(d) = self.0.take() { let _ = fs::remove_dir_all(&d); } }
}
pub(crate) fn make_image_dir(data: &Path, on: bool) -> ImageDirGuard {
    ImageDirGuard(on.then(|| create_image_dir(data)).flatten())
}
fn hash_env(allow: Option<&[String]>) -> u64 {
    let scan_all = || {
        const PRIME: u64 = 0x9e37_79b9_7f4a_7c15;
        let (mut xor_acc, mut sum_acc, mut cnt) = (0u64, 0u64, 0u64);
        for (k, v) in env::vars_os() {
            let x = hash_val((k, 0xffu8, v));
            xor_acc ^= x.wrapping_mul(PRIME);
            sum_acc = sum_acc.wrapping_add(x);
            cnt += 1;
        }
        hash_val((xor_acc, sum_acc, cnt))
    };
    match allow {
        Some(ns) => {
            let mut h = DefaultHasher::new();
            for n in BASE_ENV.iter().copied().chain(ns.iter().map(String::as_str)) {
                n.hash(&mut h);
                env::var_os(n).hash(&mut h);
            }
            h.finish()
        }
        #[cfg(not(test))]
        None => {
            static BASE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
            hash_val((*BASE.get_or_init(scan_all), env::var_os("OPENMAX_RUN_EXAMPLES"), env::var_os("OPENMAX_CHECK")))
        }
        #[cfg(test)]
        None => scan_all(),
    }
}
fn pool_key(kind: WorkerKind, cwd: &Path, allow: Option<Vec<String>>) -> PoolKey {
    let fp = hash_env(allow.as_deref());
    PoolKey(kind, cwd.to_path_buf(), allow, fp, tokio::runtime::Handle::current().id())
}
fn spawn_worker(k: &PoolKey) -> Result<Worker, String> {
    let bin_buf: Option<PathBuf>;
    let (prog, args): (&std::ffi::OsStr, Vec<&str>) = match &k.0 {
        WorkerKind::Python => (std::ffi::OsStr::new("python3"), vec!["-B", "-u", "-c", PY_RUNNER]),
        WorkerKind::PythonBin(b) => {
            let p = Path::new(b);
            let target = if !p.is_absolute() && p.components().count() > 1 {
                bin_buf = Some(k.1.join(p));
                bin_buf.as_deref().unwrap().as_os_str()
            } else {
                std::ffi::OsStr::new(b)
            };
            (target, vec!["-B", "-u", "-c", PY_RUNNER])
        }
        WorkerKind::Node => (std::ffi::OsStr::new("node"), vec!["-e", NODE_RUNNER]),
        WorkerKind::Ndjson(c, a) | WorkerKind::Mcp(c, a) => (std::ffi::OsStr::new(c), a.iter().map(String::as_str).collect()),
    };
    let mut c = Command::new(prog);
    c.args(&args).current_dir(&k.1).kill_on_drop(true).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    if let Some(ns) = &k.2 {
        c.env_clear();
        for n in BASE_ENV.iter().copied().chain(ns.iter().map(String::as_str)) { if let Some(v) = env::var_os(n) { c.env(n, v); } }
    } else { c.env("GIT_TERMINAL_PROMPT", "0"); }
    c.env("OPENMAX_SESSION", "1").env_remove("OPENMAX_HUMAN_ATTEST");
    for (ek, ev) in [("EMAIL", "openmax@localhost"), ("PYTHONUNBUFFERED", "1"), ("DEBIAN_FRONTEND", "noninteractive")] {
        if env::var_os(ek).is_none() { c.env(ek, ev); }
    }
    if let Ok(exe) = env::current_exe() { c.env("OPENMAX_BIN", exe); }
    #[cfg(unix)]
    {
        let fd3 = matches!(k.0, WorkerKind::Node);
        if fd3 { c.env("OPENMAX_PROTO_FD", "3").env("OPENMAX_IN_FD", "4"); }
        unsafe {
            c.pre_exec(move || {
                if fd3 {
                    if libc::dup2(1, 3) == -1 || libc::dup2(0, 4) == -1 || libc::dup2(2, 1) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    let dn = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                    if dn >= 0 {
                        let r = libc::dup2(dn, 0);
                        libc::close(dn);
                        if r == -1 { return Err(std::io::Error::last_os_error()); }
                    }
                }
                (libc::setsid() != -1).then_some(()).ok_or_else(std::io::Error::last_os_error)
            });
        }
    }
    let mut child = c.spawn().map_err(|e| format!("failed to start worker '{}': {e}", Path::new(prog).display()))?;
    let pid = child.id();
    if let Some(p) = pid { lk(&PGIDS).push(p); }
    Ok(Worker {
        stdin: child.stdin.take().ok_or("worker stdin unavailable")?,
        stdout: BufReader::new(child.stdout.take().ok_or("worker stdout unavailable")?),
        child, pid, next_id: 1, image_dir: None,
    })
}
async fn send_json(w: &mut Worker, v: &Value) -> Result<(), String> {
    w.stdin.write_all(format!("{v}\n").as_bytes()).await.map_err(|e| format!("worker write: {e}"))?;
    w.stdin.flush().await.map_err(|e| format!("worker flush: {e}"))
}
async fn read_line(r: &mut BufReader<ChildStdout>) -> Result<Option<Vec<u8>>, String> {
    let mut out = Vec::new();
    let n = r.take(MAX_RESP as u64 + 1).read_until(b'\n', &mut out).await.map_err(|e| format!("worker read: {e}"))?;
    if out.len() > MAX_RESP { return Err("worker response exceeded 16 MiB limit".into()); }
    Ok((n > 0).then_some(out))
}
async fn mcp_req(w: &mut Worker, method: &str, params: Value) -> Result<Result<Value, String>, String> {
    let id = w.next_id;
    w.next_id += 1;
    send_json(w, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
    loop {
        let raw = read_line(&mut w.stdout).await?.ok_or_else(|| format!("MCP exited on {method}"))?;
        let s = String::from_utf8_lossy(&raw);
        let t = s.trim();
        if t.is_empty() { continue; }
        let msg: Value = serde_json::from_str(t).map_err(|e| format!("MCP invalid JSON: {e}"))?;
        if msg["jsonrpc"].as_str() != Some("2.0") { return Err("MCP reply not JSON-RPC 2.0".into()); }
        if let Some(m) = msg["method"].as_str() {
            if let Some(rid) = msg.get("id").filter(|v| !v.is_null()) {
                let rep = if m == "ping" { json!({"jsonrpc": "2.0", "id": rid, "result": {}}) } else { json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": m}}) };
                send_json(w, &rep).await?;
            }
            continue;
        }
        if msg.get("id") != Some(&json!(id)) { continue; }
        if let Some(e) = msg.get("error") { return Ok(Err(format!("MCP {method} error: {} (code {})", one_line(e["message"].as_str().unwrap_or("error")), e["code"]))); }
        return msg.get("result").cloned().map(Ok).ok_or_else(|| "MCP reply missing result".into());
    }
}
enum Op { Ndjson(Value), Mcp(String, Value) }
enum Resp { Ndjson(i32, String, String, Option<PathBuf>), Mcp(Result<Value, String>) }
async fn run_guarded(
    key: PoolKey, timeout: Duration, cancel: &CancelToken, mut op: Op, want_img_data: Option<&Path>,
) -> Result<Resp, (bool, String)> {
    if cancel.is_cancelled() { return Err((true, "cancelled".into())); }
    let pooled = lk(&POOL).get_mut(&key).and_then(|v| loop {
        let mut w = v.pop()?;
        match w.child.try_wait() {
            Ok(None) => break Some(w),
            Ok(Some(_)) => {
                if let Some(p) = w.pid.take() { lk(&PGIDS).retain(|&x| x != p); }
            }
            Err(_) => w.kill_now(),
        }
    });
    let fm = pooled.is_none() && matches!(key.0, WorkerKind::Mcp(..));
    let mut w = match pooled { Some(w) => w, None => spawn_worker(&key).map_err(|e| (false, e))? };
    if let Some(data) = want_img_data {
        let img_root = data.join("tool-images");
        if w.image_dir.as_ref().is_none_or(|d| !d.starts_with(&img_root)) {
            if let Some(old) = w.image_dir.take() { let _ = fs::remove_dir_all(&old); }
            w.image_dir = create_image_dir(data);
        }
        if let (Op::Ndjson(req), Some(d)) = (&mut op, w.image_dir.as_deref()) {
            req["image_dir"] = Value::String(d.display().to_string());
        }
    }
    let work = async {
        if fm {
            let p = json!({"protocolVersion": MCP_VERS[0], "capabilities": {}, "clientInfo": {"name": "openmax", "version": env!("CARGO_PKG_VERSION")}});
            let init = mcp_req(&mut w, "initialize", p).await??;
            let ver = init["protocolVersion"].as_str().ok_or("MCP missing protocolVersion")?;
            if !MCP_VERS.contains(&ver) { return Err(format!("unsupported MCP protocolVersion '{ver}'")); }
            send_json(&mut w, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
        }
        match op {
            Op::Mcp(t, a) => Ok(Resp::Mcp(mcp_req(&mut w, "tools/call", json!({"name": t, "arguments": a})).await?)),
            Op::Ndjson(req) => {
                send_json(&mut w, &req).await?;
                let raw = read_line(&mut w.stdout).await?.ok_or("worker exited unexpectedly (EOF)")?;
                let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("invalid worker JSON: {e}"))?;
                let mut c = v["exit_code"].as_i64().unwrap_or(0) as i32;
                if c == 0 && !v["ok"].as_bool().unwrap_or(v.get("error").is_none()) { c = 1; }
                let f = |ks: &[&str]| ks.iter().find_map(|k| v.get(*k)).filter(|x| !x.is_null()).map_or_else(String::new, |x| x.as_str().map_or_else(|| x.to_string(), str::to_string));
                let taken_img = if want_img_data.is_some() && v["has_images"].as_bool().unwrap_or(true) {
                    w.image_dir.take()
                } else {
                    None
                };
                Ok(Resp::Ndjson(c, f(&["stdout", "output", "result"]), f(&["stderr", "error"]), taken_img))
            }
        }
    };
    let res = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err((true, "cancelled".into())),
        r = tokio::time::timeout(timeout, work) => r.map_or_else(|_| Err((false, format!("timed out after {}s", timeout.as_secs()))), |x| x.map_err(|e| (false, e))),
    };
    let Ok(v) = res else { w.kill_now(); return res; };
    let mut pool = lk(&POOL);
    let rt = key.4;
    if pool.iter().filter(|(k, _)| k.4 == rt).map(|(_, v)| v.len()).sum::<usize>() >= 16 {
        if let Some((_, xs)) = pool.iter_mut().find(|(k, xs)| k.4 == rt && !xs.is_empty()) { xs.remove(0); }
    } else if pool.values().map(Vec::len).sum::<usize>() >= 64 {
        if let Some((_, xs)) = pool.iter_mut().find(|(k, xs)| k.4 != rt && !xs.is_empty()) { xs.remove(0); }
    }
    let list = pool.entry(key).or_default();
    if list.len() < 4 { list.push(w); }
    Ok(v)
}
fn render_mcp(res: &Value, img_dir: Option<&Path>) -> Result<(bool, String), String> {
    let items = match res.get("content") { None => &[][..], Some(Value::Array(xs)) => xs, Some(_) => return Err("MCP content not array".into()) };
    let mut n = 0usize;
    let text = if items.is_empty() {
        res.get("structuredContent").filter(|v| !v.is_null()).map_or_else(String::new, Value::to_string)
    } else {
        items.iter().map(|it| match it["type"].as_str().unwrap_or("") {
            "text" => it["text"].as_str().unwrap_or_default().into(),
            "image" => {
                let (raw_d, m) = (it["data"].as_str().unwrap_or(""), it["mimeType"].as_str().unwrap_or(""));
                let clean: Vec<u8> = raw_d.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
                let mut lbl = String::new();
                if let (Some(dir), Ok(b)) = (img_dir, base64::engine::general_purpose::STANDARD.decode(&clean)) {
                    #[expect(clippy::disallowed_methods, reason = "ephemeral tool-images dir read immediately and deleted on drop")]
                    if tools::image_mime(&b).is_some() && fs::write(dir.join(format!("{n:04}")), &b).is_ok() { (lbl, n) = (format!("{n:04}, "), n + 1); }
                }
                let pad = clean.iter().rev().take_while(|&&b| b == b'=').count();
                format!("[image {lbl}{m}, {} bytes]", (clean.len() / 4 * 3).saturating_sub(pad))
            }
            "resource" => {
                let u = it["resource"]["uri"].as_str().unwrap_or("");
                it["resource"]["text"].as_str().map_or_else(|| format!("[resource {u}]"), |t| format!("[resource {u}]\n{t}"))
            }
            _ => it.to_string(),
        }).collect::<Vec<_>>().join("\n")
    };
    Ok((res["isError"].as_bool() != Some(true), text))
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_tool(
    kind: WorkerKind, name: &str, script: &Path, sha: &str, args: &Value, env: &[String],
    data: &Path, cwd: &Path, timeout_secs: u64, caps: OutputCaps, cancel: Arc<CancelToken>,
    script_argv: Option<&[String]>, meta: Option<&fs::Metadata>,
) -> ToolOutcome {
    let managed = matches!(kind, WorkerKind::Python | WorkerKind::PythonBin(_) | WorkerKind::Node);
    let want_img = (managed && caps.images).then_some(data);
    let ndjson_img = make_image_dir(data, matches!(kind, WorkerKind::Ndjson(..)) && caps.images);
    let op = match &kind {
        WorkerKind::Mcp(..) => {
            let mux = args["tool"].is_string()
                && args.get("arguments").is_some_and(|v| v.is_object() || v.is_null())
                && args.as_object().is_some_and(|m| m.len() == 2);
            let mcp_name = if mux { args["tool"].as_str().unwrap() } else { name };
            let mcp_args = if mux {
                args.get("arguments").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}))
            } else {
                args.clone()
            };
            Op::Mcp(mcp_name.into(), mcp_args)
        }
        WorkerKind::Python | WorkerKind::PythonBin(_) | WorkerKind::Node => match script_argv {
            Some(argv) => Op::Ndjson(json!({
                "mode": "script", "path": script.display().to_string(),
                "sha": file_version(script, cwd, sha, meta), "stdin": format!("{args}\n"),
                "argv": argv, "image_dir": Value::Null,
            })),
            None => Op::Ndjson(json!({
                "kind": "tool", "path": script.display().to_string(),
                "sha": file_version(script, cwd, sha, meta), "args": args, "image_dir": Value::Null,
            })),
        },
        WorkerKind::Ndjson(..) => Op::Ndjson(json!({"tool": name, "args": args, "image_dir": ndjson_img.path().map(|d| d.display().to_string())})),
    };
    let cap = caps.command_bytes;
    let res = run_guarded(pool_key(kind, cwd, Some(env.to_vec())), crate::execution::timeout_secs(timeout_secs), &cancel, op, want_img).await;
    let attach = res.is_ok();
    let mut out = match res {
        Ok(Resp::Mcp(Ok(r))) => {
            let has_img = caps.images && r.get("content").and_then(Value::as_array).is_some_and(|xs| xs.iter().any(|x| x["type"] == "image"));
            let mcp_img = make_image_dir(data, has_img);
            match render_mcp(&r, mcp_img.path()) {
                Ok((ok, raw)) => {
                    let mut o = make_outcome(ok, raw, 0, cap);
                    mcp_img.take_into(&mut o, true);
                    o
                }
                Err(e) => ToolOutcome::err(format!("external tool '{name}' failed: {e}")),
            }
        }
        Ok(Resp::Ndjson(c, so, se, taken_img)) => {
            let mut o = make_outcome(c == 0, if so.is_empty() { se } else if se.is_empty() { so } else { format!("{}\n{se}", so.trim_end_matches('\n')) }, c, cap);
            if let Some(d) = taken_img { drain_image_dir(&d, &mut o); }
            o
        }
        Ok(Resp::Mcp(Err(e))) | Err((false, e)) => ToolOutcome::err(format!("external tool '{name}' failed: {e}")),
        Err((true, _)) => ToolOutcome::err(format!("external tool '{name}' cancelled by user")),
    };
    ndjson_img.take_into(&mut out, attach);
    out
}
fn make_outcome(ok: bool, raw: String, code: i32, cap: usize) -> ToolOutcome {
    let total = raw.len() as u64;
    let (mut output, process_truncated) = if raw.len() <= cap { (raw, false) } else { (raw[ceil_char_boundary(&raw, raw.len() - cap)..].into(), true) };
    if code != 0 { output = if output.is_empty() { format!("exit code {code}") } else { format!("exit code {code}\n{output}") }; }
    ToolOutcome { ok, output, process_bytes: Some(total), process_truncated, ..ToolOutcome::default() }
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_hook(
    kind: WorkerKind, path: &Path, sha: &str, payload: &Value, cwd: &Path, timeout: Duration,
    cancel: &Arc<CancelToken>, script_argv: Option<&[String]>, meta: Option<&fs::Metadata>,
) -> Result<(i32, String, String), String> {
    let req = if let Some(argv) = script_argv {
        json!({"mode": "script", "path": path.display().to_string(), "sha": file_version(path, cwd, sha, meta), "stdin": format!("{payload}\n"), "argv": argv})
    } else if matches!(kind, WorkerKind::Python | WorkerKind::PythonBin(_) | WorkerKind::Node) {
        json!({"kind": "hook", "path": path.display().to_string(), "sha": file_version(path, cwd, sha, meta), "event": payload})
    } else {
        json!({"hook": true, "event": payload})
    };
    match run_guarded(pool_key(kind, cwd, None), timeout, cancel, Op::Ndjson(req), None).await {
        Ok(Resp::Ndjson(c, o, e, _)) => Ok((c, o, e)),
        Ok(_) => unreachable!(),
        Err((_, e)) => Err(e),
    }
}
pub(crate) async fn syntax_check(kind: WorkerKind, path: &Path, sha: &str) -> Result<(), String> {
    let abs = if path.is_absolute() { path.to_path_buf() } else { env::current_dir().map_or_else(|_| path.to_path_buf(), |c| c.join(path)) };
    #[cfg(unix)]
    let dir = Path::new("/");
    #[cfg(not(unix))]
    let dir = abs.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let req = json!({"path": abs.display().to_string(), "sha": sha, "syntax_only": true});
    match run_guarded(pool_key(kind, dir, Some(Vec::new())), Duration::from_secs(2), &CancelToken::default(), Op::Ndjson(req), None).await {
        Ok(Resp::Ndjson(0, _, _, _)) => Ok(()),
        Ok(Resp::Ndjson(_, _, se, _)) => Err(one_line(se.trim())),
        Ok(_) => unreachable!(),
        Err((_, e)) => Err(e),
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn syntax_check_and_shutdown_pool() {
        const CHILD: &str = "OPENMAX_TEST_WORKER_SHUTDOWN";
        let dir = std::env::temp_dir().join(format!("omx-worker-ut-{}", uuid::Uuid::new_v4()));
        let sub = dir.join("nested");
        std::fs::create_dir_all(&sub).unwrap();
        let (good_py, bad_py, good_js, good_esm, bad_js) = (dir.join("ok.py"), sub.join("bad.py"), dir.join("ok.js"), sub.join("ok.mjs"), sub.join("bad.js"));
        std::fs::write(&good_py, "def run(x: int) -> int:\n    return x + 1\n").unwrap();
        std::fs::write(&bad_py, "def run(:\n    pass\n").unwrap();
        std::fs::write(&good_js, "module.exports = { run: (a) => a.x };\n").unwrap();
        std::fs::write(&good_esm, "export const run = (a) => a.x;\n").unwrap();
        std::fs::write(&bad_js, "function ( {\n").unwrap();
        assert!(syntax_check(WorkerKind::Python, &good_py, "s1").await.is_ok());
        let py_err = syntax_check(WorkerKind::Python, &bad_py, "s2").await.unwrap_err();
        assert!(py_err.starts_with("SyntaxError:") && !py_err.contains("Traceback"), "py_err={py_err}");
        assert!(syntax_check(WorkerKind::Node, &good_js, "s3").await.is_ok());
        assert!(syntax_check(WorkerKind::Node, &good_esm, "s3e").await.is_ok());
        let js_err = syntax_check(WorkerKind::Node, &bad_js, "s4").await.unwrap_err();
        assert!(js_err.starts_with("SyntaxError:") && !js_err.contains("at "), "js_err={js_err}");
        // Cross-subdir syntax_check shares ONE Python and ONE Node worker keyed on "/" for this runtime.
        let rt = tokio::runtime::Handle::current().id();
        #[cfg(unix)]
        {
            let pool = POOL.lock().unwrap();
            assert_eq!(pool.keys().filter(|k| k.4 == rt && matches!(k.0, WorkerKind::Python) && k.1 == Path::new("/")).count(), 1);
            assert_eq!(pool.keys().filter(|k| k.4 == rt && matches!(k.0, WorkerKind::Node) && k.1 == Path::new("/")).count(), 1);
        }
        if std::env::var_os(CHILD).is_some() {
            shutdown_pool();
            assert!(POOL.lock().unwrap().is_empty() && PGIDS.lock().unwrap().is_empty());
        } else {
            let mut pool = lk(&POOL);
            pool.retain(|k, _| k.4 != rt);
            drop(pool);
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "worker::tests::syntax_check_and_shutdown_pool"])
                .env(CHILD, "1").output().unwrap();
            assert!(out.status.success(), "child shutdown test failed: {}", String::from_utf8_lossy(&out.stderr));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
