use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    env, fs,
    hash::{Hash, Hasher},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{atomic::{AtomicU64, Ordering}, Arc, LazyLock, Mutex, MutexGuard},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use crate::state::CancelToken;
use crate::text::{ceil_char_boundary, one_line, sha256_hex};
use crate::tools::{self, OutputCaps, ToolOutcome};
const MAX_RESP: usize = 16 * 1024 * 1024;
pub(crate) const PY_HANDSHAKE_ERR: &str = "python worker handshake failed";
pub(crate) const SH_HANDSHAKE_ERR: &str = "shell worker handshake failed";
pub(crate) const SH_FRAME_ERR: &str = "shell worker framing rejects CR/LF";
const MCP_VERS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const BASE_ENV: [&str; 4] = ["PATH", "HOME", "LANG", "TERM"];
const PY_RUNNER: &str = "\
import contextlib,inspect,io,json,os,sys,traceback,types\npfd,ifd=os.dup(1),os.dup(0);os.set_inheritable(pfd,False);os.set_inheritable(ifd,False)\ndn=os.open(os.devnull,os.O_RDONLY);os.dup2(dn,0);os.close(dn);os.dup2(2,1)\nproto,pin=os.fdopen(pfd,'w',encoding='utf-8',buffering=1),os.fdopen(ifd,'r',encoding='utf-8')\nbc,be,bp,mods,codes=os.getcwd(),dict(os.environ),sys.path[:],{},{};proto.write('{\"ready\":1}\\n');proto.flush()\nclass _Stdin(io.StringIO):\n encoding='utf-8'\n def __init__(self,s): super().__init__(s);self.buffer=io.BytesIO(s.encode('utf-8'))\nclass _NoClose(io.TextIOWrapper):\n def close(self): pass\ndef _hi(d):\n try: return bool(d and os.listdir(d))\n except OSError: return True\ndef _put(d,k,v):\n if len(d)>=128: d.clear()\n d[k]=v;return v\ndef _ex(e,err):\n if e.code is None or isinstance(e.code,int): return 0 if e.code is None else int(e.code)\n err.write(str(e.code)+'\\n');return 1\ndef _send(ok,code,so,se,img): proto.write(json.dumps({'ok':ok,'exit_code':code,'stdout':so,'stderr':se,'has_images':_hi(img)})+'\\n')\ndef _restore(img):\n if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n lg=sys.modules.get('logging')\n if lg:\n  lg.disable(lg.NOTSET);lg.root.handlers.clear();lg.root.setLevel(lg.WARNING)\n  for v in lg.Logger.manager.loggerDict.values():\n   if hasattr(v,'handlers'): v.handlers.clear()\n if sys.path!=bp: sys.path[:]=bp\n try:\n  if os.getcwd()!=bc: os.chdir(bc)\n except OSError:\n  try: os.chdir(bc)\n  except OSError: pass\n if len(os.environ)!=len(be) or any(os.environ.get(k)!=v for k,v in be.items()): os.environ.clear();os.environ.update(be)\ndef _has_fn(src,co,nm):\n if nm not in co.co_names: return False\n import ast\n return any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name==nm for n in ast.parse(src).body)\ndef _load(p,k):\n co=codes.get(k)\n if co is not None: return co,None\n with open(p,'rb') as f: rb=f.read()\n return _put(codes,k,compile(rb,p,'exec')),rb\ndef _run_s(p,k,stdin_s,argv,img):\n ob,eb=io.BytesIO(),io.BytesIO();out,err=_NoClose(ob,encoding='utf-8',write_through=True),_NoClose(eb,encoding='utf-8',write_through=True)\n oi,oa,op,om=sys.stdin,sys.argv,sys.path[:],sys.modules.get('__main__');ap=os.path.abspath(p);sdir=os.path.dirname(ap);pre_m=set(sys.modules);code=0\n try:\n  co,_=_load(p,k);sm=types.ModuleType('__main__');sm.__file__=ap;sys.modules['__main__']=sm;sys.stdin=_Stdin(stdin_s);sys.argv=[p]+argv;sys.path.insert(0,sdir)\n  with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err): exec(co,sm.__dict__)\n except SystemExit as e: code=_ex(e,err)\n except BaseException: err.write(traceback.format_exc());code=1\n finally:\n  sys.stdin,sys.argv,sys.path[:]=oi,oa,op\n  if om is None: sys.modules.pop('__main__',None)\n  else: sys.modules['__main__']=om\n  for mn in list(sys.modules):\n   if mn not in pre_m and ((getattr(sys.modules.get(mn),'__file__',None) or '').startswith((sdir,bc))): sys.modules.pop(mn,None)\n  _restore(img)\n out.flush();err.flush();return code,ob.getvalue().decode('utf-8','replace'),eb.getvalue().decode('utf-8','replace')\nfor raw in pin:\n raw=raw.strip()\n if not raw: continue\n out,err=io.StringIO(),io.StringIO();code=0;img=None\n try:\n  req=json.loads(raw);p=req['path'];sha=req.get('sha','');ih=req.get('kind')=='hook';k=(p,sha)\n  if req.get('syntax_only'):\n   try:\n    with open(p,'rb') as f: compile(f.read(),p,'exec')\n    _send(True,0,'','',None)\n   except SyntaxError as e: _send(False,1,'',f'{type(e).__name__}: {e}',None)\n   continue\n  img=req.get('image_dir')\n  if img: os.makedirs(img,exist_ok=True);os.environ['OPENMAX_IMAGE_DIR']=img\n  else: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n  nm='check' if ih else 'run';mk=(p,sha,nm);mod=False if req.get('mode')=='script' else mods.get(mk);run_s=mod is False\n  if mod is None:\n   co,rb=_load(p,k)\n   if rb is None:\n    with open(p,'rb') as f: rb=f.read()\n   if not _has_fn(rb,co,nm): _put(mods,mk,False);run_s=True\n  if not run_s:\n   res=None\n   try:\n    sys.path.insert(0,os.path.dirname(os.path.abspath(p)))\n    with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err):\n     if mod is None: co,_=_load(p,k);mod=types.ModuleType('_omx_'+sha[:16]);mod.__file__=p;exec(co,mod.__dict__);_put(mods,mk,mod)\n     fn=getattr(mod,nm,None)\n     if fn is None: raise AttributeError(f'{nm}() not defined in {p}')\n     res=fn(req.get('event')) if ih else fn(**(req.get('args') or {}))\n     if inspect.isawaitable(res): import asyncio;res=asyncio.run(res)\n   except SystemExit as e: code=_ex(e,err)\n   finally: _restore(img)\n   so,se=out.getvalue(),err.getvalue()\n   if ih and code==0 and res is not None:\n    if isinstance(res,bool): code=0 if res else 1\n    elif isinstance(res,int): code=res\n    elif isinstance(res,str) and res: code=1;so=(so+('\\n' if so and not so.endswith('\\n') else '')+res)\n   elif not ih and res is not None: r=res if isinstance(res,str) else json.dumps(res);so=(so+('\\n' if so and not so.endswith('\\n') else '')+r) if so else r\n  if run_s: code,so,se=_run_s(p,k,req.get('stdin','') if req.get('mode')=='script' else json.dumps(req.get('event' if ih else 'args') or {})+'\\n',req.get('argv') or [],img)\n  _send(code==0,code,so,se,img)\n except BaseException: _send(False,1,out.getvalue(),err.getvalue()+traceback.format_exc(),img)\n";
#[cfg(unix)]
const SH_RUNNER: &str = "_omx_wd=$(pwd);printf '{\"ready\":1}\\n' >&3;while IFS= read -r _omx_n <&4 && IFS= read -r _omx_p <&4 && IFS= read -r _omx_i <&4 && IFS= read -r _omx_in <&4;do (_omx_f=$_omx_p;_omx_d=$_omx_i;unset _omx_n _omx_p _omx_i _omx_in _omx_wd _omx_rc;exec 3>&- 4>&-;if [ -n \"$_omx_d\" ];then mkdir -p \"$_omx_d\"&&export OPENMAX_IMAGE_DIR=\"$_omx_d\";else unset OPENMAX_IMAGE_DIR;fi;set --;. \"$_omx_f\")>&3 2>&3 <<_OMX_IN_\n$_omx_in\n_OMX_IN_\n_omx_rc=$?;cd \"$_omx_wd\" 2>/dev/null;printf '\\n__OMX_DONE_%s__ %d\\n' \"$_omx_n\" \"$_omx_rc\" >&3;done\n";
const NODE_RUNNER: &str = "const fs=require('fs'),path=require('path'),rl=require('readline'),url=require('url'),vm=require('vm'),cp=require('child_process');let pfd=Number(process.env.OPENMAX_PROTO_FD||1),ifd=Number(process.env.OPENMAX_IN_FD||0);delete process.env.OPENMAX_PROTO_FD;delete process.env.OPENMAX_IN_FD;if(pfd>2){try{const n=fs.openSync('/dev/fd/'+pfd,'w');fs.closeSync(pfd);pfd=n;}catch{}}if(ifd>2){try{const n=fs.openSync('/dev/fd/'+ifd,'r');fs.closeSync(ifd);ifd=n;}catch{}}const send=o=>{const b=Buffer.from(JSON.stringify(o)+'\\n');for(let i=0;i<b.length;)i+=fs.writeSync(pfd,b,i,b.length-i);},hi=d=>{if(!d)return false;try{return fs.readdirSync(d).length>0;}catch{return true;}},bc=process.cwd(),be={...process.env},bk=Object.keys(be),mods=new Map(),oo=process.stdout.write.bind(process.stdout),oe=process.stderr.write.bind(process.stderr),ox=process.exit.bind(process);class Ex extends Error{constructor(c){super();this.c=c===undefined?0:Number(c)||0;}}const inp=ifd?fs.createReadStream(null,{fd:ifd,encoding:'utf8'}):process.stdin;(async()=>{for await(const raw of rl.createInterface({input:inp,crlfDelay:Infinity})){const l=raw.trim();if(!l)continue;let out='',err='',img=null;try{const req=JSON.parse(l),ap=path.resolve(req.path),sha=req.sha||'';if(req.syntax_only){const s=fs.readFileSync(ap,'utf8');try{new vm.Script(s,{filename:ap});}catch(e){const m=String(e&&e.message||e),def=`${e&&e.name?e.name:'SyntaxError'}: ${m}`;const r=cp.spawnSync(process.execPath,['--check',ap],{encoding:'utf8'});if(r.status!==0){const sl=(r.stderr||'').split('\\n').map(x=>x.trim()).find(x=>/^(SyntaxError|Error):/.test(x));send({ok:false,exit_code:1,stdout:'',stderr:sl||def,has_images:false});continue;}}send({ok:true,exit_code:0,stdout:'',stderr:'',has_images:false});continue;}const k=ap+'\\0'+sha;let mod=mods.get(k);if(!mod){if(mods.size>=128)mods.clear();try{delete require.cache[require.resolve(ap)];}catch{}mod=await import(url.pathToFileURL(ap).href+'?v='+sha);mods.set(k,mod);}const ih=req.kind==='hook',fn=mod[ih?'check':'run']||(mod.default&&mod.default[ih?'check':'run']);if(typeof fn!=='function')throw new Error((ih?'check':'run')+'() not defined in '+ap);img=req.image_dir||null;if(img){if(!fs.existsSync(img))fs.mkdirSync(img,{recursive:true});process.env.OPENMAX_IMAGE_DIR=img;}else delete process.env.OPENMAX_IMAGE_DIR;const cap=(dst)=>(c,enc,cb)=>{dst(String(c));const f=typeof enc==='function'?enc:cb;if(typeof f==='function')f();return true;};process.stdout.write=cap(s=>{out+=s;});process.stderr.write=cap(s=>{err+=s;});process.exit=c=>{throw new Ex(c);};let res,code=0;try{res=await fn(ih?req.event:(req.args||{}));}catch(e){if(e instanceof Ex)code=e.c;else throw e;}finally{process.stdout.write=oo;process.stderr.write=oe;process.exit=ox;if(img)delete process.env.OPENMAX_IMAGE_DIR;try{if(process.cwd()!==bc)process.chdir(bc);}catch{try{process.chdir(bc);}catch{}}const ck=Object.keys(process.env);let ed=ck.length!==bk.length;if(!ed)for(let i=0;i<ck.length;i++){const x=ck[i];if(process.env[x]!==be[x]){ed=true;break;}}if(ed){for(const kk of ck)if(!(kk in be))delete process.env[kk];Object.assign(process.env,be);}}if(ih){if(code===0){if(res===false)code=1;else if(typeof res==='number')code=res;else if(typeof res==='string'&&res){code=1;out=out?(out.endsWith('\\n')?out+res:out+'\\n'+res):res;}}}else if(res!==undefined&&res!==null){const r=typeof res==='string'?res:JSON.stringify(res);out=out?(out.endsWith('\\n')?out+r:out+'\\n'+r):r;}send({ok:code===0,exit_code:code,stdout:out,stderr:err,has_images:hi(img)});}catch(e){send({ok:false,exit_code:1,stdout:out,stderr:err+(e&&e.stack?e.stack:String(e)),has_images:hi(img)});}}})();";
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WorkerKind { Python, PythonBin(String), Node, Shell, Ndjson(String, Vec<String>), Mcp(String, Vec<String>) }
#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey(WorkerKind, PathBuf, Option<Vec<String>>, u64, tokio::runtime::Id);
struct Worker { child: Child, pid: Option<u32>, stdin: ChildStdin, stdout: BufReader<ChildStdout>, next_id: u64, image_dir: Option<PathBuf> }
static PGIDS: LazyLock<Mutex<Vec<u32>>> = LazyLock::new(Default::default);
static POOL: LazyLock<Mutex<HashMap<PoolKey, Vec<Worker>>>> = LazyLock::new(Default::default);
fn lk<T>(m: &Mutex<T>) -> MutexGuard<'_, T> { m.lock().unwrap_or_else(|e| e.into_inner()) }
fn now_ns() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()) }
fn kill_pgid(pid: u32) {
    #[cfg(unix)]
    if let Ok(pg) = libc::pid_t::try_from(pid) { unsafe { libc::kill(-pg, libc::SIGKILL) }; }
    #[cfg(not(unix))] let _ = pid;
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
    let abs = cwd.join(path);
    let owned = meta.is_none().then(|| fs::metadata(&abs).ok()).flatten();
    if let Some(st) = meta.or(owned.as_ref()).and_then(tools::stat_stamp) {
        return format!("s{:x}", hash_val((st.dev, st.ino, st.len, st.mtime, st.ctime)));
    }
    fs::read(&abs).ok().map_or_else(|| fallback.into(), |b| sha256_hex(&b))
}
fn create_image_dir(data: &Path) -> Option<PathBuf> {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let tag = format!("w-{}-{}-{}", std::process::id(), now_ns(), CALLS.fetch_add(1, Ordering::Relaxed));
    let d = data.join("tool-images").join(tag);
    (fs::create_dir_all(d.parent()?).is_ok() && fs::create_dir(&d).is_ok()).then_some(d)
}
pub(crate) struct ImageDirGuard(Option<PathBuf>);
impl ImageDirGuard {
    pub(crate) fn path(&self) -> Option<&Path> { self.0.as_deref() }
    pub(crate) fn take_into(mut self, out: &mut ToolOutcome, attach: bool) {
        if let Some(d) = self.0.take() {
            if attach { drain_image_dir(&d, out); } else { let _ = fs::remove_dir_all(&d); }
        }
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
    if let Some(ns) = allow {
        let mut h = DefaultHasher::new();
        for n in BASE_ENV.iter().copied().chain(ns.iter().map(String::as_str)) { (n, env::var_os(n)).hash(&mut h); }
        return h.finish();
    }
    let (mut xor_acc, mut sum_acc, mut cnt) = (0u64, 0u64, 0u64);
    for (k, v) in env::vars_os() {
        let x = hash_val((k, 0xffu8, v));
        xor_acc ^= x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        sum_acc = sum_acc.wrapping_add(x);
        cnt += 1;
    }
    hash_val((xor_acc, sum_acc, cnt))
}
fn pool_key(kind: WorkerKind, cwd: &Path, allow: Option<Vec<String>>) -> PoolKey {
    let fp = hash_env(allow.as_deref());
    PoolKey(kind, cwd.to_path_buf(), allow, fp, tokio::runtime::Handle::current().id())
}
fn spawn_worker(k: &PoolKey) -> Result<Worker, String> {
    use WorkerKind::*;
    let (prog, args): (PathBuf, Vec<&str>) = match &k.0 {
        Python => ("python3".into(), vec!["-B", "-u", "-c", PY_RUNNER]),
        PythonBin(b) => {
            let p = Path::new(b);
            (if !p.is_absolute() && p.components().count() > 1 { k.1.join(p) } else { p.into() }, vec!["-B", "-u", "-c", PY_RUNNER])
        }
        Node => ("node".into(), vec!["-e", NODE_RUNNER]),
        #[cfg(unix)]
        Shell => ("/bin/sh".into(), vec!["-c", SH_RUNNER]),
        #[cfg(not(unix))]
        Shell => return Err(SH_HANDSHAKE_ERR.into()),
        Ndjson(c, a) | Mcp(c, a) => (c.into(), a.iter().map(String::as_str).collect()),
    };
    let mut c = Command::new(&prog);
    c.args(&args).current_dir(&k.1).kill_on_drop(true).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    if let Some(ns) = &k.2 {
        c.env_clear();
        for n in BASE_ENV.iter().copied().chain(ns.iter().map(String::as_str)) {
            if let Some(v) = env::var_os(n) { c.env(n, v); }
        }
    } else { c.env("GIT_TERMINAL_PROMPT", "0"); }
    c.env("OPENMAX_SESSION", "1").env_remove("OPENMAX_HUMAN_ATTEST");
    for (ek, ev) in [("EMAIL", "openmax@localhost"), ("PYTHONUNBUFFERED", "1"), ("DEBIAN_FRONTEND", "noninteractive")] {
        if env::var_os(ek).is_none() { c.env(ek, ev); }
    }
    if let Ok(exe) = env::current_exe() { c.env("OPENMAX_BIN", exe); }
    #[cfg(unix)]
    {
        let fd3 = matches!(k.0, Node | Shell);
        if matches!(k.0, Node) { c.env("OPENMAX_PROTO_FD", "3").env("OPENMAX_IN_FD", "4"); }
        unsafe {
            c.pre_exec(move || {
                let err = std::io::Error::last_os_error;
                if fd3 {
                    if libc::dup2(1, 3) < 0 || libc::dup2(0, 4) < 0 || libc::dup2(2, 1) < 0 { return Err(err()); }
                    let dn = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                    if dn >= 0 { let r = libc::dup2(dn, 0); libc::close(dn); if r < 0 { return Err(err()); } }
                }
                (libc::setsid() != -1).then_some(()).ok_or_else(err)
            });
        }
    }
    let mut child = c.spawn().map_err(|e| format!("failed to start worker '{}': {e}", prog.display()))?;
    let pid = child.id();
    if let Some(p) = pid { lk(&PGIDS).push(p); }
    let stdin = child.stdin.take().ok_or("worker stdin unavailable")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("worker stdout unavailable")?);
    Ok(Worker { child, pid, stdin, stdout, next_id: 1, image_dir: None })
}
async fn send_raw(w: &mut Worker, b: &[u8]) -> Result<(), String> {
    w.stdin.write_all(b).await.map_err(|e| format!("worker write: {e}"))?;
    w.stdin.flush().await.map_err(|e| format!("worker flush: {e}"))
}
async fn send_json(w: &mut Worker, v: &Value) -> Result<(), String> { send_raw(w, format!("{v}\n").as_bytes()).await }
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
                let rep = if m == "ping" { json!({"jsonrpc": "2.0", "id": rid, "result": {}}) }
                    else { json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": m}}) };
                send_json(w, &rep).await?;
            }
            continue;
        }
        if msg.get("id") != Some(&json!(id)) { continue; }
        if let Some(e) = msg.get("error") {
            return Ok(Err(format!("MCP {method} error: {} (code {})", one_line(e["message"].as_str().unwrap_or("error")), e["code"])));
        }
        return msg.get("result").cloned().map(Ok).ok_or_else(|| "MCP reply missing result".into());
    }
}
enum Op { Ndjson(Value), Shell(String, String, String), Mcp(String, Value) }
enum Resp { Ndjson(i32, String, String, Option<PathBuf>), Mcp(Result<Value, String>) }
fn shell_nonce() -> String { uuid::Uuid::new_v4().simple().to_string() }
fn shell_framing_bad(cwd: &Path, path: &str, image_dir: &str, stdin: &str) -> bool {
    cwd.to_string_lossy().contains(['\n', '\r'])
        || path.contains(['\n', '\r'])
        || image_dir.contains(['\n', '\r'])
        || stdin.contains(['\n', '\r'])
}
async fn run_guarded(key: PoolKey, timeout: Duration, cancel: &CancelToken, mut op: Op, want_img: Option<&Path>) -> Result<Resp, (bool, String)> {
    use WorkerKind::*;
    if cancel.is_cancelled() { return Err((true, "cancelled".into())); }
    if let Op::Shell(ref p, ref s, ref d) = op {
        if shell_framing_bad(&key.1, p, d, s) { return Err((false, SH_FRAME_ERR.into())); }
    }
    let pooled = lk(&POOL).get_mut(&key).and_then(|v| loop {
        let mut w = v.pop()?;
        match w.child.try_wait() {
            Ok(None) => break Some(w),
            Ok(Some(_)) => { if let Some(p) = w.pid.take() { lk(&PGIDS).retain(|&x| x != p); } }
            Err(_) => w.kill_now(),
        }
    });
    let fresh = pooled.is_none();
    let mut w = match pooled { Some(w) => w, None => spawn_worker(&key).map_err(|e| (false, e))? };
    if let Some(data) = want_img {
        let img_root = data.join("tool-images");
        if w.image_dir.as_ref().is_none_or(|d| !d.starts_with(&img_root)) {
            if let Some(old) = w.image_dir.take() { let _ = fs::remove_dir_all(&old); }
            w.image_dir = create_image_dir(data);
        }
        if let Some(ds) = w.image_dir.as_deref().map(|d| d.display().to_string()) {
            match &mut op { Op::Ndjson(req) => req["image_dir"] = ds.into(), Op::Shell(_, _, d) => *d = ds, Op::Mcp(..) => {} }
        }
    }
    let work = async {
        if fresh && matches!(key.0, Python | PythonBin(_) | Shell) {
            let herr = match key.0 { Shell => SH_HANDSHAKE_ERR, _ => PY_HANDSHAKE_ERR };
            if read_line(&mut w.stdout).await?.ok_or(herr)?.trim_ascii() != br#"{"ready":1}"# { return Err(herr.into()); }
        }
        if fresh && matches!(key.0, Mcp(..)) {
            let p = json!({"protocolVersion": MCP_VERS[0], "capabilities": {}, "clientInfo": {"name": "openmax", "version": env!("CARGO_PKG_VERSION")}});
            let init = mcp_req(&mut w, "initialize", p).await??;
            let ver = init["protocolVersion"].as_str().ok_or("MCP missing protocolVersion")?;
            if !MCP_VERS.contains(&ver) { return Err(format!("unsupported MCP protocolVersion '{ver}'")); }
            let n = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            send_json(&mut w, &n).await?;
        }
        let eof = "worker exited unexpectedly (EOF)";
        match op {
            Op::Mcp(t, a) => Ok(Resp::Mcp(mcp_req(&mut w, "tools/call", json!({"name": t, "arguments": a})).await?)),
            Op::Shell(path, stdin, image_dir) => {
                if shell_framing_bad(&key.1, &path, &image_dir, &stdin) { return Err(SH_FRAME_ERR.into()); }
                let nonce = shell_nonce();
                send_raw(&mut w, format!("{nonce}\n{path}\n{image_dir}\n{stdin}\n").as_bytes()).await?;
                let (marker, mut buf) = (format!("__OMX_DONE_{nonce}__ "), Vec::new());
                loop {
                    let line = read_line(&mut w.stdout).await?.ok_or(eof)?;
                    if let Some(rest) = line.strip_prefix(marker.as_bytes()) {
                        if buf.last() == Some(&b'\n') { buf.pop(); }
                        let rc = String::from_utf8_lossy(rest).trim().parse().unwrap_or(1);
                        let has = want_img.is_some() && w.image_dir.as_deref().is_some_and(|d| fs::read_dir(d).map_or(true, |mut r| r.next().is_some()));
                        let out = String::from_utf8_lossy(&buf).into_owned();
                        return Ok(Resp::Ndjson(rc, out, String::new(), has.then(|| w.image_dir.take()).flatten()));
                    }
                    if buf.len() + line.len() > MAX_RESP { return Err("worker response exceeded 16 MiB limit".into()); }
                    buf.extend_from_slice(&line);
                }
            }
            Op::Ndjson(req) => {
                send_json(&mut w, &req).await?;
                let raw = read_line(&mut w.stdout).await?.ok_or(eof)?;
                let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("invalid worker JSON: {e}"))?;
                let mut c = v["exit_code"].as_i64().unwrap_or(0) as i32;
                if c == 0 && !v["ok"].as_bool().unwrap_or(v.get("error").is_none()) { c = 1; }
                let fld = |ks: &[&str]| ks.iter().find_map(|k| v.get(*k)).filter(|x| !x.is_null()).map_or_else(String::new, |x| x.as_str().map_or_else(|| x.to_string(), str::to_string));
                let taken = (want_img.is_some() && v["has_images"].as_bool().unwrap_or(true)).then(|| w.image_dir.take()).flatten();
                Ok(Resp::Ndjson(c, fld(&["stdout", "output", "result"]), fld(&["stderr", "error"]), taken))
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
    let rt_n: usize = pool.iter().filter(|(k, _)| k.4 == rt).map(|(_, v)| v.len()).sum();
    let evict = (rt_n >= 16).then_some(true).or_else(|| (pool.values().map(Vec::len).sum::<usize>() >= 64).then_some(false));
    if let Some(same_rt) = evict {
        if let Some((_, xs)) = pool.iter_mut().find(|(k, xs)| (k.4 == rt) == same_rt && !xs.is_empty()) { xs.remove(0); }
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
                if let (Some(dir), Ok(b)) = (img_dir, STANDARD.decode(&clean)) {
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
fn managed_op(kind: &WorkerKind, tgt: (&Path, &str, Option<&fs::Metadata>), payload: &Value, cwd: &Path, script_argv: Option<&[String]>, is_hook: bool) -> Option<Op> {
    use WorkerKind::*;
    match kind {
        Shell => Some(Op::Shell(cwd.join(tgt.0).display().to_string(), payload.to_string(), String::new())),
        Python | PythonBin(_) | Node => {
            let (ps, sv) = (tgt.0.display().to_string(), file_version(tgt.0, cwd, tgt.1, tgt.2));
            Some(Op::Ndjson(if let Some(argv) = script_argv {
                json!({"mode": "script", "path": ps, "sha": sv, "stdin": format!("{payload}\n"), "argv": argv, "image_dir": Value::Null})
            } else if is_hook { json!({"kind": "hook", "path": ps, "sha": sv, "event": payload}) }
            else { json!({"kind": "tool", "path": ps, "sha": sv, "args": payload, "image_dir": Value::Null}) }))
        }
        _ => None,
    }
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_tool(
    kind: WorkerKind, name: &str, script: &Path, sha: &str, args: &Value, env: &[String],
    data: &Path, cwd: &Path, timeout_secs: u64, caps: OutputCaps, cancel: Arc<CancelToken>,
    script_argv: Option<&[String]>, meta: Option<&fs::Metadata>,
) -> Result<ToolOutcome, ()> {
    use WorkerKind::*;
    let want_img = (matches!(kind, Python | PythonBin(_) | Node | Shell) && caps.images).then_some(data);
    let ndjson_img = make_image_dir(data, matches!(kind, Ndjson(..)) && caps.images);
    let is_shell = matches!(kind, Shell);
    let op = managed_op(&kind, (script, sha, meta), args, cwd, script_argv, false).unwrap_or_else(|| match &kind {
        Mcp(..) => {
            let mux = args["tool"].is_string() && args.get("arguments").is_some_and(|v| v.is_object() || v.is_null()) && args.as_object().is_some_and(|m| m.len() == 2);
            let t = if mux { args["tool"].as_str().unwrap() } else { name };
            let a = if mux { args.get("arguments").filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({})) } else { args.clone() };
            Op::Mcp(t.into(), a)
        }
        _ => Op::Ndjson(json!({"tool": name, "args": args, "image_dir": ndjson_img.path().map(|d| d.display().to_string())})),
    });
    let (key, to) = (pool_key(kind, cwd, Some(env.to_vec())), crate::execution::timeout_secs(timeout_secs));
    let res = run_guarded(key, to, &cancel, op, want_img).await;
    let attach = res.is_ok();
    let mut out = match res {
        Ok(Resp::Mcp(Ok(r))) => {
            let has_img = r.get("content").and_then(Value::as_array).is_some_and(|xs| xs.iter().any(|x| x["type"] == "image"));
            let mcp_img = make_image_dir(data, caps.images && has_img);
            match render_mcp(&r, mcp_img.path()) {
                Ok((ok, raw)) => { let mut o = make_outcome(ok, raw, 0, caps.command_bytes); mcp_img.take_into(&mut o, true); o }
                Err(e) => ToolOutcome::err(format!("external tool '{name}' failed: {e}")),
            }
        }
        Ok(Resp::Ndjson(c, so, se, taken_img)) => {
            let raw = if so.is_empty() { se } else if se.is_empty() { so } else { format!("{}\n{se}", so.trim_end_matches('\n')) };
            let mut o = make_outcome(c == 0, raw, c, caps.command_bytes);
            if let Some(d) = taken_img { drain_image_dir(&d, &mut o); }
            o
        }
        Err((false, e)) if (e == PY_HANDSHAKE_ERR && script_argv.is_some()) || (is_shell && (e == SH_HANDSHAKE_ERR || e == SH_FRAME_ERR || e.starts_with("failed to start worker "))) => return Err(()),
        Ok(Resp::Mcp(Err(e))) | Err((false, e)) => ToolOutcome::err(format!("external tool '{name}' failed: {e}")),
        Err((true, _)) => ToolOutcome::err(format!("external tool '{name}' cancelled by user")),
    };
    ndjson_img.take_into(&mut out, attach);
    Ok(out)
}
fn make_outcome(ok: bool, raw: String, code: i32, cap: usize) -> ToolOutcome {
    let total = raw.len() as u64;
    let trunc = raw.len() > cap;
    let mut output = if trunc { raw[ceil_char_boundary(&raw, raw.len() - cap)..].into() } else { raw };
    if code != 0 {
        let sep = if output.is_empty() { "" } else { "\n" };
        output = format!("exit code {code}{sep}{output}");
    }
    ToolOutcome { ok, output, process_bytes: Some(total), process_truncated: trunc, ..ToolOutcome::default() }
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_hook(
    kind: WorkerKind, path: &Path, sha: &str, payload: &Value, cwd: &Path, timeout: Duration,
    cancel: &Arc<CancelToken>, script_argv: Option<&[String]>, meta: Option<&fs::Metadata>,
) -> Result<(i32, String, String), String> {
    let op = managed_op(&kind, (path, sha, meta), payload, cwd, script_argv, true).unwrap_or_else(|| Op::Ndjson(json!({"hook": true, "event": payload})));
    match run_guarded(pool_key(kind, cwd, None), timeout, cancel, op, None).await {
        Ok(Resp::Ndjson(c, o, e, _)) => Ok((c, o, e)),
        Ok(_) => unreachable!(),
        Err((_, e)) => Err(e),
    }
}
pub(crate) async fn syntax_check(kind: WorkerKind, path: &Path, sha: &str) -> Result<(), String> {
    let abs = env::current_dir().map_or_else(|_| path.to_path_buf(), |c| c.join(path));
    #[cfg(unix)] let dir = Path::new("/");
    #[cfg(not(unix))] let dir = abs.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let key = pool_key(kind, dir, Some(Vec::new()));
    let op = Op::Ndjson(json!({"path": abs.display().to_string(), "sha": sha, "syntax_only": true}));
    match run_guarded(key, Duration::from_secs(2), &CancelToken::default(), op, None).await {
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

    #[tokio::test]
    async fn h1_shell_nonce_uuid_v4_and_crlf_framing_rejection() {
        let n1 = shell_nonce();
        let n2 = shell_nonce();
        assert_eq!(n1.len(), 32);
        assert_ne!(n1, n2);
        assert!(n1.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(n1.as_bytes()[12], b'4', "nonce must be UUIDv4: {n1}");
        assert!(matches!(n1.as_bytes()[16], b'8' | b'9' | b'a' | b'b'), "nonce must have RFC 4122 variant: {n1}");

        let cancel = CancelToken::default();
        let to = Duration::from_secs(2);
        for (cwd, path, img, stdin) in [
            (Path::new("/tmp/a\nb"), "/tmp/ok.sh", "", "{}"),
            (Path::new("/tmp/a\rb"), "/tmp/ok.sh", "", "{}"),
            (Path::new("/tmp"), "/tmp/bad\n.sh", "", "{}"),
            (Path::new("/tmp"), "/tmp/bad\r.sh", "", "{}"),
            (Path::new("/tmp"), "/tmp/ok.sh", "/tmp/img\ndir", "{}"),
            (Path::new("/tmp"), "/tmp/ok.sh", "/tmp/img\rdir", "{}"),
            (Path::new("/tmp"), "/tmp/ok.sh", "", "{\"a\":\"\n\"}"),
        ] {
            let key = pool_key(WorkerKind::Shell, cwd, Some(Vec::new()));
            let op = Op::Shell(path.into(), stdin.into(), img.into());
            let err = run_guarded(key, to, &cancel, op, None).await.err().expect("CR/LF framing must fail");
            assert_eq!(err, (false, SH_FRAME_ERR.into()));
        }
    }
}
