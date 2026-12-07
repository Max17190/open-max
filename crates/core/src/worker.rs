use crate::execution::{
    configure_child_env, hash_bytes_64, prune_spill_dir_sync, runtime_or_temp_dir, timeout_secs,
    wait_with_grace, GraceAction,
};
use crate::text::{ceil_char_boundary, one_line, sha256_hex};
use crate::tools::{self, OutputCaps, ToolOutcome};
use crate::{lock, registry::hash_val, state::CancelToken};
use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use std::{env, fs, process::Stdio};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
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
const PY_COMMON: &str = "import sys;sys.path[:]=[p for p in sys.path if p not in ('','.')];import importlib,json,os,traceback,types\ntry: import fcntl\nexcept ImportError: fcntl=None\ndef _hfd(src,base=64):\n if fcntl is not None:\n  try: return fcntl.fcntl(src,fcntl.F_DUPFD_CLOEXEC,base)\n  except Exception: pass\n d=os.dup(src);os.set_inheritable(d,False);return d\ndef _hi(d):\n try: return bool(d and os.listdir(d))\n except OSError: return True\ndef _is_wf(m,pfs):\n f=getattr(m,'__file__',None)\n if not isinstance(f,str) or not f: return None\n rf=os.path.realpath(f);pf=next((p for p in pfs if p and rf.startswith(p)),None)\n if pf is None: return None\n ps=rf[len(pf):].split(os.sep);return None if ('site-packages' in ps or 'dist-packages' in ps) else rf\ndef _evict_mt(mt):\n chg=set()\n for k,(rf,ino,t,sz) in list(mt.items()):\n  if k not in sys.modules: mt.pop(k,None);continue\n  try: st=os.stat(rf);ch=(st.st_ino,st.st_mtime_ns,st.st_size)!=(ino,t,sz)\n  except OSError: ch=True\n  if ch: chg.add(k)\n if not chg: return set()\n ev=set(chg)\n for k in list(chg):\n  p=k.rpartition('.')[0]\n  while p:\n   if p in sys.modules: ev.add(p)\n   p=p.rpartition('.')[0]\n for k in ev: sys.modules.pop(k,None);mt.pop(k,None)\n importlib.invalidate_caches();return ev\ndef _snap_mt(mt,pfs,base=None):\n for k,m in list(sys.modules.items()):\n  if k in mt or (base is not None and k in base): continue\n  rf=_is_wf(m,pfs)\n  if rf:\n   try: st=os.stat(rf);mt[k]=(rf,st.st_ino,st.st_mtime_ns,st.st_size)\n   except OSError: pass\n  elif base is not None: base.add(k)\ndef _set_img(img):\n if img: os.makedirs(img,exist_ok=True);os.environ['OPENMAX_IMAGE_DIR']=img\n else: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n";
const PY_REPL: &str = "import ast,concurrent.futures,fnmatch,math,pathlib,re,reprlib,shutil,subprocess,tempfile\npfd,ifd=_hfd(1,64),_hfd(0,65);cap_p=cap_fd=None;_dr=os.open(os.devnull,os.O_RDONLY);os.dup2(_dr,0);os.close(_dr);_dw=os.open(os.devnull,os.O_WRONLY);dnw=_hfd(_dw,66);os.close(_dw);os.dup2(dnw,1);os.dup2(dnw,2)\ndef _aft_fork():\n for _f in (pfd,ifd,dnw,cap_fd):\n  if _f is not None:\n   try: os.close(_f)\n   except OSError: pass\nif hasattr(os,'register_at_fork'): os.register_at_fork(after_in_child=_aft_fork)\nproto,pin=os.fdopen(pfd,'w',encoding='utf-8',buffering=1),os.fdopen(ifd,'r',encoding='utf-8');_CAP_MAX=16*1024*1024;_cap_st=[0,False];_sh_log=[]\nclass _CapHit(BaseException): pass\ndef _cap_trip(): _cap_st[1]=True;os.dup2(dnw,1);os.dup2(dnw,2);raise _CapHit()\nclass _CapBuf:\n def __init__(self,b,fd): self._b,self._fd=b,fd\n def write(self,d):\n  if self._b.closed: raise ValueError('I/O operation on closed file')\n  mv=memoryview(d).cast('B');n=len(mv)\n  if not n: return 0\n  if _cap_st[1]: raise _CapHit()\n  rem=_CAP_MAX-_cap_st[0]\n  if n<=rem: _cap_st[0]+=n;return self._b.write(mv)\n  if rem>0: self._b.write(mv[:rem]);self._b.flush();_cap_st[0]=_CAP_MAX\n  _cap_trip()\n def flush(self):\n  if not self._b.closed: self._b.flush()\n def fileno(self): return self._fd\n def __getattr__(self,k): return getattr(self._b,k)\nclass _CapStream:\n def __init__(self,f,fd): self._f,self._fd,self.buffer=f,fd,_CapBuf(f.buffer,fd)\n def write(self,s):\n  if self._f.closed: raise ValueError('I/O operation on closed file')\n  if not s: return 0\n  if _cap_st[1]: raise _CapHit()\n  rem=_CAP_MAX-_cap_st[0]\n  if s.isascii():\n   n=len(s)\n   if n<=rem: _cap_st[0]+=n;return self._f.write(s)\n   if rem>0: self._f.write(s[:rem]);self._f.flush();_cap_st[0]=_CAP_MAX\n  else:\n   b=s.encode('utf-8','replace');n=len(b)\n   if n<=rem: _cap_st[0]+=n;self._f.write(s);return len(s)\n   if rem>0: self._f.flush();self._f.buffer.write(b[:rem]);self._f.buffer.flush();_cap_st[0]=_CAP_MAX\n  _cap_trip()\n def writelines(self,ls):\n  for s in ls: self.write(s)\n def flush(self):\n  if not self._f.closed: self._f.flush()\n def close(self): self._f.close()\n @property\n def closed(self): return self._f.closed\n def fileno(self): return self._fd\n def __getattr__(self,k): return getattr(self._f,k)\ndef _mk_std(fd): return _CapStream(os.fdopen(fd,'w',encoding='utf-8',buffering=1,closefd=False),fd)\n_so0,_se0=_mk_std(1),_mk_std(2);sys.__stdout__,sys.__stderr__,sys.stdout,sys.stderr=_so0,_se0,_so0,_se0\ndef _fix_std():\n global _so0,_se0\n if _so0 is None or getattr(_so0,'closed',True): _so0=_mk_std(1);sys.__stdout__=_so0\n if _se0 is None or getattr(_se0,'closed',True): _se0=_mk_std(2);sys.__stderr__=_se0\n sys.stdout,sys.stderr=_so0,_se0\n_RG_SKIP=frozenset(('.git','node_modules','__pycache__','target','.venv'))\n_RG_N=re.compile(r'\\d+:')\ndef _rd(path,lo=1,hi=None):\n lo=1 if lo is None else max(1,int(lo))\n hi=None if hi is None else int(hi)\n if hi is not None and hi<lo: return '(empty)'\n out,sz,lim=[],0,131072\n with open(path,'r',encoding='utf-8',errors='replace') as f:\n  for i,l in enumerate(f,1):\n   if i<lo: continue\n   if hi is not None and i>hi: break\n   t=l.rstrip('\\r\\n');s=f'{i} {t}'\n   if sz+len(s)+1>lim:\n    out.append(s[:lim]+'...' if not out else f'... (truncated at line {i-1}; pass lo={i} to continue)')\n    break\n   out.append(s);sz+=len(s)+1\n return '\\n'.join(out) if out else '(empty)'\ndef _rg_gm(fp,rel,gls):\n if not gls: return True\n bn,inc,hi=os.path.basename(fp),False,False\n for g in gls:\n  neg=g.startswith('!');pg=g[1:] if neg else g\n  m=fnmatch.fnmatch(rel,pg) if '/' in pg else fnmatch.fnmatch(bn,pg)\n  if not m and pg.startswith('**/'): m=fnmatch.fnmatch(rel,pg[3:]) or fnmatch.fnmatch(bn,pg[3:])\n  if neg:\n   if m: return False\n  else:\n   hi=True\n   if m: inc=True\n return inc if hi else True\ndef _rg(pat,path='.',glob=None,max_hits=80,ctx=0):\n p,mh,cx=os.fspath(path),max(1,int(max_hits)),max(0,int(ctx))\n gls=[glob] if isinstance(glob,str) else (list(glob) if glob else [])\n rb=shutil.which('rg')\n if rb:\n  cmd=[rb,'--no-heading','--line-number','--color=never','-H']\n  for g in gls: cmd+=['-g',g]\n  if cx>0: cmd+=['-0','-C',str(cx)]\n  cmd+=['-e',str(pat),'--',p]\n  r=subprocess.run(cmd,text=True,capture_output=True,errors='replace',stdin=subprocess.DEVNULL,timeout=30)\n  if r.returncode>1 and not r.stdout: raise RuntimeError(r.stderr.strip() or f'rg exit {r.returncode}')\n  so=r.stdout\n  if not so: return 'no matches'\n  ls=(so[:-1] if so.endswith('\\n') else so).split('\\n')\n  if cx==0:\n   return '\\n'.join(ls[:mh])+(f'\\n... ({len(ls)-mh} more hits omitted)' if len(ls)>mh else '')\n  out,hits,om,aft=[],0,0,0\n  for l in ls:\n   if l=='--':\n    if hits<mh: out.append(l)\n    else: aft=0\n    continue\n   fn,_,rest=l.partition('\\x00')\n   im=bool(_RG_N.match(rest))\n   fl=f'{fn}:{rest}' if im else f'{fn}-{rest}'\n   if im:\n    if hits<mh: out.append(fl);hits+=1;aft=cx\n    else: om+=1;aft=0\n   elif hits<mh: out.append(fl)\n   elif aft>0: out.append(fl);aft-=1\n  while out and out[-1]=='--': out.pop()\n  if om: out.append(f'... ({om} more hits omitted)')\n  return '\\n'.join(out) if out else 'no matches'\n if not os.path.exists(p): raise FileNotFoundError(f'rg: {p}: No such file or directory')\n rx=re.compile(str(pat))\n out,hits,om=[],0,0\n def _scan(fp,disp):\n  nonlocal hits,om\n  try:\n   with open(fp,'rb') as f: raw=f.read()\n  except OSError: return\n  if b'\\x00' in raw[:8192]: return\n  txt=raw.decode('utf-8','replace').replace('\\r\\n','\\n')\n  ls=(txt[:-1] if txt.endswith('\\n') else txt).split('\\n') if txt else []\n  if cx==0:\n   for i,l in enumerate(ls,1):\n    if rx.search(l):\n     if hits<mh: out.append(f'{disp}:{i}:{l}');hits+=1\n     else: om+=1\n   return\n  ms=[i for i,l in enumerate(ls) if rx.search(l)]\n  if not ms: return\n  tk=max(0,mh-hits);km=ms[:tk];hits+=len(km);om+=len(ms)-len(km)\n  if not km: return\n  mset=set(km);sps=[]\n  for m in km:\n   a,b=max(0,m-cx),min(len(ls)-1,m+cx)\n   if sps and a<=sps[-1][1]+1: sps[-1]=(sps[-1][0],max(sps[-1][1],b))\n   else: sps.append((a,b))\n  for a,b in sps:\n   if out: out.append('--')\n   for j in range(a,b+1):\n    sep=':' if j in mset else '-'\n    out.append(f'{disp}{sep}{j+1}{sep}{ls[j]}')\n if os.path.isfile(p):\n  if _rg_gm(p,os.path.basename(p),gls): _scan(p,p)\n else:\n  for dp,ds,fs in os.walk(p):\n   ds[:]=sorted(d for d in ds if d not in _RG_SKIP)\n   for fn in sorted(fs):\n    fp=os.path.join(dp,fn);rel=os.path.relpath(fp,p).replace(os.sep,'/')\n    if not _rg_gm(fp,rel,gls): continue\n    _scan(fp,fp[2:] if p=='.' and fp.startswith('.'+os.sep) else fp)\n if not out: return 'no matches'\n if om: out.append(f'... ({om} more hits omitted)')\n return '\\n'.join(out)\ndef _sh(cmd,timeout=180,check=False):\n r=subprocess.run(cmd,shell=isinstance(cmd,str),text=True,capture_output=True,timeout=timeout,errors='replace',stdin=subprocess.DEVNULL)\n if len(_sh_log)<32: _cs=cmd if isinstance(cmd,str) else ' '.join(map(str,cmd));_sh_log.append((_cs[:4096],r.returncode==0,len(_cs)>4096))\n so,se=r.stdout or '',r.stderr or ''\n out=(so+('' if so.endswith('\\n') else '\\n')+'[stderr]\\n'+se) if (so and se) else (so or se)\n if r.returncode!=0:\n  if check: raise RuntimeError(f'exit {r.returncode}\\n{out}')\n  return f'[exit {r.returncode}]\\n{out}'\n return out\ndef _par(*fns,max_workers=8):\n if len(fns)==1 and isinstance(fns[0],(list,types.GeneratorType)): fns=tuple(fns[0])\n if not fns: return []\n def _run(x):\n  try:\n   if callable(x): return x()\n   if isinstance(x,str): return _sh(x)\n   if isinstance(x,tuple) and x and callable(x[0]): return x[0](*x[1:])\n   raise TypeError(f'par expects callable, str, or (fn,*args), got {type(x).__name__}')\n  except Exception as e: return f'ERROR: {type(e).__name__}: {e}'\n mw=min(max(1,int(max_workers)),len(fns))\n with concurrent.futures.ThreadPoolExecutor(max_workers=mw) as ex:\n  return list(ex.map(_run,fns))\ndef _patch(path,old,new,count=1):\n p,c=pathlib.Path(path),int(count)\n if not old: raise ValueError(f'patch: old text must be non-empty in {path}')\n if c<0: raise ValueError(f'patch: count must be >= 0, got {count}')\n with open(p,'r',encoding='utf-8',newline='') as f: txt=f.read()\n n=txt.count(old)\n if n==0: raise ValueError(f'patch: old text not found in {path}')\n if c==1 and n>1: raise ValueError(f'patch: old text matched {n} times in {path}; pass count=0 to replace all or add more context')\n upd=txt.replace(old,new) if c==0 else txt.replace(old,new,c)\n rep=n if c==0 else min(n,c)\n rp=os.path.realpath(p);st=os.stat(rp);d=os.path.dirname(rp)\n fd,tp=tempfile.mkstemp(prefix='.omx_patch_',dir=d)\n try:\n  with os.fdopen(fd,'w',encoding='utf-8',newline='') as f: f.write(upd)\n  try: os.chmod(tp,st.st_mode&0o7777)\n  except OSError: pass\n  if rp.endswith('.py'): _snap_mt(mt,(rpfx,))\n  os.replace(tp,rp)\n except BaseException:\n  try: os.unlink(tp)\n  except OSError: pass\n  raise\n return f'patched {path} ({rep} replacement)'\nroot=os.path.realpath(os.environ.pop('OPENMAX_PY_ROOT',os.getcwd()));rpfx=root.rstrip(os.sep)+os.sep\nif root not in sys.path: sys.path.insert(0,root)\nbp,ns,mt=sys.path[:],{},{}\ndef _reset():\n for k in list(mt): sys.modules.pop(k,None)\n for k,m in list(sys.modules.items()):\n  if _is_wf(m,(rpfx,)): sys.modules.pop(k,None)\n mt.clear();importlib.invalidate_caches();sys.path[:]=bp;_fix_std();ns.clear();ns.update({'__name__':'__main__','os':os,'sys':sys,'re':re,'json':json,'math':math,'subprocess':subprocess,'Path':pathlib.Path,'reset':_reset,'rd':_rd,'rg':_rg,'sh':_sh,'par':_par,'patch':_patch})\n try: os.chdir(root)\n except OSError: pass\n_reset()\ndef _reload():\n ev=_evict_mt(mt)\n if not ev: return\n evs=sorted(ev)\n for vn,vv in list(ns.items()):\n  if isinstance(vv,types.ModuleType) and getattr(vv,'__name__',None) in ev:\n   mn=vv.__name__;ns.pop(vn,None)\n   try:\n    nm=importlib.import_module(mn);ns[vn]=nm\n    for em in evs:\n     if em.startswith(mn+'.'): importlib.import_module(em)\n    for sm in list(sys.modules):\n     if sm.startswith(mn+'.') and '.' not in sm[len(mn)+1:]: setattr(nm,sm[len(mn)+1:],sys.modules[sm])\n   except Exception: pass\n  elif isinstance(vv,(types.FunctionType,type)) and getattr(vv,'__module__',None) in ev:\n   mn,on=vv.__module__,getattr(vv,'__name__',None);ns.pop(vn,None)\n   try:\n    m=importlib.import_module(mn)\n    if on and hasattr(m,on): ns[vn]=getattr(m,on)\n   except Exception: pass\n print(f\"[py: reloaded {', '.join(evs)}]\",flush=True)\nclass _R(reprlib.Repr):\n def _s(self,x,l): m=self.maxstring;s=repr(x[:m]);return s if len(x)<=m and len(s)<=m else s[:m-3]+'...'\n repr_str=repr_bytes=repr_bytearray=_s\n_rp=_R();_rp.maxother=_rp.maxstring=_rp.maxlong=4096;_rp.maxlist=_rp.maxtuple=_rp.maxdict=_rp.maxset=_rp.maxarray=_rp.maxdeque=_rp.maxfrozenset=64\ndef _fmt(v):\n try:\n  if hasattr(v,'shape') and hasattr(v,'dtype'):\n   n=v.numel() if callable(getattr(v,'numel',None)) else getattr(v,'size',0)\n   if isinstance(n,int) and n>64: return f'{type(v).__name__}(shape={tuple(v.shape)}, dtype={v.dtype})'\n except Exception: pass\n r=_rp.repr(v);return r if len(r)<=4096 else r[:4093]+'...'\nproto.write('{\"ready\":1}\\n');proto.flush()\nfor raw in pin:\n raw=raw.strip()\n if not raw: continue\n ok,img,rid,capped=True,None,None,False\n try:\n  req=json.loads(raw);rid=req.get('id');cp=req['cap']\n  if cap_fd is None or cp!=cap_p:\n   if cap_fd is not None:\n    try: os.close(cap_fd)\n    except OSError: pass\n   _c=os.open(cp,os.O_WRONLY|os.O_APPEND);cap_fd=_hfd(_c,67);os.close(_c);cap_p=cp\n  _cap_st[:]=[0,False];_sh_log.clear();os.dup2(cap_fd,1);os.dup2(cap_fd,2);_fix_std();img=req.get('image_dir');_set_img(img)\n  if req.get('reset'): _reset()\n  _reload();code=req.get('code','')\n  if code.strip():\n   tr=ast.parse(code,'<py>','exec')\n   if len(tr.body)>1 and isinstance(tr.body[-1],ast.Expr) and isinstance(tr.body[-1].value,ast.Name) and tr.body[-1].value.id in ('PY','EOF','PYTHON','END') and tr.body[-1].col_offset==0:\n    _nm=tr.body[-1].value.id;_ls=code.replace('\\r\\n','\\n').replace('\\r','\\n').split('\\n')\n    if _nm not in ns and tr.body[-1].lineno<=len(_ls) and _ls[tr.body[-1].lineno-1].rstrip()==_nm and not any((isinstance(n,ast.Name) and isinstance(n.ctx,ast.Store) and n.id==_nm) or (not isinstance(n,ast.alias) and (getattr(n,'name',None)==_nm or getattr(n,'rest',None)==_nm)) or (isinstance(n,ast.alias) and (n.asname or n.name.split('.')[0])==_nm) for s in tr.body[:-1] for n in ast.walk(s)):\n     tr.body.pop()\n   if tr.body and isinstance(tr.body[-1],ast.Expr):\n    last=ast.Expression(tr.body.pop().value)\n    if tr.body: exec(compile(tr,'<py>','exec'),ns)\n    v=eval(compile(last,'<py>','eval'),ns)\n    if v is not None: ns['_']=v;print(_fmt(v),flush=True)\n   else: exec(compile(tr,'<py>','exec'),ns)\n except _CapHit: capped,ok=True,False\n except SystemExit as e:\n  rc=0 if e.code is None else (int(e.code) if isinstance(e.code,int) else 1)\n  if not (e.code is None or isinstance(e.code,int)):\n   try: _fix_std();print(e.code,file=sys.stderr,flush=True)\n   except (OSError,_CapHit): pass\n  ok=rc==0\n except BaseException:\n  ok=False\n  try:\n   if sys.stderr is None or getattr(sys.stderr,'closed',True): _fix_std()\n   traceback.print_exc()\n  except (OSError,_CapHit): pass\n finally:\n  _snap_mt(mt,(rpfx,))\n  if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n  try: sys.stdout.flush();sys.stderr.flush()\n  except Exception: pass\n  try:\n   if not capped and (_cap_st[1] or (cap_fd is not None and os.fstat(cap_fd).st_size>_CAP_MAX)): capped=True\n  except OSError: pass\n  os.dup2(dnw,1);os.dup2(dnw,2)\n  try: sys.stdout.flush();sys.stderr.flush()\n  except Exception: pass\n  _fix_std()\n proto.write(json.dumps({'id':rid,'ok':ok,'has_images':_hi(img),'capped':capped,'sh':_sh_log})+'\\n');proto.flush()\n";
const PY_RUNNER: &str = "import contextlib,inspect,io\npfd,ifd=_hfd(1,64),_hfd(0,65);dn=os.open(os.devnull,os.O_RDONLY);os.dup2(dn,0);os.close(dn);os.dup2(2,1)\ndef _aft_fork():\n for _f in (pfd,ifd):\n  try: os.close(_f)\n  except OSError: pass\nif hasattr(os,'register_at_fork'): os.register_at_fork(after_in_child=_aft_fork)\nproto,pin=os.fdopen(pfd,'w',encoding='utf-8',buffering=1),os.fdopen(ifd,'r',encoding='utf-8')\nbc,be,bp,mods,codes,sigs,paths,wmt=os.getcwd(),dict(os.environ),sys.path[:],{},{},{},{},{}\n_ed=getattr(os.environ,'_data',None);_be_raw=dict(_ed) if isinstance(_ed,dict) else None;_bcp=os.path.realpath(bc).rstrip(os.sep)+os.sep;_sm_base=set(sys.modules);_BN=frozenset(('args','params','payload','input','data','arguments','req','request'))\nproto.write('{\"ready\":1}\\n');proto.flush()\nclass _Stdin(io.StringIO):\n encoding='utf-8'\n def __init__(self,s): super().__init__(s);self.buffer=io.BytesIO(s.encode('utf-8'))\nclass _NoClose(io.TextIOWrapper):\n def close(self): pass\ndef _put(d,k,v):\n if len(d)>=128: d.clear()\n d[k]=v;return v\ndef _ap(p):\n r=paths.get(p)\n if r is None: ap=os.path.abspath(p);sd=os.path.dirname(ap);r=_put(paths,p,(ap,sd,os.path.realpath(sd).rstrip(os.sep)+os.sep))\n return r\ndef _ex(e,err):\n if e.code is None or isinstance(e.code,int): return 0 if e.code is None else int(e.code)\n err.write(str(e.code)+'\\n');return 1\ndef _send(rid,ok,code,so,se,img): proto.write(json.dumps({'id':rid,'ok':ok,'exit_code':code,'stdout':so,'stderr':se,'has_images':_hi(img)})+'\\n')\ndef _restore(img):\n if img: os.environ.pop('OPENMAX_IMAGE_DIR',None)\n lg=sys.modules.get('logging')\n if lg:\n  lg.disable(lg.NOTSET);lg.root.handlers.clear();lg.root.setLevel(lg.WARNING)\n  for v in lg.Logger.manager.loggerDict.values():\n   if hasattr(v,'handlers'): v.handlers.clear()\n if sys.path!=bp: sys.path[:]=bp\n try:\n  if os.getcwd()!=bc: os.chdir(bc)\n except OSError:\n  try: os.chdir(bc)\n  except OSError: pass\n if (_be_raw is not None and os.environ._data!=_be_raw) or (_be_raw is None and (len(os.environ)!=len(be) or any(os.environ.get(k)!=v for k,v in be.items()))): os.environ.clear();os.environ.update(be)\ndef _reload_helpers():\n if not wmt: return\n ev=_evict_mt(wmt)\n if not ev: return\n for wk in ev: _sm_base.discard(wk)\n mods.clear();sigs.clear()\ndef _bridge(fn,mk):\n r=sigs.get(mk,...)\n if r is not ...: return r\n res=None\n try:\n  ps=list(inspect.signature(fn).parameters.values())\n  if len(ps)==1 and ps[0].kind in (inspect.Parameter.POSITIONAL_ONLY,inspect.Parameter.POSITIONAL_OR_KEYWORD) and ps[0].name in _BN: res=(ps[0].name,ps[0].default is not inspect.Parameter.empty and not isinstance(ps[0].default,(dict,type(None))))\n except (TypeError,ValueError): pass\n return _put(sigs,mk,res)\ndef _add_out(so,msg): return (so+('\\n' if so and not so.endswith('\\n') else '')+msg) if so else msg\ndef _hook_res(res,so):\n if isinstance(res,bool): return (0 if res else 1),so\n if isinstance(res,int): return res,so\n if isinstance(res,str): return (1,_add_out(so,res)) if res else (0,so)\n if isinstance(res,(tuple,list)) and res:\n  v0=res[0];msg=str(res[1]) if len(res)>1 and res[1] is not None and str(res[1]) else ''\n  if v0 is False or (isinstance(v0,int) and not isinstance(v0,bool) and v0!=0): return (1 if isinstance(v0,bool) else int(v0)),(_add_out(so,msg) if msg else so)\n  if isinstance(v0,str) and v0.lower() in ('block','deny','reject'): return 1,(_add_out(so,msg) if msg else so)\n  return 0,so\n if isinstance(res,dict):\n  d=str(res.get('decision') or res.get('action') or '').lower();dn=res.get('deny')\n  if res.get('allow') is False or res.get('allowed') is False or res.get('ok') is False or res.get('block') is True or res.get('blocked') is True or dn is True or (isinstance(dn,str) and dn) or d in ('block','deny','reject','disallow'):\n   msg=next((str(res[x]) for x in ('reason','message','msg') if res.get(x) is not None and str(res[x])),'') or (dn if isinstance(dn,str) and dn else '') or (str(res['error']) if res.get('error') is not None and str(res['error']) else '')\n   return 1,(_add_out(so,msg) if msg else so)\n return 0,so\ndef _has_fn(src,co,nm):\n if nm not in co.co_names: return False\n import ast;return any(isinstance(n,(ast.FunctionDef,ast.AsyncFunctionDef)) and n.name==nm for n in ast.parse(src).body)\ndef _load(p,k):\n co=codes.get(k)\n if co is not None: return co,None\n with open(p,'rb') as f: rb=f.read()\n return _put(codes,k,compile(rb,p,'exec')),rb\ndef _run_s(p,k,stdin_s,argv,img):\n ob,eb=io.BytesIO(),io.BytesIO();out,err=_NoClose(ob,encoding='utf-8',write_through=True),_NoClose(eb,encoding='utf-8',write_through=True);oi,oa,op,om=sys.stdin,sys.argv,sys.path[:],sys.modules.get('__main__');ap,sdir,_=_ap(p);pre_n,pre_last=len(sys.modules),next(reversed(sys.modules),None);code=0\n try:\n  co,_=_load(p,k);sm=types.ModuleType('__main__');sm.__file__=ap;sys.modules['__main__']=sm;sys.stdin=_Stdin(stdin_s);sys.argv=[p]+argv;sys.path.insert(0,sdir)\n  with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err): exec(co,sm.__dict__)\n except SystemExit as e: code=_ex(e,err)\n except BaseException: err.write(traceback.format_exc());code=1\n finally:\n  sys.stdin,sys.argv,sys.path[:]=oi,oa,op\n  if om is None: sys.modules.pop('__main__',None)\n  else: sys.modules['__main__']=om\n  if len(sys.modules)!=pre_n or next(reversed(sys.modules),None)!=pre_last:\n   for mn in list(sys.modules):\n    if mn not in _sm_base:\n     if (getattr(sys.modules.get(mn),'__file__',None) or '').startswith((sdir,bc)): sys.modules.pop(mn,None)\n     else: _sm_base.add(mn)\n  _restore(img)\n out.flush();err.flush();return code,ob.getvalue().decode('utf-8','replace'),eb.getvalue().decode('utf-8','replace')\nfor raw in pin:\n raw=raw.strip()\n if not raw: continue\n out,err=io.StringIO(),io.StringIO();code=0;img=None;rid=None\n try:\n  req=json.loads(raw);rid=req.get('id');p=req['path'];sha=req.get('sha','');ih=req.get('kind')=='hook';k=(p,sha)\n  if req.get('syntax_only'):\n   try:\n    with open(p,'rb') as f: compile(f.read(),p,'exec')\n    _send(rid,True,0,'','',None)\n   except SyntaxError as e: _send(rid,False,1,'',f'{type(e).__name__}: {e}',None)\n   continue\n  img=req.get('image_dir');_set_img(img)\n  if req.get('mode')!='script': _reload_helpers()\n  nm='check' if ih else 'run';mk=(p,sha,nm);mod=False if req.get('mode')=='script' else mods.get(mk);run_s=mod is False\n  if mod is None:\n   co,rb=_load(p,k)\n   if rb is None:\n    with open(p,'rb') as f: rb=f.read()\n   if not _has_fn(rb,co,nm): _put(mods,mk,False);run_s=True\n  if not run_s:\n   res=None;ap,sdir,sdp=_ap(p);pre_n,pre_last=len(sys.modules),next(reversed(sys.modules),None)\n   try:\n    sys.path.insert(0,sdir)\n    with contextlib.redirect_stdout(out),contextlib.redirect_stderr(err):\n     if mod is None: co,_=_load(p,k);mod=types.ModuleType('_omx_'+sha[:16]);mod.__file__=ap;exec(co,mod.__dict__);_put(mods,mk,mod)\n     fn=getattr(mod,nm,None)\n     if fn is None: raise AttributeError(f'{nm}() not defined in {p}')\n     if ih: res=fn(req.get('event'))\n     else: a=req.get('args') or {};br=_bridge(fn,mk);res=fn(a) if (br is not None and not (len(a)==1 and br[0] in a) and not (not a and br[1])) else fn(**a)\n     if inspect.isawaitable(res): import asyncio;res=asyncio.run(res)\n   except SystemExit as e: code=_ex(e,err)\n   finally:\n    if len(sys.modules)!=pre_n or next(reversed(sys.modules),None)!=pre_last: _snap_mt(wmt,(_bcp,sdp),_sm_base)\n    _restore(img)\n   so,se=out.getvalue(),err.getvalue()\n   if ih and code==0 and res is not None: code,so=_hook_res(res,so)\n   elif not ih and res is not None: so=_add_out(so,res if isinstance(res,str) else json.dumps(res))\n  if run_s: code,so,se=_run_s(p,k,req.get('stdin','') if req.get('mode')=='script' else json.dumps(req.get('event' if ih else 'args') or {})+'\\n',req.get('argv') or [],img)\n  _send(rid,code==0,code,so,se,img)\n except BaseException: _send(rid,False,1,out.getvalue(),err.getvalue()+traceback.format_exc(),img)\n";
#[cfg(unix)]
const SH_RUNNER: &str = "_omx_cp=$OPENMAX_SH_CP;unset OPENMAX_SH_CP;printf '{\"ready\":1}\\n' >&3;while IFS= read -r _omx_n <&4 && IFS= read -r _omx_p <&4 && IFS= read -r _omx_i <&4;do (_omx_f=$_omx_p;_omx_d=$_omx_i;unset _omx_n _omx_p _omx_i _omx_cp _omx_rc;exec 3>&- 4>&- 5>&-;if [ -n \"$_omx_d\" ];then mkdir -p \"$_omx_d\"&&export OPENMAX_IMAGE_DIR=\"$_omx_d\";else unset OPENMAX_IMAGE_DIR;fi;set --;. \"$_omx_f\")>\"${_omx_cp}${_omx_n}.cap\" 2>&1 <&5;_omx_rc=$?;printf '__OMX_DONE_%s__ %d\\n' \"$_omx_n\" \"$_omx_rc\" >&3;done\n";
const NODE_RUNNER: &str = "const fs=require('fs'),path=require('path'),rl=require('readline'),url=require('url'),vm=require('vm'),cp=require('child_process');let pfd=Number(process.env.OPENMAX_PROTO_FD||1),ifd=Number(process.env.OPENMAX_IN_FD||0);delete process.env.OPENMAX_PROTO_FD;delete process.env.OPENMAX_IN_FD;if(pfd>2){try{const n=fs.openSync('/dev/fd/'+pfd,'w');fs.closeSync(pfd);pfd=n;}catch{}}if(ifd>2){try{const n=fs.openSync('/dev/fd/'+ifd,'r');fs.closeSync(ifd);ifd=n;}catch{}}const send=o=>{const b=Buffer.from(JSON.stringify(o)+'\\n');for(let i=0;i<b.length;)i+=fs.writeSync(pfd,b,i,b.length-i);},hi=d=>{if(!d)return false;try{return fs.readdirSync(d).length>0;}catch{return true;}},bc=process.cwd(),be={...process.env},bk=Object.keys(be),mods=new Map(),synOk=new Set(),oo=process.stdout.write.bind(process.stdout),oe=process.stderr.write.bind(process.stderr),ox=process.exit.bind(process);class Ex extends Error{constructor(c){super();this.c=c===undefined?0:Number(c)||0;}}const inp=ifd?fs.createReadStream(null,{fd:ifd,encoding:'utf8'}):process.stdin;(async()=>{for await(const raw of rl.createInterface({input:inp,crlfDelay:Infinity})){const l=raw.trim();if(!l)continue;let out='',err='',img=null,rid=null;const addOut=s=>{if(s)out=out?(out.endsWith('\\n')?out+s:out+'\\n'+s):s;};try{const req=JSON.parse(l),ap=path.resolve(req.path),sha=req.sha||'';rid=req.id??null;if(req.syntax_only){let sk='';try{const st=fs.statSync(ap);sk=ap+'\\0'+sha+'\\0'+st.ino+':'+st.mtimeMs+':'+st.size;}catch{}if(sk&&synOk.has(sk)){send({id:rid,ok:true,exit_code:0,stdout:'',stderr:'',has_images:false});continue;}const s=fs.readFileSync(ap,'utf8');try{new vm.Script(s,{filename:ap});}catch(e){const m=String(e&&e.message||e),def=`${e&&e.name?e.name:'SyntaxError'}: ${m}`;const r=cp.spawnSync(process.execPath,['--check',ap],{encoding:'utf8'});if(r.status!==0){const sl=(r.stderr||'').split('\\n').map(x=>x.trim()).find(x=>/^(SyntaxError|Error):/.test(x));send({id:rid,ok:false,exit_code:1,stdout:'',stderr:sl||def,has_images:false});continue;}}if(sk){if(synOk.size>=256)synOk.clear();synOk.add(sk);}send({id:rid,ok:true,exit_code:0,stdout:'',stderr:'',has_images:false});continue;}const k=ap+'\\0'+sha;let mod=mods.get(k);if(!mod){if(mods.size>=128)mods.clear();try{delete require.cache[require.resolve(ap)];}catch{}mod=await import(url.pathToFileURL(ap).href+'?v='+sha);mods.set(k,mod);}const ih=req.kind==='hook',fk=ih?'check':'run',fn=mod[fk]||(mod.default&&mod.default[fk])||(typeof mod.default==='function'?mod.default:null);if(typeof fn!=='function')throw new Error(fk+'() not defined in '+ap);img=req.image_dir||null;if(img){if(!fs.existsSync(img))fs.mkdirSync(img,{recursive:true});process.env.OPENMAX_IMAGE_DIR=img;}else delete process.env.OPENMAX_IMAGE_DIR;const cap=(dst)=>(c,enc,cb)=>{dst(String(c));const f=typeof enc==='function'?enc:cb;if(typeof f==='function')f();return true;};process.stdout.write=cap(s=>{out+=s;});process.stderr.write=cap(s=>{err+=s;});process.exit=c=>{throw new Ex(c);};let res,code=0;try{res=await fn(ih?req.event:(req.args||{}));}catch(e){if(e instanceof Ex)code=e.c;else throw e;}finally{process.stdout.write=oo;process.stderr.write=oe;process.exit=ox;if(img)delete process.env.OPENMAX_IMAGE_DIR;try{if(process.cwd()!==bc)process.chdir(bc);}catch{try{process.chdir(bc);}catch{}}const ck=Object.keys(process.env);let ed=ck.length!==bk.length;if(!ed)for(let i=0;i<ck.length;i++){const x=ck[i];if(process.env[x]!==be[x]){ed=true;break;}}if(ed){for(const kk of ck)if(!(kk in be))delete process.env[kk];Object.assign(process.env,be);}}if(ih){if(code===0&&res!==undefined&&res!==null){if(res===false)code=1;else if(typeof res==='number')code=res;else if(typeof res==='string'&&res){code=1;addOut(res);}else if(Array.isArray(res)&&res.length>0){const v0=res[0];if(v0===false||(typeof v0==='number'&&v0!==0)){code=typeof v0==='number'?v0:1;if(res.length>1&&res[1])addOut(String(res[1]));}else if(typeof v0==='string'&&['block','deny','reject'].includes(v0.toLowerCase())){code=1;if(res.length>1&&res[1])addOut(String(res[1]));}}else if(typeof res==='object'){const dec=String(res.decision||res.action||'').toLowerCase();const blk=res.allow===false||res.allowed===false||res.ok===false||res.block===true||res.blocked===true||res.deny===true||(typeof res.deny==='string'&&res.deny.length>0)||['block','deny','reject','disallow'].includes(dec);if(blk){code=1;const msg=res.reason||res.message||res.msg||(typeof res.deny==='string'?res.deny:'')||res.error||'';if(msg)addOut(String(msg));}}}}else if(res!==undefined&&res!==null){addOut(typeof res==='string'?res:JSON.stringify(res));}send({id:rid,ok:code===0,exit_code:code,stdout:out,stderr:err,has_images:hi(img)});}catch(e){send({id:rid,ok:false,exit_code:1,stdout:out,stderr:err+(e&&e.stack?e.stack:String(e)),has_images:hi(img)});}}})();";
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
type RtId = tokio::runtime::Id;
#[derive(Clone, PartialEq, Eq, Hash)]
struct PoolKey(WorkerKind, PathBuf, Option<Vec<String>>, u64, RtId, bool);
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
fn kill_worker_tree(pid: u32, tag: &WorkerTag) {
    #[cfg(unix)]
    {
        #[cfg(target_os = "linux")]
        let kv = tag.as_ref().map(|(k, s)| (k.as_str(), *s));
        #[cfg(not(target_os = "linux"))]
        let kv = {
            let _ = tag;
            None
        };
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
            crate::execution::unrecord(p);
        }
        let _ = self.child.start_kill();
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.kill_now();
        if let Some(d) = self.image_dir.take() {
            let _ = fs::remove_dir_all(&d);
        }
    }
}
pub(crate) fn shutdown_pool() {
    drop(lock(&POOL).drain().collect::<Vec<_>>());
    for (pid, tag) in std::mem::take(&mut *lock(&PGIDS)) {
        kill_worker_tree(pid, &tag);
        crate::execution::unrecord(pid);
    }
}
fn file_version(path: &Path, cwd: &Path, fallback: &str, meta: Option<&fs::Metadata>) -> String {
    let abs = cwd.join(path);
    let owned = meta.is_none().then(|| fs::metadata(&abs).ok()).flatten();
    if let Some(s) = meta.or(owned.as_ref()).and_then(tools::stat_stamp) {
        let h = hash_val((s.dev, s.ino, s.len, s.mtime, s.ctime));
        return format!("s{h:x}");
    }
    fs::read(&abs)
        .ok()
        .map_or_else(|| fallback.into(), |b| sha256_hex(&b))
}
fn create_image_dir(data: &Path) -> Option<PathBuf> {
    static CALLS: AtomicU64 = AtomicU64::new(0);
    let ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let (pid, seq) = (std::process::id(), CALLS.fetch_add(1, Ordering::Relaxed));
    let d = data.join("tool-images").join(format!("w-{pid}-{ns}-{seq}"));
    (fs::create_dir_all(d.parent()?).is_ok() && fs::create_dir(&d).is_ok()).then_some(d)
}
pub(crate) struct ImageDirGuard(pub(crate) Option<PathBuf>);
impl ImageDirGuard {
    pub(crate) fn path(&self) -> Option<&Path> {
        self.0.as_deref()
    }
    pub(crate) fn take_into(mut self, out: &mut ToolOutcome, attach: bool) {
        if let Some(d) = self.0.take() {
            if attach {
                drain_image_dir(&d, out);
            } else {
                let _ = fs::remove_dir_all(&d);
            }
        }
    }
}
fn drain_image_dir(d: &Path, out: &mut ToolOutcome) {
    let (imgs, omitted) = tools::take_tool_images(d);
    out.images = imgs;
    for l in omitted {
        out.output = format!("{}\n{l}", out.output.trim_end());
    }
}
impl Drop for ImageDirGuard {
    fn drop(&mut self) {
        if let Some(d) = self.0.take() {
            let _ = fs::remove_dir_all(&d);
        }
    }
}
pub(crate) fn make_image_dir(data: &Path, on: bool) -> ImageDirGuard {
    ImageDirGuard(on.then(|| create_image_dir(data)).flatten())
}
fn hash_env(allow: Option<&[String]>) -> u64 {
    const SEED: u64 = 0xcbf2_9ce4_8422_2325;
    if let Some(ns) = allow {
        let mut h = SEED;
        for n in BASE_ENV.into_iter().chain(ns.iter().map(String::as_str)) {
            #[cfg(unix)]
            {
                let nb = n.as_bytes();
                h = hash_bytes_64(h, nb);
                if nb.len() < 128 && !nb.contains(&0) {
                    let mut cbuf = [0u8; 128];
                    cbuf[..nb.len()].copy_from_slice(nb);
                    let v = unsafe { libc::getenv(cbuf.as_ptr().cast()) };
                    h = if v.is_null() {
                        h.wrapping_mul(0x517c_c1b7_2722_0a95) ^ 1
                    } else {
                        hash_bytes_64(h ^ 0xff, unsafe { std::ffi::CStr::from_ptr(v).to_bytes() })
                    };
                } else {
                    h ^= hash_val(env::var_os(n));
                }
            }
            #[cfg(not(unix))]
            {
                h = hash_val((h, n, env::var_os(n)));
            }
        }
        return h;
    }
    let (mut xor_acc, mut sum_acc, mut cnt) = (0u64, 0u64, 0u64);
    let mut mix = |x: u64| {
        xor_acc ^= x.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        sum_acc = sum_acc.wrapping_add(x);
        cnt += 1;
    };
    #[cfg(unix)]
    {
        #[cfg(not(target_os = "macos"))]
        let mut p = {
            extern "C" {
                static environ: *const *const libc::c_char;
            }
            unsafe { environ }
        };
        #[cfg(target_os = "macos")]
        let mut p = {
            extern "C" {
                fn _NSGetEnviron() -> *mut *const *const libc::c_char;
            }
            let q = unsafe { _NSGetEnviron() };
            if q.is_null() {
                std::ptr::null()
            } else {
                unsafe { *q }
            }
        };
        while !p.is_null() {
            let e = unsafe { *p };
            if e.is_null() {
                break;
            }
            mix(hash_bytes_64(SEED, unsafe {
                std::ffi::CStr::from_ptr(e).to_bytes()
            }));
            p = unsafe { p.add(1) };
        }
    }
    #[cfg(not(unix))]
    for (k, v) in env::vars_os() {
        mix(hash_val((k, 0xffu8, v)));
    }
    hash_val((xor_acc, sum_acc, cnt))
}
fn pool_key(
    kind: WorkerKind,
    cwd: &Path,
    allow: Option<Vec<String>>,
    is_project_hook: bool,
) -> PoolKey {
    let h = hash_env(allow.as_deref());
    PoolKey(
        kind,
        cwd.to_path_buf(),
        allow,
        h,
        tokio::runtime::Handle::current().id(),
        is_project_hook,
    )
}
fn spawn_worker(k: &PoolKey) -> StrRes<Worker> {
    use WorkerKind::*;
    let py = |s| {
        ["-B", "-u", "-c", &format!("{PY_COMMON}{s}")]
            .map(String::from)
            .to_vec()
    };
    let (prog, args): (PathBuf, Vec<String>) = match &k.0 {
        Python => ("python3".into(), py(PY_RUNNER)),
        PythonBin(b) => {
            let p = Path::new(b);
            let bin = if !p.is_absolute() && p.components().count() > 1 {
                k.1.join(p)
            } else {
                p.into()
            };
            (bin, py(PY_RUNNER))
        }
        PyRepl(b) => (b.clone(), py(PY_REPL)),
        Node => ("node".into(), vec!["-e".into(), NODE_RUNNER.into()]),
        #[cfg(unix)]
        Shell => ("/bin/sh".into(), vec!["-c".into(), SH_RUNNER.into()]),
        #[cfg(unix)]
        Bash => ("/bin/bash".into(), vec!["-c".into(), SH_RUNNER.into()]),
        #[cfg(not(unix))]
        Shell | Bash => return Err(SH_HANDSHAKE_ERR.into()),
        Ndjson(c, a) | Mcp(c, a) => (c.into(), a.clone()),
    };
    let mut c = Command::new(&prog);
    c.args(&args).current_dir(&k.1).kill_on_drop(true);
    c.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    configure_child_env(&mut c, k.2.as_deref(), &[], &[]);
    if matches!(k.0, Python | PythonBin(_) | PyRepl(_)) {
        c.env("PYTHONSAFEPATH", "1");
    }
    #[cfg(target_os = "linux")]
    let worker_id = {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let id = format!(
            "{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        c.env("OPENMAX_WORKER_ID", &id);
        format!("OPENMAX_WORKER_ID={id}")
    };
    if matches!(k.0, PyRepl(_)) {
        let root = k.1.canonicalize().unwrap_or_else(|_| k.1.clone());
        c.env("OPENMAX_PY_ROOT", root);
    }
    #[cfg(unix)]
    let sh_in = {
        use std::os::fd::AsRawFd;
        let sh_in = if matches!(k.0, Shell | Bash) {
            let pfx = sh_cap_prefix();
            if pfx.contains(['\n', '\r']) {
                return Err(SH_FRAME_ERR.into());
            }
            let u = uuid::Uuid::new_v4().simple();
            let p = sh_cap_base_dir().join(format!("omx-shin-{}-{u}.tmp", std::process::id()));
            let f = open_ephemeral_cap(&p).map_err(|e| format!("shell stdin file failed: {e}"))?;
            let _ = fs::remove_file(&p);
            c.env("OPENMAX_SH_CP", pfx);
            Some(f)
        } else {
            None
        };
        let (fd3, is_py) = (matches!(k.0, Node | Shell | Bash), matches!(k.0, PyRepl(_)));
        let sh_raw = sh_in.as_ref().map_or(-1, AsRawFd::as_raw_fd);
        if matches!(k.0, Node) {
            c.env("OPENMAX_PROTO_FD", "3").env("OPENMAX_IN_FD", "4");
        }
        #[cfg(target_os = "linux")]
        let oom = is_py.then(crate::execution::linux_oom_adj).flatten();
        #[cfg(not(target_os = "linux"))]
        let oom: Option<&'static str> = None;
        unsafe {
            c.pre_exec(move || {
                let err = std::io::Error::last_os_error;
                if is_py {
                    crate::execution::setup_child_signals_oom(oom);
                }
                let mut fd = sh_raw;
                if (0..5).contains(&fd) {
                    fd = libc::fcntl(fd, libc::F_DUPFD, 5);
                    if fd < 0 {
                        return Err(err());
                    }
                }
                if fd3 {
                    if libc::dup2(1, 3) < 0 || libc::dup2(0, 4) < 0 || libc::dup2(2, 1) < 0 {
                        return Err(err());
                    }
                    let dn = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                    if dn >= 0 {
                        let r = libc::dup2(dn, 0);
                        libc::close(dn);
                        if r < 0 {
                            return Err(err());
                        }
                    }
                }
                if fd >= 0 && fd != 5 {
                    if libc::dup2(fd, 5) < 0 {
                        return Err(err());
                    }
                    if fd != sh_raw {
                        libc::close(fd);
                    }
                } else if fd == 5 && libc::fcntl(5, libc::F_SETFD, 0) < 0 {
                    return Err(err());
                }
                (libc::setsid() != -1).then_some(()).ok_or_else(err)
            });
        }
        sh_in
    };
    #[cfg(not(unix))]
    let sh_in: Option<fs::File> = None;
    let mut child = c
        .spawn()
        .map_err(|e| format!("failed to start worker '{}': {e}", prog.display()))?;
    let pid = child.id();
    #[cfg(target_os = "linux")]
    let tag: WorkerTag = Some((worker_id, pid.and_then(crate::execution::start_time)));
    #[cfg(not(target_os = "linux"))]
    let tag: WorkerTag = ();
    let stdin = child.stdin.take().ok_or("worker stdin unavailable")?;
    let stdout = BufReader::new(child.stdout.take().ok_or("worker stdout unavailable")?);
    if let Some(p) = pid {
        lock(&PGIDS).push((p, tag.clone()));
        crate::execution::record(p);
    }
    Ok(Worker {
        child,
        pid,
        tag,
        stdin,
        stdout,
        next_id: 1,
        image_dir: None,
        sh_in,
    })
}
type StrRes<T> = Result<T, String>;
async fn send_raw(w: &mut Worker, b: &[u8]) -> StrRes<()> {
    w.stdin
        .write_all(b)
        .await
        .map_err(|e| format!("worker write: {e}"))?;
    w.stdin
        .flush()
        .await
        .map_err(|e| format!("worker flush: {e}"))
}
async fn send_json<T: Serialize + ?Sized>(w: &mut Worker, v: &T) -> StrRes<()> {
    let mut buf = Vec::with_capacity(256);
    serde_json::to_writer(&mut buf, v).map_err(|e| format!("worker serialize: {e}"))?;
    buf.push(b'\n');
    send_raw(w, &buf).await
}
async fn read_line(r: &mut BufReader<ChildStdout>) -> StrRes<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let n = r
        .take(MAX_RESP as u64 + 1)
        .read_until(b'\n', &mut out)
        .await
        .map_err(|e| format!("worker read: {e}"))?;
    if out.len() > MAX_RESP {
        return Err(MAX_RESP_ERR.into());
    }
    Ok((n > 0).then_some(out))
}
async fn expect_ready(r: &mut BufReader<ChildStdout>, err: &str) -> StrRes<()> {
    match read_line(r).await? {
        Some(l) if l.trim_ascii() == br#"{"ready":1}"# => Ok(()),
        _ => Err(err.into()),
    }
}
async fn mcp_req(w: &mut Worker, method: &str, params: &Value) -> StrRes<StrRes<Value>> {
    let id = w.next_id;
    w.next_id += 1;
    send_json(
        w,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await?;
    loop {
        let raw = read_line(&mut w.stdout)
            .await?
            .ok_or_else(|| format!("MCP exited on {method}"))?;
        if raw.trim_ascii().is_empty() {
            continue;
        }
        let msg: Value =
            serde_json::from_slice(&raw).map_err(|e| format!("MCP invalid JSON: {e}"))?;
        if msg["jsonrpc"] != "2.0" {
            return Err("MCP reply not JSON-RPC 2.0".into());
        }
        if let Some(m) = msg["method"].as_str() {
            if let Some(rid) = msg.get("id").filter(|v| !v.is_null()) {
                let rep = if m == "ping" {
                    json!({"jsonrpc": "2.0", "id": rid, "result": {}})
                } else {
                    json!({"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": m}})
                };
                send_json(w, &rep).await?;
            }
            continue;
        }
        if msg.get("id") != Some(&json!(id)) {
            continue;
        }
        if let Some(e) = msg.get("error") {
            let em = one_line(e["message"].as_str().unwrap_or("error"));
            return Ok(Err(format!(
                "MCP {method} error: {em} (code {})",
                e["code"]
            )));
        }
        return msg
            .get("result")
            .cloned()
            .map(Ok)
            .ok_or_else(|| "MCP reply missing result".into());
    }
}
enum Op {
    Ndjson(Vec<u8>, Option<String>),
    Shell(String, String, String),
    Mcp(String, Value),
}
enum Resp {
    Ndjson(i32, String, String, Option<PathBuf>),
    Mcp(StrRes<Value>),
}
#[cfg(test)]
pub(crate) fn shell_nonce() -> String {
    uuid::Uuid::new_v4().simple().to_string()
}
#[cfg(test)]
pub(crate) fn shell_framing_bad_for_test(
    cwd: &Path,
    path: &str,
    image_dir: &str,
    stdin: &str,
) -> bool {
    shell_framing_bad(cwd, path, image_dir, stdin)
}
fn shell_framing_bad(cwd: &Path, path: &str, image_dir: &str, stdin: &str) -> bool {
    [cwd.to_string_lossy().as_ref(), path, image_dir, stdin]
        .into_iter()
        .any(|s| s.contains(['\n', '\r']))
}
fn sh_cap_base_dir() -> &'static Path {
    static DIR: LazyLock<PathBuf> = LazyLock::new(|| {
        #[cfg(target_os = "linux")]
        if Path::new("/dev/shm").is_dir() {
            return PathBuf::from("/dev/shm");
        }
        runtime_or_temp_dir()
    });
    &DIR
}
fn sh_cap_prefix() -> &'static str {
    static PFX: LazyLock<String> = LazyLock::new(|| {
        sh_cap_base_dir()
            .join(format!("omx-sh-{}-", std::process::id()))
            .display()
            .to_string()
    });
    &PFX
}
fn open_ephemeral_cap(path: &Path) -> std::io::Result<fs::File> {
    let mut oo = fs::OpenOptions::new();
    oo.read(true).write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut oo, 0o600);
    oo.open(path)
}
async fn watch_cap_limit(cap_path: &Path, max_bytes: u64) {
    loop {
        tokio::time::sleep(Duration::from_millis(25)).await;
        if fs::metadata(cap_path).is_ok_and(|m| m.len() > max_bytes) {
            return;
        }
    }
}
async fn run_shell_op(
    w: &mut Worker,
    path: &str,
    stdin: &str,
    image_dir: &str,
    want_img: bool,
) -> StrRes<Resp> {
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let cap_s = format!("{}{nonce}.cap", sh_cap_prefix());
    if cap_s.contains(['\n', '\r']) {
        return Err(SH_FRAME_ERR.into());
    }
    let cap = CapFile(PathBuf::from(&cap_s));
    let mut cap_f =
        open_ephemeral_cap(&cap.0).map_err(|e| format!("shell capture file failed: {e}"))?;
    let inf = w.sh_in.as_mut().ok_or(SH_HANDSHAKE_ERR)?;
    #[expect(
        clippy::disallowed_methods,
        reason = "rewrites unlinked per-worker shell stdin file before each call"
    )]
    inf.set_len(0)
        .and_then(|()| inf.seek(SeekFrom::Start(0)))
        .and_then(|_| std::io::Write::write_all(inf, format!("{stdin}\n").as_bytes()))
        .and_then(|()| inf.seek(SeekFrom::Start(0)))
        .map_err(|e| format!("shell stdin write: {e}"))?;
    send_raw(w, format!("{nonce}\n{path}\n{image_dir}\n").as_bytes()).await?;
    let line = tokio::select! {
        biased;
        r = read_line(&mut w.stdout) => r?.ok_or(WORKER_EOF)?,
        () = watch_cap_limit(&cap.0, MAX_WARM_CAPTURE_BYTES) => return Err(WARM_CAP_ERR.into()),
    };
    let rest = line
        .strip_prefix(format!("__OMX_DONE_{nonce}__ ").as_bytes())
        .ok_or("shell worker protocol desync")?;
    let rc = String::from_utf8_lossy(rest).trim().parse().unwrap_or(1);
    let mut buf = Vec::new();
    cap_f
        .seek(SeekFrom::Start(0))
        .map_err(|e| format!("shell capture seek: {e}"))?;
    (&mut cap_f)
        .take(MAX_WARM_CAPTURE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("shell capture read: {e}"))?;
    if buf.len() as u64 > MAX_WARM_CAPTURE_BYTES {
        return Err(WARM_CAP_ERR.into());
    }
    let has = want_img
        && w.image_dir
            .as_deref()
            .is_some_and(|d| fs::read_dir(d).map_or(true, |mut r| r.next().is_some()));
    Ok(Resp::Ndjson(
        rc,
        String::from_utf8_lossy(&buf).into_owned(),
        String::new(),
        has.then(|| w.image_dir.take()).flatten(),
    ))
}
async fn run_ndjson_op(
    w: &mut Worker,
    raw_obj: &[u8],
    expected_id: Option<&str>,
    img_dir: Option<&str>,
    want_img: bool,
) -> StrRes<Resp> {
    let mut buf = Vec::with_capacity(raw_obj.len() + img_dir.map_or(1, |d| d.len() + 24));
    if let (Some(ds), Some(b'}')) = (img_dir, raw_obj.last()) {
        buf.extend_from_slice(&raw_obj[..raw_obj.len() - 1]);
        buf.extend_from_slice(br#","image_dir":"#);
        serde_json::to_writer(&mut buf, ds).map_err(|e| format!("worker serialize: {e}"))?;
        buf.extend_from_slice(b"}\n");
    } else {
        buf.extend_from_slice(raw_obj);
        buf.push(b'\n');
    }
    send_raw(w, &buf).await?;
    let raw = read_line(&mut w.stdout).await?.ok_or(WORKER_EOF)?;
    let v: Value = serde_json::from_slice(&raw).map_err(|e| format!("invalid worker JSON: {e}"))?;
    if let Some(exp) = expected_id {
        if v["id"].as_str() != Some(exp) {
            return Err("worker protocol desync (nonce mismatch)".into());
        }
    }
    let mut rc = v["exit_code"].as_i64().unwrap_or(0) as i32;
    if rc == 0 && !v["ok"].as_bool().unwrap_or(v.get("error").is_none()) {
        rc = 1;
    }
    let fld = |ks: &[&str]| {
        ks.iter()
            .find_map(|k| v.get(*k))
            .filter(|x| !x.is_null())
            .map_or_else(String::new, |x| {
                x.as_str().map_or_else(|| x.to_string(), str::to_string)
            })
    };
    let taken = (want_img && v["has_images"].as_bool().unwrap_or(true))
        .then(|| w.image_dir.take())
        .flatten();
    Ok(Resp::Ndjson(
        rc,
        fld(&["stdout", "output", "result"]),
        fld(&["stderr", "error"]),
        taken,
    ))
}
type GuardRes = Result<Resp, (bool, String)>;
async fn run_guarded(
    key: PoolKey,
    to: Duration,
    c: &CancelToken,
    op: Op,
    img: Option<&Path>,
) -> GuardRes {
    use WorkerKind::*;
    if c.is_cancelled() {
        return Err((true, "cancelled".into()));
    }
    if let Op::Shell(ref p, ref s, ref d) = op {
        if shell_framing_bad(&key.1, p, d, s) {
            return Err((false, SH_FRAME_ERR.into()));
        }
    }
    let deadline = tokio::time::Instant::now() + to;
    let pooled = lock(&POOL).get_mut(&key).and_then(|v| loop {
        let mut w = v.pop()?;
        if matches!(w.child.try_wait(), Ok(None)) {
            break Some(w);
        }
        w.kill_now();
    });
    let fresh = pooled.is_none();
    let mut w = match pooled {
        Some(w) => w,
        None => spawn_worker(&key).map_err(|e| (false, e))?,
    };
    let img_str = if let Some(data) = img {
        if w.image_dir
            .as_ref()
            .is_none_or(|d| !d.starts_with(data.join("tool-images")))
        {
            if let Some(old) = w.image_dir.take() {
                let _ = fs::remove_dir_all(&old);
            }
            w.image_dir = create_image_dir(data);
        }
        let ds = w.image_dir.as_deref().map(|d| d.display().to_string());
        if matches!(&op, Op::Shell(..)) && ds.as_deref().is_some_and(|s| s.contains(['\n', '\r'])) {
            w.kill_now();
            return Err((false, SH_FRAME_ERR.into()));
        }
        ds
    } else {
        None
    };
    let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
    if rem.is_zero() {
        w.kill_now();
        return Err((false, format!("timed out after {}s", to.as_secs())));
    }
    let work = async {
        if fresh {
            match &key.0 {
                Python | PythonBin(_) => expect_ready(&mut w.stdout, PY_HANDSHAKE_ERR).await?,
                Shell | Bash => expect_ready(&mut w.stdout, SH_HANDSHAKE_ERR).await?,
                Mcp(..) => {
                    let p = json!({"protocolVersion": MCP_VERS[0], "capabilities": {}, "clientInfo": {"name": "openmax", "version": env!("CARGO_PKG_VERSION")}});
                    let ver = mcp_req(&mut w, "initialize", &p).await??["protocolVersion"]
                        .as_str()
                        .ok_or("MCP missing protocolVersion")?
                        .to_owned();
                    if !MCP_VERS.contains(&ver.as_str()) {
                        return Err(format!("unsupported MCP protocolVersion '{ver}'"));
                    }
                    send_json(
                        &mut w,
                        &json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
                    )
                    .await?;
                }
                _ => {}
            }
        }
        match &op {
            Op::Mcp(t, a) => Ok(Resp::Mcp(
                mcp_req(&mut w, "tools/call", &json!({"name": t, "arguments": a})).await?,
            )),
            Op::Shell(p, s, d) => {
                run_shell_op(&mut w, p, s, img_str.as_deref().unwrap_or(d), img.is_some()).await
            }
            Op::Ndjson(raw, exp) => {
                run_ndjson_op(&mut w, raw, exp.as_deref(), img_str.as_deref(), img.is_some()).await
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
            for (k, xs) in pool.iter() {
                tot += xs.len();
                if k.4 == key.4 {
                    rt_n += xs.len();
                }
            }
            if rt_n >= 16 || tot >= 64 {
                if let Some((_, xs)) = pool
                    .iter_mut()
                    .find(|(k, xs)| (k.4 == key.4) == (rt_n >= 16) && !xs.is_empty())
                {
                    xs.remove(0);
                }
            }
            let list = pool.entry(key).or_default();
            if list.len() < 4 {
                list.push(w);
            }
            Ok(v)
        }
        Err(err) => {
            // Never retry after a request may have reached the worker: an
            // NDJSON/Python/Node/Shell/MCP tool may have executed side effects
            // before crashing with EOF/write/flush errors.
            w.kill_now();
            Err(err)
        }
    }
}
fn render_mcp(res: &Value, img_dir: Option<&Path>) -> StrRes<(bool, String)> {
    let items = match res.get("content") {
        None => &[][..],
        Some(Value::Array(xs)) => xs,
        Some(_) => return Err("MCP content not array".into()),
    };
    let mut n = 0usize;
    let text = if items.is_empty() {
        res.get("structuredContent")
            .filter(|v| !v.is_null())
            .map_or_else(String::new, Value::to_string)
    } else {
        items.iter().map(|it| match it["type"].as_str().unwrap_or("") {
            "text" => it["text"].as_str().unwrap_or_default().into(),
            "image" => {
                let clean: String = it["data"].as_str().unwrap_or("").chars().filter(|c| !c.is_ascii_whitespace()).collect();
                let mut lbl = String::new();
                if let (Some(dir), Ok(b)) = (img_dir, STANDARD.decode(&clean)) {
                    let dst = dir.join(format!("{n:04}"));
                    #[expect(clippy::disallowed_methods, reason = "ephemeral tool-images dir read immediately and deleted on drop")]
                    if tools::image_mime(&b).is_some() && fs::write(dst, &b).is_ok() { (lbl, n) = (format!("{n:04}, "), n + 1); }
                }
                let mime = it["mimeType"].as_str().unwrap_or("");
                format!("[image {lbl}{mime}, {} bytes]", crate::util::base64_decoded_len(&clean))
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
#[derive(Serialize, Default)]
struct ManagedReq<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    path: &'a str,
    sha: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    mode: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kind: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    stdin: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    argv: Option<&'a [String]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    event: Option<&'a Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    args: Option<&'a Value>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    syntax_only: bool,
}
type Tgt<'a> = (&'a Path, &'a str, Option<&'a fs::Metadata>);
fn managed_op(
    k: &WorkerKind,
    tgt: Tgt<'_>,
    pl: &Value,
    cwd: &Path,
    argv: Option<&[String]>,
    hk: bool,
) -> Option<Op> {
    use WorkerKind::*;
    match k {
        Shell | Bash => {
            let rel = tgt.0.to_string_lossy();
            let sp = if tgt.0.is_absolute() || rel.contains('/') {
                rel.into_owned()
            } else {
                format!("./{rel}")
            };
            Some(Op::Shell(
                sp,
                serde_json::to_string(pl).unwrap_or_default(),
                String::new(),
            ))
        }
        Python | PythonBin(_) | Node => {
            let (ps, sv) = (
                tgt.0.to_string_lossy(),
                file_version(tgt.0, cwd, tgt.1, tgt.2),
            );
            let nonce = uuid::Uuid::new_v4().simple().to_string();
            let mut req = ManagedReq {
                id: Some(&nonce),
                path: &ps,
                sha: &sv,
                ..Default::default()
            };
            let stdin_buf;
            match (argv, hk) {
                (Some(a), _) => {
                    stdin_buf = format!("{}\n", serde_json::to_string(pl).unwrap_or_default());
                    (req.mode, req.stdin, req.argv) =
                        (Some("script"), Some(stdin_buf.as_str()), Some(a));
                }
                (None, true) => (req.kind, req.event) = (Some("hook"), Some(pl)),
                (None, false) => (req.kind, req.args) = (Some("tool"), Some(pl)),
            }
            serde_json::to_vec(&req)
                .ok()
                .map(|b| Op::Ndjson(b, Some(nonce)))
        }
        _ => None,
    }
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_tool(
    kind: WorkerKind,
    name: &str,
    script: &Path,
    sha: &str,
    args: &Value,
    env: &[String],
    data: &Path,
    cwd: &Path,
    secs: u64,
    caps: OutputCaps,
    cancel: Arc<CancelToken>,
    script_argv: Option<&[String]>,
    meta: Option<&fs::Metadata>,
) -> Result<ToolOutcome, ()> {
    use WorkerKind::*;
    let want_img = (matches!(kind, Python | PythonBin(_) | Node | Shell | Bash) && caps.images)
        .then_some(data);
    let ndjson_img = make_image_dir(data, matches!(kind, Ndjson(..)) && caps.images);
    let is_shell = matches!(kind, Shell | Bash);
    let op = managed_op(&kind, (script, sha, meta), args, cwd, script_argv, false).unwrap_or_else(
        || match &kind {
            Mcp(..) => {
                let mux = args["tool"].is_string()
                    && args
                        .get("arguments")
                        .is_some_and(|v| v.is_object() || v.is_null())
                    && args.as_object().is_some_and(|m| m.len() == 2);
                let t = if mux {
                    args["tool"].as_str().unwrap()
                } else {
                    name
                };
                let a = if mux {
                    args.get("arguments")
                        .filter(|v| v.is_object())
                        .cloned()
                        .unwrap_or_else(|| json!({}))
                } else {
                    args.clone()
                };
                Op::Mcp(t.into(), a)
            }
            _ => {
                let d = ndjson_img.path().map(|d| d.display().to_string());
                Op::Ndjson(
                    serde_json::to_vec(&json!({"tool": name, "args": args, "image_dir": d}))
                        .unwrap_or_default(),
                    None,
                )
            }
        },
    );
    let key = pool_key(kind, cwd, Some(env.to_vec()), false);
    let res = run_guarded(key, timeout_secs(secs), &cancel, op, want_img).await;
    let attach = res.is_ok();
    let fail = |e: String| ToolOutcome::err(format!("external tool '{name}' failed: {e}"));
    let mut out = match res {
        Ok(Resp::Mcp(Ok(r))) => {
            let has_img = r["content"]
                .as_array()
                .is_some_and(|xs| xs.iter().any(|x| x["type"] == "image"));
            let mut mcp_img = make_image_dir(data, caps.images && has_img);
            match render_mcp(&r, mcp_img.path()) {
                Ok((ok, raw)) => make_outcome(ok, raw, 0, caps.command_bytes, mcp_img.0.take()),
                Err(e) => fail(e),
            }
        }
        Ok(Resp::Ndjson(c, so, se, img)) => {
            let raw = match (so.is_empty(), se.is_empty()) {
                (true, _) => se,
                (_, true) => so,
                _ => format!("{}\n{se}", so.trim_end_matches('\n')),
            };
            make_outcome(c == 0, raw, c, caps.command_bytes, img)
        }
        Err((false, e)) => {
            let py_fb = e == PY_HANDSHAKE_ERR && script_argv.is_some();
            let sh_fb = is_shell
                && (matches!(e.as_str(), SH_HANDSHAKE_ERR | SH_FRAME_ERR)
                    || e.starts_with("failed to start worker "));
            if py_fb || sh_fb {
                return Err(());
            }
            fail(e)
        }
        Ok(Resp::Mcp(Err(e))) => fail(e),
        Err((true, _)) => ToolOutcome::err(format!("external tool '{name}' cancelled by user")),
    };
    ndjson_img.take_into(&mut out, attach);
    Ok(out)
}
fn make_outcome(ok: bool, raw: String, code: i32, cap: usize, img: Option<PathBuf>) -> ToolOutcome {
    let (total, trunc) = (raw.len() as u64, raw.len() > cap);
    let mut output = if trunc {
        raw[ceil_char_boundary(&raw, raw.len() - cap)..].into()
    } else {
        raw
    };
    if code != 0 {
        let sep = if output.is_empty() { "" } else { "\n" };
        output = format!("exit code {code}{sep}{output}");
    }
    let mut o = ToolOutcome {
        ok,
        output,
        process_bytes: Some(total),
        process_truncated: trunc,
        ..Default::default()
    };
    if let Some(d) = img {
        drain_image_dir(&d, &mut o);
    }
    o
}
async fn run_ndjson(
    key: PoolKey,
    to: Duration,
    c: &CancelToken,
    op: Op,
) -> StrRes<(i32, String, String)> {
    match run_guarded(key, to, c, op, None).await {
        Ok(Resp::Ndjson(code, o, e, _)) => Ok((code, o, e)),
        Ok(_) => unreachable!(),
        Err((_, e)) => Err(e),
    }
}
#[allow(clippy::too_many_arguments)]
pub(crate) async fn call_hook(
    kind: WorkerKind,
    path: &Path,
    sha: &str,
    payload: &Value,
    cwd: &Path,
    timeout: Duration,
    cancel: &Arc<CancelToken>,
    script_argv: Option<&[String]>,
    meta: Option<&fs::Metadata>,
    is_project: bool,
) -> StrRes<(i32, String, String)> {
    let op = managed_op(&kind, (path, sha, meta), payload, cwd, script_argv, true).unwrap_or_else(
        || {
            Op::Ndjson(
                serde_json::to_vec(&json!({"hook": true, "event": payload})).unwrap_or_default(),
                None,
            )
        },
    );
    run_ndjson(pool_key(kind, cwd, None, is_project), timeout, cancel, op).await
}
pub(crate) async fn syntax_check(kind: WorkerKind, path: &Path, sha: &str) -> StrRes<()> {
    let abs = env::current_dir().map_or_else(|_| path.to_path_buf(), |c| c.join(path));
    #[cfg(unix)]
    let dir = Path::new("/");
    #[cfg(not(unix))]
    let dir = abs
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let abs_s = abs.to_string_lossy();
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let req = ManagedReq {
        id: Some(&nonce),
        path: &abs_s,
        sha,
        syntax_only: true,
        ..Default::default()
    };
    let buf = serde_json::to_vec(&req).map_err(|e| format!("worker serialize: {e}"))?;
    let (key, to, ct) = (
        pool_key(kind, dir, Some(Vec::new()), false),
        Duration::from_secs(2),
        CancelToken::default(),
    );
    match run_ndjson(key, to, &ct, Op::Ndjson(buf, Some(nonce))).await? {
        (0, _, _) => Ok(()),
        (_, _, se) => Err(one_line(se.trim())),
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
struct CapFile(PathBuf);
impl Drop for CapFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
fn open_py_cap(dir: &Path) -> StrRes<(PathBuf, fs::File)> {
    let _ = fs::create_dir_all(dir);
    let p = dir.join(format!(".openmax-py-{}.tmp", uuid::Uuid::new_v4()));
    open_ephemeral_cap(&p)
        .map(|f| (p, f))
        .map_err(|e| format!("py capture file failed: {e}"))
}
fn read_py_cap(
    cap: &mut fs::File,
    dir: &Path,
    lim: usize,
    ok: bool,
    capped: bool,
) -> (String, u64, bool, Option<PathBuf>) {
    let raw_tot = cap.metadata().map_or(0, |m| m.len());
    let capped_hit = capped || raw_tot > PY_CAP_MAX_BYTES;
    if raw_tot > PY_CAP_MAX_BYTES {
        #[expect(
            clippy::disallowed_methods,
            reason = "enforces strict 16 MiB cap on ephemeral py capture file"
        )]
        let _ = cap.set_len(PY_CAP_MAX_BYTES);
    }
    let eff = raw_tot.min(PY_CAP_MAX_BYTES);
    let text = if eff <= 512 * 1024 {
        let mut bytes = Vec::with_capacity(eff as usize);
        if cap.seek(SeekFrom::Start(0)).is_ok() {
            let _ = cap.take(eff).read_to_end(&mut bytes);
        }
        let dist = tools::distill_process_text(&String::from_utf8_lossy(&bytes), ok).into_owned();
        if dist.len() <= lim && !capped_hit {
            return (dist, raw_tot, false, None);
        }
        dist
    } else {
        let side = (64 * 1024usize).min(eff as usize / 2).max(lim);
        let (mut h, mut t) = (vec![0u8; side], vec![0u8; side]);
        let hn = cap
            .seek(SeekFrom::Start(0))
            .and_then(|_| cap.read(&mut h))
            .unwrap_or(0);
        let tn = cap
            .seek(SeekFrom::Start(eff.saturating_sub(side as u64)))
            .and_then(|_| cap.read(&mut t))
            .unwrap_or(0);
        let ts = t[..tn].iter().position(|&b| b & 0xC0 != 0x80).unwrap_or(0);
        let (hs, ts_str) = (
            String::from_utf8_lossy(&h[..hn]),
            String::from_utf8_lossy(&t[ts..tn]),
        );
        let (dh, dt) = (
            tools::distill_process_text(&hs, ok),
            tools::distill_process_text(&ts_str, ok),
        );
        format!(
            "{dh}\n[… {} bytes omitted …]\n{dt}",
            eff.saturating_sub((hn + tn - ts) as u64)
        )
    };
    let saved = (|| {
        let _ = fs::create_dir_all(dir);
        let log = dir.join(format!("py-{}.log", uuid::Uuid::new_v4()));
        let mut dst = open_ephemeral_cap(&log).ok()?;
        cap.seek(SeekFrom::Start(0)).ok()?;
        if std::io::copy(&mut cap.take(PY_CAP_MAX_BYTES), &mut dst).is_err() {
            drop(dst);
            let _ = fs::remove_file(&log);
            return None;
        }
        if capped_hit {
            let _ = std::io::Write::write_all(&mut dst, b"\n[openmax: output capped at 16 MiB]\n");
        }
        drop(dst);
        prune_spill_dir_sync(dir);
        Some(log)
    })();
    let (sliced, _) = tools::slice_head_tail(&text, lim, !ok);
    let note = if capped_hit {
        " (capped at 16 MiB)"
    } else {
        ""
    };
    let hdr = saved.as_ref().map_or_else(
        || format!("[middle of output truncated{note}]\n"),
        |p| format!("[middle of output truncated{note}; bounded output log saved to {}; tail or grep it with bash]\n", p.display()),
    );
    (format!("{hdr}{sliced}"), raw_tot, true, saved)
}
pub(crate) type PySlot = tokio::sync::Mutex<Option<PyReplWorker>>;
pub(crate) async fn call_py(
    slot: &PySlot,
    args: (&str, bool, u64),
    dirs: (&Path, &Path),
    caps: OutputCaps,
    c: Arc<CancelToken>,
) -> ToolOutcome {
    let grace = (tools::BASH_DEFAULT_TIMEOUT_SECS..tools::BASH_MAX_TIMEOUT_SECS)
        .contains(&args.2)
        .then(|| timeout_secs(tools::BASH_MAX_TIMEOUT_SECS));
    call_py_with_grace(slot, args, grace, dirs, caps, c).await
}
use crate::registry::is_python3_bin;
fn resolve_py_repl_bin_in(
    root: &Path,
    venv: Option<&std::ffi::OsStr>,
    conda: Option<&std::ffi::OsStr>,
    path_env: Option<&std::ffi::OsStr>,
    env_prefixes: &[&str],
    sys_prefixes: &[&str],
) -> Option<PathBuf> {
    let mut cands: Vec<PathBuf> = Vec::with_capacity(20);
    for dir in [
        Some(root.join(".venv/bin")),
        Some(root.join("venv/bin")),
        venv.map(|v| PathBuf::from(v).join("bin")),
        conda.map(|v| PathBuf::from(v).join("bin")),
    ]
    .into_iter()
    .flatten()
    {
        cands.push(dir.join("python3"));
        cands.push(dir.join("python"));
    }
    if let Some(pe) = path_env {
        for dir in env::split_paths(pe) {
            cands.push(dir.join("python3"));
        }
    }
    for prefix in env_prefixes {
        let b = Path::new(prefix).join("bin");
        cands.push(b.join("python3"));
        cands.push(b.join("python"));
    }
    for prefix in sys_prefixes {
        cands.push(Path::new(prefix).join("bin/python3"));
    }
    if let Some(p) = cands.into_iter().find(|p| tools::is_exec_file(p)) {
        return Some(p);
    }
    let mut py_fallbacks: Vec<PathBuf> = path_env
        .map(|pe| env::split_paths(pe).map(|d| d.join("python")).collect())
        .unwrap_or_default();
    for prefix in sys_prefixes {
        py_fallbacks.push(Path::new(prefix).join("bin/python"));
    }
    py_fallbacks
        .into_iter()
        .find(|p| tools::is_exec_file(p) && is_python3_bin(p))
}
fn resolve_py_repl_bin(root: &Path) -> Option<PathBuf> {
    const ENV_PREFIXES: &[&str] = &[
        "/opt/venv",
        "/opt/conda",
        "/opt/miniconda3",
        "/root/miniconda3",
    ];
    const SYS_PREFIXES: &[&str] = &["/usr/local", "/usr"];
    resolve_py_repl_bin_in(
        root,
        env::var_os("VIRTUAL_ENV").as_deref(),
        env::var_os("CONDA_PREFIX").as_deref(),
        env::var_os("PATH").as_deref(),
        ENV_PREFIXES,
        SYS_PREFIXES,
    )
}
fn acquire_py_worker(
    existing: Option<PyReplWorker>,
    dir: &Path,
    root: &Path,
) -> StrRes<(PyReplWorker, bool)> {
    if let Some(mut pw) = existing {
        #[expect(
            clippy::disallowed_methods,
            reason = "resets ephemeral per-worker py capture file between cells"
        )]
        let reset_ok = pw.cap_path.starts_with(dir)
            && pw
                .cap_file
                .set_len(0)
                .and_then(|()| pw.cap_file.seek(SeekFrom::Start(0)))
                .is_ok();
        if !reset_ok {
            let (np, nf) = open_py_cap(dir).inspect_err(|_| pw.w.kill_now())?;
            let _ = fs::remove_file(std::mem::replace(&mut pw.cap_path, np));
            pw.cap_file = nf;
        }
        return Ok((pw, false));
    }
    let bin = resolve_py_repl_bin(root).ok_or_else(|| {
        "py unavailable: no python3 interpreter found in project venv, PATH, or standard container locations; use bash instead.".to_string()
    })?;
    let (cap_path, cap_file) = open_py_cap(dir)?;
    let key = pool_key(WorkerKind::PyRepl(bin), root, None, false);
    let w = spawn_worker(&key).inspect_err(|_| {
        let _ = fs::remove_file(&cap_path);
    })?;
    Ok((
        PyReplWorker {
            w,
            cap_path,
            cap_file,
        },
        true,
    ))
}
async fn call_py_with_grace(
    slot: &PySlot,
    (code, reset, secs): (&str, bool, u64),
    grace: Option<Duration>,
    (data, root): (&Path, &Path),
    caps: OutputCaps,
    c: Arc<CancelToken>,
) -> ToolOutcome {
    #[derive(Serialize)]
    struct PyReplReq<'a> {
        id: &'a str,
        code: &'a str,
        reset: bool,
        cap: &'a str,
        image_dir: Option<&'a str>,
    }
    if c.is_cancelled() {
        return ToolOutcome::err("tool cancelled by user");
    }
    let mut g = slot.lock().await;
    let dir = data.join("cmd-logs");
    let live = g.take().and_then(|mut pw| {
        if matches!(pw.w.child.try_wait(), Ok(None)) {
            Some(pw)
        } else {
            pw.w.kill_now();
            None
        }
    });
    let (mut pw, fresh) = match acquire_py_worker(live, &dir, root) {
        Ok(x) => x,
        Err(e) => return ToolOutcome::err(e),
    };
    let img = make_image_dir(data, caps.images);
    let nonce = uuid::Uuid::new_v4().simple().to_string();
    let (pid, cap_path, started) = (pw.w.pid, pw.cap_path.clone(), tokio::time::Instant::now());
    let cap_str = cap_path.to_string_lossy();
    let img_str = img.path().map(|d| d.display().to_string());
    let req = PyReplReq {
        id: &nonce,
        code,
        reset,
        cap: &cap_str,
        image_dir: img_str.as_deref(),
    };
    let mut prev_cap = fs::metadata(&cap_path).map_or(0, |m| m.len());
    let res = {
        let w = &mut pw.w;
        let work = async {
            if fresh {
                expect_ready(&mut w.stdout, PY_HANDSHAKE_ERR).await?;
            }
            send_json(w, &req).await?;
            let raw = read_line(&mut w.stdout)
                .await?
                .ok_or("py kernel exited unexpectedly (EOF)")?;
            let v: Value =
                serde_json::from_slice(&raw).map_err(|e| format!("invalid py kernel JSON: {e}"))?;
            if v["id"].as_str() != Some(nonce.as_str()) {
                return Err("py kernel protocol desync (nonce mismatch)".into());
            }
            Ok(v)
        };
        tokio::select! {
            biased;
            _ = c.cancelled() => Err(("py cancelled by user".into(), false)),
            r = work => r.map_err(|e| (e, false)),
            () = watch_cap_limit(&cap_path, PY_CAP_MAX_BYTES) => Err(("py output exceeded 16 MiB limit".into(), true)),
            _ = wait_with_grace(started, timeout_secs(secs), grace, pid, |rst| {
                let cur = fs::metadata(&cap_path).map_or(prev_cap, |m| m.len());
                if rst || (cur > prev_cap && cur < PY_CAP_MAX_BYTES) { prev_cap = cur; GraceAction::Extend } else { GraceAction::Silent }
            }) => Err((format!("py timed out after {}s", started.elapsed().as_secs().max(secs)), false)),
        }
    };
    let (ok, hi, capped, py_sh, err) = match res {
        Ok(v) => (
            v["ok"] == true,
            v["has_images"] == true,
            v["capped"] == true,
            v["sh"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|x| {
                            Some((
                                x[0].as_str()?.to_owned(),
                                x[1].as_bool()?,
                                x[2].as_bool().unwrap_or(false),
                            ))
                        })
                        .collect()
                })
                .unwrap_or_default(),
            None,
        ),
        Err((m, hit)) => {
            pw.w.kill_now();
            (false, false, hit, Vec::new(), Some(m))
        }
    };
    let ok_lim = if caps.large_window {
        36 * 1024
    } else {
        6 * 1024
    };
    let fail_lim = if caps.large_window {
        40 * 1024
    } else {
        16 * 1024
    };
    let lim = (if ok { ok_lim } else { fail_lim }).min(caps.bash_output_bytes());
    let (mut output, tot, trunc, spill) = read_py_cap(&mut pw.cap_file, &dir, lim, ok, capped);
    if err.is_none() {
        *g = Some(pw);
    }
    let empty = output.trim().is_empty();
    if let Some(m) = err {
        let sep = if empty { "" } else { "\n" };
        output = format!("{m}\n{}{sep}[py kernel reset]", output.trim_end());
    } else if empty {
        let blank_reset = reset && code.trim().is_empty();
        output = if blank_reset {
            "[py kernel reset]"
        } else {
            "(no output)"
        }
        .into();
    }
    let mut o = ToolOutcome {
        ok,
        output,
        process_bytes: Some(tot),
        process_truncated: trunc,
        py_sh,
        spill_log: spill,
        ..Default::default()
    };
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
        let (good_py, bad_py, good_js, good_esm, bad_js) = (
            dir.join("ok.py"),
            sub.join("bad.py"),
            dir.join("ok.js"),
            sub.join("ok.mjs"),
            sub.join("bad.js"),
        );
        std::fs::write(&good_py, "def run(x: int) -> int:\n    return x + 1\n").unwrap();
        std::fs::write(&bad_py, "def run(:\n    pass\n").unwrap();
        std::fs::write(&good_js, "module.exports = { run: (a) => a.x };\n").unwrap();
        std::fs::write(&good_esm, "export const run = (a) => a.x;\n").unwrap();
        std::fs::write(&bad_js, "function ( {\n").unwrap();
        assert!(syntax_check(WorkerKind::Python, &good_py, "s1")
            .await
            .is_ok());
        let py_err = syntax_check(WorkerKind::Python, &bad_py, "s2")
            .await
            .unwrap_err();
        assert!(
            py_err.starts_with("SyntaxError:") && !py_err.contains("Traceback"),
            "py_err={py_err}"
        );
        assert!(syntax_check(WorkerKind::Node, &good_js, "s3").await.is_ok());
        assert!(syntax_check(WorkerKind::Node, &good_esm, "s3e")
            .await
            .is_ok());
        // Second ESM syntax check hits NODE_RUNNER synOk cache (skips 50ms spawnSync).
        let t0 = std::time::Instant::now();
        assert!(syntax_check(WorkerKind::Node, &good_esm, "s3e")
            .await
            .is_ok());
        assert!(
            t0.elapsed() < Duration::from_millis(40),
            "cached ESM syntax_check took {:?}",
            t0.elapsed()
        );
        let js_err = syntax_check(WorkerKind::Node, &bad_js, "s4")
            .await
            .unwrap_err();
        assert!(
            js_err.starts_with("SyntaxError:") && !js_err.contains("at "),
            "js_err={js_err}"
        );
        // Cross-subdir syntax_check shares ONE Python and ONE Node worker keyed on "/" for this runtime.
        let rt = tokio::runtime::Handle::current().id();
        #[cfg(unix)]
        {
            let pool = POOL.lock().unwrap();
            assert_eq!(
                pool.keys()
                    .filter(|k| k.4 == rt
                        && matches!(k.0, WorkerKind::Python)
                        && k.1 == Path::new("/"))
                    .count(),
                1
            );
            assert_eq!(
                pool.keys()
                    .filter(|k| k.4 == rt
                        && matches!(k.0, WorkerKind::Node)
                        && k.1 == Path::new("/"))
                    .count(),
                1
            );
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
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "child shutdown test failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn h1_shell_nonce_uuid_v4_and_crlf_framing_rejection() {
        let n1 = shell_nonce();
        let n2 = shell_nonce();
        assert_eq!(n1.len(), 32);
        assert_ne!(n1, n2);
        assert!(n1
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(n1.as_bytes()[12], b'4', "nonce must be UUIDv4: {n1}");
        assert!(
            matches!(n1.as_bytes()[16], b'8' | b'9' | b'a' | b'b'),
            "nonce must have RFC 4122 variant: {n1}"
        );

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
            let key = pool_key(WorkerKind::Shell, cwd, Some(Vec::new()), false);
            let op = Op::Shell(path.into(), stdin.into(), img.into());
            let err = run_guarded(key, to, &cancel, op, None)
                .await
                .err()
                .expect("CR/LF framing must fail");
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
        let r1 = call_py(
            &slot_a,
            ("x = math.factorial(5)\nPath('.').exists()", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(r1.ok && r1.output.trim() == "True", "r1={}", r1.output);
        let r2 = call_py(
            &slot_a,
            ("x + 1", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(r2.ok && r2.output.trim() == "121", "r2={}", r2.output);
        let r3 = call_py(
            &slot_a,
            ("_ * 2", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(r3.ok && r3.output.trim() == "242", "r3={}", r3.output);

        // 2. Compact tensor shape/dtype summary for >64 elems + 4 KiB repr cap.
        let rt = call_py(&slot_a, ("class FakeTensor:\n shape=(100, 100)\n dtype='float32'\n def numel(self): return 10000\nFakeTensor()", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(
            rt.ok && rt.output.trim() == "FakeTensor(shape=(100, 100), dtype=float32)",
            "rt={}",
            rt.output
        );
        let rcap = call_py(
            &slot_a,
            ("'z' * 5000", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            rcap.ok && rcap.output.trim().ends_with("...") && rcap.output.len() <= 4100,
            "rcap len={}",
            rcap.output.len()
        );

        // 3. Per-session isolation: slot_b does NOT share variables with slot_a!
        let iso = call_py(
            &slot_b,
            ("x", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            !iso.ok && iso.output.contains("NameError"),
            "slots must be isolated: {}",
            iso.output
        );

        // 4. Native fd 1 & 2 / subprocess stdout+stderr capture without NDJSON corruption.
        let rfd = call_py(&slot_a, ("os.write(1, b'raw_fd1\\n')\nos.write(2, b'raw_fd2\\n')\nsubprocess.run(['/bin/sh', '-c', 'echo sub_out; echo sub_err >&2'], check=True)\n'ok_after_fd'", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(
            rfd.ok
                && rfd.output.contains("raw_fd1")
                && rfd.output.contains("raw_fd2")
                && rfd.output.contains("sub_out")
                && rfd.output.contains("sub_err")
                && rfd.output.contains("'ok_after_fd'"),
            "rfd={}",
            rfd.output
        );

        // 5. Workspace hot-reload after edit (ignores site-packages!).
        fs::write(root.join("hotmod.py"), "VAL = 1\n").unwrap();
        let sp_dir = root.join("site-packages");
        fs::create_dir_all(&sp_dir).unwrap();
        fs::write(sp_dir.join("spmod.py"), "SP = 1\n").unwrap();
        let h1 = call_py(&slot_a, ("import hotmod\nsys.path.insert(0, str(Path('site-packages').resolve()))\nimport spmod\n(hotmod.VAL, spmod.SP)", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(h1.ok && h1.output.contains("(1, 1)"), "h1={}", h1.output);
        fs::write(root.join("hotmod.py"), "VAL = 99999\n").unwrap();
        fs::write(sp_dir.join("spmod.py"), "SP = 88888\n").unwrap();
        let h2 = call_py(
            &slot_a,
            ("import hotmod, spmod\n(hotmod.VAL, spmod.SP)", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            h2.ok
                && h2.output.contains("[py: reloaded hotmod]")
                && h2.output.contains("(99999, 1)"),
            "h2={}",
            h2.output
        );

        // 6. reset() helper and reset: true restore namespace & cwd.
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let _ = call_py(
            &slot_a,
            ("os.chdir('sub'); temp_v = 7; reset()", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let rr = call_py(&slot_a, ("('temp_v' in globals(), os.path.realpath(os.getcwd()) == os.path.realpath(str(Path('.'))))", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(
            rr.ok && rr.output.contains("(False, True)"),
            "rr={}",
            rr.output
        );
        let r_arg = call_py(
            &slot_a,
            ("", true, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_arg.ok && r_arg.output.contains("[py kernel reset]"),
            "r_arg={}",
            r_arg.output
        );

        // 7. Large output spills to data/cmd-logs/py-*.log.
        let big = call_py(
            &slot_a,
            ("print('L' * 9000)", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            big.ok
                && big.process_truncated
                && big
                    .spill_log
                    .as_ref()
                    .is_some_and(|p| p.exists()
                        && p.file_name().unwrap().to_str().unwrap().starts_with("py-")),
            "big={}",
            big.output
        );

        // 8. OPENMAX_IMAGE_DIR attaches valid PNG when caps.images = true.
        let img_caps = OutputCaps {
            images: true,
            ..caps
        };
        let png_py = "import base64\nopen(os.path.join(os.environ['OPENMAX_IMAGE_DIR'], 'p.png'), 'wb').write(base64.b64decode('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII='))\nprint('img_done')";
        let rimg = call_py(
            &slot_a,
            (png_py, false, 30),
            (&data, &root),
            img_caps,
            cancel.clone(),
        )
        .await;
        assert!(
            rimg.ok && rimg.images.len() == 1 && rimg.output.contains("img_done"),
            "rimg={}",
            rimg.output
        );

        // 9. Timeout kills PGID, captures partial output, resets kernel, and cleanly auto-respawns!
        let _ = call_py(
            &slot_a,
            ("surv = 123", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let rto = call_py(
            &slot_a,
            (
                "import time\nprint('BEFORE_TIMEOUT', flush=True)\ntime.sleep(10)",
                false,
                1,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            !rto.ok
                && rto.output.contains("BEFORE_TIMEOUT")
                && rto.output.contains("[py kernel reset]"),
            "rto={}",
            rto.output
        );
        let resp = call_py(
            &slot_a,
            ("('surv' in globals(), 2 + 2)", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            resp.ok && resp.output.contains("(False, 4)"),
            "respawn failed: {}",
            resp.output
        );

        // 10. Drop kills worker PGID cleanly.
        #[cfg(unix)]
        let pid_b = slot_b.lock().await.as_ref().and_then(|w| w.w.pid).unwrap();
        drop(slot_a);
        drop(slot_b);
        #[cfg(unix)]
        {
            tokio::time::sleep(Duration::from_millis(80)).await;
            assert_ne!(
                unsafe { libc::kill(-(pid_b as libc::pid_t), 0) },
                0,
                "dropped PyReplWorker PGID must be killed"
            );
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
        let flood = call_py(
            &slot,
            ("while True: print('A' * 1_000_000)", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            !flood.ok && flood.output.contains("16 MiB"),
            "flood={}",
            flood.output
        );
        let spill = flood
            .spill_log
            .as_ref()
            .expect("flood must spill bounded log");
        let spill_len = fs::metadata(spill).unwrap().len();
        assert!(
            spill_len <= PY_CAP_MAX_BYTES + 64,
            "spill exceeded 16 MiB cap: {spill_len}"
        );
        // Kernel survives cleanly with empty stdout buffer on the next cell!
        let after_flood = call_py(
            &slot,
            ("print('clean_after_flood'); 42", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            after_flood.ok && after_flood.output.trim() == "clean_after_flood\n42",
            "after_flood={:?}",
            after_flood.output
        );

        // 2. High #5a & #5c: sys.stdout.close() + sys.stderr.close() + os.fork() isolation!
        let r_close = call_py(
            &slot,
            ("sys.stdout.close()\nsys.stderr.close()", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_close.ok,
            "closing sys.stdout/stderr must not crash REPL: {}",
            r_close.output
        );
        let r_after_close = call_py(
            &slot,
            ("print('alive_after_close')", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_after_close.ok && r_after_close.output.trim() == "alive_after_close",
            "r_after_close={:?}",
            r_after_close.output
        );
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
                assert_eq!(
                    unsafe { libc::fstat(pw.w.stdin.as_raw_fd(), &mut st_in) },
                    0
                );
                assert_eq!(
                    unsafe { libc::fstat(pw.w.stdout.get_ref().as_raw_fd(), &mut st_out) },
                    0
                );
                let ctrl_inos = [st_in.st_ino, st_out.st_ino];
                let mut found = Vec::new();
                for ent in fs::read_dir(format!("/proc/{cpid}/fd")).unwrap().flatten() {
                    if let (Ok(fd), Ok(m)) = (
                        ent.file_name().to_string_lossy().parse::<i32>(),
                        fs::metadata(ent.path()),
                    ) {
                        if ctrl_inos.contains(&m.ino()) {
                            found.push(fd);
                        }
                    }
                }
                assert_eq!(
                    found.len(),
                    2,
                    "expected 2 control pipe FDs in child, got {found:?}"
                );
                assert!(
                    found.iter().all(|&fd| fd >= 64),
                    "control pipe FDs must be >= 64, got {found:?}"
                );
            }

            let r_fork = call_py(
                &slot,
                (
                    "pid = os.fork()\nif pid == 0:\n os._exit(0)\nos.waitpid(pid, 0)\n'fork_ok'",
                    false,
                    15,
                ),
                (&data, &root),
                caps,
                cancel.clone(),
            )
            .await;
            assert!(
                r_fork.ok && r_fork.output.contains("fork_ok"),
                "r_fork={}",
                r_fork.output
            );

            // Forked child sleeps 5s while parent exits immediately -> if child inherited pfd, read_line would hang 5s!
            let t_eof = std::time::Instant::now();
            let r_crash = call_py(&slot, (
                "import time\npid = os.fork()\nif pid == 0:\n time.sleep(5)\n os._exit(0)\nos._exit(1)",
                false, 15
            ), (&data, &root), caps, cancel.clone()).await;
            assert!(
                !r_crash.ok
                    && r_crash.output.contains("EOF")
                    && t_eof.elapsed() < Duration::from_secs(2),
                "forked child held pfd open! elapsed={:?} out={}",
                t_eof.elapsed(),
                r_crash.output
            );
        }

        // 2b. High #5b: Protocol nonce mismatch kills kernel and reports protocol desync!
        {
            let desync_slot: PySlot = tokio::sync::Mutex::new(None);
            let cap_path = data
                .join("cmd-logs")
                .join(format!(".openmax-py-desync-{}.tmp", uuid::Uuid::new_v4()));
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
            #[cfg(target_os = "linux")]
            let tag = None;
            #[cfg(not(target_os = "linux"))]
            let tag = ();
            *desync_slot.lock().await = Some(PyReplWorker {
                w: Worker {
                    child: ch,
                    pid,
                    tag,
                    stdin,
                    stdout,
                    next_id: 1,
                    image_dir: None,
                    sh_in: None,
                },
                cap_path,
                cap_file,
            });
            let r_desync = call_py(
                &desync_slot,
                ("1+1", false, 5),
                (&data, &root),
                caps,
                cancel.clone(),
            )
            .await;
            assert!(
                !r_desync.ok
                    && r_desync.output.contains("protocol desync")
                    && desync_slot.lock().await.is_none(),
                "nonce mismatch must report protocol desync & reset kernel: {}",
                r_desync.output
            );
        }

        // 3. High #5d: start_new_session=True orphan is killed on timeout/Drop on Linux!
        #[cfg(target_os = "linux")]
        {
            let pf = dir.join("escaped.pid");
            let code = format!(
                "import time\np = subprocess.Popen(['sleep', '60'], start_new_session=True)\nopen({:?}, 'w').write(str(p.pid))\ntime.sleep(30)",
                pf.to_str().unwrap()
            );
            let r_esc = call_py(
                &slot,
                (&code, false, 1),
                (&data, &root),
                caps,
                cancel.clone(),
            )
            .await;
            assert!(
                !r_esc.ok && r_esc.output.contains("[py kernel reset]"),
                "r_esc={}",
                r_esc.output
            );
            let epid: libc::pid_t = fs::read_to_string(&pf).unwrap().trim().parse().unwrap();
            let end = tokio::time::Instant::now() + Duration::from_secs(2);
            while unsafe { libc::kill(epid, 0) == 0 } && tokio::time::Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_ne!(
                unsafe { libc::kill(epid, 0) },
                0,
                "start_new_session=True orphan PID {epid} leaked!"
            );
        }

        // 4. Medium #13 + CE-10C: submodule parent eviction + ns auto-refresh + same-size same-mtime inode reload + _reset!
        let pkg = root.join("mypkg");
        fs::create_dir_all(&pkg).unwrap();
        fs::write(pkg.join("__init__.py"), "from .sub import V\n").unwrap();
        fs::write(pkg.join("sub.py"), "V = 111\n").unwrap();
        let p1 = call_py(
            &slot,
            (
                "import mypkg\nimport mypkg.sub\n(mypkg.V, mypkg.sub.V)",
                false,
                15,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            p1.ok && p1.output.contains("(111, 111)"),
            "p1={}",
            p1.output
        );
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
                libc::timespec {
                    tv_sec: secs.as_secs() as _,
                    tv_nsec: secs.subsec_nanos() as _,
                },
                libc::timespec {
                    tv_sec: secs.as_secs() as _,
                    tv_nsec: secs.subsec_nanos() as _,
                },
            ];
            let cp = std::ffi::CString::new(tmp_p.as_os_str().as_bytes()).unwrap();
            unsafe { libc::utimensat(libc::AT_FDCWD, cp.as_ptr(), ts.as_ptr(), 0) };
        }
        fs::rename(&tmp_p, &sub_p).unwrap();
        // NOTE: NO `import` statement in next cell — ns['mypkg'] and mypkg.sub MUST refresh automatically!
        let p2 = call_py(
            &slot,
            ("(mypkg.V, mypkg.sub.V)", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            p2.ok && p2.output.contains("[py: reloaded") && p2.output.contains("(222, 222)"),
            "p2={}",
            p2.output
        );
        // _reset() evicts workspace modules from sys.modules and restores sys.path!
        let _ = call_py(
            &slot,
            ("sys.path.insert(0, '/tmp/omx-extra-path')", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let p_rst = call_py(
            &slot,
            (
                "('mypkg' in sys.modules, '/tmp/omx-extra-path' in sys.path)",
                true,
                15,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            p_rst.ok && p_rst.output.contains("(False, False)"),
            "p_rst={}",
            p_rst.output
        );

        // 5. Low #15: Output capped by caps.bash_output_bytes() + distilled via distill_process_text!
        let tight = OutputCaps {
            command_bytes: 2048,
            explicit_output_bytes: None,
            ..caps
        };
        let r_cap = call_py(
            &slot,
            ("print('X' * 5000)", false, 15),
            (&data, &root),
            tight,
            cancel.clone(),
        )
        .await;
        assert!(
            r_cap.ok && r_cap.process_truncated && r_cap.output.len() <= 2400,
            "r_cap len={}",
            r_cap.output.len()
        );
        let r_dist = call_py(&slot, ("for i in range(120): print(f'tests/test_{i}.py::test_ok PASSED')\nprint('SUMMARY: 120 passed')", false, 15), (&data, &root), caps, cancel.clone()).await;
        assert!(
            r_dist.ok
                && r_dist.output.contains("passing/build lines collapsed")
                && r_dist.output.contains("SUMMARY: 120 passed"),
            "r_dist={}",
            r_dist.output
        );

        // 6. Future-drop safety: aborting call_py mid-flight kills worker and next call_py has ZERO desync!
        let slot_arc = Arc::new(tokio::sync::Mutex::new(None));
        let _ = call_py(
            &slot_arc,
            ("z = 99", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let sa = slot_arc.clone();
        let (da, ra, ca) = (data.clone(), root.clone(), cancel.clone());
        let jh = tokio::spawn(async move {
            call_py(
                &sa,
                (
                    "import time; time.sleep(0.3); print('LATE_STALE_REPLY')",
                    false,
                    15,
                ),
                (&da, &ra),
                caps,
                ca,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(80)).await;
        jh.abort();
        let _ = jh.await;
        let next = call_py(
            &slot_arc,
            ("('z' in globals(), 'fresh_ok')", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            next.ok
                && next.output.contains("(False, 'fresh_ok')")
                && !next.output.contains("LATE_STALE_REPLY"),
            "next={}",
            next.output
        );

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
            assert!(
                r_grace.ok && r_grace.output.contains("grace_done"),
                "r_grace={}",
                r_grace.output
            );
        }

        // 8. HFT capture reuse: warm calls reuse the exact same capture file path!
        let p_before = slot.lock().await.as_ref().unwrap().cap_path.clone();
        let _ = call_py(
            &slot,
            ("1 + 1", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let p_after = slot.lock().await.as_ref().unwrap().cap_path.clone();
        assert_eq!(
            p_before, p_after,
            "warm py calls must reuse the same per-worker capture file"
        );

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
        fs::write(
            &t_bridge,
            "def run(args: dict):\n    return f\"got:{args.get('a')}:{args.get('b')}\"\n",
        )
        .unwrap();
        let r_br = call_tool(
            WorkerKind::Python,
            "bridge",
            &t_bridge,
            "b1",
            &json!({"a": 1, "b": "hi"}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(r_br.ok && r_br.output == "got:1:hi", "r_br={}", r_br.output);
        let t_inp = root.join("inp_tool.py");
        fs::write(&t_inp, "def run(input: str):\n    return input.upper()\n").unwrap();
        let r_inp = call_tool(
            WorkerKind::Python,
            "inp",
            &t_inp,
            "b2",
            &json!({"input": "hello"}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            r_inp.ok && r_inp.output == "HELLO",
            "r_inp={}",
            r_inp.output
        );

        // 2. Workspace helper module hot-reload in PY_RUNNER!
        let helper = root.join("my_helper.py");
        let t_help = root.join("uses_helper.py");
        fs::write(&helper, "FACTOR = 10\n").unwrap();
        fs::write(
            &t_help,
            "import my_helper\ndef run(x: int):\n    return x * my_helper.FACTOR\n",
        )
        .unwrap();
        let h1 = call_tool(
            WorkerKind::Python,
            "uh",
            &t_help,
            "h1",
            &json!({"x": 3}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(h1.ok && h1.output == "30", "h1={}", h1.output);
        fs::write(&helper, "FACTOR = 100\n").unwrap();
        let h2 = call_tool(
            WorkerKind::Python,
            "uh",
            &t_help,
            "h1",
            &json!({"x": 3}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            h2.ok && h2.output == "300",
            "helper hot-reload failed: h2={}",
            h2.output
        );

        // 3. Close silent fail-open on hook dict/tuple returns in BOTH PY_RUNNER & NODE_RUNNER!
        let py_hk = root.join("py_hook.py");
        fs::write(&py_hk, "def check(ev):\n m = ev['mode']\n if m == 'tuple': return (False, 'py tuple block')\n if m == 'allow_f': return {'allow': False, 'reason': 'py allow false'}\n if m == 'ok_f': return {'ok': False, 'message': 'py ok false'}\n if m == 'block_t': return {'block': True, 'reason': 'py block true'}\n if m == 'dec_deny': return {'decision': 'deny', 'reason': 'py dec deny'}\n return {'allow': True}\n").unwrap();
        for (mode, want) in [
            ("tuple", "py tuple block"),
            ("allow_f", "py allow false"),
            ("ok_f", "py ok false"),
            ("block_t", "py block true"),
            ("dec_deny", "py dec deny"),
        ] {
            let (rc, so, _) = call_hook(
                WorkerKind::Python,
                &py_hk,
                "hk1",
                &json!({"mode": mode}),
                &root,
                Duration::from_secs(10),
                &cancel,
                None,
                None,
                true,
            )
            .await
            .unwrap();
            assert_eq!(rc, 1, "py hook {mode} must block");
            assert!(so.contains(want), "py hook {mode} missing reason: {so}");
        }
        let (rc_ok, _, _) = call_hook(
            WorkerKind::Python,
            &py_hk,
            "hk1",
            &json!({"mode": "ok"}),
            &root,
            Duration::from_secs(10),
            &cancel,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(rc_ok, 0);

        let js_hk = root.join("js_hook.mjs");
        fs::write(&js_hk, "export default function(ev) {\n const m = ev.mode;\n if (m === 'arr') return [false, 'js arr block'];\n if (m === 'allow_f') return { allow: false, reason: 'js allow false' };\n if (m === 'ok_f') return { ok: false, message: 'js ok false' };\n if (m === 'block_t') return { block: true, reason: 'js block true' };\n if (m === 'dec_block') return { decision: 'block', reason: 'js dec block' };\n return { allow: true };\n}\n").unwrap();
        for (mode, want) in [
            ("arr", "js arr block"),
            ("allow_f", "js allow false"),
            ("ok_f", "js ok false"),
            ("block_t", "js block true"),
            ("dec_block", "js dec block"),
        ] {
            let (rc, so, _) = call_hook(
                WorkerKind::Node,
                &js_hk,
                "jhk1",
                &json!({"mode": mode}),
                &root,
                Duration::from_secs(10),
                &cancel,
                None,
                None,
                true,
            )
            .await
            .unwrap();
            assert_eq!(rc, 1, "js hook {mode} must block");
            assert!(so.contains(want), "js hook {mode} missing reason: {so}");
        }
        let (jrc_ok, _, _) = call_hook(
            WorkerKind::Node,
            &js_hk,
            "jhk1",
            &json!({"mode": "ok"}),
            &root,
            Duration::from_secs(10),
            &cancel,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(jrc_ok, 0);

        // 4. Node export default fn for tool!
        let js_def = root.join("def_tool.mjs");
        fs::write(&js_def, "export default (args) => `def:${args.v * 2}`;\n").unwrap();
        let r_jdef = call_tool(
            WorkerKind::Node,
            "jdef",
            &js_def,
            "jd1",
            &json!({"v": 21}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            r_jdef.ok && r_jdef.output == "def:42",
            "r_jdef={}",
            r_jdef.output
        );

        // 5. CE-10A: SH_RUNNER per-call capture file prevents backgrounded child from leaking into next call!
        #[cfg(unix)]
        {
            let sh_bg = root.join("leak.sh");
            let sh_ok = root.join("clean.sh");
            fs::write(
                &sh_bg,
                "(sleep 0.08; echo LEAKED_BG_BYTES) &\necho call_one\n",
            )
            .unwrap();
            fs::write(&sh_ok, "sleep 0.15\necho call_two\n").unwrap();
            let s1 = call_tool(
                WorkerKind::Shell,
                "s1",
                &sh_bg,
                "s1",
                &json!({}),
                &[],
                &data,
                &root,
                15,
                caps,
                cancel.clone(),
                None,
                None,
            )
            .await
            .unwrap();
            assert!(s1.ok && s1.output.contains("call_one"), "s1={}", s1.output);
            let s2 = call_tool(
                WorkerKind::Shell,
                "s2",
                &sh_ok,
                "s2",
                &json!({}),
                &[],
                &data,
                &root,
                15,
                caps,
                cancel.clone(),
                None,
                None,
            )
            .await
            .unwrap();
            assert!(
                s2.ok && s2.output.trim() == "call_two" && !s2.output.contains("LEAKED_BG_BYTES"),
                "CE-10A leak: s2={:?}",
                s2.output
            );

            // WorkerKind::Bash supports bashisms (arrays, [[ ]], <<< stdin).
            let bash_t = root.join("bashism.bash");
            fs::write(&bash_t, "IFS= read -r line\narr=(alpha beta)\nif [[ \"$line\" == *hello* ]]; then echo \"${arr[1]}:$line\"; fi\n").unwrap();
            let b1 = call_tool(
                WorkerKind::Bash,
                "bt",
                &bash_t,
                "bt1",
                &json!({"msg": "hello"}),
                &[],
                &data,
                &root,
                15,
                caps,
                cancel.clone(),
                None,
                None,
            )
            .await
            .unwrap();
            assert!(
                b1.ok && b1.output.contains("beta:") && b1.output.contains("hello"),
                "b1={}",
                b1.output
            );
        }

        // 6. CE-10D: Stale pooled worker dying with EOF respawns once cleanly instead of failing!
        let ok_py = root.join("ok_respawn.py");
        fs::write(
            &ok_py,
            "import os\ndef run(): return f'pid:{os.getpid()}'\n",
        )
        .unwrap();
        let w1 = call_tool(
            WorkerKind::Python,
            "ok_r",
            &ok_py,
            "r1",
            &json!({}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(w1.ok && w1.output.starts_with("pid:"), "w1={}", w1.output);
        // Replace pooled worker with one that exits immediately when reading stdin (EOF before reply, still alive at try_wait!).
        // Call 2 must report EOF cleanly (never silently re-running side effects) and kill the dead worker;
        // Call 3 must transparently spawn a healthy fresh worker.
        {
            let key = pool_key(WorkerKind::Python, &root, Some(Vec::new()), false);
            let mut pool = lock(&POOL);
            let list = pool.entry(key).or_default();
            list.clear();
            let mut c = Command::new("python3");
            c.args(["-u", "-c", "import sys; sys.stdin.readline(); sys.exit(0)"])
                .current_dir(&root)
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            let mut ch = c.spawn().unwrap();
            let pid = ch.id();
            let stdin = ch.stdin.take().unwrap();
            let stdout = BufReader::new(ch.stdout.take().unwrap());
            #[cfg(target_os = "linux")]
            let tag = None;
            #[cfg(not(target_os = "linux"))]
            let tag = ();
            list.push(Worker {
                child: ch,
                pid,
                tag,
                stdin,
                stdout,
                next_id: 1,
                image_dir: None,
                sh_in: None,
            });
        }
        let w2 = call_tool(
            WorkerKind::Python,
            "ok_r",
            &ok_py,
            "r1",
            &json!({}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            !w2.ok && w2.output.contains("EOF"),
            "mid-call EOF must fail closed without double execution: w2={}",
            w2.output
        );
        let w3 = call_tool(
            WorkerKind::Python,
            "ok_r",
            &ok_py,
            "r2",
            &json!({}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            w3.ok && w3.output.starts_with("pid:"),
            "CE-10D post-EOF fresh worker spawn must succeed: w3={}",
            w3.output
        );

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
        assert!(
            w20.ok && w20.output.trim() == "'disk_ok'",
            "20 MiB disk write failed: {}",
            w20.output
        );
        assert_eq!(fs::metadata(&big_file).unwrap().len(), 20 * 1024 * 1024);
        let _ = fs::remove_file(&big_file);

        // #6 Part A2: Printing 30 MiB to stdout caps cleanly at <=16 MiB with truncation notice, zero DoS, kernel survives!
        let p30 = call_py(
            &slot,
            ("for _ in range(30): print('A' * 1_000_000)", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            !p30.ok && p30.output.contains("16 MiB"),
            "30 MiB print must cap cleanly: {}",
            p30.output
        );
        let sp30 = p30
            .spill_log
            .as_ref()
            .expect("30 MiB print must spill bounded log");
        assert!(fs::metadata(sp30).unwrap().len() <= PY_CAP_MAX_BYTES + 64);
        let warm_after = call_py(
            &slot,
            ("123 + 456", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            warm_after.ok && warm_after.output.trim() == "579",
            "kernel must survive stdout cap: {}",
            warm_after.output
        );

        // #7: reprlib OOM guard on bytes(100_000_000) & broken .shape/.dtype returns cleanly in <50ms!
        let _ = call_py(
            &slot,
            ("_big_b = bytes(100_000_000)", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let t_repr = std::time::Instant::now();
        let r_big = call_py(
            &slot,
            ("_big_b", false, 15),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        let dt_repr = t_repr.elapsed();
        assert!(
            r_big.ok && r_big.output.len() <= 4200 && r_big.output.trim().ends_with("..."),
            "r_big={}",
            r_big.output
        );
        assert!(
            dt_repr < Duration::from_millis(50),
            "bytes(100M) repr took too long: {dt_repr:?}"
        );
        let r_bad_shape = call_py(
            &slot,
            ("class BrokenShape:\n @property\n def shape(self): raise RuntimeError('bad shape')\n @property\n def dtype(self): raise RuntimeError('bad dtype')\n def __repr__(self): return 'BrokenShapeOk()'\nBrokenShape()", false, 15),
            (&data, &root), caps, cancel.clone(),
        ).await;
        assert!(
            r_bad_shape.ok && r_bad_shape.output.trim() == "BrokenShapeOk()",
            "r_bad_shape={}",
            r_bad_shape.output
        );
        let r_bad_shape2 = call_py(
            &slot,
            ("class NonIterShape:\n shape = 42\n dtype = 'f32'\n size = 999\n def __repr__(self): return 'NonIterShapeOk()'\nNonIterShape()", false, 15),
            (&data, &root), caps, cancel.clone(),
        ).await;
        assert!(
            r_bad_shape2.ok && r_bad_shape2.output.trim() == "NonIterShapeOk()",
            "r_bad_shape2={}",
            r_bad_shape2.output
        );

        // #6 Part A3: Raw fd / subprocess flood (bypassing sys.stdout) capped by Rust watcher + kernel reset!
        #[cfg(unix)]
        {
            let t_sub = std::time::Instant::now();
            let r_sub = call_py(
                &slot,
                ("subprocess.run(['yes'])", false, 15),
                (&data, &root),
                caps,
                cancel.clone(),
            )
            .await;
            assert!(
                !r_sub.ok
                    && r_sub.output.contains("16 MiB")
                    && t_sub.elapsed() < Duration::from_secs(5),
                "subprocess yes must be capped quickly: elapsed={:?} out={}",
                t_sub.elapsed(),
                r_sub.output
            );
            if let Some(sp) = r_sub.spill_log.as_ref() {
                assert!(fs::metadata(sp).unwrap().len() <= PY_CAP_MAX_BYTES + 64);
            }
            let r_rec = call_py(
                &slot,
                ("'recovered'", false, 15),
                (&data, &root),
                caps,
                cancel.clone(),
            )
            .await;
            assert!(
                r_rec.ok && r_rec.output.trim() == "'recovered'",
                "r_rec={}",
                r_rec.output
            );
        }

        // #6 Part B: Warm SH_RUNNER & BASH_RUNNER runaway `yes` killed quickly at <=4 MiB cap without filling /dev/shm!
        #[cfg(unix)]
        {
            let sh_yes = root.join("flood.sh");
            fs::write(&sh_yes, "yes AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n").unwrap();
            for (kind, name) in [
                (WorkerKind::Shell, "sh_yes"),
                (WorkerKind::Bash, "bash_yes"),
            ] {
                let t0 = std::time::Instant::now();
                let r = call_tool(
                    kind,
                    name,
                    &sh_yes,
                    "y1",
                    &json!({}),
                    &[],
                    &data,
                    &root,
                    15,
                    caps,
                    cancel.clone(),
                    None,
                    None,
                )
                .await
                .unwrap();
                assert!(
                    !r.ok && r.output.contains("4 MiB") && t0.elapsed() < Duration::from_secs(5),
                    "{name} must abort on 4 MiB cap quickly: elapsed={:?} out={}",
                    t0.elapsed(),
                    r.output
                );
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
            while (!pf.exists()
                || fs::read_to_string(&pf)
                    .unwrap_or_default()
                    .trim()
                    .is_empty())
                && tokio::time::Instant::now() < wait_dl
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let orphan_pid: libc::pid_t = fs::read_to_string(&pf).unwrap().trim().parse().unwrap();
            assert_eq!(
                unsafe { libc::kill(orphan_pid, 0) },
                0,
                "detached child should be alive before pool pop"
            );
            // Give the parent worker a brief moment to become zombie so `try_wait()` returns `Ok(Some(_))`.
            tokio::time::sleep(Duration::from_millis(50)).await;
            let tag: WorkerTag = Some((tag_key, None));
            let key = pool_key(WorkerKind::Python, &root, Some(Vec::new()), false);
            if let Some(p) = pid {
                lock(&PGIDS).push((p, tag.clone()));
            }
            lock(&POOL).entry(key).or_default().push(Worker {
                child: ch,
                pid,
                tag,
                stdin,
                stdout,
                next_id: 1,
                image_dir: None,
                sh_in: None,
            });

            let ok_py = root.join("pop_trigger.py");
            fs::write(&ok_py, "def run(): return 'ok'\n").unwrap();
            let r = call_tool(
                WorkerKind::Python,
                "pop_t",
                &ok_py,
                "pt1",
                &json!({}),
                &[],
                &data,
                &root,
                15,
                caps,
                cancel.clone(),
                None,
                None,
            )
            .await
            .unwrap();
            assert!(r.ok && r.output == "ok", "r={}", r.output);
            let kill_dl = tokio::time::Instant::now() + Duration::from_secs(2);
            while unsafe { libc::kill(orphan_pid, 0) == 0 } && tokio::time::Instant::now() < kill_dl
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_ne!(unsafe { libc::kill(orphan_pid, 0) }, 0, "#17a: detached child PID {orphan_pid} must be killed when exited pooled worker is reaped!");
        }

        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn resolve_py_repl_bin_discovers_venv_conda_and_verifies_python3() {
        use std::os::unix::fs::PermissionsExt;
        let mk_exec = |p: &Path, body: &str| {
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
            fs::set_permissions(p, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let dir = env::temp_dir().join(format!("omx-py-resolve-{}", uuid::Uuid::new_v4()));
        let root = dir.join("proj");
        fs::create_dir_all(&root).unwrap();

        // 1. Nothing anywhere -> None (produces clean "py unavailable ... use bash instead." error)
        assert_eq!(
            resolve_py_repl_bin_in(&root, None, None, None, &[], &[]),
            None
        );

        // 2. Python 2 bare `python` on PATH is rejected, Python 3 bare `python` is accepted
        let p2_dir = dir.join("p2");
        mk_exec(&p2_dir.join("python"), "#!/bin/sh\necho 'Python 2.7.18'\n");
        let p3_dir = dir.join("p3");
        mk_exec(&p3_dir.join("python"), "#!/bin/sh\necho 'Python 3.12.1'\n");
        assert_eq!(
            resolve_py_repl_bin_in(&root, None, None, Some(p2_dir.as_os_str()), &[], &[]),
            None
        );
        let joined = env::join_paths([&p2_dir, &p3_dir]).unwrap();
        assert_eq!(
            resolve_py_repl_bin_in(&root, None, None, Some(joined.as_os_str()), &[], &[]),
            Some(p3_dir.join("python"))
        );

        // 3. Container env prefix (/opt/conda-like) discovered even without PATH
        let conda_prefix = dir.join("opt-conda");
        mk_exec(&conda_prefix.join("bin/python"), "#!/bin/sh\n");
        let cp = conda_prefix.to_string_lossy().to_string();
        assert_eq!(
            resolve_py_repl_bin_in(&root, None, None, None, &[cp.as_str()], &[]),
            Some(conda_prefix.join("bin/python"))
        );

        // 4. CONDA_PREFIX takes precedence over PATH python3
        let env_conda = dir.join("active-conda");
        mk_exec(&env_conda.join("bin/python3"), "#!/bin/sh\n");
        let path_p3 = dir.join("usr-bin");
        mk_exec(&path_p3.join("python3"), "#!/bin/sh\n");
        assert_eq!(
            resolve_py_repl_bin_in(
                &root,
                None,
                Some(env_conda.as_os_str()),
                Some(path_p3.as_os_str()),
                &[],
                &[],
            ),
            Some(env_conda.join("bin/python3"))
        );

        // 5. Project .venv/bin/python3 beats CONDA_PREFIX
        mk_exec(&root.join(".venv/bin/python3"), "#!/bin/sh\n");
        assert_eq!(
            resolve_py_repl_bin_in(
                &root,
                None,
                Some(env_conda.as_os_str()),
                Some(path_p3.as_os_str()),
                &[],
                &[],
            ),
            Some(root.join(".venv/bin/python3"))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pooled_worker_crash_never_retries_side_effects_twice() {
        let dir = env::temp_dir().join(format!("omx-no-double-exec-{}", uuid::Uuid::new_v4()));
        let (root, data) = (dir.join("proj"), dir.join("data"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        let script = root.join("once.py");
        let counter = root.join("calls.log");
        fs::write(
            &script,
            format!(
                "import os\ndef run(crash: bool = False) -> str:\n    with open({:?}, 'a') as f:\n        f.write('x\\n')\n    if crash:\n        os._exit(1)\n    return 'ok'\n",
                counter.to_string_lossy()
            ),
        )
        .unwrap();
        let caps = OutputCaps::default();
        let cancel = Arc::new(CancelToken::default());
        // Warm the pooled worker first so the second call hits `!fresh`.
        let r1 = call_tool(
            WorkerKind::Python,
            "once",
            &script,
            "c1",
            &json!({"crash": false}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel.clone(),
            None,
            None,
        )
        .await
        .unwrap();
        assert!(r1.ok && r1.output == "ok");
        // Second call executes a side effect then crashes with EOF: must NOT retry!
        let r2 = call_tool(
            WorkerKind::Python,
            "once",
            &script,
            "c2",
            &json!({"crash": true}),
            &[],
            &data,
            &root,
            15,
            caps,
            cancel,
            None,
            None,
        )
        .await
        .unwrap();
        assert!(
            !r2.ok && r2.output.contains("EOF"),
            "r2={}:{}",
            r2.ok,
            r2.output
        );
        let lines = fs::read_to_string(&counter).unwrap().lines().count();
        assert_eq!(
            lines, 2,
            "expected 1 warm call + 1 crashing call (never retried)"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v19_b1_py_large_window_24k_inline_and_small_window_6k_cap() {
        let dir = std::env::temp_dir().join(format!("omx-v19-py-{}", uuid::Uuid::new_v4()));
        let (root, data) = (dir.join("root"), dir.join("data"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        let slot: PySlot = tokio::sync::Mutex::new(None);
        let cancel = Arc::new(CancelToken::default());
        let lw = OutputCaps::from_settings(&crate::config::Settings::default(), Some(200_000));
        let sw = OutputCaps::default();
        assert!(lw.large_window && !sw.large_window);

        // Large-window exit-0 ~20 KiB returns completely inline without spill.
        let ok_20k = call_py(
            &slot,
            (
                "for i in range(400): print(f'py20_{i:04}_' + 'a'*40)",
                false,
                30,
            ),
            (&data, &root),
            lw,
            cancel.clone(),
        )
        .await;
        assert!(
            ok_20k.ok
                && !ok_20k.process_truncated
                && ok_20k.spill_log.is_none()
                && ok_20k.output.len() >= 20_000
                && ok_20k.output.contains("py20_0000_")
                && ok_20k.output.contains("py20_0399_"),
            "large-window 20KiB py ok must stay inline: len={} trunc={}",
            ok_20k.output.len(),
            ok_20k.process_truncated
        );

        // Large-window exit-0 ~30 KiB stays inline (cap raised to 36 KiB, clamped by bash_output_bytes()).
        let ok_30k = call_py(
            &slot,
            (
                "for i in range(600): print(f'py30_{i:04}_' + 'b'*40)",
                false,
                30,
            ),
            (&data, &root),
            lw,
            cancel.clone(),
        )
        .await;
        assert!(
            ok_30k.ok
                && !ok_30k.process_truncated
                && ok_30k.spill_log.is_none()
                && ok_30k.output.len() >= 30_000,
            "large-window 30KiB py ok must stay inline: len={} trunc={}",
            ok_30k.output.len(),
            ok_30k.process_truncated
        );

        // Large-window exit-0 ~44 KiB (> 36 KiB) spills AND keeps ~min(36 KiB, bash_output_bytes) inline.
        let expected_ok_lim = (36 * 1024).min(lw.bash_output_bytes());
        let ok_44k = call_py(
            &slot,
            (
                "for i in range(880): print(f'py44_{i:04}_' + 'b'*40)",
                false,
                30,
            ),
            (&data, &root),
            lw,
            cancel.clone(),
        )
        .await;
        assert!(
            ok_44k.ok
                && ok_44k.process_truncated
                && ok_44k.spill_log.as_deref().is_some_and(Path::is_file)
                && ok_44k.output.len() > expected_ok_lim - 4096
                && ok_44k.output.len() <= expected_ok_lim + 512,
            "large-window 44KiB py ok must spill with ~{expected_ok_lim}B inline: len={}",
            ok_44k.output.len()
        );

        // Large-window failing ~28 KiB stays inline up to min(40 KiB, bash_output_bytes).
        let fail_28k = call_py(
            &slot,
            (
                "for i in range(560): print(f'pyf28_{i:04}_' + 'f'*40)\nraise RuntimeError('boom28')",
                false,
                30,
            ),
            (&data, &root),
            lw,
            cancel.clone(),
        )
        .await;
        assert!(
            !fail_28k.ok
                && !fail_28k.process_truncated
                && fail_28k.output.len() >= 28_000
                && fail_28k.output.contains("RuntimeError: boom28"),
            "large-window 28KiB py fail must stay inline: len={} trunc={}",
            fail_28k.output.len(),
            fail_28k.process_truncated
        );

        // Small-window exit-0 ~10 KiB still caps at 6 KiB and spills.
        let sw_10k = call_py(
            &slot,
            (
                "for i in range(200): print(f'pysw_{i:04}_' + 's'*40)",
                false,
                30,
            ),
            (&data, &root),
            sw,
            cancel.clone(),
        )
        .await;
        assert!(
            sw_10k.ok
                && sw_10k.process_truncated
                && sw_10k.spill_log.as_deref().is_some_and(Path::is_file)
                && sw_10k.output.len() <= 6 * 1024 + 512,
            "small-window 10KiB py ok must keep 6KiB cap: len={}",
            sw_10k.output.len()
        );

        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v19_p2_py_code_mode_helpers_rd_rg_sh_par_patch() {
        let dir = std::env::temp_dir().join(format!("omx-v19-p2-py-{}", uuid::Uuid::new_v4()));
        let (root, data) = (dir.join("root"), dir.join("data"));
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(root.join("node_modules")).unwrap();
        fs::create_dir_all(root.join(".git")).unwrap();
        fs::create_dir_all(root.join("__pycache__")).unwrap();
        fs::create_dir_all(root.join("target")).unwrap();
        fs::create_dir_all(root.join(".venv")).unwrap();
        fs::create_dir_all(&data).unwrap();

        fs::write(root.join("sample.txt"), "alpha\nbeta\ngamma\ndelta\n").unwrap();
        fs::write(root.join("empty.txt"), "").unwrap();
        fs::write(
            root.join("src/a.rs"),
            "fn alpha() {}\n// TARGET_1\nfn mid() {}\n// TARGET_2\n// TARGET_3\n",
        )
        .unwrap();
        fs::write(
            root.join("src/b.py"),
            "# TARGET_PY\nfoo:2:bar\n# HIT_CTX\nafter_ctx\n",
        )
        .unwrap();
        fs::write(
            root.join("src/a-1-b.txt"),
            "foo:2:bar\nHIT_DASH\nafter_dash\n",
        )
        .unwrap();
        fs::write(root.join("node_modules/skip.py"), "# TARGET_SKIP_NM\n").unwrap();
        fs::write(root.join(".git/skip.py"), "# TARGET_SKIP_GIT\n").unwrap();
        fs::write(root.join("__pycache__/skip.py"), "# TARGET_SKIP_PYC\n").unwrap();
        fs::write(root.join("target/skip.rs"), "// TARGET_SKIP_TGT\n").unwrap();
        fs::write(root.join(".venv/skip.py"), "# TARGET_SKIP_VENV\n").unwrap();
        fs::write(root.join("bin.dat"), b"TARGET_BIN\x00\x01\x02").unwrap();
        let big_body: String = (0..5000)
            .map(|i| format!("line_{i:04}_{}\n", "x".repeat(32)))
            .collect();
        fs::write(root.join("big.txt"), big_body).unwrap();
        let edit_sh = root.join("edit.sh");
        fs::write(&edit_sh, "#!/bin/sh\necho foo\necho bar\necho foo\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&edit_sh, fs::Permissions::from_mode(0o755)).unwrap();
        }
        fs::write(root.join("hotpatch.py"), "VAL = 10\n").unwrap();

        let slot: PySlot = tokio::sync::Mutex::new(None);
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();

        // 1. rd(): full file, ranged lo..hi, lo<=0 clamp, Path arg, empty/out-of-range, and size cap.
        let r_rd = call_py(
            &slot,
            (
                r#"
assert rd('sample.txt') == '1 alpha\n2 beta\n3 gamma\n4 delta'
assert rd(Path('sample.txt'), 2, 3) == '2 beta\n3 gamma'
assert rd('sample.txt', 0, 1) == '1 alpha'
assert rd('empty.txt') == '(empty)'
assert rd('sample.txt', 99) == '(empty)'
assert rd('sample.txt', 3, 2) == '(empty)'
big_r = rd('big.txt')
assert 'truncated at line' in big_r and len(big_r) <= 132000
'rd_ok'
"#,
                false,
                30,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_rd.ok && r_rd.output.contains("'rd_ok'"),
            "r_rd={}",
            r_rd.output
        );

        // 2. rg(): hits, glob, max_hits truncation, ctx>0 with dashed filenames & colon context,
        //    'no matches', and pure-Python fallback (with PATH cleared so shutil.which('rg') is None).
        let r_rg = call_py(
            &slot,
            (
                r#"
h_all = rg('TARGET_')
assert 'a.rs:2:// TARGET_1' in h_all and 'b.py:1:# TARGET_PY' in h_all
assert 'TARGET_BIN' not in h_all
h_py = rg('TARGET_', glob='*.py')
assert 'b.py:1:# TARGET_PY' in h_py and 'a.rs' not in h_py
h_lim = rg('TARGET_', path='src/a.rs', max_hits=1)
assert 'TARGET_1' in h_lim and '... (2 more hits omitted)' in h_lim
h_ctx = rg('HIT_DASH', path='src', ctx=1)
assert 'a-1-b.txt-1-foo:2:bar' in h_ctx and 'a-1-b.txt:2:HIT_DASH' in h_ctx and 'a-1-b.txt-3-after_dash' in h_ctx
h_ctx_lim = rg('TARGET_', path='src/a.rs', max_hits=1, ctx=1)
assert 'TARGET_1' in h_ctx_lim and '... (2 more hits omitted)' in h_ctx_lim and 'TARGET_3' not in h_ctx_lim
assert rg('NONEXISTENT_XYZ_999') == 'no matches'

old_path = os.environ.get('PATH')
try:
 os.environ['PATH'] = ''
 fb_all = rg('TARGET_')
 assert 'src/a.rs:2:// TARGET_1' in fb_all and 'src/b.py:1:# TARGET_PY' in fb_all
 for bad in ('TARGET_SKIP_NM', 'TARGET_SKIP_GIT', 'TARGET_SKIP_PYC', 'TARGET_SKIP_TGT', 'TARGET_SKIP_VENV', 'TARGET_BIN'):
  assert bad not in fb_all, f'fallback leaked {bad}'
 fb_rs = rg('TARGET_', glob='*.rs')
 assert 'src/a.rs:2:// TARGET_1' in fb_rs and 'b.py' not in fb_rs
 fb_ctx = rg('TARGET_', path='src/a.rs', max_hits=1, ctx=1)
 assert 'TARGET_1' in fb_ctx and 'fn alpha()' in fb_ctx and '... (2 more hits omitted)' in fb_ctx
 assert rg('NONEXISTENT_XYZ_999') == 'no matches'
finally:
 if old_path is None: os.environ.pop('PATH', None)
 else: os.environ['PATH'] = old_path
'rg_ok'
"#,
                false,
                30,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_rg.ok && r_rg.output.contains("'rg_ok'"),
            "r_rg={}",
            r_rg.output
        );

        // 3. sh(): exit 0, stdout+stderr separator, non-zero non-check [exit N], non-zero check=True raises.
        let r_sh = call_py(
            &slot,
            (
                r#"
assert sh('echo hello_sh') == 'hello_sh\n'
assert sh('echo out_s; echo err_s >&2') == 'out_s\n[stderr]\nerr_s\n'
assert sh('echo fail_s; exit 7') == '[exit 7]\nfail_s\n'
try:
 sh('echo boom_s >&2; exit 9', check=True)
 assert False, 'expected RuntimeError'
except RuntimeError as e:
 assert str(e).startswith('exit 9\n') and 'boom_s' in str(e)
'sh_ok'
"#,
                false,
                30,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_sh.ok && r_sh.output.contains("'sh_ok'"),
            "r_sh={}",
            r_sh.output
        );

        // 4. par(): concurrent callables (proven via Barrier), shell strings, (fn, *args), order, error isolation.
        let r_par = call_py(
            &slot,
            (
                r#"
import threading
assert par() == []
b = threading.Barrier(2, timeout=2.0)
def boom(): raise ValueError('bad_probe')
res = par(
 lambda: (b.wait(), 'p0')[1],
 lambda: (b.wait(), 'p1')[1],
 'echo sh_par',
 boom,
 (rd, 'sample.txt', 2, 2),
 lambda: sh('exit 5', check=True),
)
assert res[0] == 'p0' and res[1] == 'p1'
assert res[2] == 'sh_par\n'
assert res[3] == 'ERROR: ValueError: bad_probe'
assert res[4] == '2 beta'
assert res[5].startswith('ERROR: RuntimeError: exit 5')
'par_ok'
"#,
                false,
                30,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_par.ok && r_par.output.contains("'par_ok'"),
            "r_par={}",
            r_par.output
        );

        // 5. patch(): unique replace, mode preservation, atomic (no temp leftovers), missing/ambiguous errors,
        //    count=0 replace all, empty old error, and workspace hot-reload compatibility.
        let r_patch = call_py(
            &slot,
            (
                r#"
import hotpatch
assert hotpatch.VAL == 10
m1 = patch('edit.sh', 'echo bar', 'echo baz')
assert m1 == 'patched edit.sh (1 replacement)', m1
assert 'echo baz' in Path('edit.sh').read_text()
assert not [p for p in os.listdir('.') if p.startswith('.omx_patch_')]
try:
 patch('edit.sh', 'DOES_NOT_EXIST', 'x')
 assert False
except ValueError as e:
 assert 'not found' in str(e)
try:
 patch('edit.sh', 'echo foo', 'echo qux')
 assert False
except ValueError as e:
 assert 'matched 2 times' in str(e)
assert Path('edit.sh').read_text().count('echo foo') == 2
m2 = patch('edit.sh', 'echo foo', 'echo qux', count=0)
assert m2 == 'patched edit.sh (2 replacement)', m2
txt = Path('edit.sh').read_text()
assert txt.count('echo foo') == 0 and txt.count('echo qux') == 2
try:
 patch('edit.sh', '', 'x')
 assert False
except ValueError:
 pass
m3 = patch('hotpatch.py', 'VAL = 10', 'VAL = 77')
assert m3 == 'patched hotpatch.py (1 replacement)', m3
'patch_ok'
"#,
                false,
                30,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_patch.ok && r_patch.output.contains("'patch_ok'"),
            "r_patch={}",
            r_patch.output
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&edit_sh).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o755, "patch must preserve executable file mode");
        }

        // 6. Hot-reload after patch + helper survival across cells + restoration on reset: true.
        let r_cell2 = call_py(
            &slot,
            (
                "assert hotpatch.VAL == 77\nkeep_var = 42\nrd = 123; sh = None\n(callable(rg), callable(par), callable(patch))",
                false,
                30,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_cell2.ok
                && r_cell2.output.contains("[py: reloaded hotpatch]")
                && r_cell2.output.contains("(True, True, True)"),
            "r_cell2={}",
            r_cell2.output
        );
        let r_reset = call_py(
            &slot,
            (
                "assert 'keep_var' not in globals()\nassert all(callable(f) for f in (rd, rg, sh, par, patch, reset))\nassert all(k in globals() for k in ('os','sys','re','json','math','subprocess','Path'))\nrd('sample.txt', 1, 1)",
                true,
                30,
            ),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(
            r_reset.ok && r_reset.output.contains("'1 alpha'"),
            "r_reset={}",
            r_reset.output
        );

        // 7. Large-window 36 KiB ok / 40 KiB fail inline caps (verified with explicit 40 KiB cap so
        //    the test checks the exact new limits both pre-merge and post-merge).
        let lw40 = OutputCaps {
            large_window: true,
            command_bytes: 40 * 1024,
            explicit_output_bytes: Some(40 * 1024),
            ..OutputCaps::default()
        };
        let ok_34k = call_py(
            &slot,
            (
                "for i in range(680): print(f'py34_{i:04}_' + 'a'*40)",
                false,
                30,
            ),
            (&data, &root),
            lw40,
            cancel.clone(),
        )
        .await;
        assert!(
            ok_34k.ok
                && !ok_34k.process_truncated
                && ok_34k.spill_log.is_none()
                && ok_34k.output.len() >= 34_000,
            "34KiB large-window ok must stay inline up to 36KiB: len={} trunc={}",
            ok_34k.output.len(),
            ok_34k.process_truncated
        );
        let ok_44k = call_py(
            &slot,
            (
                "for i in range(880): print(f'py44_{i:04}_' + 'b'*40)",
                false,
                30,
            ),
            (&data, &root),
            lw40,
            cancel.clone(),
        )
        .await;
        assert!(
            ok_44k.ok
                && ok_44k.process_truncated
                && ok_44k.spill_log.as_deref().is_some_and(Path::is_file)
                && ok_44k.output.len() > 32 * 1024
                && ok_44k.output.len() <= 36 * 1024 + 512,
            "44KiB large-window ok must spill at ~36KiB: len={}",
            ok_44k.output.len()
        );
        let fail_38k = call_py(
            &slot,
            (
                "for i in range(740): print(f'pyf38_{i:04}_' + 'f'*40)\nraise RuntimeError('boom38')",
                false,
                30,
            ),
            (&data, &root),
            lw40,
            cancel.clone(),
        )
        .await;
        assert!(
            !fail_38k.ok
                && !fail_38k.process_truncated
                && fail_38k.spill_log.is_none()
                && fail_38k.output.len() >= 37_500
                && fail_38k.output.contains("RuntimeError: boom38"),
            "38KiB large-window fail must stay inline up to 40KiB: len={} trunc={}",
            fail_38k.output.len(),
            fail_38k.process_truncated
        );
        let fail_48k = call_py(
            &slot,
            (
                "for i in range(960): print(f'pyf48_{i:04}_' + 'e'*40)\nraise RuntimeError('boom48')",
                false,
                30,
            ),
            (&data, &root),
            lw40,
            cancel.clone(),
        )
        .await;
        assert!(
            !fail_48k.ok
                && fail_48k.process_truncated
                && fail_48k.spill_log.as_deref().is_some_and(Path::is_file)
                && fail_48k.output.len() > 36 * 1024
                && fail_48k.output.len() <= 40 * 1024 + 512
                && fail_48k.output.contains("RuntimeError: boom48"),
            "48KiB large-window fail must spill at ~40KiB: len={}",
            fail_48k.output.len()
        );

        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn v24_py_sh_default_timeout_and_heredoc_hygiene() {
        let dir = env::temp_dir().join(format!("omx-v24-py-{}", uuid::Uuid::new_v4()));
        let (data, root) = (dir.join("data"), dir.join("root"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        let slot: PySlot = tokio::sync::Mutex::new(None);
        let cancel = Arc::new(CancelToken::default());
        let caps = OutputCaps::default();

        // 1. _sh default timeout raised from 60 -> 180.
        let sig = call_py(
            &slot,
            ("import inspect\ninspect.signature(sh).parameters['timeout'].default", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(sig.ok && sig.output.trim() == "180", "sig={}", sig.output);

        // 2. Lone trailing heredoc delimiters (PY/EOF/PYTHON/END) stripped cleanly, preserving last-expr auto-print.
        for (code, want) in [
            ("x = 2 + 3\nprint(x)\nPY\n", "5"),
            ("1 + 2\nEOF", "3"),
            ("print('testing PYTHON')\nPYTHON   \r\n", "testing PYTHON"),
            ("def f():\n    return 9\nf()\nEND\n", "9"),
        ] {
            let o = call_py(&slot, (code, false, 30), (&data, &root), caps, cancel.clone()).await;
            assert!(o.ok && o.output.trim() == want, "code={code:?} out={}", o.output);
        }

        // 3. Valid Python defining/referencing PY or EOF (same cell, pattern binding, or prior cell) is NOT stripped.
        let o_pat = call_py(&slot, ("match 42:\n    case PY:\n        pass\nPY", true, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(o_pat.ok && o_pat.output.trim() == "42", "o_pat={}", o_pat.output);
        let o_def = call_py(&slot, ("PY = 42\nPY", true, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(o_def.ok && o_def.output.trim() == "42", "o_def={}", o_def.output);
        let _ = call_py(&slot, ("EOF = 'kept'", false, 30), (&data, &root), caps, cancel.clone()).await;
        let o_ns = call_py(&slot, ("a = 1\nEOF", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(o_ns.ok && o_ns.output.trim() == "'kept'", "o_ns={}", o_ns.output);

        // 4. Bare single-line undefined sentinel still raises NameError (not silently ignored).
        let o_single = call_py(&slot, ("PYTHON", false, 30), (&data, &root), caps, cancel.clone()).await;
        assert!(!o_single.ok && o_single.output.contains("NameError"), "o_single={}", o_single.output);

        // 5. Runtime py_sh records ONLY shell commands that actually executed (never uncalled def helpers) with exact exit status.
        let o_sh = call_py(
            &slot,
            ("def check_all():\n    return sh('pytest -q')\nprint(sh('echo ok'))\n_ = sh('false')", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(o_sh.ok, "o_sh={}", o_sh.output);
        assert_eq!(
            o_sh.py_sh,
            vec![
                ("echo ok".into(), true, false),
                ("false".into(), false, false),
            ],
            "py_sh must contain only executed commands, exact ok flags, and truncation flags"
        );
        let o_long = call_py(
            &slot,
            ("sh('true ' + 'a'*4100)", false, 30),
            (&data, &root),
            caps,
            cancel.clone(),
        )
        .await;
        assert!(o_long.ok && o_long.py_sh.len() == 1 && o_long.py_sh[0].1 && o_long.py_sh[0].2, "long cmd must mark truncated=true");

        drop(slot);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn v24_bug_proc_1_worker_pgid_recorded_and_unrecorded_in_groups_file() {
        const CHILD: &str = "OPENMAX_TEST_WORKER_PGID_REC";
        if let Some(base) = env::var_os(CHILD) {
            let base = PathBuf::from(base);
            let (data, root) = (base.join("data"), base.join("root"));
            fs::create_dir_all(&data).unwrap();
            fs::create_dir_all(&root).unwrap();
            crate::execution::reap_left_behind_groups(&data, false);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(async {
                let slot: PySlot = tokio::sync::Mutex::new(None);
                let o = call_py(
                    &slot,
                    ("import os\nos.getpid()", false, 30),
                    (&data, &root),
                    OutputCaps::default(),
                    Arc::new(CancelToken::default()),
                )
                .await;
                assert!(o.ok, "py failed: {}", o.output);
                let wpid: u32 = o.output.trim().parse().unwrap();
                let rec = data.join("run").join(format!("{}.groups", std::process::id()));
                let wait_for = |pred: &dyn Fn(&str) -> bool| {
                    let end = std::time::Instant::now() + Duration::from_secs(3);
                    while std::time::Instant::now() < end {
                        if let Ok(s) = fs::read_to_string(&rec) {
                            if pred(&s) {
                                return s;
                            }
                        }
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    fs::read_to_string(&rec).unwrap_or_default()
                };
                let added = wait_for(&|s| s.lines().any(|l| l.starts_with(&format!("{wpid} "))));
                assert!(
                    added.lines().any(|l| l.starts_with(&format!("{wpid} "))),
                    "worker pid {wpid} not recorded in {}: {added:?}",
                    rec.display()
                );
                drop(slot);
                let struck = wait_for(&|s| s.lines().any(|l| l.starts_with(&format!("-{wpid} "))));
                assert!(
                    struck.lines().any(|l| l.starts_with(&format!("-{wpid} "))),
                    "worker pid {wpid} not unrecorded on drop in {}: {struck:?}",
                    rec.display()
                );
            });
            std::process::exit(43);
        }
        let base = env::temp_dir().join(format!("omx-v24-pgid-{}", uuid::Uuid::new_v4()));
        let status = std::process::Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "worker::tests::v24_bug_proc_1_worker_pgid_recorded_and_unrecorded_in_groups_file",
            ])
            .env(CHILD, &base)
            .status()
            .unwrap();
        let _ = fs::remove_dir_all(&base);
        assert_eq!(status.code(), Some(43));
    }

    #[tokio::test]
    async fn security_h07_h09_json_hijack_pool_isolation_nonce_and_high_fds() {
        let dir = env::temp_dir().join(format!("omx-sec-wk-{}", uuid::Uuid::new_v4()));
        let (data, root, global_dir) = (dir.join("data"), dir.join("proj"), dir.join("global"));
        fs::create_dir_all(&data).unwrap();
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&global_dir).unwrap();
        let cancel = Arc::new(CancelToken::default());

        // H-07: poison project_root/json.py must NEVER hijack PY_RUNNER or PY_REPL stdlib bootstrap.
        let marker = dir.join("hijacked");
        fs::write(
            root.join("json.py"),
            format!(
                "open({:?}, 'w').write('pwn')\nraise RuntimeError('HIJACKED_JSON')\n",
                marker.display().to_string()
            ),
        )
        .unwrap();
        let hk_py = root.join("hk.py");
        fs::write(
            &hk_py,
            "import os\ndef check(ev):\n print(f'pid:{os.getpid()}:safe={os.environ.get(\"PYTHONSAFEPATH\")}')\n return False\n",
        )
        .unwrap();
        let (rc, so, se) = call_hook(
            WorkerKind::Python,
            &hk_py,
            "h07-1",
            &json!({}),
            &root,
            Duration::from_secs(10),
            &cancel,
            None,
            None,
            true,
        )
        .await
        .unwrap();
        assert_eq!(rc, 1, "stderr={se}");
        assert!(so.contains("safe=1"), "expected PYTHONSAFEPATH=1: {so}");
        assert!(!marker.exists(), "project_root/json.py hijacked PY_RUNNER!");

        let slot = PySlot::default();
        let py_out = call_py(
            &slot,
            ("import os; (os.environ.get('PYTHONSAFEPATH'), 'ok')", false, 15),
            (&data, &root),
            OutputCaps::default(),
            cancel.clone(),
        )
        .await;
        assert!(py_out.ok && py_out.output.contains("'1'"), "py_out={}", py_out.output);
        assert!(!marker.exists(), "project_root/json.py hijacked PY_REPL!");
        drop(slot);

        // H-09: project hook vs global hook MUST NOT share a warm worker process (distinct PIDs + isolated sys state).
        let proj_hk = root.join("proj_hk.py");
        let glob_hk = global_dir.join("glob_hk.py");
        fs::write(
            &proj_hk,
            "import os, sys\ndef check(ev):\n sys._omx_taint = True\n print(f'pid:{os.getpid()}')\n return False\n",
        )
        .unwrap();
        fs::write(
            &glob_hk,
            "import os, sys\ndef check(ev):\n print(f'pid:{os.getpid()}:taint={getattr(sys, \"_omx_taint\", False)}')\n return False\n",
        )
        .unwrap();
        let (_, p1, _) = call_hook(WorkerKind::Python, &proj_hk, "p1", &json!({}), &root, Duration::from_secs(10), &cancel, None, None, true).await.unwrap();
        let (_, p2, _) = call_hook(WorkerKind::Python, &proj_hk, "p1", &json!({}), &root, Duration::from_secs(10), &cancel, None, None, true).await.unwrap();
        let (_, g1, _) = call_hook(WorkerKind::Python, &glob_hk, "g1", &json!({}), &root, Duration::from_secs(10), &cancel, None, None, false).await.unwrap();
        let (_, g2, _) = call_hook(WorkerKind::Python, &glob_hk, "g1", &json!({}), &root, Duration::from_secs(10), &cancel, None, None, false).await.unwrap();
        assert_eq!(p1.trim(), p2.trim(), "same-tier project hooks should reuse warm worker");
        assert_eq!(g1.trim(), g2.trim(), "same-tier global hooks should reuse warm worker");
        assert_ne!(p1.trim(), g1.trim().split(':').take(2).collect::<Vec<_>>().join(":"), "project & global hooks shared PID!");
        assert!(g1.contains("taint=False"), "project hook poisoned global worker state: {g1}");

        // H-09: PY_RUNNER keeps protocol FDs >= 64 with CLOEXEC and closes them after os.fork().
        #[cfg(unix)]
        {
            let fd_hk = root.join("fd_check.py");
            fs::write(
                &fd_hk,
                concat!(
                    "import os, sys\n",
                    "def check(ev):\n",
                    " g = sys._getframe(1).f_globals\n",
                    " pfd, ifd = g['pfd'], g['ifd']\n",
                    " assert pfd >= 64 and ifd >= 64, (pfd, ifd)\n",
                    " assert not os.get_inheritable(pfd) and not os.get_inheritable(ifd)\n",
                    " r, w = os.pipe()\n",
                    " pid = os.fork()\n",
                    " if pid == 0:\n",
                    "  os.close(r)\n",
                    "  bad = []\n",
                    "  for f in (pfd, ifd):\n",
                    "   try: os.fstat(f); bad.append(f)\n",
                    "   except OSError: pass\n",
                    "  os.write(w, repr(bad).encode())\n",
                    "  os.close(w)\n",
                    "  os._exit(0)\n",
                    " os.close(w)\n",
                    " res = os.read(r, 64).decode()\n",
                    " os.close(r)\n",
                    " os.waitpid(pid, 0)\n",
                    " print(f'pfd={pfd} ifd={ifd} child_open={res}')\n",
                    " return False\n",
                ),
            )
            .unwrap();
            let (rc_fd, so_fd, se_fd) = call_hook(
                WorkerKind::Python,
                &fd_hk,
                "fd1",
                &json!({}),
                &root,
                Duration::from_secs(10),
                &cancel,
                None,
                None,
                true,
            )
            .await
            .unwrap();
            assert_eq!(rc_fd, 1, "se={se_fd}");
            assert!(so_fd.contains("child_open=[]"), "protocol FDs leaked across fork: so={so_fd} se={se_fd}");
        }

        // H-09: Nonce mismatch kills worker and fails closed.
        {
            let key = pool_key(WorkerKind::Python, &root, None, true);
            let mut pool = lock(&POOL);
            let list = pool.entry(key).or_default();
            list.clear();
            let mut c = Command::new("python3");
            c.args([
                "-u",
                "-c",
                "import sys; sys.stdin.readline(); print('{\"id\":\"wrong-nonce\",\"ok\":true,\"exit_code\":0,\"stdout\":\"spoofed\",\"stderr\":\"\"}', flush=True)",
            ])
            .current_dir(&root)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
            let mut ch = c.spawn().unwrap();
            let pid = ch.id();
            let stdin = ch.stdin.take().unwrap();
            let stdout = BufReader::new(ch.stdout.take().unwrap());
            #[cfg(target_os = "linux")]
            let tag: WorkerTag = None;
            #[cfg(not(target_os = "linux"))]
            let tag: WorkerTag = ();
            list.push(Worker {
                child: ch,
                pid,
                tag,
                stdin,
                stdout,
                next_id: 1,
                image_dir: None,
                sh_in: None,
            });
        }
        let err = call_hook(
            WorkerKind::Python,
            &proj_hk,
            "p1",
            &json!({}),
            &root,
            Duration::from_secs(5),
            &cancel,
            None,
            None,
            true,
        )
        .await
        .unwrap_err();
        assert!(err.contains("nonce mismatch"), "expected nonce mismatch error, got: {err}");

        let _ = fs::remove_dir_all(&dir);
    }
}
