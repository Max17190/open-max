use std::collections::{hash_map::DefaultHasher, HashMap};
use std::hash::{Hash, Hasher};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, process::Stdio};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use crate::text::{ceil_char_boundary, one_line, sha256_hex};
use crate::tools::{self, OutputCaps, ToolOutcome};
use crate::{lock, registry::hash_val, state::CancelToken};
const MAX_RESP: usize = 16 * 1024 * 1024;
const PY_CAP_MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_WARM_CAPTURE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_RESP_ERR: &str = "worker response exceeded 16 MiB limit";
const WARM_CAP_ERR: &str = "shell worker output exceeded 4 MiB limit";
const WORKER_EOF: &str = "worker exited unexpectedly (EOF)";
pub(crate) const PY_HANDSHAKE_ERR: &str = "python worker handshake failed";
pub(crate) const SH_HANDSHAKE_ERR: &str = "shell worker handshake failed";
pub(crate) const SH_FRAME_ERR: &str = "shell worker framing rejects CR/LF";
const MCP_VERS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const BASE_ENV: [&str; 4] = ["PATH", "HOME", "LANG", "TERM"];
const PY_REPL: &str = "\
import ast,importlib,json,math,os,pathlib,re,reprlib,subprocess,sys,traceback,types
try: import fcntl
except ImportError: fcntl=None
def _hfd(src,base=64):
 if fcntl is not None:
  try: return fcntl.fcntl(src,fcntl.F_DUPFD_CLOEXEC,base)
  except Exception: pass
 d=os.dup(src);os.set_inheritable(d,False);return d
pfd,ifd=_hfd(1,64),_hfd(0,65)
_dr=os.open(os.devnull,os.O_RDONLY);os.dup2(_dr,0);os.close(_dr)
_dw=os.open(os.devnull,os.O_WRONLY);dnw=_hfd(_dw,66);os.close(_dw)
os.dup2(dnw,1);os.dup2(dnw,2)
cap_p,cap_fd=None,None
def _aft_fork():
 for _f in (pfd,ifd,dnw,cap_fd):
  if _f is not None:
   try: os.close(_f)
   except OSError: pass
if hasattr(os,'register_at_fork'): os.register_at_fork(after_in_child=_aft_fork)
proto,pin=os.fdopen(pfd,'w',encoding='utf-8',buffering=1),os.fdopen(ifd,'r',encoding='utf-8')
_CAP_MAX=16*1024*1024
_cap_st=[0,False]
class _CapHit(BaseException): pass
class _CapBuf:
 def __init__(self,b,fd): self._b=b;self._fd=fd
 def write(self,d):
  if self._b.closed: raise ValueError('I/O operation on closed file')
  mv=memoryview(d).cast('B');n=len(mv)
  if n==0: return 0
  if _cap_st[1]: raise _CapHit()
  rem=_CAP_MAX-_cap_st[0]
  if n<=rem: _cap_st[0]+=n;return self._b.write(mv)
  if rem>0: self._b.write(mv[:rem]);self._b.flush();_cap_st[0]=_CAP_MAX
  _cap_st[1]=True;os.dup2(dnw,1);os.dup2(dnw,2)
  raise _CapHit()
 def flush(self):
  if not self._b.closed: self._b.flush()
 def fileno(self): return self._fd
 def __getattr__(self,k): return getattr(self._b,k)
class _CapStream:
 def __init__(self,f,fd): self._f=f;self._fd=fd;self.buffer=_CapBuf(f.buffer,fd)
 def write(self,s):
  if self._f.closed: raise ValueError('I/O operation on closed file')
  if not s: return 0
  if _cap_st[1]: raise _CapHit()
  if s.isascii():
   n=len(s);rem=_CAP_MAX-_cap_st[0]
   if n<=rem: _cap_st[0]+=n;return self._f.write(s)
   if rem>0: self._f.write(s[:rem]);self._f.flush();_cap_st[0]=_CAP_MAX
  else:
   b=s.encode('utf-8','replace');n=len(b);rem=_CAP_MAX-_cap_st[0]
   if n<=rem: _cap_st[0]+=n;self._f.write(s);return len(s)
   if rem>0: self._f.flush();self._f.buffer.write(b[:rem]);self._f.buffer.flush();_cap_st[0]=_CAP_MAX
  _cap_st[1]=True;os.dup2(dnw,1);os.dup2(dnw,2)
  raise _CapHit()
 def writelines(self,ls):
  for s in ls: self.write(s)
 def flush(self):
  if not self._f.closed: self._f.flush()
 def close(self): self._f.close()
 @property
 def closed(self): return self._f.closed
 def fileno(self): return self._fd
 def __getattr__(self,k): return getattr(self._f,k)
_so0=_CapStream(os.fdopen(1,'w',encoding='utf-8',buffering=1,closefd=False),1)
_se0=_CapStream(os.fdopen(2,'w',encoding='utf-8',buffering=1,closefd=False),2)
sys.__stdout__,sys.__stderr__,sys.stdout,sys.stderr=_so0,_se0,_so0,_se0
def _fix_std():
 global _so0,_se0
 if _so0 is None or getattr(_so0,'closed',True):
  _so0=_CapStream(os.fdopen(1,'w',encoding='utf-8',buffering=1,closefd=False),1);sys.__stdout__=_so0
 if _se0 is None or getattr(_se0,'closed',True):
  _se0=_CapStream(os.fdopen(2,'w',encoding='utf-8',buffering=1,closefd=False),2);sys.__stderr__=_se0
 sys.stdout,sys.stderr=_so0,_se0
root=os.path.realpath(os.environ.pop('OPENMAX_PY_ROOT',os.getcwd()));rpfx=root.rstrip(os.sep)+os.sep
if root not in sys.path: sys.path.insert(0,root)
bp=sys.path[:];ns,mt={},{}
def _hi(d):
 try: return bool(d and os.listdir(d))
 except OSError: return True
def _wf(m):
 f=getattr(m,'__file__',None)
 if not isinstance(f,str) or not f: return None
 rf=os.path.realpath(f)
 if not rf.startswith(rpfx): return None
 ps=rf[len(rpfx):].split(os.sep)
 return None if ('site-packages' in ps or 'dist-packages' in ps) else rf
def _reset():
 for k in list(mt): sys.modules.pop(k,None)
 for k,m in list(sys.modules.items()):
  if _wf(m): sys.modules.pop(k,None)
 mt.clear();importlib.invalidate_caches();sys.path[:]=bp;_fix_std()
 ns.clear();ns.update({'__name__':'__main__','os':os,'sys':sys,'re':re,'json':json,'math':math,'subprocess':subprocess,'Path':pathlib.Path,'reset':_reset})
 try: os.chdir(root)
 except OSError: pass
_reset()
def _reload():
 chg=set()
 for k,(rf,ino,t,sz) in list(mt.items()):
  if k not in sys.modules: mt.pop(k,None);continue
  try: st=os.stat(rf);ch=(st.st_ino,st.st_mtime_ns,st.st_size)!=(ino,t,sz)
  except OSError: ch=True
  if ch: chg.add(k)
 if not chg: return
 ev=set(chg)
 for k in list(chg):
  p=k.rpartition('.')[0]
  while p:
   if p in sys.modules: ev.add(p)
   p=p.rpartition('.')[0]
 for k in ev: sys.modules.pop(k,None);mt.pop(k,None)
 importlib.invalidate_caches();evs=sorted(ev)
 for vn,vv in list(ns.items()):
  if isinstance(vv,types.ModuleType) and getattr(vv,'__name__',None) in ev:
   mn=vv.__name__;ns.pop(vn,None)
   try:
    nm=importlib.import_module(mn);ns[vn]=nm
    for em in evs:
     if em.startswith(mn+'.'): importlib.import_module(em)
    for sm in list(sys.modules):
     if sm.startswith(mn+'.') and '.' not in sm[len(mn)+1:]: setattr(nm,sm[len(mn)+1:],sys.modules[sm])
   except Exception: pass
  elif isinstance(vv,(types.FunctionType,type)) and getattr(vv,'__module__',None) in ev:
   mn,on=vv.__module__,getattr(vv,'__name__',None);ns.pop(vn,None)
   try:
    m=importlib.import_module(mn)
    if on and hasattr(m,on): ns[vn]=getattr(m,on)
   except Exception: pass
 print(f\"[py: reloaded {', '.join(evs)}]\",flush=True)
def _snap():
 for k,m in list(sys.modules.items()):
  if k in mt: continue
  rf=_wf(m)
  if rf:
   try: st=os.stat(rf);mt[k]=(rf,st.st_ino,st.st_mtime_ns,st.st_size)
   except OSError: pass
class _R(reprlib.Repr):
 def repr_str(self,x,l):
  s=repr(x[:self.maxstring])
  return s if len(x)<=self.maxstring and len(s)<=self.maxstring else s[:self.maxstring-3]+'...'
 def repr_bytes(self,x,l):
  s=repr(x[:self.maxstring])
  return s if len(x)<=self.maxstring and len(s)<=self.maxstring else s[:self.maxstring-3]+'...'
 def repr_bytearray(self,x,l):
  s=repr(x[:self.maxstring])
  return s if len(x)<=self.maxstring and len(s)<=self.maxstring else s[:self.maxstring-3]+'...'
_rp=_R();_rp.maxother=_rp.maxstring=_rp.maxlong=4096;_rp.maxlist=_rp.maxtuple=_rp.maxdict=_rp.maxset=_rp.maxarray=_rp.maxdeque=_rp.maxfrozenset=64
def _fmt(v):
 try:
  if hasattr(v,'shape') and hasattr(v,'dtype'):
   n=v.numel() if callable(getattr(v,'numel',None)) else getattr(v,'size',0)
   if isinstance(n,int) and n>64: return f'{type(v).__name__}(shape={tuple(v.shape)}, dtype={v.dtype})'
 except Exception: pass
 r=_rp.repr(v);return r if len(r)<=4096 else r[:4093]+'...'
proto.write('{\"ready\":1}\\n');proto.flush()
for raw in pin:
 raw=raw.strip()
 if not raw: continue
 ok,img,rid,capped=True,None,None,False
 try:
  req=json.loads(raw);rid=req.get('id');cp=req['cap']
  if cap_fd is None or cp!=cap_p:
   if cap_fd is not None:
    try: os.close(cap_fd)
    except OSError: pass
   _c=os.open(cp,os.O_WRONLY|os.O_APPEND);cap_fd=_hfd(_c,67);os.close(_c);cap_p=cp
  _cap_st[0]=0;_cap_st[1]=False
  os.dup2(cap_fd,1);os.dup2(cap_fd,2);_fix_std()
  img=req.get('image_dir')
  if img: os.makedirs(img,exist_ok=True);os.environ['OPENMAX_IMAGE_DIR']=img
  else: os.environ.pop('OPENMAX_IMAGE_DIR',None)
  if req.get('reset'): _reset()
  _reload();code=req.get('code','')
  if code.strip():
   tr=ast.parse(code,'<py>','exec')
   if tr.body and isinstance(tr.body[-1],ast.Expr):
    last=ast.Expression(tr.body.pop().value)
    if tr.body: exec(compile(tr,'<py>','exec'),ns)
    v=eval(compile(last,'<py>','eval'),ns)
    if v is not None: ns['_']=v;print(_fmt(v),flush=True)
   else: exec(compile(tr,'<py>','exec'),ns)
 except _CapHit:
  capped=True;ok=False
 except SystemExit as e:
  rc=0 if e.code is None else (int(e.code) if isinstance(e.code,int) else 1)
  if not (e.code is None or isinstance(e.code,int)):
   try: _fix_std();print(e.code,file=sys.stderr,flush=True)
   except (OSError,_CapHit): pass
  ok=rc==0
 except BaseException:
  ok=False
  try:
   if sys.stderr is None or getattr(sys.stderr,'closed',True): _fix_std()
   traceback.print_exc()
  except (OSError,_CapHit): pass
 finally:
  _snap()
  if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)
  try: sys.stdout.flush();sys.stderr.flush()
  except Exception: pass
  try:
   if not capped and (_cap_st[1] or (cap_fd is not None and os.fstat(cap_fd).st_size>_CAP_MAX)): capped=True
  except OSError: pass
  os.dup2(dnw,1);os.dup2(dnw,2)
  try: sys.stdout.flush();sys.stderr.flush()
  except Exception: pass
  _fix_std()
 proto.write(json.dumps({'id':rid,'ok':ok,'has_images':_hi(img),'capped':capped})+'\\n');proto.flush()
";
const PY_RUNNER: &str = "\
import contextlib,importlib,inspect,io,json,os,sys,traceback,types
pfd,ifd=os.dup(1),os.dup(0);os.set_inheritable(pfd,False);os.set_inheritable(ifd,False)
dn=os.open(os.devnull,os.O_RDONLY);os.dup2(dn,0);os.close(dn);os.dup2(2,1)
proto,pin=os.fdopen(pfd,'w',encoding='utf-8',buffering=1),os.fdopen(ifd,'r',encoding='utf-8')
bc,be,bp,mods,codes,sigs,paths,wmt=os.getcwd(),dict(os.environ),sys.path[:],{},{},{},{},{}
_ed=getattr(os.environ,'_data',None);_be_raw=dict(_ed) if isinstance(_ed,dict) else None
_bcp=os.path.realpath(bc).rstrip(os.sep)+os.sep;_sm_base=set(sys.modules)
_BN=frozenset(('args','params','payload','input','data','arguments','req','request'))
proto.write('{\"ready\":1}\\n');proto.flush()
class _Stdin(io.StringIO):
 encoding='utf-8'
 def __init__(self,s): super().__init__(s);self.buffer=io.BytesIO(s.encode('utf-8'))
class _NoClose(io.TextIOWrapper):
 def close(self): pass
def _hi(d):
 try: return bool(d and os.listdir(d))
 except OSError: return True
def _put(d,k,v):
 if len(d)>=128: d.clear()
 d[k]=v;return v
def _ap(p):
 r=paths.get(p)
 if r is None:
  ap=os.path.abspath(p);sd=os.path.dirname(ap);sdp=os.path.realpath(sd).rstrip(os.sep)+os.sep;r=_put(paths,p,(ap,sd,sdp))
 return r
def _ex(e,err):
 if e.code is None or isinstance(e.code,int): return 0 if e.code is None else int(e.code)
 err.write(str(e.code)+'\\n');return 1
def _send(ok,code,so,se,img): proto.write(json.dumps({'ok':ok,'exit_code':code,'stdout':so,'stderr':se,'has_images':_hi(img)})+'\\n')
def _restore(img):
 if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)
 lg=sys.modules.get('logging')
 if lg:
  lg.disable(lg.NOTSET);lg.root.handlers.clear();lg.root.setLevel(lg.WARNING)
  for v in lg.Logger.manager.loggerDict.values():
   if hasattr(v,'handlers'): v.handlers.clear()
 if sys.path!=bp: sys.path[:]=bp
 try:
  if os.getcwd()!=bc: os.chdir(bc)
 except OSError:
  try: os.chdir(bc)
  except OSError: pass
 if _be_raw is not None:
  if os.environ._data!=_be_raw: os.environ.clear();os.environ.update(be)
 elif len(os.environ)!=len(be) or any(os.environ.get(k)!=v for k,v in be.items()):
  os.environ.clear();os.environ.update(be)
def _local_wf(m,sdp):
 f=getattr(m,'__file__',None)
 if not isinstance(f,str) or not f: return None
 rf=os.path.realpath(f)
 pf=_bcp if rf.startswith(_bcp) else (sdp if sdp and rf.startswith(sdp) else None)
 if pf is None: return None
 ps=rf[len(pf):].split(os.sep)
 return None if ('site-packages' in ps or 'dist-packages' in ps) else rf
def _reload_helpers():
 if not wmt: return
 chg=set()
 for wk,(rf,ino,t,sz) in list(wmt.items()):
  if wk not in sys.modules: wmt.pop(wk,None);continue
  try: st=os.stat(rf);ch=(st.st_ino,st.st_mtime_ns,st.st_size)!=(ino,t,sz)
  except OSError: ch=True
  if ch: chg.add(wk)
 if not chg: return
 ev=set(chg)
 for wk in list(chg):
  pp=wk.rpartition('.')[0]
  while pp:
   if pp in sys.modules: ev.add(pp)
   pp=pp.rpartition('.')[0]
 for wk in ev: sys.modules.pop(wk,None);wmt.pop(wk,None);_sm_base.discard(wk)
 importlib.invalidate_caches();mods.clear();sigs.clear()
def _snap_helpers(pre_n,pre_last,sdp):
 if len(sys.modules)==pre_n and next(reversed(sys.modules),None)==pre_last: return
 for mn,m in list(sys.modules.items()):
  if mn in wmt or mn in _sm_base: continue
  rf=_local_wf(m,sdp)
  if rf:
   try: st=os.stat(rf);wmt[mn]=(rf,st.st_ino,st.st_mtime_ns,st.st_size)
   except OSError: pass
  else: _sm_base.add(mn)
def _bridge(fn,mk):
 r=sigs.get(mk,...)
 if r is not ...: return r
 res=None
 try:
  ps=list(inspect.signature(fn).parameters.values())
  if len(ps)==1 and ps[0].kind in (inspect.Parameter.POSITIONAL_ONLY,inspect.Parameter.POSITIONAL_OR_KEYWORD) and ps[0].name in _BN:
   nd=ps[0].default is not inspect.Parameter.empty and not isinstance(ps[0].default,(dict,type(None)))
   res=(ps[0].name,nd)
 except (TypeError,ValueError): pass
 return _put(sigs,mk,res)
def _add_out(so,msg): return (so+('\\n' if so and not so.endswith('\\n') else '')+msg) if so else msg
def _hook_res(res,so):
 if isinstance(res,bool): return (0 if res else 1),so
 if isinstance(res,int): return res,so
 if isinstance(res,str): return (1,_add_out(so,res)) if res else (0,so)
 if isinstance(res,(tuple,list)) and res:
  v0=res[0]
  if v0 is False or (isinstance(v0,int) and not isinstance(v0,bool) and v0!=0):
   rc=1 if isinstance(v0,bool) else int(v0)
   msg=str(res[1]) if len(res)>1 and res[1] is not None else ''
   return rc,(_add_out(so,msg) if msg else so)
  return 0,so
 if isinstance(res,dict):
  dec=str(res.get('decision') or '').lower()
  if res.get('allow') is False or res.get('ok') is False or res.get('block') is True or dec in ('block','deny'):
   msg=next((str(res[x]) for x in ('reason','message','msg','deny','error') if res.get(x) is not None and str(res[x])),'')
   return 1,(_add_out(so,msg) if msg else so)
 return 0,so
def _has_fn(src,co,nm):
 if nm not in co.co_names: return False
 import ast
 return any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name==nm for n in ast.parse(src).body)
def _load(p,k):
 co=codes.get(k)
 if co is not None: return co,None
 with open(p,'rb') as f: rb=f.read()
 return _put(codes,k,compile(rb,p,'exec')),rb
def _run_s(p,k,stdin_s,argv,img):
 ob,eb=io.BytesIO(),io.BytesIO();out,err=_NoClose(ob,encoding='utf-8',write_through=True),_NoClose(eb,encoding='utf-8',write_through=True)
 oi,oa,op,om=sys.stdin,sys.argv,sys.path[:],sys.modules.get('__main__');ap,sdir,_=_ap(p);pre_n,pre_last=len(sys.modules),next(reversed(sys.modules),None);code=0
 try:
  co,_=_load(p,k);sm=types.ModuleType('__main__');sm.__file__=ap;sys.modules['__main__']=sm;sys.stdin=_Stdin(stdin_s);sys.argv=[p]+argv;sys.path.insert(0,sdir)
  with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err): exec(co,sm.__dict__)
 except SystemExit as e: code=_ex(e,err)
 except BaseException: err.write(traceback.format_exc());code=1
 finally:
  sys.stdin,sys.argv,sys.path[:]=oi,oa,op
  if om is None: sys.modules.pop('__main__',None)
  else: sys.modules['__main__']=om
  if len(sys.modules)!=pre_n or next(reversed(sys.modules),None)!=pre_last:
   for mn in list(sys.modules):
    if mn not in _sm_base:
     if (getattr(sys.modules.get(mn),'__file__',None) or '').startswith((sdir,bc)): sys.modules.pop(mn,None)
     else: _sm_base.add(mn)
  _restore(img)
 out.flush();err.flush();return code,ob.getvalue().decode('utf-8','replace'),eb.getvalue().decode('utf-8','replace')
for raw in pin:
 raw=raw.strip()
 if not raw: continue
 out,err=io.StringIO(),io.StringIO();code=0;img=None
 try:
  req=json.loads(raw);p=req['path'];sha=req.get('sha','');ih=req.get('kind')=='hook';k=(p,sha)
  if req.get('syntax_only'):
   try:
    with open(p,'rb') as f: compile(f.read(),p,'exec')
    _send(True,0,'','',None)
   except SyntaxError as e: _send(False,1,'',f'{type(e).__name__}: {e}',None)
   continue
  img=req.get('image_dir')
  if img: os.makedirs(img,exist_ok=True);os.environ['OPENMAX_IMAGE_DIR']=img
  else: os.environ.pop('OPENMAX_IMAGE_DIR',None)
  if req.get('mode')!='script': _reload_helpers()
  nm='check' if ih else 'run';mk=(p,sha,nm);mod=False if req.get('mode')=='script' else mods.get(mk);run_s=mod is False
  if mod is None:
   co,rb=_load(p,k)
   if rb is None:
    with open(p,'rb') as f: rb=f.read()
   if not _has_fn(rb,co,nm): _put(mods,mk,False);run_s=True
  if not run_s:
   res=None;ap,sdir,sdp=_ap(p);pre_n,pre_last=len(sys.modules),next(reversed(sys.modules),None)
   try:
    sys.path.insert(0,sdir)
    with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err):
     if mod is None: co,_=_load(p,k);mod=types.ModuleType('_omx_'+sha[:16]);mod.__file__=ap;exec(co,mod.__dict__);_put(mods,mk,mod)
     fn=getattr(mod,nm,None)
     if fn is None: raise AttributeError(f'{nm}() not defined in {p}')
     if ih: res=fn(req.get('event'))
     else:
      a=req.get('args') or {};br=_bridge(fn,mk)
      res=fn(a) if (br is not None and not (len(a)==1 and br[0] in a) and not (not a and br[1])) else fn(**a)
     if inspect.isawaitable(res): import asyncio;res=asyncio.run(res)
   except SystemExit as e: code=_ex(e,err)
   finally:
    _snap_helpers(pre_n,pre_last,sdp)
    _restore(img)
   so,se=out.getvalue(),err.getvalue()
   if ih and code==0 and res is not None: code,so=_hook_res(res,so)
   elif not ih and res is not None: so=_add_out(so,res if isinstance(res,str) else json.dumps(res))
  if run_s: code,so,se=_run_s(p,k,req.get('stdin','') if req.get('mode')=='script' else json.dumps(req.get('event' if ih else 'args') or {})+'\\n',req.get('argv') or [],img)
  _send(code==0,code,so,se,img)
 except BaseException: _send(False,1,out.getvalue(),err.getvalue()+traceback.format_exc(),img)
";
#[cfg(unix)]
const SH_RUNNER: &str = "_omx_cp=$OPENMAX_SH_CP;unset OPENMAX_SH_CP;printf '{\"ready\":1}\\n' >&3;while IFS= read -r _omx_n <&4 && IFS= read -r _omx_p <&4 && IFS= read -r _omx_i <&4;do (_omx_f=$_omx_p;_omx_d=$_omx_i;unset _omx_n _omx_p _omx_i _omx_cp _omx_rc;exec 3>&- 4>&- 5>&-;if [ -n \"$_omx_d\" ];then mkdir -p \"$_omx_d\"&&export OPENMAX_IMAGE_DIR=\"$_omx_d\";else unset OPENMAX_IMAGE_DIR;fi;set --;. \"$_omx_f\")>\"${_omx_cp}${_omx_n}.cap\" 2>&1 <&5;_omx_rc=$?;printf '__OMX_DONE_%s__ %d\\n' \"$_omx_n\" \"$_omx_rc\" >&3;done\n";
#[cfg(unix)]
const BASH_RUNNER: &str = "_omx_wd=$(pwd);printf '{\"ready\":1}\\n' >&3;while IFS= read -r _omx_n <&4 && IFS= read -r _omx_p <&4 && IFS= read -r _omx_i <&4 && IFS= read -r _omx_c <&4 && IFS= read -r _omx_in <&4;do (_omx_f=$_omx_p;_omx_d=$_omx_i;unset _omx_n _omx_p _omx_i _omx_c _omx_in _omx_wd _omx_rc;exec 3>&- 4>&-;if [ -n \"$_omx_d\" ];then mkdir -p \"$_omx_d\"&&export OPENMAX_IMAGE_DIR=\"$_omx_d\";else unset OPENMAX_IMAGE_DIR;fi;set --;. \"$_omx_f\")>\"$_omx_c\" 2>&1 <<<\"$_omx_in\";_omx_rc=$?;cd \"$_omx_wd\" 2>/dev/null;printf '__OMX_DONE_%s__ %d\\n' \"$_omx_n\" \"$_omx_rc\" >&3;done\n";
const NODE_RUNNER: &str = "const fs=require('fs'),path=require('path'),rl=require('readline'),url=require('url'),vm=require('vm'),cp=require('child_process');let pfd=Number(process.env.OPENMAX_PROTO_FD||1),ifd=Number(process.env.OPENMAX_IN_FD||0);delete process.env.OPENMAX_PROTO_FD;delete process.env.OPENMAX_IN_FD;if(pfd>2){try{const n=fs.openSync('/dev/fd/'+pfd,'w');fs.closeSync(pfd);pfd=n;}catch{}}if(ifd>2){try{const n=fs.openSync('/dev/fd/'+ifd,'r');fs.closeSync(ifd);ifd=n;}catch{}}const send=o=>{const b=Buffer.from(JSON.stringify(o)+'\\n');for(let i=0;i<b.length;)i+=fs.writeSync(pfd,b,i,b.length-i);},hi=d=>{if(!d)return false;try{return fs.readdirSync(d).length>0;}catch{return true;}},bc=process.cwd(),be={...process.env},bk=Object.keys(be),mods=new Map(),synOk=new Set(),oo=process.stdout.write.bind(process.stdout),oe=process.stderr.write.bind(process.stderr),ox=process.exit.bind(process);class Ex extends Error{constructor(c){super();this.c=c===undefined?0:Number(c)||0;}}const inp=ifd?fs.createReadStream(null,{fd:ifd,encoding:'utf8'}):process.stdin;(async()=>{for await(const raw of rl.createInterface({input:inp,crlfDelay:Infinity})){const l=raw.trim();if(!l)continue;let out='',err='',img=null;const addOut=s=>{if(s)out=out?(out.endsWith('\\n')?out+s:out+'\\n'+s):s;};try{const req=JSON.parse(l),ap=path.resolve(req.path),sha=req.sha||'';if(req.syntax_only){let sk='';try{const st=fs.statSync(ap);sk=ap+'\\0'+sha+'\\0'+st.ino+':'+st.mtimeMs+':'+st.size;}catch{}if(sk&&synOk.has(sk)){send({ok:true,exit_code:0,stdout:'',stderr:'',has_images:false});continue;}const s=fs.readFileSync(ap,'utf8');try{new vm.Script(s,{filename:ap});}catch(e){const m=String(e&&e.message||e),def=`${e&&e.name?e.name:'SyntaxError'}: ${m}`;const r=cp.spawnSync(process.execPath,['--check',ap],{encoding:'utf8'});if(r.status!==0){const sl=(r.stderr||'').split('\\n').map(x=>x.trim()).find(x=>/^(SyntaxError|Error):/.test(x));send({ok:false,exit_code:1,stdout:'',stderr:sl||def,has_images:false});continue;}}if(sk){if(synOk.size>=256)synOk.clear();synOk.add(sk);}send({ok:true,exit_code:0,stdout:'',stderr:'',has_images:false});continue;}const k=ap+'\\0'+sha;let mod=mods.get(k);if(!mod){if(mods.size>=128)mods.clear();try{delete require.cache[require.resolve(ap)];}catch{}mod=await import(url.pathToFileURL(ap).href+'?v='+sha);mods.set(k,mod);}const ih=req.kind==='hook',fk=ih?'check':'run',fn=mod[fk]||(mod.default&&mod.default[fk])||(typeof mod.default==='function'?mod.default:null);if(typeof fn!=='function')throw new Error(fk+'() not defined in '+ap);img=req.image_dir||null;if(img){if(!fs.existsSync(img))fs.mkdirSync(img,{recursive:true});process.env.OPENMAX_IMAGE_DIR=img;}else delete process.env.OPENMAX_IMAGE_DIR;const cap=(dst)=>(c,enc,cb)=>{dst(String(c));const f=typeof enc==='function'?enc:cb;if(typeof f==='function')f();return true;};process.stdout.write=cap(s=>{out+=s;});process.stderr.write=cap(s=>{err+=s;});process.exit=c=>{throw new Ex(c);};let res,code=0;try{res=await fn(ih?req.event:(req.args||{}));}catch(e){if(e instanceof Ex)code=e.c;else throw e;}finally{process.stdout.write=oo;process.stderr.write=oe;process.exit=ox;if(img)delete process.env.OPENMAX_IMAGE_DIR;try{if(process.cwd()!==bc)process.chdir(bc);}catch{try{process.chdir(bc);}catch{}}const ck=Object.keys(process.env);let ed=ck.length!==bk.length;if(!ed)for(let i=0;i<ck.length;i++){const x=ck[i];if(process.env[x]!==be[x]){ed=true;break;}}if(ed){for(const kk of ck)if(!(kk in be))delete process.env[kk];Object.assign(process.env,be);}}if(ih){if(code===0&&res!==undefined&&res!==null){if(res===false)code=1;else if(typeof res==='number')code=res;else if(typeof res==='string'&&res){code=1;addOut(res);}else if(Array.isArray(res)&&res.length>0){const v0=res[0];if(v0===false||(typeof v0==='number'&&v0!==0)){code=typeof v0==='number'?v0:1;if(res.length>1&&res[1]!=null)addOut(String(res[1]));}}else if(typeof res==='object'){const dec=typeof res.decision==='string'?res.decision.toLowerCase():'';if(res.allow===false||res.ok===false||res.block===true||dec==='block'||dec==='deny'){code=1;const msg=res.reason??res.message??res.msg??res.deny??res.error;if(msg!=null)addOut(String(msg));}}}}else if(res!==undefined&&res!==null){addOut(typeof res==='string'?res:JSON.stringify(res));}send({ok:code===0,exit_code:code,stdout:out,stderr:err,has_images:hi(img)});}catch(e){send({ok:false,exit_code:1,stdout:out,stderr:err+(e&&e.stack?e.stack:String(e)),has_images:hi(img)});}}})();";
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum WorkerKind {
    Python,
    PythonBin(String),
    PyRepl(PathBuf),
    Node,
    Shell,
    #[allow(dead_code)]
    Bash,
    Ndjson(String, Vec<String>),
    Mcp(String, Vec<String>),
}
#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey(WorkerKind, PathBuf, Option<Vec<String>>, u64, tokio::runtime::Id);
#[cfg(target_os = "linux")]
type WorkerTag = Option<(String, Option<u64>)>;
#[cfg(not(target_os = "linux"))]
type WorkerTag = ();
struct Worker {
    child: Child,
    pid: Option<u32>,
    tag: WorkerTag,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
    image_dir: Option<PathBuf>,
    sh_in: Option<fs::File>,
}
static PGIDS: LazyLock<Mutex<Vec<(u32, WorkerTag)>>> = LazyLock::new(Default::default);
static POOL: LazyLock<Mutex<HashMap<PoolKey, Vec<Worker>>>> = LazyLock::new(Default::default);
fn now_ns() -> u128 { SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos()) }
fn allow_env(ns: &[String]) -> impl Iterator<Item = &str> { BASE_ENV.into_iter().chain(ns.iter().map(String::as_str)) }
fn kill_worker_tree(pid: u32, tag: &WorkerTag) {
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        let kv = tag.as_ref().map(|(k, s)| (k.as_str(), *s));
        #[cfg(not(target_os = "linux"))]
        let kv = { let _ = tag; None };
        crate::execution::kill_session_and_tagged(pid, kv);
    }
    #[cfg(not(unix))]
    let _ = (pid, tag);
}
impl Worker {
    fn kill_now(&mut self) {
        if let Some(p) = self.pid.take() {
            kill_worker_tree(p, &self.tag);
            lock(&PGIDS).retain(|(x, _)| *x != p);
        }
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
    for (pid, tag) in std::mem::take(&mut *lock(&PGIDS)) { kill_worker_tree(pid, &tag); }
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
#[cfg(all(unix, not(target_os = "macos")))]
unsafe fn raw_environ() -> *const *const libc::c_char {
    extern "C" { static environ: *const *const libc::c_char; }
    environ
}
#[cfg(target_os = "macos")]
unsafe fn raw_environ() -> *const *const libc::c_char {
    extern "C" { fn _NSGetEnviron() -> *mut *const *const libc::c_char; }
    let p = _NSGetEnviron();
    if p.is_null() { std::ptr::null() } else { *p }
}
fn hash_env(allow: Option<&[String]>) -> u64 {
    const SEED: u64 = 0xcbf2_9ce4_8422_2325;
    if let Some(ns) = allow {
        #[cfg(unix)]
        {
            let mut h = SEED;
            for n in allow_env(ns) {
                h = crate::execution::hash_bytes_64(h, n.as_bytes());
                let nb = n.as_bytes();
                if nb.len() < 128 && !nb.contains(&0) {
                    let mut cbuf = [0u8; 128];
                    cbuf[..nb.len()].copy_from_slice(nb);
                    let v = unsafe { libc::getenv(cbuf.as_ptr().cast()) };
                    if !v.is_null() {
                        let vb = unsafe { std::ffi::CStr::from_ptr(v).to_bytes() };
                        h = crate::execution::hash_bytes_64(h ^ 0xff, vb);
                    } else {
                        h = h.wrapping_mul(0x517c_c1b7_2722_0a95) ^ 1;
                    }
                } else {
                    let mut dh = DefaultHasher::new();
                    env::var_os(n).hash(&mut dh);
                    h ^= dh.finish();
                }
            }
            return h;
        }
        #[cfg(not(unix))]
        {
            let mut h = DefaultHasher::new();
            for n in allow_env(ns) { (n, env::var_os(n)).hash(&mut h); }
            return h.finish();
        }
    }
    #[cfg(unix)]
    {
        let (mut xor_acc, mut sum_acc, mut cnt) = (0u64, 0u64, 0u64);
        let mut p = unsafe { raw_environ() };
        while !p.is_null() {
            let entry = unsafe { *p };
            if entry.is_null() { break; }
            let bytes = unsafe { std::ffi::CStr::from_ptr(entry).to_bytes() };
            let x = crate::execution::hash_bytes_64(SEED, bytes);
            xor_acc ^= x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            sum_acc = sum_acc.wrapping_add(x);
            cnt += 1;
            p = unsafe { p.add(1) };
        }
        hash_val((xor_acc, sum_acc, cnt))
    }
    #[cfg(not(unix))]
    {
        let (mut xor_acc, mut sum_acc, mut cnt) = (0u64, 0u64, 0u64);
        for (k, v) in env::vars_os() {
            let x = hash_val((k, 0xffu8, v));
            xor_acc ^= x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
            sum_acc = sum_acc.wrapping_add(x);
            cnt += 1;
        }
        hash_val((xor_acc, sum_acc, cnt))
    }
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
        #[cfg(unix)] Bash => ("/bin/bash".into(), vec!["-c", BASH_RUNNER]),
        #[cfg(not(unix))] Shell | Bash => return Err(SH_HANDSHAKE_ERR.into()),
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
    #[cfg(target_os = "linux")]
    let worker_id = {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = format!("{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));
        c.env("OPENMAX_WORKER_ID", &id);
        format!("OPENMAX_WORKER_ID={id}")
    };
    for (ek, ev) in [("EMAIL", "openmax@localhost"), ("PYTHONUNBUFFERED", "1"), ("DEBIAN_FRONTEND", "noninteractive")] {
        if env::var_os(ek).is_none() { c.env(ek, ev); }
    }
    if let Ok(exe) = env::current_exe() { c.env("OPENMAX_BIN", exe); }
    if matches!(k.0, PyRepl(_)) {
        c.env("OPENMAX_PY_ROOT", k.1.canonicalize().unwrap_or_else(|_| k.1.clone()));
    }
    #[cfg(unix)]
    let sh_in = if matches!(k.0, Shell) {
        let cap_pfx = sh_cap_prefix();
        if cap_pfx.contains(['\n', '\r']) { return Err(SH_FRAME_ERR.into()); }
        let p = sh_cap_base_dir().join(format!("omx-shin-{}-{}.tmp", std::process::id(), uuid::Uuid::new_v4().simple()));
        let f = open_ephemeral_cap(&p).map_err(|e| format!("shell stdin file failed: {e}"))?;
        let _ = fs::remove_file(&p);
        c.env("OPENMAX_SH_CP", cap_pfx);
        Some(f)
    } else { None };
    #[cfg(not(unix))]
    let sh_in: Option<fs::File> = None;
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let (fd3, is_py) = (matches!(k.0, Node | Shell | Bash), matches!(k.0, PyRepl(_)));
        let sh_in_raw: libc::c_int = sh_in.as_ref().map_or(-1, AsRawFd::as_raw_fd);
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
                let mut sh_fd = sh_in_raw;
                if (0..5).contains(&sh_fd) {
                    sh_fd = libc::fcntl(sh_fd, libc::F_DUPFD, 5);
                    if sh_fd < 0 { return Err(err()); }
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
                if sh_fd >= 0 {
                    if sh_fd != 5 {
                        if libc::dup2(sh_fd, 5) < 0 { return Err(err()); }
                        if sh_fd != sh_in_raw { libc::close(sh_fd); }
                    } else if libc::fcntl(5, libc::F_SETFD, 0) < 0 {
                        return Err(err());
                    }
                }
                (libc::setsid() != -1).then_some(()).ok_or_else(err)
            });
        }
    }
    let mut child = c.spawn().map_err(|e| format!("failed to start worker '{}': {e}", prog.display()))?;
    let pid = child.id();
    #[cfg(target_os = "linux")]
    let tag: WorkerTag = Some((worker_id, pid.and_then(crate::execution::start_time)));
    #[cfg(not(target_os = "linux"))]
    let tag: WorkerTag = ();
    if let Some(p) = pid { lock(&PGIDS).push((p, tag.clone())); }
    let stdin = child.stdin.take().ok_or("worker stdin unavailable")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("worker stdout unavailable")?);
    Ok(Worker { child, pid, tag, stdin, stdout, next_id: 1, image_dir: None, sh_in })
}
type StrRes<T> = Result<T, String>;
async fn send_raw(w: &mut Worker, b: &[u8]) -> StrRes<()> {
    w.stdin.write_all(b).await.map_err(|e| format!("worker write: {e}"))?;
    w.stdin.flush().await.map_err(|e| format!("worker flush: {e}"))
}
async fn send_json<T: Serialize + ?Sized>(w: &mut Worker, v: &T) -> StrRes<()> {
    let mut buf = Vec::with_capacity(256);
    serde_json::to_writer(&mut buf, v).map_err(|e| format!("worker serialize: {e}"))?;
    buf.push(b'\n');
    send_raw(w, &buf).await
}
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
async fn mcp_req(w: &mut Worker, method: &str, params: &Value) -> StrRes<StrRes<Value>> {
    #[derive(Serialize)]
    struct Req<'a> { jsonrpc: &'static str, id: u64, method: &'a str, params: &'a Value }
    let id = w.next_id;
    w.next_id += 1;
    send_json(w, &Req { jsonrpc: "2.0", id, method, params }).await?;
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
enum Op { Ndjson(Value), NdjsonObj(Vec<u8>), Shell(String, String, String), Mcp(String, Value) }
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
fn sh_cap_base_dir() -> &'static Path {
    static DIR: LazyLock<PathBuf> = LazyLock::new(|| {
        #[cfg(target_os = "linux")]
        {
            let shm = Path::new("/dev/shm");
            if shm.is_dir() { return shm.to_path_buf(); }
        }
        env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|d| d.is_absolute() && d.is_dir())
            .unwrap_or_else(env::temp_dir)
    });
    &DIR
}
fn sh_cap_prefix() -> &'static str {
    static PFX: LazyLock<String> = LazyLock::new(|| {
        sh_cap_base_dir().join(format!("omx-sh-{}-", std::process::id())).display().to_string()
    });
    &PFX
}
fn open_ephemeral_cap(path: &Path) -> std::io::Result<fs::File> {
    let mut oo = fs::OpenOptions::new();
    oo.read(true).write(true).create_new(true);
    #[cfg(unix)] std::os::unix::fs::OpenOptionsExt::mode(&mut oo, 0o600);
    oo.open(path)
}
fn send_ndjson_obj_bytes(raw_obj: &[u8], img_dir: Option<&str>) -> StrRes<Vec<u8>> {
    if let Some(ds) = img_dir {
        if raw_obj.last() == Some(&b'}') {
            let mut buf = Vec::with_capacity(raw_obj.len() + ds.len() + 24);
            buf.extend_from_slice(&raw_obj[..raw_obj.len() - 1]);
            buf.extend_from_slice(br#","image_dir":"#);
            serde_json::to_writer(&mut buf, ds).map_err(|e| format!("worker serialize: {e}"))?;
            buf.extend_from_slice(b"}\n");
            return Ok(buf);
        }
    }
    let mut buf = Vec::with_capacity(raw_obj.len() + 1);
    buf.extend_from_slice(raw_obj);
    buf.push(b'\n');
    Ok(buf)
}
fn is_pooled_eof_err(e: &str) -> bool {
    e == WORKER_EOF || e.starts_with("worker write:") || e.starts_with("worker flush:") || e.starts_with("MCP exited on ")
}
async fn watch_cap_limit(cap_path: &Path, max_bytes: u64) {
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if fs::metadata(cap_path).is_ok_and(|m| m.len() > max_bytes) { return; }
    }
}
type GuardRes = Result<Resp, (bool, String)>;
async fn run_guarded(key: PoolKey, to: Duration, c: &CancelToken, op: Op, img: Option<&Path>) -> GuardRes {
    use WorkerKind::*;
    if c.is_cancelled() { return Err((true, "cancelled".into())); }
    if let Op::Shell(ref p, ref s, ref d) = op {
        if shell_framing_bad(&key.1, p, d, s) { return Err((false, SH_FRAME_ERR.into())); }
    }
    let deadline = tokio::time::Instant::now() + to;
    for attempt in 0..2 {
        let pooled = (attempt == 0).then(|| {
            lock(&POOL).get_mut(&key).and_then(|v| loop {
                let mut w = v.pop()?;
                match w.child.try_wait() {
                    Ok(None) => break Some(w),
                    Ok(Some(_)) => {
                        if let Some(p) = w.pid.take() {
                            kill_worker_tree(p, &w.tag);
                            lock(&PGIDS).retain(|(x, _)| *x != p);
                        }
                    }
                    Err(_) => w.kill_now(),
                }
            })
        }).flatten();
        let fresh = pooled.is_none();
        let mut w = match pooled { Some(w) => w, None => spawn_worker(&key).map_err(|e| (false, e))? };
        let img_str = if let Some(data) = img {
            let img_root = data.join("tool-images");
            if w.image_dir.as_ref().is_none_or(|d| !d.starts_with(&img_root)) {
                if let Some(old) = w.image_dir.take() { let _ = fs::remove_dir_all(&old); }
                w.image_dir = create_image_dir(data);
            }
            let ds = w.image_dir.as_deref().map(|d| d.display().to_string());
            if let (Op::Shell(..), Some(ref s)) = (&op, &ds) {
                if s.contains(['\n', '\r']) { w.kill_now(); return Err((false, SH_FRAME_ERR.into())); }
            }
            ds
        } else { None };
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() { w.kill_now(); return Err((false, format!("timed out after {}s", to.as_secs()))); }
        let work = async {
            if fresh {
                match &key.0 {
                    Python | PythonBin(_) => expect_ready(&mut w.stdout, PY_HANDSHAKE_ERR).await?,
                    Shell | Bash => expect_ready(&mut w.stdout, SH_HANDSHAKE_ERR).await?,
                    Mcp(..) => {
                        let ci = json!({"name": "openmax", "version": env!("CARGO_PKG_VERSION")});
                        let init = mcp_req(&mut w, "initialize", &json!({"protocolVersion": MCP_VERS[0], "capabilities": {}, "clientInfo": ci})).await??;
                        let ver = init["protocolVersion"].as_str().ok_or("MCP missing protocolVersion")?;
                        if !MCP_VERS.contains(&ver) { return Err(format!("unsupported MCP protocolVersion '{ver}'")); }
                        send_json(&mut w, &json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await?;
                    }
                    _ => {}
                }
            }
            match &op {
                Op::Mcp(t, a) => Ok(Resp::Mcp(mcp_req(&mut w, "tools/call", &json!({"name": t, "arguments": a})).await?)),
                Op::Shell(path, stdin, base_img) => {
                    let nonce = uuid::Uuid::new_v4().simple().to_string();
                    let cap_s = format!("{}{nonce}.cap", sh_cap_prefix());
                    if cap_s.contains(['\n', '\r']) { return Err(SH_FRAME_ERR.into()); }
                    let cap = CapFile(PathBuf::from(&cap_s));
                    let mut cap_f = open_ephemeral_cap(&cap.0).map_err(|e| format!("shell capture file failed: {e}"))?;
                    let image_dir = img_str.as_deref().unwrap_or(base_img.as_str());
                    if let Some(ref mut inf) = w.sh_in {
                        let mut ibuf = Vec::with_capacity(stdin.len() + 1);
                        ibuf.extend_from_slice(stdin.as_bytes());
                        ibuf.push(b'\n');
                        #[expect(clippy::disallowed_methods, reason = "rewrites unlinked per-worker shell stdin file before each call")]
                        inf.set_len(0)
                            .and_then(|()| inf.seek(SeekFrom::Start(0)))
                            .and_then(|_| std::io::Write::write_all(inf, &ibuf))
                            .and_then(|()| inf.seek(SeekFrom::Start(0)))
                            .map_err(|e| format!("shell stdin write: {e}"))?;
                        send_raw(&mut w, format!("{nonce}\n{path}\n{image_dir}\n").as_bytes()).await?;
                    } else {
                        send_raw(&mut w, format!("{nonce}\n{path}\n{image_dir}\n{cap_s}\n{stdin}\n").as_bytes()).await?;
                    }
                    let marker = format!("__OMX_DONE_{nonce}__ ");
                    let line = tokio::select! {
                        biased;
                        r = read_line(&mut w.stdout) => r?.ok_or(WORKER_EOF)?,
                        () = watch_cap_limit(&cap.0, MAX_WARM_CAPTURE_BYTES) => {
                            return Err(WARM_CAP_ERR.into());
                        }
                    };
                    let rest = line.strip_prefix(marker.as_bytes()).ok_or("shell worker protocol desync")?;
                    let rc = String::from_utf8_lossy(rest).trim().parse().unwrap_or(1);
                    let mut buf = Vec::new();
                    cap_f.seek(SeekFrom::Start(0)).map_err(|e| format!("shell capture seek: {e}"))?;
                    (&mut cap_f).take(MAX_WARM_CAPTURE_BYTES + 1).read_to_end(&mut buf).map_err(|e| format!("shell capture read: {e}"))?;
                    if buf.len() as u64 > MAX_WARM_CAPTURE_BYTES { return Err(WARM_CAP_ERR.into()); }
                    let has = img.is_some() && w.image_dir.as_deref().is_some_and(|d| fs::read_dir(d).map_or(true, |mut r| r.next().is_some()));
                    Ok(Resp::Ndjson(rc, String::from_utf8_lossy(&buf).into_owned(), String::new(), has.then(|| w.image_dir.take()).flatten()))
                }
                Op::NdjsonObj(raw_obj) => {
                    let payload = send_ndjson_obj_bytes(raw_obj, img_str.as_deref())?;
                    send_raw(&mut w, &payload).await?;
                    let raw = read_line(&mut w.stdout).await?.ok_or(WORKER_EOF)?;
                    parse_ndjson_resp(&raw, img.is_some(), &mut w)
                }
                Op::Ndjson(req) => {
                    if let Some(ds) = img_str.as_deref() {
                        let mut patched = req.clone();
                        patched["image_dir"] = ds.into();
                        send_json(&mut w, &patched).await?;
                    } else {
                        send_json(&mut w, req).await?;
                    }
                    let raw = read_line(&mut w.stdout).await?.ok_or(WORKER_EOF)?;
                    parse_ndjson_resp(&raw, img.is_some(), &mut w)
                }
            }
        };
        let res = tokio::select! {
            biased;
            _ = c.cancelled() => Err((true, "cancelled".into())),
            r = tokio::time::timeout(rem, work) => r.map_or_else(|_| Err((false, format!("timed out after {}s", to.as_secs()))), |x| x.map_err(|e| (false, e))),
        };
        match res {
            Ok(v) => {
                let mut pool = lock(&POOL);
                let (mut rt_n, mut tot) = (0, 0);
                for (k, xs) in pool.iter() { tot += xs.len(); if k.4 == key.4 { rt_n += xs.len(); } }
                if rt_n >= 16 || tot >= 64 {
                    let same = rt_n >= 16;
                    if let Some((_, xs)) = pool.iter_mut().find(|(k, xs)| (k.4 == key.4) == same && !xs.is_empty()) { xs.remove(0); }
                }
                let list = pool.entry(key).or_default();
                if list.len() < 4 { list.push(w); }
                return Ok(v);
            }
            Err((false, ref e)) if !fresh && attempt == 0 && !c.is_cancelled() && is_pooled_eof_err(e) => {
                w.kill_now();
                continue;
            }
            Err(err) => {
                w.kill_now();
                return Err(err);
            }
        }
    }
    Err((false, WORKER_EOF.into()))
}
fn parse_ndjson_resp(raw: &[u8], want_img: bool, w: &mut Worker) -> StrRes<Resp> {
    let v: Value = serde_json::from_slice(raw).map_err(|e| format!("invalid worker JSON: {e}"))?;
    let mut rc = v["exit_code"].as_i64().unwrap_or(0) as i32;
    if rc == 0 && !v["ok"].as_bool().unwrap_or(v.get("error").is_none()) { rc = 1; }
    let fld = |ks: &[&str]| ks.iter().find_map(|k| v.get(*k)).filter(|x| !x.is_null()).map_or_else(String::new, |x| x.as_str().map_or_else(|| x.to_string(), str::to_string));
    let taken = (want_img && v["has_images"].as_bool().unwrap_or(true)).then(|| w.image_dir.take()).flatten();
    Ok(Resp::Ndjson(rc, fld(&["stdout", "output", "result"]), fld(&["stderr", "error"]), taken))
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
    #[derive(Serialize)]
    struct ScriptReq<'a> { mode: &'static str, path: &'a str, sha: &'a str, stdin: &'a str, argv: &'a [String] }
    #[derive(Serialize)]
    struct HookReq<'a> { kind: &'static str, path: &'a str, sha: &'a str, event: &'a Value }
    #[derive(Serialize)]
    struct ToolReq<'a> { kind: &'static str, path: &'a str, sha: &'a str, args: &'a Value }
    use WorkerKind::*;
    match k {
        Shell | Bash => {
            let sp = if tgt.0.is_absolute() {
                tgt.0.display().to_string()
            } else {
                let rel = tgt.0.to_string_lossy();
                if rel.contains('/') { rel.into_owned() } else { format!("./{rel}") }
            };
            Some(Op::Shell(sp, serde_json::to_string(pl).unwrap_or_default(), String::new()))
        }
        Python | PythonBin(_) | Node => {
            let ps = tgt.0.to_string_lossy();
            let sv = file_version(tgt.0, cwd, tgt.1, tgt.2);
            let mut buf = Vec::with_capacity(256);
            let ok = match (argv, hk) {
                (Some(a), _) => {
                    let mut stdin = serde_json::to_string(pl).unwrap_or_default();
                    stdin.push('\n');
                    serde_json::to_writer(&mut buf, &ScriptReq { mode: "script", path: &ps, sha: &sv, stdin: &stdin, argv: a }).is_ok()
                }
                (None, true) => serde_json::to_writer(&mut buf, &HookReq { kind: "hook", path: &ps, sha: &sv, event: pl }).is_ok(),
                (None, false) => serde_json::to_writer(&mut buf, &ToolReq { kind: "tool", path: &ps, sha: &sv, args: pl }).is_ok(),
            };
            ok.then_some(Op::NdjsonObj(buf))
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
    let want_img = (matches!(kind, Python | PythonBin(_) | Node | Shell | Bash) && caps.images).then_some(data);
    let ndjson_img = make_image_dir(data, matches!(kind, Ndjson(..)) && caps.images);
    let is_shell = matches!(kind, Shell | Bash);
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
    #[derive(Serialize)]
    struct SynReq<'a> { path: &'a str, sha: &'a str, syntax_only: bool }
    let abs = env::current_dir().map_or_else(|_| path.to_path_buf(), |c| c.join(path));
    #[cfg(unix)] let dir = Path::new("/");
    #[cfg(not(unix))] let dir = abs.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let k = pool_key(kind, dir, Some(Vec::new()));
    let (to, c) = (Duration::from_secs(2), CancelToken::default());
    let abs_s = abs.to_string_lossy();
    let mut buf = Vec::with_capacity(abs_s.len() + sha.len() + 48);
    serde_json::to_writer(&mut buf, &SynReq { path: &abs_s, sha, syntax_only: true }).map_err(|e| format!("worker serialize: {e}"))?;
    match run_guarded(k, to, &c, Op::NdjsonObj(buf), None).await {
        Ok(Resp::Ndjson(0, _, _, _)) => Ok(()),
        Ok(Resp::Ndjson(_, _, se, _)) => Err(one_line(se.trim())),
        Ok(_) => unreachable!(),
        Err((_, e)) => Err(e),
    }
}
pub(crate) struct PyReplWorker {
    w: Worker,
    cap_path: PathBuf,
    cap_file: fs::File,
}
impl Drop for PyReplWorker {
    fn drop(&mut self) {
        self.w.kill_now();
        let _ = fs::remove_file(&self.cap_path);
    }
}
struct PyInFlight(Option<PyReplWorker>);
impl Drop for PyInFlight {
    fn drop(&mut self) {
        if let Some(mut pw) = self.0.take() {
            pw.w.kill_now();
        }
    }
}
fn resolve_py_bin(root: &Path) -> PathBuf {
    let ve = env::var_os("VIRTUAL_ENV").map(|v| PathBuf::from(v).join("bin/python"));
    [Some(root.join(".venv/bin/python")), Some(root.join("venv/bin/python")), ve]
        .into_iter().flatten().find(|p| tools::is_exec_file(p)).unwrap_or_else(|| "python3".into())
}
struct CapFile(PathBuf);
impl Drop for CapFile { fn drop(&mut self) { let _ = fs::remove_file(&self.0); } }
fn save_py_spill(cap_file: &mut fs::File, dir: &Path, capped_hit: bool) -> Option<PathBuf> {
    let _ = fs::create_dir_all(dir);
    let log = dir.join(format!("py-{}.log", uuid::Uuid::new_v4()));
    let mut dst = open_ephemeral_cap(&log).ok()?;
    cap_file.seek(SeekFrom::Start(0)).ok()?;
    let copy_res = std::io::copy(&mut cap_file.take(PY_CAP_MAX_BYTES), &mut dst);
    if copy_res.is_err() {
        drop(dst);
        let _ = fs::remove_file(&log);
        return None;
    }
    if capped_hit {
        let _ = std::io::Write::write_all(&mut dst, b"\n[openmax: output capped at 16 MiB]\n");
    }
    drop(dst);
    crate::execution::prune_spill_dir_sync(dir);
    Some(log)
}
fn read_py_cap(cap_file: &mut fs::File, dir: &Path, lim: usize, ok: bool, capped: bool) -> (String, u64, bool, Option<PathBuf>) {
    let raw_tot = cap_file.metadata().map_or(0, |m| m.len());
    let capped_hit = capped || raw_tot > PY_CAP_MAX_BYTES;
    if raw_tot > PY_CAP_MAX_BYTES {
        #[expect(clippy::disallowed_methods, reason = "enforces strict 16 MiB cap on ephemeral py capture file")]
        let _ = cap_file.set_len(PY_CAP_MAX_BYTES);
    }
    let eff_tot = raw_tot.min(PY_CAP_MAX_BYTES);
    const IN_MEM_DISTILL_CAP: u64 = 512 * 1024;
    if eff_tot <= IN_MEM_DISTILL_CAP {
        let mut bytes = Vec::with_capacity(eff_tot as usize);
        if cap_file.seek(SeekFrom::Start(0)).is_ok() {
            let _ = cap_file.take(eff_tot).read_to_end(&mut bytes);
        }
        let raw = String::from_utf8_lossy(&bytes);
        let dist = tools::distill_process_text(&raw, ok);
        if dist.len() <= lim && !capped_hit {
            return (dist.into_owned(), raw_tot, false, None);
        }
        let saved = save_py_spill(cap_file, dir, capped_hit);
        let (sliced, _) = tools::slice_head_tail(&dist, lim, !ok);
        let cap_note = if capped_hit { " (capped at 16 MiB)" } else { "" };
        let hdr = saved.as_ref().map_or_else(
            || format!("[middle of output truncated{cap_note}]\n"),
            |p| format!("[middle of output truncated{cap_note}; bounded output log saved to {}; tail or grep it with bash]\n", p.display()),
        );
        return (format!("{hdr}{sliced}"), raw_tot, true, saved);
    }
    let saved = save_py_spill(cap_file, dir, capped_hit);
    let sample_side = (64 * 1024usize).min(eff_tot as usize / 2).max(lim);
    let (mut h, mut t) = (vec![0u8; sample_side], vec![0u8; sample_side]);
    let hn = cap_file.seek(SeekFrom::Start(0)).and_then(|_| cap_file.read(&mut h)).unwrap_or(0);
    let tn = cap_file.seek(SeekFrom::Start(eff_tot.saturating_sub(sample_side as u64))).and_then(|_| cap_file.read(&mut t)).unwrap_or(0);
    let ts = t[..tn].iter().position(|&b| b & 0xC0 != 0x80).unwrap_or(0);
    let head_s = String::from_utf8_lossy(&h[..hn]);
    let tail_s = String::from_utf8_lossy(&t[ts..tn]);
    let dh = tools::distill_process_text(&head_s, ok);
    let dt = tools::distill_process_text(&tail_s, ok);
    let om = eff_tot.saturating_sub((hn + tn - ts) as u64);
    let combined = format!("{dh}\n[… {om} bytes omitted …]\n{dt}");
    let (sliced, _) = tools::slice_head_tail(&combined, lim, !ok);
    let cap_note = if capped_hit { " (capped at 16 MiB)" } else { "" };
    let hdr = saved.as_ref().map_or_else(
        || format!("[middle of output truncated{cap_note}]\n"),
        |p| format!("[middle of output truncated{cap_note}; bounded output log saved to {}; tail or grep it with bash]\n", p.display()),
    );
    (format!("{hdr}{sliced}"), raw_tot, true, saved)
}
async fn wait_py_deadline(limit: Duration, gcap: Option<Duration>, pid: Option<u32>, cap_path: &Path) {
    let started = tokio::time::Instant::now();
    let (mut dl, cap) = (started + limit, gcap.filter(|&m| m > limit).map(|m| started + m));
    let mut prev_bytes = fs::metadata(cap_path).map_or(0, |m| m.len());
    let mut silent_ext_used = false;
    loop {
        tokio::time::sleep_until(dl).await;
        let Some(cap) = cap.filter(|&c| tokio::time::Instant::now() < c) else { break };
        let cur_bytes = fs::metadata(cap_path).map_or(prev_bytes, |m| m.len());
        if cur_bytes > prev_bytes && cur_bytes < PY_CAP_MAX_BYTES {
            prev_bytes = cur_bytes;
            dl = (tokio::time::Instant::now() + crate::execution::timeout_secs(120)).min(cap);
            continue;
        }
        if silent_ext_used { break; }
        let active = match pid {
            #[cfg(target_os = "linux")]
            Some(l) => {
                let (c0, io0) = tokio::task::spawn_blocking(move || crate::execution::session_cpu_and_io(l)).await.unwrap_or((0, 0));
                let probe = crate::execution::timeout_secs(1)
                    .max(Duration::from_millis(100))
                    .min(cap.saturating_duration_since(tokio::time::Instant::now()));
                tokio::time::sleep(probe).await;
                let (c1, io1) = tokio::task::spawn_blocking(move || crate::execution::session_cpu_and_io(l)).await.unwrap_or((0, 0));
                c1 > c0 || io1 > io0
            }
            _ => false,
        };
        if !active { break; }
        silent_ext_used = true;
        prev_bytes = fs::metadata(cap_path).map_or(cur_bytes, |m| m.len());
        dl = (tokio::time::Instant::now() + crate::execution::timeout_secs(120)).min(cap);
    }
}
pub(crate) type PySlot = tokio::sync::Mutex<Option<PyReplWorker>>;
pub(crate) async fn call_py(slot: &PySlot, (code, reset, secs): (&str, bool, u64), (data, root): (&Path, &Path), caps: OutputCaps, c: Arc<CancelToken>) -> ToolOutcome {
    let grace = (tools::BASH_DEFAULT_TIMEOUT_SECS..tools::BASH_MAX_TIMEOUT_SECS)
        .contains(&secs)
        .then(|| crate::execution::timeout_secs(tools::BASH_MAX_TIMEOUT_SECS));
    call_py_with_grace(slot, (code, reset, secs), grace, (data, root), caps, c).await
}
async fn call_py_with_grace(
    slot: &PySlot, (code, reset, secs): (&str, bool, u64), grace: Option<Duration>,
    (data, root): (&Path, &Path), caps: OutputCaps, c: Arc<CancelToken>,
) -> ToolOutcome {
    #[derive(Serialize)]
    struct PyReplReq<'a> { id: &'a str, code: &'a str, reset: bool, cap: &'a str, image_dir: Option<&'a str> }
    if c.is_cancelled() { return ToolOutcome::err("tool cancelled by user"); }
    let mut g = slot.lock().await;
    let dir = data.join("cmd-logs");
    let existing = g.take().and_then(|mut pw| match pw.w.child.try_wait() {
        Ok(None) => Some(pw),
        _ => { pw.w.kill_now(); None }
    });
    let fresh = existing.is_none();
    let mut inflight = PyInFlight(match existing {
        Some(mut pw) => {
            #[expect(clippy::disallowed_methods, reason = "resets ephemeral per-worker py capture file between cells")]
            let reset_ok = pw.cap_path.starts_with(&dir)
                && pw.cap_file.set_len(0).and_then(|()| pw.cap_file.seek(SeekFrom::Start(0))).is_ok();
            if !reset_ok {
                let _ = fs::create_dir_all(&dir);
                let new_path = dir.join(format!(".openmax-py-{}.tmp", uuid::Uuid::new_v4()));
                let new_file = match open_ephemeral_cap(&new_path) {
                    Ok(f) => f,
                    Err(e) => { pw.w.kill_now(); return ToolOutcome::err(format!("py capture file failed: {e}")); }
                };
                let old_path = std::mem::replace(&mut pw.cap_path, new_path);
                pw.cap_file = new_file;
                let _ = fs::remove_file(&old_path);
            }
            Some(pw)
        }
        None => {
            let _ = fs::create_dir_all(&dir);
            let cap_path = dir.join(format!(".openmax-py-{}.tmp", uuid::Uuid::new_v4()));
            let cap_file = match open_ephemeral_cap(&cap_path) {
                Ok(f) => f,
                Err(e) => return ToolOutcome::err(format!("py capture file failed: {e}")),
            };
            let k = pool_key(WorkerKind::PyRepl(resolve_py_bin(root)), root, None);
            match spawn_worker(&k) {
                Ok(w) => Some(PyReplWorker { w, cap_path, cap_file }),
                Err(e) => { let _ = fs::remove_file(&cap_path); return ToolOutcome::err(e); }
            }
        }
    });
    let img = make_image_dir(data, caps.images);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let (pid, cap_path_clone) = {
        let pw = inflight.0.as_ref().unwrap();
        (pw.w.pid, pw.cap_path.clone())
    };
    let cap_str = cap_path_clone.to_string_lossy();
    let img_str = img.path().map(|d| d.display().to_string());
    let req = PyReplReq { id: &nonce, code, reset, cap: &cap_str, image_dir: img_str.as_deref() };
    let started = tokio::time::Instant::now();
    let res = {
        let w = &mut inflight.0.as_mut().unwrap().w;
        let work = async {
            if fresh { expect_ready(&mut w.stdout, PY_HANDSHAKE_ERR).await?; }
            send_json(w, &req).await?;
            let raw = read_line(&mut w.stdout).await?.ok_or("py kernel exited unexpectedly (EOF)")?;
            let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("invalid py kernel JSON: {e}"))?;
            if v.get("id").and_then(Value::as_str) != Some(nonce.as_str()) {
                return Err("py kernel protocol desync (nonce mismatch)".into());
            }
            Ok(v)
        };
        tokio::select! {
            biased;
            _ = c.cancelled() => Err(("py cancelled by user".into(), false)),
            r = work => r.map_err(|e| (e, false)),
            () = watch_cap_limit(&cap_path_clone, PY_CAP_MAX_BYTES) => {
                Err(("py output exceeded 16 MiB limit".into(), true))
            }
            _ = wait_py_deadline(crate::execution::timeout_secs(secs), grace, pid, &cap_path_clone) => {
                let shown = started.elapsed().as_secs().max(secs);
                Err((format!("py timed out after {shown}s"), false))
            }
        }
    };
    let (ok, hi, capped, err) = match res {
        Ok(v) => (v["ok"] == true, v["has_images"] == true, v["capped"] == true, None),
        Err((m, cap_hit)) => {
            if let Some(pw) = inflight.0.as_mut() { pw.w.kill_now(); }
            (false, false, cap_hit, Some(m))
        }
    };
    let lim = (if ok { 6 * 1024 } else { 16 * 1024 }).min(caps.bash_output_bytes());
    let (mut out, tot, trunc, spill) = read_py_cap(&mut inflight.0.as_mut().unwrap().cap_file, &dir, lim, ok, capped);
    if err.is_none() { *g = inflight.0.take(); }
    drop(inflight);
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
        // Second ESM syntax check hits NODE_RUNNER synOk cache (skips 50ms spawnSync).
        let t0 = std::time::Instant::now();
        assert!(syntax_check(WorkerKind::Node, &good_esm, "s3e").await.is_ok());
        assert!(t0.elapsed() < Duration::from_millis(40), "cached ESM syntax_check took {:?}", t0.elapsed());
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
        let pid_b = slot_b.lock().await.as_ref().and_then(|w| w.w.pid).unwrap();
        drop(slot_a);
        drop(slot_b);
        #[cfg(unix)]
        {
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_ne!(unsafe { libc::kill(-(pid_b as libc::pid_t), 0) }, 0, "dropped PyReplWorker PGID must be killed");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn core_v15_py_hardening_cap_fd_fork_setsid_reload_reset_drop_grace_distill() {
        let dir = std::env::temp_dir().join(format!("omx-py-v15-{}", uuid::Uuid::new_v4()));
        let (data, root) = (dir.join("data"), dir.join("proj"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();
        let slot: PySlot = tokio::sync::Mutex::new(None);

        // 1. Critical #2: Bounded 16 MiB capture cap stops runaway output loop cleanly without disk DoS!
        let flood = call_py(&slot, ("while True: print('A' * 1_000_000)", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(!flood.ok && flood.output.contains("16 MiB"), "flood={}", flood.output);
        let spill = flood.spill_log.as_ref().expect("flood must spill bounded log");
        let spill_len = fs::metadata(spill).unwrap().len();
        assert!(spill_len <= PY_CAP_MAX_BYTES + 64, "spill exceeded 16 MiB cap: {spill_len}");
        // Kernel survives cleanly with empty stdout buffer on the next cell!
        let after_flood = call_py(&slot, ("print('clean_after_flood'); 42", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(after_flood.ok && after_flood.output.trim() == "clean_after_flood\n42", "after_flood={:?}", after_flood.output);

        // 2. High #5a & #5c: sys.stdout.close() + sys.stderr.close() + os.fork() isolation!
        let r_close = call_py(&slot, ("sys.stdout.close()\nsys.stderr.close()", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(r_close.ok, "closing sys.stdout/stderr must not crash REPL: {}", r_close.output);
        let r_after_close = call_py(&slot, ("print('alive_after_close')", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(r_after_close.ok && r_after_close.output.trim() == "alive_after_close", "r_after_close={:?}", r_after_close.output);
        #[cfg(unix)]
        {
            // Control FDs (pfd/ifd) must be >= 64 (never low fds 0..63), and forked children must close them!
            #[cfg(target_os = "linux")]
            {
                use std::os::fd::AsRawFd;
                use std::os::unix::fs::MetadataExt;
                let g = slot.lock().await;
                let pw = g.as_ref().unwrap();
                let cpid = pw.w.pid.unwrap();
                let mut st_in: libc::stat = unsafe { std::mem::zeroed() };
                let mut st_out: libc::stat = unsafe { std::mem::zeroed() };
                assert_eq!(unsafe { libc::fstat(pw.w.stdin.as_raw_fd(), &mut st_in) }, 0);
                assert_eq!(unsafe { libc::fstat(pw.w.stdout.get_ref().as_raw_fd(), &mut st_out) }, 0);
                let ctrl_inos = [st_in.st_ino, st_out.st_ino];
                let mut found = Vec::new();
                for ent in fs::read_dir(format!("/proc/{cpid}/fd")).unwrap().flatten() {
                    if let (Ok(fd), Ok(m)) = (ent.file_name().to_string_lossy().parse::<i32>(), fs::metadata(ent.path())) {
                        if ctrl_inos.contains(&m.ino()) { found.push(fd); }
                    }
                }
                assert_eq!(found.len(), 2, "expected 2 control pipe FDs in child, got {found:?}");
                assert!(found.iter().all(|&fd| fd >= 64), "control pipe FDs must be >= 64, got {found:?}");
            }

            let r_fork = call_py(&slot, (
                "pid = os.fork()\nif pid == 0:\n os._exit(0)\nos.waitpid(pid, 0)\n'fork_ok'",
                false, 15
            ), (&data, &root), caps, cancel.clone()).await;
            assert!(r_fork.ok && r_fork.output.contains("fork_ok"), "r_fork={}", r_fork.output);

            // Forked child sleeps 5s while parent exits immediately -> if child inherited pfd, read_line would hang 5s!
            let t_eof = std::time::Instant::now();
            let r_crash = call_py(&slot, (
                "import time\npid = os.fork()\nif pid == 0:\n time.sleep(5)\n os._exit(0)\nos._exit(1)",
                false, 15
            ), (&data, &root), caps, cancel.clone()).await;
            assert!(!r_crash.ok && r_crash.output.contains("EOF") && t_eof.elapsed() < Duration::from_secs(2),
                "forked child held pfd open! elapsed={:?} out={}", t_eof.elapsed(), r_crash.output);
        }

        // 2b. High #5b: Protocol nonce mismatch kills kernel and reports protocol desync!
        {
            let desync_slot: PySlot = tokio::sync::Mutex::new(None);
            let cap_path = data.join("cmd-logs").join(format!(".openmax-py-desync-{}.tmp", uuid::Uuid::new_v4()));
            let _ = fs::create_dir_all(cap_path.parent().unwrap());
            let cap_file = open_ephemeral_cap(&cap_path).unwrap();
            let mut c = Command::new("python3");
            c.args(["-u", "-c", "import json, sys\nsys.stdin.readline()\nprint(json.dumps({'id':'wrong-nonce','ok':True,'has_images':False}), flush=True)\n"])
                .current_dir(&root).kill_on_drop(true)
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
            let mut ch = c.spawn().unwrap();
            let pid = ch.id();
            let stdin = ch.stdin.take().unwrap();
            let stdout = BufReader::new(ch.stdout.take().unwrap());
            #[cfg(target_os = "linux")] let tag = None;
            #[cfg(not(target_os = "linux"))] let tag = ();
            *desync_slot.lock().await = Some(PyReplWorker {
                w: Worker { child: ch, pid, tag, stdin, stdout, next_id: 1, image_dir: None, sh_in: None },
                cap_path,
                cap_file,
            });
            let r_desync = call_py(&desync_slot, ("1+1", false, 5), (&data, &root), caps, cancel.clone()).await;
            assert!(!r_desync.ok && r_desync.output.contains("protocol desync") && desync_slot.lock().await.is_none(),
                "nonce mismatch must report protocol desync & reset kernel: {}", r_desync.output);
        }

        // 3. High #5d: start_new_session=True orphan is killed on timeout/Drop on Linux!
        #[cfg(target_os = "linux")]
        {
            let pf = dir.join("escaped.pid");
            let code = format!(
                "import time\np = subprocess.Popen(['sleep', '60'], start_new_session=True)\nopen({:?}, 'w').write(str(p.pid))\ntime.sleep(30)",
                pf.to_str().unwrap()
            );
            let r_esc = call_py(&slot, (&code, false, 1), (&data, &root), caps, cancel.clone()).await;
            assert!(!r_esc.ok && r_esc.output.contains("[py kernel reset]"), "r_esc={}", r_esc.output);
            let epid: libc::pid_t = fs::read_to_string(&pf).unwrap().trim().parse().unwrap();
            let end = tokio::time::Instant::now() + Duration::from_secs(2);
            while unsafe { libc::kill(epid, 0) == 0 } && tokio::time::Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_ne!(unsafe { libc::kill(epid, 0) }, 0, "start_new_session=True orphan PID {epid} leaked!");
        }

        // 4. Medium #13 + CE-10C: submodule parent eviction + ns auto-refresh + same-size same-mtime inode reload + _reset!
        let pkg = root.join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("__init__.py"), "from .sub import V\n").unwrap();
        fs::write(pkg.join("sub.py"), "V = 111\n").unwrap();
        let p1 = call_py(&slot, ("import mypkg\nimport mypkg.sub\n(mypkg.V, mypkg.sub.V)", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(p1.ok && p1.output.contains("(111, 111)"), "p1={}", p1.output);
        // Atomic rename replacement with SAME size ("V = 222\n" == 8 B) AND SAME mtime (CE-10C)!
        let sub_p = pkg.join("sub.py");
        let tmp_p = pkg.join("sub.py.tmp");
        let orig_mtime = fs::metadata(&sub_p).unwrap().modified().unwrap();
        fs::write(&tmp_p, "V = 222\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let secs = orig_mtime.duration_since(UNIX_EPOCH).unwrap();
            let ts = [
                libc::timespec { tv_sec: secs.as_secs() as _, tv_nsec: secs.subsec_nanos() as _ },
                libc::timespec { tv_sec: secs.as_secs() as _, tv_nsec: secs.subsec_nanos() as _ },
            ];
            let cp = std::ffi::CString::new(tmp_p.as_os_str().as_bytes()).unwrap();
            unsafe { libc::utimensat(libc::AT_FDCWD, cp.as_ptr(), ts.as_ptr(), 0) };
        }
        fs::rename(&tmp_p, &sub_p).unwrap();
        // NOTE: NO `import` statement in next cell — ns['mypkg'] and mypkg.sub MUST refresh automatically!
        let p2 = call_py(&slot, ("(mypkg.V, mypkg.sub.V)", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(p2.ok && p2.output.contains("[py: reloaded") && p2.output.contains("(222, 222)"), "p2={}", p2.output);
        // _reset() evicts workspace modules from sys.modules and restores sys.path!
        let _ = call_py(&slot, ("sys.path.insert(0, '/tmp/omx-extra-path')", false, 15), (&data, &root), caps, cancel.clone()).await;
        let p_rst = call_py(&slot, ("('mypkg' in sys.modules, '/tmp/omx-extra-path' in sys.path)", true, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(p_rst.ok && p_rst.output.contains("(False, False)"), "p_rst={}", p_rst.output);

        // 5. Low #15: Output capped by caps.bash_output_bytes() + distilled via distill_process_text!
        let tight = OutputCaps { command_bytes: 2048, explicit_output_bytes: None, ..caps };
        let r_cap = call_py(&slot, ("print('X' * 5000)", false, 15), (&data, &root), tight, cancel.clone()).await;
        assert!(r_cap.ok && r_cap.process_truncated && r_cap.output.len() <= 2400, "r_cap len={}", r_cap.output.len());
        let r_dist = call_py(&slot, ("for i in range(120): print(f'tests/test_{i}.py::test_ok PASSED')\nprint('SUMMARY: 120 passed')", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(r_dist.ok && r_dist.output.contains("passing/build lines collapsed") && r_dist.output.contains("SUMMARY: 120 passed"), "r_dist={}", r_dist.output);

        // 6. Future-drop safety: aborting call_py mid-flight kills worker and next call_py has ZERO desync!
        let slot_arc = Arc::new(tokio::sync::Mutex::new(None));
        let _ = call_py(&slot_arc, ("z = 99", false, 15), (&data, &root), caps, cancel.clone()).await;
        let sa = slot_arc.clone();
        let (da, ra, ca) = (data.clone(), root.clone(), cancel.clone());
        let jh = tokio::spawn(async move {
            call_py(&sa, ("import time; time.sleep(0.3); print('LATE_STALE_REPLY')", false, 15), (&da, &ra), caps, ca).await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        jh.abort();
        let _ = jh.await;
        let next = call_py(&slot_arc, ("('z' in globals(), 'fresh_ok')", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(next.ok && next.output.contains("(False, 'fresh_ok')") && !next.output.contains("LATE_STALE_REPLY"), "next={}", next.output);

        // 7. Multi-Model #9: Active-progress grace on call_py extends past initial timeout when capture grows!
        {
            let _s = crate::execution::short_seconds(Duration::from_millis(10));
            let r_grace = call_py_with_grace(
                &slot,
                ("import time\nfor i in range(8):\n print(f'step {i}', flush=True)\n time.sleep(0.05)\n'grace_done'", false, 15),
                Some(crate::execution::timeout_secs(200)),
                (&data, &root),
                caps,
                cancel.clone(),
            ).await;
            assert!(r_grace.ok && r_grace.output.contains("grace_done"), "r_grace={}", r_grace.output);
        }

        // 8. HFT capture reuse: warm calls reuse the exact same capture file path!
        let p_before = slot.lock().await.as_ref().unwrap().cap_path.clone();
        let _ = call_py(&slot, ("1 + 1", false, 15), (&data, &root), caps, cancel.clone()).await;
        let p_after = slot.lock().await.as_ref().unwrap().cap_path.clone();
        assert_eq!(p_before, p_after, "warm py calls must reuse the same per-worker capture file");

        drop(slot);
        drop(slot_arc);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn core_v15_self_ext_100x_bridge_hooks_node_bash_ce10a_ce10d_and_hft_env() {
        let dir = std::env::temp_dir().join(format!("omx-se15-{}", uuid::Uuid::new_v4()));
        let (data, root) = (dir.join("data"), dir.join("proj"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();

        // 1. Python def run(args: dict) auto-bridge + single-param 'input' preservation!
        let t_bridge = root.join("bridge_tool.py");
        fs::write(&t_bridge, "def run(args: dict):\n    return f\"got:{args.get('a')}:{args.get('b')}\"\n").unwrap();
        let r_br = call_tool(WorkerKind::Python, "bridge", &t_bridge, "b1", &json!({"a": 1, "b": "hi"}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
        assert!(r_br.ok && r_br.output == "got:1:hi", "r_br={}", r_br.output);
        let t_inp = root.join("inp_tool.py");
        fs::write(&t_inp, "def run(input: str):\n    return input.upper()\n").unwrap();
        let r_inp = call_tool(WorkerKind::Python, "inp", &t_inp, "b2", &json!({"input": "hello"}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
        assert!(r_inp.ok && r_inp.output == "HELLO", "r_inp={}", r_inp.output);

        // 2. Workspace helper module hot-reload in PY_RUNNER!
        let helper = root.join("my_helper.py");
        let t_help = root.join("uses_helper.py");
        fs::write(&helper, "FACTOR = 10\n").unwrap();
        fs::write(&t_help, "import my_helper\ndef run(x: int):\n    return x * my_helper.FACTOR\n").unwrap();
        let h1 = call_tool(WorkerKind::Python, "uh", &t_help, "h1", &json!({"x": 3}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
        assert!(h1.ok && h1.output == "30", "h1={}", h1.output);
        fs::write(&helper, "FACTOR = 100\n").unwrap();
        let h2 = call_tool(WorkerKind::Python, "uh", &t_help, "h1", &json!({"x": 3}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
        assert!(h2.ok && h2.output == "300", "helper hot-reload failed: h2={}", h2.output);

        // 3. Close silent fail-open on hook dict/tuple returns in BOTH PY_RUNNER & NODE_RUNNER!
        let py_hk = root.join("py_hook.py");
        fs::write(&py_hk, "def check(ev):\n m = ev['mode']\n if m == 'tuple': return (False, 'py tuple block')\n if m == 'allow_f': return {'allow': False, 'reason': 'py allow false'}\n if m == 'ok_f': return {'ok': False, 'message': 'py ok false'}\n if m == 'block_t': return {'block': True, 'reason': 'py block true'}\n if m == 'dec_deny': return {'decision': 'deny', 'reason': 'py dec deny'}\n return {'allow': True}\n").unwrap();
        for (mode, want) in [("tuple", "py tuple block"), ("allow_f", "py allow false"), ("ok_f", "py ok false"), ("block_t", "py block true"), ("dec_deny", "py dec deny")] {
            let (rc, so, _) = call_hook(WorkerKind::Python, &py_hk, "hk1", &json!({"mode": mode}), &root, Duration::from_secs(10), &cancel, None, None).await.unwrap();
            assert_eq!(rc, 1, "py hook {mode} must block");
            assert!(so.contains(want), "py hook {mode} missing reason: {so}");
        }
        let (rc_ok, _, _) = call_hook(WorkerKind::Python, &py_hk, "hk1", &json!({"mode": "ok"}), &root, Duration::from_secs(10), &cancel, None, None).await.unwrap();
        assert_eq!(rc_ok, 0);

        let js_hk = root.join("js_hook.mjs");
        fs::write(&js_hk, "export default function(ev) {\n const m = ev.mode;\n if (m === 'arr') return [false, 'js arr block'];\n if (m === 'allow_f') return { allow: false, reason: 'js allow false' };\n if (m === 'ok_f') return { ok: false, message: 'js ok false' };\n if (m === 'block_t') return { block: true, reason: 'js block true' };\n if (m === 'dec_block') return { decision: 'block', reason: 'js dec block' };\n return { allow: true };\n}\n").unwrap();
        for (mode, want) in [("arr", "js arr block"), ("allow_f", "js allow false"), ("ok_f", "js ok false"), ("block_t", "js block true"), ("dec_block", "js dec block")] {
            let (rc, so, _) = call_hook(WorkerKind::Node, &js_hk, "jhk1", &json!({"mode": mode}), &root, Duration::from_secs(10), &cancel, None, None).await.unwrap();
            assert_eq!(rc, 1, "js hook {mode} must block");
            assert!(so.contains(want), "js hook {mode} missing reason: {so}");
        }
        let (jrc_ok, _, _) = call_hook(WorkerKind::Node, &js_hk, "jhk1", &json!({"mode": "ok"}), &root, Duration::from_secs(10), &cancel, None, None).await.unwrap();
        assert_eq!(jrc_ok, 0);

        // 4. Node export default fn for tool!
        let js_def = root.join("def_tool.mjs");
        fs::write(&js_def, "export default (args) => `def:${args.v * 2}`;\n").unwrap();
        let r_jdef = call_tool(WorkerKind::Node, "jdef", &js_def, "jd1", &json!({"v": 21}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
        assert!(r_jdef.ok && r_jdef.output == "def:42", "r_jdef={}", r_jdef.output);

        // 5. CE-10A: SH_RUNNER per-call capture file prevents backgrounded child from leaking into next call!
        #[cfg(unix)]
        {
            let sh_bg = root.join("leak.sh");
            let sh_ok = root.join("clean.sh");
            fs::write(&sh_bg, "(sleep 0.08; echo LEAKED_BG_BYTES) &\necho call_one\n").unwrap();
            fs::write(&sh_ok, "sleep 0.15\necho call_two\n").unwrap();
            let s1 = call_tool(WorkerKind::Shell, "s1", &sh_bg, "s1", &json!({}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
            assert!(s1.ok && s1.output.contains("call_one"), "s1={}", s1.output);
            let s2 = call_tool(WorkerKind::Shell, "s2", &sh_ok, "s2", &json!({}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
            assert!(s2.ok && s2.output.trim() == "call_two" && !s2.output.contains("LEAKED_BG_BYTES"), "CE-10A leak: s2={:?}", s2.output);

            // WorkerKind::Bash supports bashisms (arrays, [[ ]], <<< stdin).
            let bash_t = root.join("bashism.bash");
            fs::write(&bash_t, "IFS= read -r line\narr=(alpha beta)\nif [[ \"$line\" == *hello* ]]; then echo \"${arr[1]}:$line\"; fi\n").unwrap();
            let b1 = call_tool(WorkerKind::Bash, "bt", &bash_t, "bt1", &json!({"msg": "hello"}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
            assert!(b1.ok && b1.output.contains("beta:") && b1.output.contains("hello"), "b1={}", b1.output);
        }

        // 6. CE-10D: Stale pooled worker dying with EOF respawns once cleanly instead of failing!
        let ok_py = root.join("ok_respawn.py");
        fs::write(&ok_py, "import os\ndef run(): return f'pid:{os.getpid()}'\n").unwrap();
        let w1 = call_tool(WorkerKind::Python, "ok_r", &ok_py, "r1", &json!({}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
        assert!(w1.ok && w1.output.starts_with("pid:"), "w1={}", w1.output);
        // Simulate pooled worker crashing right as next call starts by closing its stdin/killing it cleanly after pooling?
        // Replace pooled worker with one that exits immediately when reading stdin (EOF before reply, still alive at try_wait!).
        {
            let key = pool_key(WorkerKind::Python, &root, Some(Vec::new()));
            let mut pool = lock(&POOL);
            let list = pool.entry(key).or_default();
            list.clear();
            let mut c = Command::new("python3");
            c.args(["-u", "-c", "import sys; sys.stdin.readline(); sys.exit(0)"])
                .current_dir(&root).kill_on_drop(true)
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
            let mut ch = c.spawn().unwrap();
            let pid = ch.id();
            let stdin = ch.stdin.take().unwrap();
            let stdout = BufReader::new(ch.stdout.take().unwrap());
            #[cfg(target_os = "linux")] let tag = None;
            #[cfg(not(target_os = "linux"))] let tag = ();
            list.push(Worker { child: ch, pid, tag, stdin, stdout, next_id: 1, image_dir: None, sh_in: None });
        }
        let w2 = call_tool(WorkerKind::Python, "ok_r", &ok_py, "r1", &json!({}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
        assert!(w2.ok && w2.output.starts_with("pid:"), "CE-10D respawn must succeed: w2={}", w2.output);

        // 7. HFT hash_env(None) returns deterministic non-zero hash with zero OsString allocs.
        let e1 = hash_env(None);
        let e2 = hash_env(None);
        assert_eq!(e1, e2);
        assert_ne!(e1, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v15_blind_challenger_py_disk_write_cap_reprlib_warm_shm_and_pooled_exit_tree() {
        let dir = std::env::temp_dir().join(format!("omx-bc3-w-{}", uuid::Uuid::new_v4()));
        let (data, root) = (dir.join("data"), dir.join("proj"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();
        let slot: PySlot = tokio::sync::Mutex::new(None);

        // #6 Part A1: PyRepl MUST write >16 MiB (20 MiB) files to disk cleanly without EFBIG!
        let big_file = root.join("artifact_20m.bin");
        let w20 = call_py(
            &slot,
            ("with open('artifact_20m.bin', 'wb') as f:\n f.write(b'Z' * (20 * 1024 * 1024))\n'disk_ok'", false, 30),
            (&data, &root), caps, cancel.clone(),
        ).await;
        assert!(w20.ok && w20.output.trim() == "'disk_ok'", "20 MiB disk write failed: {}", w20.output);
        assert_eq!(fs::metadata(&big_file).unwrap().len(), 20 * 1024 * 1024);
        let _ = fs::remove_file(&big_file);

        // #6 Part A2: Printing 30 MiB to stdout caps cleanly at <=16 MiB with truncation notice, zero DoS, kernel survives!
        let p30 = call_py(
            &slot,
            ("for _ in range(30): print('A' * 1_000_000)", false, 15),
            (&data, &root), caps, cancel.clone(),
        ).await;
        assert!(!p30.ok && p30.output.contains("16 MiB"), "30 MiB print must cap cleanly: {}", p30.output);
        let sp30 = p30.spill_log.as_ref().expect("30 MiB print must spill bounded log");
        assert!(fs::metadata(sp30).unwrap().len() <= PY_CAP_MAX_BYTES + 64);
        let warm_after = call_py(&slot, ("123 + 456", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(warm_after.ok && warm_after.output.trim() == "579", "kernel must survive stdout cap: {}", warm_after.output);

        // #7: reprlib OOM guard on bytes(100_000_000) & broken .shape/.dtype returns cleanly in <50ms!
        let _ = call_py(&slot, ("_big_b = bytes(100_000_000)", false, 15), (&data, &root), caps, cancel.clone()).await;
        let t_repr = std::time::Instant::now();
        let r_big = call_py(&slot, ("_big_b", false, 15), (&data, &root), caps, cancel.clone()).await;
        let dt_repr = t_repr.elapsed();
        assert!(r_big.ok && r_big.output.len() <= 4200 && r_big.output.trim().ends_with("..."), "r_big={}", r_big.output);
        assert!(dt_repr < Duration::from_millis(50), "bytes(100M) repr took too long: {dt_repr:?}");
        let r_bad_shape = call_py(
            &slot,
            ("class BrokenShape:\n @property\n def shape(self): raise RuntimeError('bad shape')\n @property\n def dtype(self): raise RuntimeError('bad dtype')\n def __repr__(self): return 'BrokenShapeOk()'\nBrokenShape()", false, 15),
            (&data, &root), caps, cancel.clone(),
        ).await;
        assert!(r_bad_shape.ok && r_bad_shape.output.trim() == "BrokenShapeOk()", "r_bad_shape={}", r_bad_shape.output);
        let r_bad_shape2 = call_py(
            &slot,
            ("class NonIterShape:\n shape = 42\n dtype = 'f32'\n size = 999\n def __repr__(self): return 'NonIterShapeOk()'\nNonIterShape()", false, 15),
            (&data, &root), caps, cancel.clone(),
        ).await;
        assert!(r_bad_shape2.ok && r_bad_shape2.output.trim() == "NonIterShapeOk()", "r_bad_shape2={}", r_bad_shape2.output);

        // #6 Part A3: Raw fd / subprocess flood (bypassing sys.stdout) capped by Rust watcher + kernel reset!
        #[cfg(unix)]
        {
            let t_sub = std::time::Instant::now();
            let r_sub = call_py(
                &slot,
                ("subprocess.run(['yes'])", false, 15),
                (&data, &root), caps, cancel.clone(),
            ).await;
            assert!(!r_sub.ok && r_sub.output.contains("16 MiB") && t_sub.elapsed() < Duration::from_secs(5),
                "subprocess yes must be capped quickly: elapsed={:?} out={}", t_sub.elapsed(), r_sub.output);
            if let Some(sp) = r_sub.spill_log.as_ref() {
                assert!(fs::metadata(sp).unwrap().len() <= PY_CAP_MAX_BYTES + 64);
            }
            let r_rec = call_py(&slot, ("'recovered'", false, 15), (&data, &root), caps, cancel.clone()).await;
            assert!(r_rec.ok && r_rec.output.trim() == "'recovered'", "r_rec={}", r_rec.output);
        }

        // #6 Part B: Warm SH_RUNNER & BASH_RUNNER runaway `yes` killed quickly at <=4 MiB cap without filling /dev/shm!
        #[cfg(unix)]
        {
            let sh_yes = root.join("flood.sh");
            fs::write(&sh_yes, "yes AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n").unwrap();
            for (kind, name) in [(WorkerKind::Shell, "sh_yes"), (WorkerKind::Bash, "bash_yes")] {
                let t0 = std::time::Instant::now();
                let r = call_tool(kind, name, &sh_yes, "y1", &json!({}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
                assert!(!r.ok && r.output.contains("4 MiB") && t0.elapsed() < Duration::from_secs(5),
                    "{name} must abort on 4 MiB cap quickly: elapsed={:?} out={}", t0.elapsed(), r.output);
            }
        }

        // #17a: Pooled worker exiting on its own (`Ok(Some(_))`) still kills its detached descendant tree!
        #[cfg(target_os = "linux")]
        {
            let pf = dir.join("pooled_orphan.pid");
            let tag_key = format!("OPENMAX_WORKER_ID=bc17a-{}", uuid::Uuid::new_v4().simple());
            let mut c = Command::new("python3");
            c.args([
                "-u", "-c",
                &format!(
                    "import subprocess, sys\np = subprocess.Popen(['sleep', '60'], start_new_session=True)\nopen({:?}, 'w').write(str(p.pid))\nsys.exit(0)\n",
                    pf.to_str().unwrap()
                ),
            ])
                .current_dir(&root)
                .env("OPENMAX_WORKER_ID", tag_key.strip_prefix("OPENMAX_WORKER_ID=").unwrap())
                .kill_on_drop(true)
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
            let mut ch = c.spawn().unwrap();
            let pid = ch.id();
            let stdin = ch.stdin.take().unwrap();
            let stdout = BufReader::new(ch.stdout.take().unwrap());
            // Wait until the worker writes the detached child's PID and exits on its own.
            let wait_dl = tokio::time::Instant::now() + Duration::from_secs(3);
            while (!pf.exists() || fs::read_to_string(&pf).unwrap_or_default().trim().is_empty()) && tokio::time::Instant::now() < wait_dl {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let orphan_pid: libc::pid_t = fs::read_to_string(&pf).unwrap().trim().parse().unwrap();
            assert_eq!(unsafe { libc::kill(orphan_pid, 0) }, 0, "detached child should be alive before pool pop");
            // Give the parent worker a brief moment to become zombie so `try_wait()` returns `Ok(Some(_))`.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let tag: WorkerTag = Some((tag_key, None));
            let key = pool_key(WorkerKind::Python, &root, Some(Vec::new()));
            if let Some(p) = pid { lock(&PGIDS).push((p, tag.clone())); }
            lock(&POOL).entry(key).or_default().push(Worker { child: ch, pid, tag, stdin, stdout, next_id: 1, image_dir: None, sh_in: None });

            let ok_py = root.join("pop_trigger.py");
            fs::write(&ok_py, "def run(): return 'ok'\n").unwrap();
            let r = call_tool(WorkerKind::Python, "pop_t", &ok_py, "pt1", &json!({}), &[], &data, &root, 15, caps, cancel.clone(), None, None).await.unwrap();
            assert!(r.ok && r.output == "ok", "r={}", r.output);
            let kill_dl = tokio::time::Instant::now() + Duration::from_secs(2);
            while unsafe { libc::kill(orphan_pid, 0) == 0 } && tokio::time::Instant::now() < kill_dl {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_ne!(unsafe { libc::kill(orphan_pid, 0) }, 0, "#17a: detached child PID {orphan_pid} must be killed when exited pooled worker is reaped!");
        }

        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }
}
