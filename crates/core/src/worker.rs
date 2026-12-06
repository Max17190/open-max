use std::collections::{hash_map::DefaultHasher, HashMap};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, process::Stdio};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use crate::text::{ceil_char_boundary, one_line, sha256_hex};
use crate::tools::{self, OutputCaps, ToolOutcome};
use crate::{lock, registry::hash_val, state::CancelToken};
const MAX_RESP: usize = 16 * 1024 * 1024;
const MAX_RESP_ERR: &str = "worker response exceeded 16 MiB limit";
pub(crate) const PY_HANDSHAKE_ERR: &str = "python worker handshake failed";
pub(crate) const SH_HANDSHAKE_ERR: &str = "shell worker handshake failed";
pub(crate) const SH_FRAME_ERR: &str = "shell worker framing rejects CR/LF";
const MCP_VERS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const BASE_ENV: [&str; 4] = ["PATH", "HOME", "LANG", "TERM"];
const PY_REPL: &str = "import ast,importlib,json,math,os,pathlib,re,subprocess,sys,traceback\npfd,ifd=os.dup(1),os.dup(0);os.set_inheritable(pfd,False);os.set_inheritable(ifd,False)\ndnr=os.open(os.devnull,os.O_RDONLY);os.dup2(dnr,0);os.close(dnr)\ndnw=os.open(os.devnull,os.O_WRONLY);os.set_inheritable(dnw,False);os.dup2(dnw,1);os.dup2(dnw,2)\nproto,pin=os.fdopen(pfd,'w',encoding='utf-8',buffering=1),os.fdopen(ifd,'r',encoding='utf-8')\nroot=os.path.realpath(os.environ.pop('OPENMAX_PY_ROOT',os.getcwd()));rpfx=root.rstrip(os.sep)+os.sep\nif root not in sys.path: sys.path.insert(0,root)\nns,mt={},{}\ndef _reset():\n ns.clear();ns.update({'__name__':'__main__','os':os,'sys':sys,'re':re,'json':json,'math':math,'subprocess':subprocess,'Path':pathlib.Path,'reset':_reset})\n try: os.chdir(root)\n except OSError: pass\n_reset()\ndef _hi(d):\n try: return bool(d and os.listdir(d))\n except OSError: return True\ndef _wf(m):\n f=getattr(m,'__file__',None)\n if not isinstance(f,str) or not f: return None\n rf=os.path.realpath(f)\n if not rf.startswith(rpfx): return None\n ps=rf[len(rpfx):].split(os.sep)\n return None if ('site-packages' in ps or 'dist-packages' in ps) else rf\ndef _reload():\n ev=[]\n for k,(rf,t,sz) in list(mt.items()):\n  if k not in sys.modules: mt.pop(k,None);continue\n  try: st=os.stat(rf);ch=(st.st_mtime_ns,st.st_size)!=(t,sz)\n  except OSError: ch=True\n  if ch: sys.modules.pop(k,None);mt.pop(k,None);ev.append(k)\n if ev: importlib.invalidate_caches();ev.sort();print(f\"[py: reloaded {', '.join(ev)}]\",flush=True)\ndef _snap():\n for k,m in list(sys.modules.items()):\n  if k in mt: continue\n  rf=_wf(m)\n  if rf:\n   try: st=os.stat(rf);mt[k]=(rf,st.st_mtime_ns,st.st_size)\n   except OSError: pass\ndef _fmt(v):\n if hasattr(v,'shape') and hasattr(v,'dtype'):\n  n=v.numel() if callable(getattr(v,'numel',None)) else getattr(v,'size',0)\n  if isinstance(n,int) and n>64: return f'{type(v).__name__}(shape={tuple(v.shape)}, dtype={v.dtype})'\n r=repr(v);return r if len(r)<=4096 else r[:4093]+'...'\nproto.write('{\"ready\":1}\\n');proto.flush()\nfor raw in pin:\n raw=raw.strip()\n if not raw: continue\n ok,img=True,None\n try:\n  req=json.loads(raw);cfd=os.open(req['cap'],os.O_WRONLY|os.O_APPEND);os.dup2(cfd,1);os.dup2(cfd,2);os.close(cfd)\n  img=req.get('image_dir')\n  if img: os.makedirs(img,exist_ok=True);os.environ['OPENMAX_IMAGE_DIR']=img\n  else: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n  if req.get('reset'): _reset()\n  _reload();code=req.get('code','')\n  if code.strip():\n   tr=ast.parse(code,'<py>','exec')\n   if tr.body and isinstance(tr.body[-1],ast.Expr):\n    last=ast.Expression(tr.body.pop().value)\n    if tr.body: exec(compile(tr,'<py>','exec'),ns)\n    v=eval(compile(last,'<py>','eval'),ns)\n    if v is not None: ns['_']=v;print(_fmt(v),flush=True)\n   else: exec(compile(tr,'<py>','exec'),ns)\n except SystemExit as e:\n  rc=0 if e.code is None else (int(e.code) if isinstance(e.code,int) else 1)\n  if not (e.code is None or isinstance(e.code,int)): print(e.code,file=sys.stderr,flush=True)\n  ok=rc==0\n except BaseException: traceback.print_exc();ok=False\n finally:\n  _snap()\n  if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n  try: sys.stdout.flush();sys.stderr.flush()\n  except Exception: pass\n  os.dup2(dnw,1);os.dup2(dnw,2)\n proto.write(json.dumps({'ok':ok,'has_images':_hi(img)})+'\\n');proto.flush()\n";
const PY_RUNNER: &str = "\
import contextlib,inspect,io,json,os,sys,traceback,types\npfd,ifd=os.dup(1),os.dup(0);os.set_inheritable(pfd,False);os.set_inheritable(ifd,False)\ndn=os.open(os.devnull,os.O_RDONLY);os.dup2(dn,0);os.close(dn);os.dup2(2,1)\nproto,pin=os.fdopen(pfd,'w',encoding='utf-8',buffering=1),os.fdopen(ifd,'r',encoding='utf-8')\nbc,be,bp,mods,codes=os.getcwd(),dict(os.environ),sys.path[:],{},{};proto.write('{\"ready\":1}\\n');proto.flush()\nclass _Stdin(io.StringIO):\n encoding='utf-8'\n def __init__(self,s): super().__init__(s);self.buffer=io.BytesIO(s.encode('utf-8'))\nclass _NoClose(io.TextIOWrapper):\n def close(self): pass\ndef _hi(d):\n try: return bool(d and os.listdir(d))\n except OSError: return True\ndef _put(d,k,v):\n if len(d)>=128: d.clear()\n d[k]=v;return v\ndef _ex(e,err):\n if e.code is None or isinstance(e.code,int): return 0 if e.code is None else int(e.code)\n err.write(str(e.code)+'\\n');return 1\ndef _send(ok,code,so,se,img): proto.write(json.dumps({'ok':ok,'exit_code':code,'stdout':so,'stderr':se,'has_images':_hi(img)})+'\\n')\ndef _restore(img):\n if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n lg=sys.modules.get('logging')\n if lg:\n  lg.disable(lg.NOTSET);lg.root.handlers.clear();lg.root.setLevel(lg.WARNING)\n  for v in lg.Logger.manager.loggerDict.values():\n   if hasattr(v,'handlers'): v.handlers.clear()\n if sys.path!=bp: sys.path[:]=bp\n try:\n  if os.getcwd()!=bc: os.chdir(bc)\n except OSError:\n  try: os.chdir(bc)\n  except OSError: pass\n if len(os.environ)!=len(be) or any(os.environ.get(k)!=v for k,v in be.items()): os.environ.clear();os.environ.update(be)\ndef _has_fn(src,co,nm):\n if nm not in co.co_names: return False\n import ast\n return any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name==nm for n in ast.parse(src).body)\ndef _load(p,k):\n co=codes.get(k)\n if co is not None: return co,None\n with open(p,'rb') as f: rb=f.read()\n return _put(codes,k,compile(rb,p,'exec')),rb\ndef _run_s(p,k,stdin_s,argv,img):\n ob,eb=io.BytesIO(),io.BytesIO();out,err=_NoClose(ob,encoding='utf-8',write_through=True),_NoClose(eb,encoding='utf-8',write_through=True)\n oi,oa,op,om=sys.stdin,sys.argv,sys.path[:],sys.modules.get('__main__');ap=os.path.abspath(p);sdir=os.path.dirname(ap);pre_m=set(sys.modules);code=0\n try:\n  co,_=_load(p,k);sm=types.ModuleType('__main__');sm.__file__=ap;sys.modules['__main__']=sm;sys.stdin=_Stdin(stdin_s);sys.argv=[p]+argv;sys.path.insert(0,sdir)\n  with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err): exec(co,sm.__dict__)\n except SystemExit as e: code=_ex(e,err)\n except BaseException: err.write(traceback.format_exc());code=1\n finally:\n  sys.stdin,sys.argv,sys.path[:]=oi,oa,op\n  if om is None: sys.modules.pop('__main__',None)\n  else: sys.modules['__main__']=om\n  for mn in list(sys.modules):\n   if mn not in pre_m and ((getattr(sys.modules.get(mn),'__file__',None) or '').startswith((sdir,bc))): sys.modules.pop(mn,None)\n  _restore(img)\n out.flush();err.flush();return code,ob.getvalue().decode('utf-8','replace'),eb.getvalue().decode('utf-8','replace')\nfor raw in pin:\n raw=raw.strip()\n if not raw: continue\n out,err=io.StringIO(),io.StringIO();code=0;img=None\n try:\n  req=json.loads(raw);p=req['path'];sha=req.get('sha','');ih=req.get('kind')=='hook';k=(p,sha)\n  if req.get('syntax_only'):\n   try:\n    with open(p,'rb') as f: compile(f.read(),p,'exec')\n    _send(True,0,'','',None)\n   except SyntaxError as e: _send(False,1,'',f'{type(e).__name__}: {e}',None)\n   continue\n  img=req.get('image_dir')\n  if img: os.makedirs(img,exist_ok=True);os.environ['OPENMAX_IMAGE_DIR']=img\n  else: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n  nm='check' if ih else 'run';mk=(p,sha,nm);mod=False if req.get('mode')=='script' else mods.get(mk);run_s=mod is False\n  if mod is None:\n   co,rb=_load(p,k)\n   if rb is None:\n    with open(p,'rb') as f: rb=f.read()\n   if not _has_fn(rb,co,nm): _put(mods,mk,False);run_s=True\n  if not run_s:\n   res=None\n   try:\n    sys.path.insert(0,os.path.dirname(os.path.abspath(p)))\n    with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err):\n     if mod is None: co,_=_load(p,k);mod=types.ModuleType('_omx_'+sha[:16]);mod.__file__=p;exec(co,mod.__dict__);_put(mods,mk,mod)\n     fn=getattr(mod,nm,None)\n     if fn is None: raise AttributeError(f'{nm}() not defined in {p}')\n     res=fn(req.get('event')) if ih else fn(**(req.get('args') or {}))\n     if inspect.isawaitable(res): import asyncio;res=asyncio.run(res)\n   except SystemExit as e: code=_ex(e,err)\n   finally: _restore(img)\n   so,se=out.getvalue(),err.getvalue()\n   if ih and code==0 and res is not None:\n    if isinstance(res,bool): code=0 if res else 1\n    elif isinstance(res,int): code=res\n    elif isinstance(res,str) and res: code=1;so=(so+('\\n' if so and not so.endswith('\\n') else '')+res)\n   elif not ih and res is not None: r=res if isinstance(res,str) else json.dumps(res);so=(so+('\\n' if so and not so.endswith('\\n') else '')+r) if so else r\n  if run_s: code,so,se=_run_s(p,k,req.get('stdin','') if req.get('mode')=='script' else json.dumps(req.get('event' if ih else 'args') or {})+'\\n',req.get('argv') or [],img)\n  _send(code==0,code,so,se,img)\n except BaseException: _send(False,1,out.getvalue(),err.getvalue()+traceback.format_exc(),img)\n";
#[cfg(unix)]
const SH_RUNNER: &str = "_omx_wd=$(pwd);printf '{\"ready\":1}\\n' >&3;while IFS= read -r _omx_n <&4 && IFS= read -r _omx_p <&4 && IFS= read -r _omx_i <&4 && IFS= read -r _omx_in <&4;do (_omx_f=$_omx_p;_omx_d=$_omx_i;unset _omx_n _omx_p _omx_i _omx_in _omx_wd _omx_rc;exec 3>&- 4>&-;if [ -n \"$_omx_d\" ];then mkdir -p \"$_omx_d\"&&export OPENMAX_IMAGE_DIR=\"$_omx_d\";else unset OPENMAX_IMAGE_DIR;fi;set --;. \"$_omx_f\")>&3 2>&3 <<_OMX_IN_\n$_omx_in\n_OMX_IN_\n_omx_rc=$?;cd \"$_omx_wd\" 2>/dev/null;printf '\\n__OMX_DONE_%s__ %d\\n' \"$_omx_n\" \"$_omx_rc\" >&3;done\n";
const NODE_RUNNER: &str = "const fs=require('fs'),path=require('path'),rl=require('readline'),url=require('url'),vm=require('vm'),cp=require('child_process');let pfd=Number(process.env.OPENMAX_PROTO_FD||1),ifd=Number(process.env.OPENMAX_IN_FD||0);delete process.env.OPENMAX_PROTO_FD;delete process.env.OPENMAX_IN_FD;if(pfd>2){try{const n=fs.openSync('/dev/fd/'+pfd,'w');fs.closeSync(pfd);pfd=n;}catch{}}if(ifd>2){try{const n=fs.openSync('/dev/fd/'+ifd,'r');fs.closeSync(ifd);ifd=n;}catch{}}const send=o=>{const b=Buffer.from(JSON.stringify(o)+'\\n');for(let i=0;i<b.length;)i+=fs.writeSync(pfd,b,i,b.length-i);},hi=d=>{if(!d)return false;try{return fs.readdirSync(d).length>0;}catch{return true;}},bc=process.cwd(),be={...process.env},bk=Object.keys(be),mods=new Map(),oo=process.stdout.write.bind(process.stdout),oe=process.stderr.write.bind(process.stderr),ox=process.exit.bind(process);class Ex extends Error{constructor(c){super();this.c=c===undefined?0:Number(c)||0;}}const inp=ifd?fs.createReadStream(null,{fd:ifd,encoding:'utf8'}):process.stdin;(async()=>{for await(const raw of rl.createInterface({input:inp,crlfDelay:Infinity})){const l=raw.trim();if(!l)continue;let out='',err='',img=null;try{const req=JSON.parse(l),ap=path.resolve(req.path),sha=req.sha||'';if(req.syntax_only){const s=fs.readFileSync(ap,'utf8');try{new vm.Script(s,{filename:ap});}catch(e){const m=String(e&&e.message||e),def=`${e&&e.name?e.name:'SyntaxError'}: ${m}`;const r=cp.spawnSync(process.execPath,['--check',ap],{encoding:'utf8'});if(r.status!==0){const sl=(r.stderr||'').split('\\n').map(x=>x.trim()).find(x=>/^(SyntaxError|Error):/.test(x));send({ok:false,exit_code:1,stdout:'',stderr:sl||def,has_images:false});continue;}}send({ok:true,exit_code:0,stdout:'',stderr:'',has_images:false});continue;}const k=ap+'\\0'+sha;let mod=mods.get(k);if(!mod){if(mods.size>=128)mods.clear();try{delete require.cache[require.resolve(ap)];}catch{}mod=await import(url.pathToFileURL(ap).href+'?v='+sha);mods.set(k,mod);}const ih=req.kind==='hook',fn=mod[ih?'check':'run']||(mod.default&&mod.default[ih?'check':'run']);if(typeof fn!=='function')throw new Error((ih?'check':'run')+'() not defined in '+ap);img=req.image_dir||null;if(img){if(!fs.existsSync(img))fs.mkdirSync(img,{recursive:true});process.env.OPENMAX_IMAGE_DIR=img;}else delete process.env.OPENMAX_IMAGE_DIR;const cap=(dst)=>(c,enc,cb)=>{dst(String(c));const f=typeof enc==='function'?enc:cb;if(typeof f==='function')f();return true;};process.stdout.write=cap(s=>{out+=s;});process.stderr.write=cap(s=>{err+=s;});process.exit=c=>{throw new Ex(c);};let res,code=0;try{res=await fn(ih?req.event:(req.args||{}));}catch(e){if(e instanceof Ex)code=e.c;else throw e;}finally{process.stdout.write=oo;process.stderr.write=oe;process.exit=ox;if(img)delete process.env.OPENMAX_IMAGE_DIR;try{if(process.cwd()!==bc)process.chdir(bc);}catch{try{process.chdir(bc);}catch{}}const ck=Object.keys(process.env);let ed=ck.length!==bk.length;if(!ed)for(let i=0;i<ck.length;i++){const x=ck[i];if(process.env[x]!==be[x]){ed=true;break;}}if(ed){for(const kk of ck)if(!(kk in be))delete process.env[kk];Object.assign(process.env,be);}}if(ih){if(code===0){if(res===false)code=1;else if(typeof res==='number')code=res;else if(typeof res==='string'&&res){code=1;out=out?(out.endsWith('\\n')?out+res:out+'\\n'+res):res;}}}else if(res!==undefined&&res!==null){const r=typeof res==='string'?res:JSON.stringify(res);out=out?(out.endsWith('\\n')?out+r:out+'\\n'+r):r;}send({ok:code===0,exit_code:code,stdout:out,stderr:err,has_images:hi(img)});}catch(e){send({ok:false,exit_code:1,stdout:out,stderr:err+(e&&e.stack?e.stack:String(e)),has_images:hi(img)});}}})();";
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WorkerKind { Python, PythonBin(String), PyRepl(PathBuf), Node, Shell, Ndjson(String, Vec<String>), Mcp(String, Vec<String>) }
#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey(WorkerKind, PathBuf, Option<Vec<String>>, u64, tokio::runtime::Id);
struct Worker { child: Child, pid: Option<u32>, stdin: ChildStdin, stdout: BufReader<ChildStdout>, next_id: u64, image_dir: Option<PathBuf> }
static PGIDS: LazyLock<Mutex<Vec<u32>>> = LazyLock::new(Default::default);
static POOL: LazyLock<Mutex<HashMap<PoolKey, Vec<Worker>>>> = LazyLock::new(Default::default);
fn now_ns() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()) }
fn allow_env(ns: &[String]) -> impl Iterator<Item = &str> { BASE_ENV.into_iter().chain(ns.iter().map(String::as_str)) }
fn kill_pgid(pid: u32) {
    #[cfg(unix)]
    if let Ok(pg) = libc::pid_t::try_from(pid) { unsafe { libc::kill(-pg, libc::SIGKILL) }; }
    #[cfg(not(unix))] let _ = pid;
}
impl Worker {
    fn kill_now(&mut self) {
        if let Some(p) = self.pid.take() { kill_pgid(p); lock(&PGIDS).retain(|&x| x != p); }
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
    drop(lock(&POOL).drain().collect::<Vec<_>>());
    for pid in std::mem::take(&mut *lock(&PGIDS)) { kill_pgid(pid); }
}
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
    let d = data.join("tool-images").join(format!("w-{}-{}-{}", std::process::id(), now_ns(), CALLS.fetch_add(1, Ordering::Relaxed)));
    (fs::create_dir_all(d.parent()?).is_ok() && fs::create_dir(&d).is_ok()).then_some(d)
}
pub(crate) struct ImageDirGuard(pub(crate) Option<PathBuf>);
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
        for n in allow_env(ns) { (n, env::var_os(n)).hash(&mut h); }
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
fn spawn_worker(k: &PoolKey) -> StrRes<Worker> {
    use WorkerKind::*;
    let (prog, args): (PathBuf, Vec<&str>) = match &k.0 {
        Python => ("python3".into(), vec!["-B", "-u", "-c", PY_RUNNER]),
        PythonBin(b) => {
            let p = Path::new(b);
            let bin = if !p.is_absolute() && p.components().count() > 1 { k.1.join(p) } else { p.into() };
            (bin, vec!["-B", "-u", "-c", PY_RUNNER])
        }
        PyRepl(b) => (b.clone(), vec!["-B", "-u", "-c", PY_REPL]),
        Node => ("node".into(), vec!["-e", NODE_RUNNER]),
        #[cfg(unix)] Shell => ("/bin/sh".into(), vec!["-c", SH_RUNNER]),
        #[cfg(not(unix))] Shell => return Err(SH_HANDSHAKE_ERR.into()),
        Ndjson(c, a) | Mcp(c, a) => (c.into(), a.iter().map(String::as_str).collect()),
    };
    let mut c = Command::new(&prog);
    c.args(&args).current_dir(&k.1).kill_on_drop(true);
    c.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
    if let Some(ns) = &k.2 {
        c.env_clear().envs(allow_env(ns).filter_map(|n| env::var_os(n).map(|v| (n, v))));
    } else {
        c.env("GIT_TERMINAL_PROMPT", "0");
    }
    c.env("OPENMAX_SESSION", "1").env_remove("OPENMAX_HUMAN_ATTEST");
    for (ek, ev) in [("EMAIL", "openmax@localhost"), ("PYTHONUNBUFFERED", "1"), ("DEBIAN_FRONTEND", "noninteractive")] {
        if env::var_os(ek).is_none() { c.env(ek, ev); }
    }
    if let Ok(exe) = env::current_exe() { c.env("OPENMAX_BIN", exe); }
    if matches!(k.0, PyRepl(_)) {
        c.env("OPENMAX_PY_ROOT", k.1.canonicalize().unwrap_or_else(|_| k.1.clone()));
    }
    #[cfg(unix)]
    {
        let (fd3, is_py) = (matches!(k.0, Node | Shell), matches!(k.0, PyRepl(_)));
        if matches!(k.0, Node) { c.env("OPENMAX_PROTO_FD", "3").env("OPENMAX_IN_FD", "4"); }
        #[cfg(target_os = "linux")]
        let oom = is_py.then(crate::execution::linux_oom_adj).flatten();
        unsafe {
            c.pre_exec(move || {
                let err = std::io::Error::last_os_error;
                if is_py {
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                    libc::signal(libc::SIGQUIT, libc::SIG_DFL);
                    #[cfg(target_os = "linux")]
                    if let Some(s) = oom {
                        let fd = libc::open(c"/proc/self/oom_score_adj".as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                        if fd >= 0 {
                            let _ = libc::write(fd, s.as_ptr().cast(), s.len());
                            libc::close(fd);
                        }
                    }
                }
                if fd3 {
                    if libc::dup2(1, 3) < 0 || libc::dup2(0, 4) < 0 || libc::dup2(2, 1) < 0 { return Err(err()); }
                    let dn = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                    if dn >= 0 {
                        let r = libc::dup2(dn, 0);
                        libc::close(dn);
                        if r < 0 { return Err(err()); }
                    }
                }
                (libc::setsid() != -1).then_some(()).ok_or_else(err)
            });
        }
    }
    let mut child = c.spawn().map_err(|e| format!("failed to start worker '{}': {e}", prog.display()))?;
    let pid = child.id().inspect(|&p| lock(&PGIDS).push(p));
    let stdin = child.stdin.take().ok_or("worker stdin unavailable")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("worker stdout unavailable")?);
    Ok(Worker { child, pid, stdin, stdout, next_id: 1, image_dir: None })
}
type StrRes<T> = Result<T, String>;
async fn send_raw(w: &mut Worker, b: &[u8]) -> StrRes<()> {
    w.stdin.write_all(b).await.map_err(|e| format!("worker write: {e}"))?;
    w.stdin.flush().await.map_err(|e| format!("worker flush: {e}"))
}
async fn send_json(w: &mut Worker, v: &Value) -> StrRes<()> { send_raw(w, format!("{v}\n").as_bytes()).await }
async fn read_line(r: &mut BufReader<ChildStdout>) -> StrRes<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let n = r.take(MAX_RESP as u64 + 1).read_until(b'\n', &mut out).await.map_err(|e| format!("worker read: {e}"))?;
    if out.len() > MAX_RESP { return Err(MAX_RESP_ERR.into()); }
    Ok((n > 0).then_some(out))
}
async fn expect_ready(r: &mut BufReader<ChildStdout>, err: &str) -> StrRes<()> {
    match read_line(r).await? {
        Some(l) if l.trim_ascii() == br#"{"ready":1}"# => Ok(()),
        _ => Err(err.into()),
    }
}
async fn mcp_req(w: &mut Worker, method: &str, params: Value) -> StrRes<StrRes<Value>> {
    let id = w.next_id;
    w.next_id += 1;
    send_json(w, &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await?;
    loop {
        let raw = read_line(&mut w.stdout).await?.ok_or_else(|| format!("MCP exited on {method}"))?;
        if raw.trim_ascii().is_empty() { continue; }
        let msg: Value = serde_json::from_slice(&raw).map_err(|e| format!("MCP invalid JSON: {e}"))?;
        if msg["jsonrpc"] != "2.0" { return Err("MCP reply not JSON-RPC 2.0".into()); }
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
            let em = one_line(e["message"].as_str().unwrap_or("error"));
            return Ok(Err(format!("MCP {method} error: {em} (code {})", e["code"])));
        }
        return msg.get("result").cloned().map(Ok).ok_or_else(|| "MCP reply missing result".into());
    }
}
enum Op { Ndjson(Value), Shell(String, String, String), Mcp(String, Value) }
enum Resp { Ndjson(i32, String, String, Option<PathBuf>), Mcp(StrRes<Value>) }
#[cfg(test)]
pub(crate) fn shell_nonce() -> String { uuid::Uuid::new_v4().simple().to_string() }
#[cfg(test)]
pub(crate) fn shell_framing_bad_for_test(cwd: &Path, path: &str, image_dir: &str, stdin: &str) -> bool {
    shell_framing_bad(cwd, path, image_dir, stdin)
}
fn shell_framing_bad(cwd: &Path, path: &str, image_dir: &str, stdin: &str) -> bool {
    [cwd.to_string_lossy().as_ref(), path, image_dir, stdin].into_iter().any(|s| s.contains(['\n', '\r']))
}
type GuardRes = Result<Resp, (bool, String)>;
async fn run_guarded(key: PoolKey, to: Duration, c: &CancelToken, mut op: Op, img: Option<&Path>) -> GuardRes {
    use WorkerKind::*;
    if c.is_cancelled() { return Err((true, "cancelled".into())); }
    if let Op::Shell(ref p, ref s, ref d) = op {
        if shell_framing_bad(&key.1, p, d, s) { return Err((false, SH_FRAME_ERR.into())); }
    }
    let pooled = lock(&POOL).get_mut(&key).and_then(|v| loop {
        let mut w = v.pop()?;
        match w.child.try_wait() {
            Ok(None) => break Some(w),
            Ok(Some(_)) => { if let Some(p) = w.pid.take() { lock(&PGIDS).retain(|&x| x != p); } }
            Err(_) => w.kill_now(),
        }
    });
    let fresh = pooled.is_none();
    let mut w = match pooled { Some(w) => w, None => spawn_worker(&key).map_err(|e| (false, e))? };
    if let Some(data) = img {
        let img_root = data.join("tool-images");
        if w.image_dir.as_ref().is_none_or(|d| !d.starts_with(&img_root)) {
            if let Some(old) = w.image_dir.take() { let _ = fs::remove_dir_all(&old); }
            w.image_dir = create_image_dir(data);
        }
        if let Some(ds) = w.image_dir.as_deref().map(|d| d.display().to_string()) {
            match &mut op {
                Op::Ndjson(req) => req["image_dir"] = ds.into(),
                Op::Shell(_, _, d) if ds.contains(['\n', '\r']) => return Err((false, SH_FRAME_ERR.into())),
                Op::Shell(_, _, d) => *d = ds,
                Op::Mcp(..) => {}
            }
        }
    }
    let work = async {
        if fresh {
            match &key.0 {
                Python | PythonBin(_) => expect_ready(&mut w.stdout, PY_HANDSHAKE_ERR).await?,
                Shell => expect_ready(&mut w.stdout, SH_HANDSHAKE_ERR).await?,
                Mcp(..) => {
                    let ci = json!({"name": "openmax", "version": env!("CARGO_PKG_VERSION")});
                    let init = mcp_req(&mut w, "initialize", json!({"protocolVersion": MCP_VERS[0], "capabilities": {}, "clientInfo": ci})).await??;
                    let ver = init["protocolVersion"].as_str().ok_or("MCP missing protocolVersion")?;
                    if !MCP_VERS.contains(&ver) { return Err(format!("unsupported MCP protocolVersion '{ver}'")); }
                    send_json(&mut w, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
                }
                _ => {}
            }
        }
        let eof = "worker exited unexpectedly (EOF)";
        match op {
            Op::Mcp(t, a) => Ok(Resp::Mcp(mcp_req(&mut w, "tools/call", json!({"name": t, "arguments": a})).await?)),
            Op::Shell(path, stdin, image_dir) => {
                let nonce = uuid::Uuid::new_v4().simple().to_string();
                send_raw(&mut w, format!("{nonce}\n{path}\n{image_dir}\n{stdin}\n").as_bytes()).await?;
                let (marker, mut buf) = (format!("__OMX_DONE_{nonce}__ "), Vec::new());
                loop {
                    let line = read_line(&mut w.stdout).await?.ok_or(eof)?;
                    if let Some(rest) = line.strip_prefix(marker.as_bytes()) {
                        if buf.last() == Some(&b'\n') { buf.pop(); }
                        let rc = String::from_utf8_lossy(rest).trim().parse().unwrap_or(1);
                        let has = img.is_some() && w.image_dir.as_deref().is_some_and(|d| fs::read_dir(d).map_or(true, |mut r| r.next().is_some()));
                        return Ok(Resp::Ndjson(rc, String::from_utf8_lossy(&buf).into_owned(), String::new(), has.then(|| w.image_dir.take()).flatten()));
                    }
                    if buf.len() + line.len() > MAX_RESP { return Err(MAX_RESP_ERR.into()); }
                    buf.extend_from_slice(&line);
                }
            }
            Op::Ndjson(req) => {
                send_json(&mut w, &req).await?;
                let raw = read_line(&mut w.stdout).await?.ok_or(eof)?;
                let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("invalid worker JSON: {e}"))?;
                let mut rc = v["exit_code"].as_i64().unwrap_or(0) as i32;
                if rc == 0 && !v["ok"].as_bool().unwrap_or(v.get("error").is_none()) { rc = 1; }
                let fld = |ks: &[&str]| ks.iter().find_map(|k| v.get(*k)).filter(|x| !x.is_null()).map_or_else(String::new, |x| x.as_str().map_or_else(|| x.to_string(), str::to_string));
                let taken = (img.is_some() && v["has_images"].as_bool().unwrap_or(true)).then(|| w.image_dir.take()).flatten();
                Ok(Resp::Ndjson(rc, fld(&["stdout", "output", "result"]), fld(&["stderr", "error"]), taken))
            }
        }
    };
    let res = tokio::select! {
        biased;
        _ = c.cancelled() => Err((true, "cancelled".into())),
        r = tokio::time::timeout(to, work) => r.map_or_else(|_| Err((false, format!("timed out after {}s", to.as_secs()))), |x| x.map_err(|e| (false, e))),
    };
    let Ok(v) = res else { w.kill_now(); return res; };
    let mut pool = lock(&POOL);
    let (mut rt_n, mut tot) = (0, 0);
    for (k, xs) in pool.iter() { tot += xs.len(); if k.4 == key.4 { rt_n += xs.len(); } }
    if rt_n >= 16 || tot >= 64 {
        let same = rt_n >= 16;
        if let Some((_, xs)) = pool.iter_mut().find(|(k, xs)| (k.4 == key.4) == same && !xs.is_empty()) { xs.remove(0); }
    }
    let list = pool.entry(key).or_default();
    if list.len() < 4 { list.push(w); }
    Ok(v)
}
fn render_mcp(res: &Value, img_dir: Option<&Path>) -> StrRes<(bool, String)> {
    let items = match res.get("content") { None => &[][..], Some(Value::Array(xs)) => xs, Some(_) => return Err("MCP content not array".into()) };
    let mut n = 0usize;
    let text = if items.is_empty() {
        res.get("structuredContent").filter(|v| !v.is_null()).map_or_else(String::new, Value::to_string)
    } else {
        items.iter().map(|it| match it["type"].as_str().unwrap_or("") {
            "text" => it["text"].as_str().unwrap_or_default().into(),
            "image" => {
                let clean: Vec<u8> = it["data"].as_str().unwrap_or("").bytes().filter(|b| !b.is_ascii_whitespace()).collect();
                let mut lbl = String::new();
                if let (Some(dir), Ok(b)) = (img_dir, STANDARD.decode(&clean)) {
                    #[expect(clippy::disallowed_methods, reason = "ephemeral tool-images dir read immediately and deleted on drop")]
                    if tools::image_mime(&b).is_some() && fs::write(dir.join(format!("{n:04}")), &b).is_ok() { (lbl, n) = (format!("{n:04}, "), n + 1); }
                }
                let pad = clean.iter().rev().take_while(|&&b| b == b'=').count();
                let bytes = (clean.len() / 4 * 3).saturating_sub(pad);
                format!("[image {lbl}{}, {bytes} bytes]", it["mimeType"].as_str().unwrap_or(""))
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
type Tgt<'a> = (&'a Path, &'a str, Option<&'a fs::Metadata>);
fn managed_op(k: &WorkerKind, tgt: Tgt<'_>, pl: &Value, cwd: &Path, argv: Option<&[String]>, hk: bool) -> Option<Op> {
    use WorkerKind::*;
    match k {
        Shell => Some(Op::Shell(cwd.join(tgt.0).display().to_string(), pl.to_string(), String::new())),
        Python | PythonBin(_) | Node => {
            let (ps, sv) = (tgt.0.display().to_string(), file_version(tgt.0, cwd, tgt.1, tgt.2));
            Some(Op::Ndjson(match (argv, hk) {
                (Some(a), _) => json!({"mode": "script", "path": ps, "sha": sv, "stdin": format!("{pl}\n"), "argv": a, "image_dir": Value::Null}),
                (None, true) => json!({"kind": "hook", "path": ps, "sha": sv, "event": pl}),
                (None, false) => json!({"kind": "tool", "path": ps, "sha": sv, "args": pl, "image_dir": Value::Null}),
            }))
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
    let k = pool_key(kind, cwd, Some(env.to_vec()));
    let to = crate::execution::timeout_secs(timeout_secs);
    let res = run_guarded(k, to, &cancel, op, want_img).await;
    let attach = res.is_ok();
    let fail = |e: String| ToolOutcome::err(format!("external tool '{name}' failed: {e}"));
    let mut out = match res {
        Ok(Resp::Mcp(Ok(r))) => {
            let has_img = r.get("content").and_then(Value::as_array).is_some_and(|xs| xs.iter().any(|x| x["type"] == "image"));
            let mut mcp_img = make_image_dir(data, caps.images && has_img);
            match render_mcp(&r, mcp_img.path()) {
                Ok((ok, raw)) => make_outcome(ok, raw, 0, caps.command_bytes, mcp_img.0.take()),
                Err(e) => fail(e),
            }
        }
        Ok(Resp::Ndjson(c, so, se, img)) => {
            let raw = match (so.is_empty(), se.is_empty()) { (true, _) => se, (_, true) => so, _ => format!("{}\n{se}", so.trim_end_matches('\n')) };
            make_outcome(c == 0, raw, c, caps.command_bytes, img)
        }
        Err((false, e)) if (e == PY_HANDSHAKE_ERR && script_argv.is_some()) || (is_shell && (matches!(e.as_str(), SH_HANDSHAKE_ERR | SH_FRAME_ERR) || e.starts_with("failed to start worker "))) => return Err(()),
        Ok(Resp::Mcp(Err(e))) | Err((false, e)) => fail(e),
        Err((true, _)) => ToolOutcome::err(format!("external tool '{name}' cancelled by user")),
    };
    ndjson_img.take_into(&mut out, attach);
    Ok(out)
}
fn make_outcome(ok: bool, raw: String, code: i32, cap: usize, img: Option<PathBuf>) -> ToolOutcome {
    let (total, trunc) = (raw.len() as u64, raw.len() > cap);
    let mut output = if trunc { raw[ceil_char_boundary(&raw, raw.len() - cap)..].into() } else { raw };
    if code != 0 { output = format!("exit code {code}{}{output}", if output.is_empty() { "" } else { "\n" }); }
    let mut o = ToolOutcome { ok, output, process_bytes: Some(total), process_truncated: trunc, ..ToolOutcome::default() };
    if let Some(d) = img { drain_image_dir(&d, &mut o); }
    o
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
    let k = pool_key(kind, dir, Some(Vec::new()));
    let (to, c) = (Duration::from_secs(2), CancelToken::default());
    let op = Op::Ndjson(json!({"path": abs.display().to_string(), "sha": sha, "syntax_only": true}));
    match run_guarded(k, to, &c, op, None).await {
        Ok(Resp::Ndjson(0, _, _, _)) => Ok(()),
        Ok(Resp::Ndjson(_, _, se, _)) => Err(one_line(se.trim())),
        Ok(_) => unreachable!(),
        Err((_, e)) => Err(e),
    }
}
pub(crate) struct PyReplWorker(Worker);
fn resolve_py_bin(root: &Path) -> PathBuf {
    let ve = env::var_os("VIRTUAL_ENV").map(|v| PathBuf::from(v).join("bin/python"));
    [Some(root.join(".venv/bin/python")), Some(root.join("venv/bin/python")), ve]
        .into_iter().flatten().find(|p| tools::is_exec_file(p)).unwrap_or_else(|| "python3".into())
}
struct CapFile(PathBuf);
impl Drop for CapFile { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
fn read_py_cap(path: &Path, dir: &Path, lim: usize) -> (String, u64, bool, Option<PathBuf>) {
    use std::io::{Read, Seek, SeekFrom};
    let tot = fs::metadata(path).map_or(0, |m| m.len());
    if tot <= lim as u64 {
        return (String::from_utf8_lossy(&fs::read(path).unwrap_or_default()).into_owned(), tot, false, None);
    }
    let log = dir.join(format!("py-{}.log", uuid::Uuid::new_v4()));
    let saved = fs::rename(path, &log).is_ok().then(|| { crate::execution::prune_spill_dir_sync(dir); log });
    let mut prev = String::new();
    if let Ok(mut f) = fs::File::open(saved.as_deref().unwrap_or(path)) {
        let (hb, tb) = (lim / 4, lim.saturating_sub(lim / 4 + 48));
        let (mut h, mut t) = (vec![0u8; hb], vec![0u8; tb]);
        let hn = f.read(&mut h).unwrap_or(0);
        let tn = f.seek(SeekFrom::End(-(tb as i64))).and_then(|_| f.read(&mut t)).unwrap_or(0);
        let ts = t[..tn].iter().position(|&b| b & 0xC0 != 0x80).unwrap_or(0);
        let om = tot.saturating_sub((hn + tn - ts) as u64);
        prev = format!("{}\n[… {om} bytes omitted …]\n{}", String::from_utf8_lossy(&h[..hn]), String::from_utf8_lossy(&t[ts..tn]));
    }
    let hdr = saved.as_ref().map_or_else(
        || "[middle of output truncated]\n".into(),
        |p| format!("[middle of output truncated; bounded output log saved to {}; tail or grep it with bash]\n", p.display()),
    );
    (format!("{hdr}{prev}"), tot, true, saved)
}
pub(crate) type PySlot = tokio::sync::Mutex<Option<PyReplWorker>>;
pub(crate) async fn call_py(slot: &PySlot, (code, reset, secs): (&str, bool, u64), (data, root): (&Path, &Path), caps: OutputCaps, c: Arc<CancelToken>) -> ToolOutcome {
    if c.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
    let mut g = slot.lock().await;
    if !g.as_mut().is_some_and(|w| matches!(w.0.child.try_wait(), Ok(None))) { *g = None; }
    let fresh = g.is_none();
    if fresh {
        let k = pool_key(WorkerKind::PyRepl(resolve_py_bin(root)), root, None);
        match spawn_worker(&k) { Ok(w) => *g = Some(PyReplWorker(w)), Err(e) => return ToolOutcome::err(e) }
    }
    let dir = data.join("cmd-logs");
    let _ = fs::create_dir_all(&dir);
    let cap = CapFile(dir.join(format!(".openmax-py-{}.tmp", uuid::Uuid::new_v4())));
    let mut oo = fs::OpenOptions::new();
    oo.write(true).create_new(true);
    #[cfg(unix)] std::os::unix::fs::OpenOptionsExt::mode(&mut oo, 0o600);
    if let Err(e) = oo.open(&cap.0) { return ToolOutcome::err(format!("py capture file failed: {e}")); }
    let img = make_image_dir(data, caps.images);
    let req = json!({"code": code, "reset": reset, "cap": cap.0.display().to_string(), "image_dir": img.path().map(|d| d.display().to_string())});
    let w = &mut g.as_mut().unwrap().0;
    let work = async {
        if fresh { expect_ready(&mut w.stdout, PY_HANDSHAKE_ERR).await?; }
        send_json(w, &req).await?;
        let raw = read_line(&mut w.stdout).await?.ok_or("py kernel exited unexpectedly (EOF)")?;
        serde_json::from_slice::<Value>(&raw).map_err(|e| format!("invalid py kernel JSON: {e}"))
    };
    let res = tokio::select! {
        biased;
        _ = c.cancelled() => Err("py cancelled by user".into()),
        r = tokio::time::timeout(crate::execution::timeout_secs(secs), work) => r.unwrap_or_else(|_| Err(format!("py timed out after {secs}s"))),
    };
    let (ok, hi, err) = match res {
        Ok(v) => (v["ok"] == true, v["has_images"] == true, None),
        Err(m) => { if let Some(mut d) = g.take() { d.0.kill_now(); } (false, false, Some(m)) }
    };
    let lim = (if ok { 6 * 1024 } else { 16 * 1024 }).min(caps.explicit_output_bytes.unwrap_or(usize::MAX));
    let (mut out, tot, trunc, spill) = read_py_cap(&cap.0, &dir, lim);
    let empty = out.trim().is_empty();
    if let Some(m) = err {
        out = format!("{m}\n{}{}[py kernel reset]", out.trim_end(), if empty { "" } else { "\n" });
    } else if empty {
        out = if reset && code.trim().is_empty() { "[py kernel reset]" } else { "(no output)" }.into();
    }
    let mut o = if ok { ToolOutcome::ok(out) } else { ToolOutcome::err(out) };
    (o.process_bytes, o.process_truncated, o.spill_log) = (Some(tot), trunc, spill);
    img.take_into(&mut o, hi);
    o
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
            let mut pool = lock(&POOL);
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

    #[tokio::test]
    async fn apex_v14b_py_kernel_persistence_repr_capture_reload_reset_spill_and_isolation() {
        let dir = std::env::temp_dir().join(format!("omx-py-ut-{}", uuid::Uuid::new_v4()));
        let (data, root) = (dir.join("data"), dir.join("proj"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();
        let slot_a: PySlot = tokio::sync::Mutex::new(None);
        let slot_b: PySlot = tokio::sync::Mutex::new(None);

        // 1. Variable persistence + pre-imports + AST last-expression auto-repr & `_` binding.
        let r1 = call_py(&slot_a, ("x = math.factorial(5)\nPath('.').exists()", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(r1.ok && r1.output.trim() == "True", "r1={}", r1.output);
        let r2 = call_py(&slot_a, ("x + 1", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(r2.ok && r2.output.trim() == "121", "r2={}", r2.output);
        let r3 = call_py(&slot_a, ("_ * 2", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(r3.ok && r3.output.trim() == "242", "r3={}", r3.output);

        // 2. Compact tensor shape/dtype summary for >64 elems + 4 KiB repr cap.
        let rt = call_py(&slot_a, ("class FakeTensor:\n shape=(100, 100)\n dtype='float32'\n def numel(self): return 10000\nFakeTensor()", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(rt.ok && rt.output.trim() == "FakeTensor(shape=(100, 100), dtype=float32)", "rt={}", rt.output);
        let rcap = call_py(&slot_a, ("'z' * 5000", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(rcap.ok && rcap.output.trim().ends_with("...") && rcap.output.len() <= 4100, "rcap len={}", rcap.output.len());

        // 3. Per-session isolation: slot_b does NOT share variables with slot_a!
        let iso = call_py(&slot_b, ("x", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(!iso.ok && iso.output.contains("NameError"), "slots must be isolated: {}", iso.output);

        // 4. Native fd 1 & 2 / subprocess stdout+stderr capture without NDJSON corruption.
        let rfd = call_py(&slot_a, ("os.write(1, b'raw_fd1\\n')\nos.write(2, b'raw_fd2\\n')\nsubprocess.run(['/bin/sh', '-c', 'echo sub_out; echo sub_err >&2'], check=True)\n'ok_after_fd'", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(rfd.ok && rfd.output.contains("raw_fd1") && rfd.output.contains("raw_fd2") && rfd.output.contains("sub_out") && rfd.output.contains("sub_err") && rfd.output.contains("'ok_after_fd'"), "rfd={}", rfd.output);

        // 5. Workspace hot-reload after edit (ignores site-packages!).
        fs::write(root.join("hotmod.py"), "VAL = 1\n").unwrap();
        let sp_dir = root.join("site-packages");
        fs::create_dir_all(&sp_dir).unwrap();
        fs::write(sp_dir.join("spmod.py"), "SP = 1\n").unwrap();
        let h1 = call_py(&slot_a, ("import hotmod\nsys.path.insert(0, str(Path('site-packages').resolve()))\nimport spmod\n(hotmod.VAL, spmod.SP)", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(h1.ok && h1.output.contains("(1, 1)"), "h1={}", h1.output);
        fs::write(root.join("hotmod.py"), "VAL = 99999\n").unwrap();
        fs::write(sp_dir.join("spmod.py"), "SP = 88888\n").unwrap();
        let h2 = call_py(&slot_a, ("import hotmod, spmod\n(hotmod.VAL, spmod.SP)", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(h2.ok && h2.output.contains("[py: reloaded hotmod]") && h2.output.contains("(99999, 1)"), "h2={}", h2.output);

        // 6. reset() helper and reset: true restore namespace & cwd.
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let _ = call_py(&slot_a, ("os.chdir('sub'); temp_v = 7; reset()", false, 30), (&data, &root), caps, cancel.clone()).await;
        let rr = call_py(&slot_a, ("('temp_v' in globals(), os.path.realpath(os.getcwd()) == os.path.realpath(str(Path('.'))))", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(rr.ok && rr.output.contains("(False, True)"), "rr={}", rr.output);
        let r_arg = call_py(&slot_a, ("", true, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(r_arg.ok && r_arg.output.contains("[py kernel reset]"), "r_arg={}", r_arg.output);

        // 7. Large output spills to data/cmd-logs/py-*.log.
        let big = call_py(&slot_a, ("print('L' * 9000)", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(big.ok && big.process_truncated && big.spill_log.as_ref().is_some_and(|p| p.exists() && p.file_name().unwrap().to_str().unwrap().starts_with("py-")), "big={}", big.output);

        // 8. OPENMAX_IMAGE_DIR attaches valid PNG when caps.images = true.
        let img_caps = OutputCaps { images: true, ..caps };
        let png_py = "import base64\nopen(os.path.join(os.environ['OPENMAX_IMAGE_DIR'], 'p.png'), 'wb').write(base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='))\nprint('img_done')";
        let rimg = call_py(&slot_a, (png_py, false, 30), (&data, &root), img_caps, cancel.clone()).await;
        assert!(rimg.ok && rimg.images.len() == 1 && rimg.output.contains("img_done"), "rimg={}", rimg.output);

        // 9. Timeout kills PGID, captures partial output, resets kernel, and cleanly auto-respawns!
        let _ = call_py(&slot_a, ("surv = 123", false, 30), (&data, &root), caps, cancel.clone()).await;
        let rto = call_py(&slot_a, ("import time\nprint('BEFORE_TIMEOUT', flush=True)\ntime.sleep(10)", false, 1), (&data, &root), caps, cancel.clone()).await;
        assert!(!rto.ok && rto.output.contains("BEFORE_TIMEOUT") && rto.output.contains("[py kernel reset]"), "rto={}", rto.output);
        let resp = call_py(&slot_a, ("('surv' in globals(), 2 + 2)", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(resp.ok && resp.output.contains("(False, 4)"), "respawn failed: {}", resp.output);

        // 10. Drop kills worker PGID cleanly.
        #[cfg(unix)]
        let pid_b = slot_b.lock().await.as_ref().and_then(|w| w.0.pid).unwrap();
        drop(slot_a);
        drop(slot_b);
        #[cfg(unix)]
        {
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_ne!(unsafe { libc::kill(-(pid_b as libc::pid_t), 0) }, 0, "dropped PyReplWorker PGID must be killed");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
