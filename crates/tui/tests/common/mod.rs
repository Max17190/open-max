#![allow(dead_code, clippy::disallowed_methods)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use open_max_core::config::ApprovalMode;
use serde_json::{json, Value};

pub const BIN: &str = env!("CARGO_BIN_EXE_openmax");
pub const HELLO_SSE: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"stub says hi\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":3}}\n\n",
    "data: [DONE]\n\n",
);
const PROXY_VARS: &str =
    "HTTP_PROXY http_proxy HTTPS_PROXY https_proxy ALL_PROXY all_proxy NO_PROXY no_proxy";

pub struct Ws {
    pub base: PathBuf,
    pub project: PathBuf,
    pub home: PathBuf,
    pub data: PathBuf,
}

impl Ws {
    pub fn new(tag: &str) -> Self {
        let ws = Self::bare(tag);
        std::fs::create_dir_all(&ws.data).unwrap();
        ws
    }
    pub fn bare(tag: &str) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let base = std::env::temp_dir().join(format!("om-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (project, home) = (base.join("project"), base.join("home"));
        let data = home.join(".openmax");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&home).unwrap();
        Self {
            base,
            project,
            home,
            data,
        }
    }
    pub fn sse(tag: &str, mode: &str, bodies: &[String]) -> (Self, Server) {
        let (ws, srv) = (Self::new(tag), Server::sse(bodies));
        ws.settings(&srv.url, mode);
        (ws, srv)
    }
    pub fn cmd(&self) -> Command {
        self.cmd_in(&self.project)
    }
    pub fn cmd_in(&self, dir: &Path) -> Command {
        let mut c = Command::new(BIN);
        c.current_dir(dir)
            .env("HOME", &self.home)
            .env("OPENMAX_HUMAN_ATTEST", "1");
        c.env_remove("OPENMAX_API_KEY")
            .env_remove("OPENMAX_SESSION");
        c
    }
    pub fn plain_cmd(&self) -> Command {
        let mut c = self.cmd();
        c.env_remove("OPENMAX_HUMAN_ATTEST");
        c
    }
    pub fn write(&self, rel: &str, data: impl AsRef<[u8]>) -> PathBuf {
        write_at(self.project.join(rel), data)
    }
    pub fn write_data(&self, rel: &str, data: impl AsRef<[u8]>) -> PathBuf {
        write_at(self.data.join(rel), data)
    }
    pub fn read(&self, rel: &str) -> String {
        std::fs::read_to_string(self.project.join(rel)).unwrap()
    }
    pub fn json_data(&self, rel: &str) -> Value {
        read_json(&self.data.join(rel))
    }
    pub fn settings(&self, url: &str, mode: &str) {
        let s = format!(
            r#"{{"base_url":"{url}","model":"stub-model","approval_mode":"{mode}","context_tokens":16384}}"#
        );
        self.write_data("settings.json", s);
    }
    pub fn trust(&self, mode: ApprovalMode) {
        std::fs::create_dir_all(&self.data).unwrap();
        let (_, got) = open_max_core::trust::grant_trust(&self.data, &self.project, mode).unwrap();
        assert_eq!(got, Some(mode));
    }
    pub fn approval_mode(&self) -> ApprovalMode {
        let (core, _) = open_max_core::state::Core::new(self.data.clone()).unwrap();
        core.approval_mode(&self.project)
    }
    pub fn run(&self, args: &[&str]) -> Out {
        run_cmd(self.cmd().args(args))
    }
    pub fn run_in(&self, dir: &Path, args: &[&str]) -> Out {
        run_cmd(self.cmd_in(dir).args(args))
    }
    pub fn run_plain(&self, args: &[&str]) -> Out {
        run_cmd(self.plain_cmd().args(args))
    }
    pub fn run_env(&self, envs: &[(&str, &str)], args: &[&str]) -> Out {
        let mut c = self.cmd();
        c.envs(envs.iter().copied());
        run_cmd(c.args(args))
    }
    pub fn json_turn(&self, prompt: &str) -> Out {
        self.run_env(
            &[("OPENMAX_TEST_BACKOFF_UNIT_MS", "1")],
            &["--trust-project", "--json", "-p", prompt],
        )
    }
}

impl Drop for Ws {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

fn write_at(path: PathBuf, data: impl AsRef<[u8]>) -> PathBuf {
    if let Some(p) = path.parent() {
        std::fs::create_dir_all(p).unwrap();
    }
    std::fs::write(&path, data).unwrap();
    path
}

pub fn no_proxy(c: &mut Command) -> &mut Command {
    for v in PROXY_VARS.split_whitespace() {
        c.env_remove(v);
    }
    c
}

pub fn json_parse(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}
pub fn read_json(p: &Path) -> Value {
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}
pub fn read_pids(p: &Path) -> Vec<i32> {
    let txt = std::fs::read_to_string(p).unwrap_or_default();
    txt.lines().filter_map(|l| l.trim().parse().ok()).collect()
}

pub fn spawn_piped(cmd: &mut Command) -> Child {
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}
pub fn spawn_bg(cmd: &mut Command) -> Child {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}
pub fn run_cmd(cmd: &mut Command) -> Out {
    Out::from_output(finish(spawn_bg(cmd)))
}

pub struct Out {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
}

impl Out {
    pub fn from_output(o: Output) -> Self {
        let out = String::from_utf8_lossy(&o.stdout).into_owned();
        let err = String::from_utf8_lossy(&o.stderr).into_owned();
        Self {
            code: o.status.code(),
            out,
            err,
        }
    }
    pub fn events(&self) -> Vec<Value> {
        let p = |l: &str| serde_json::from_str(l).unwrap_or_else(|e| panic!("bad JSON ({e}): {l}"));
        self.out.lines().map(p).collect()
    }
    pub fn tool_ends(&self) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|e| e["type"] == "tool_end")
            .collect()
    }
    pub fn has_ev(&self, kind: &str, field: &str, needle: &str) -> bool {
        let m =
            |e: &Value| e["type"] == kind && e[field].as_str().is_some_and(|s| s.contains(needle));
        self.events().iter().any(m)
    }
    pub fn done_reason(&self) -> String {
        let last = self.out.lines().last().unwrap_or_default();
        json_parse(last)["stop_reason"]
            .as_str()
            .unwrap_or("")
            .into()
    }
}

pub fn wait_for(bound: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + bound;
    while !cond() {
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    true
}

pub fn finish(child: Child) -> Output {
    finish_within(child, Duration::from_secs(30))
}

fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut p) = pipe {
            let _ = p.read_to_end(&mut bytes);
        }
        bytes
    })
}

pub fn finish_within(mut child: Child, bound: Duration) -> Output {
    let (stdout, stderr) = (drain(child.stdout.take()), drain(child.stderr.take()));
    let deadline = Instant::now() + bound;
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            let err = String::from_utf8_lossy(&stderr.join().unwrap()).into_owned();
            panic!("still running after {bound:?}: {err}");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    Output {
        status,
        stdout: stdout.join().unwrap(),
        stderr: stderr.join().unwrap(),
    }
}

pub fn read_http(stream: &mut TcpStream) -> Option<(String, String)> {
    let (mut head, mut b) = (Vec::new(), [0u8; 1]);
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut b).ok() != Some(1) {
            return None;
        }
        head.push(b[0]);
    }
    let headers = String::from_utf8_lossy(&head).into_owned();
    let cl = |l: &str| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse().ok())?
    };
    let len: usize = headers.lines().find_map(cl).unwrap_or(0);
    let mut body = vec![0u8; len];
    if len > 0 && stream.read_exact(&mut body).is_err() {
        return None;
    }
    Some((headers, String::from_utf8_lossy(&body).into_owned()))
}

pub fn read_request(stream: &mut TcpStream) -> Option<String> {
    read_http(stream).map(|(_, b)| b)
}

pub fn http_resp(status: &str, ctype: &str, body: &str) -> String {
    let n = body.len();
    format!("HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nConnection: close\r\nContent-Length: {n}\r\n\r\n{body}")
}

pub struct Server {
    pub url: String,
    pub bodies: Arc<Mutex<Vec<String>>>,
    pub headers: Arc<Mutex<Vec<String>>>,
    handle: Option<JoinHandle<()>>,
}

impl Server {
    pub fn http(responses: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let bodies = Arc::new(Mutex::new(Vec::new()));
        let headers = Arc::new(Mutex::new(Vec::new()));
        let (b, h) = (bodies.clone(), headers.clone());
        let handle = std::thread::spawn(move || {
            for resp in responses {
                let Ok((mut s, _)) = listener.accept() else {
                    return;
                };
                let Some((head, body)) = read_http(&mut s) else {
                    return;
                };
                h.lock().unwrap().push(head);
                b.lock().unwrap().push(body);
                let _ = s.write_all(resp.as_bytes());
            }
        });
        Self {
            url,
            bodies,
            headers,
            handle: Some(handle),
        }
    }
    pub fn sse(bodies: &[String]) -> Self {
        let rs = bodies
            .iter()
            .map(|s| http_resp("200 OK", "text/event-stream", s));
        Self::http(rs.collect())
    }
    pub fn json(replies: &[(&str, &str)]) -> Self {
        let rs = replies
            .iter()
            .map(|(st, b)| http_resp(st, "application/json", b));
        Self::http(rs.collect())
    }
    pub fn stub() -> Self {
        Self::sse(&vec![HELLO_SSE.to_string(); 4])
    }
    pub fn requests(&self) -> Vec<String> {
        self.bodies.lock().unwrap().clone()
    }
    pub fn requests_json(&self) -> Vec<Value> {
        self.requests()
            .into_iter()
            .map(|b| json_parse(&b))
            .collect()
    }
    pub fn join(mut self) {
        if let Some(h) = self.handle.take() {
            h.join().unwrap();
        }
    }
}

pub fn sse(chunks: &[Value]) -> String {
    let mut out = String::new();
    for c in chunks {
        out.push_str(&format!("data: {c}\n\n"));
    }
    out.push_str("data: [DONE]\n\n");
    out
}
pub fn sse_text(text: &str) -> String {
    sse(&[
        json!({"choices":[{"delta":{"content":text},"finish_reason":null}]}),
        json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
    ])
}
pub fn sse_call(name: &str, args: Value) -> String {
    sse_calls(&[(name, args)])
}
pub fn sse_calls(calls: &[(&str, Value)]) -> String {
    let mk = |(i, (n, a)): (usize, &(&str, Value))| json!({"index":i,"id":format!("call_{i}"),"type":"function","function":{"name":n,"arguments":a.to_string()}});
    let deltas: Vec<Value> = calls.iter().enumerate().map(mk).collect();
    sse(&[
        json!({"choices":[{"delta":{"tool_calls":deltas},"finish_reason":null}]}),
        json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
    ])
}
pub fn bash_call(command: &str) -> String {
    sse_call("bash", json!({"command": command}))
}

#[cfg(unix)]
pub fn chmod(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(unix)]
pub fn mkfifo(path: &Path) {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
}

#[cfg(unix)]
pub fn kill(pid: i32, sig: libc::c_int) -> i32 {
    unsafe { libc::kill(pid, sig) }
}

#[cfg(unix)]
pub fn pseudo_terminal() -> (std::fs::File, std::fs::File) {
    use std::os::fd::AsRawFd;
    use std::os::unix::{ffi::OsStrExt, fs::OpenOptionsExt};

    static PTSNAME: Mutex<()> = Mutex::new(());
    let open = |p: &Path| {
        let mut o = std::fs::OpenOptions::new();
        o.read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(p)
            .unwrap()
    };
    let ctrl = open(Path::new("/dev/ptmx"));
    let fd = ctrl.as_raw_fd();
    let path = {
        let _g = PTSNAME.lock().unwrap_or_else(|e| e.into_inner());
        unsafe {
            assert_eq!((libc::grantpt(fd), libc::unlockpt(fd)), (0, 0));
            let name = libc::ptsname(fd);
            assert!(!name.is_null(), "ptsname");
            std::ffi::OsStr::from_bytes(std::ffi::CStr::from_ptr(name).to_bytes()).to_owned()
        }
    };
    (ctrl, open(Path::new(&path)))
}

#[cfg(unix)]
pub fn set_size(fd: &std::fs::File, cols: u16, rows: u16) {
    use std::os::fd::AsRawFd;
    let mut sz: libc::winsize = unsafe { std::mem::zeroed() };
    (sz.ws_row, sz.ws_col) = (rows, cols);
    assert_eq!(
        unsafe { libc::ioctl(fd.as_raw_fd(), libc::TIOCSWINSZ as _, &sz) },
        0
    );
}

#[cfg(unix)]
pub fn without_controlling_terminal(command: &mut Command) -> &mut Command {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(|| {
            let ok = libc::setsid() != -1;
            ok.then_some(()).ok_or_else(std::io::Error::last_os_error)
        })
    }
}

#[cfg(unix)]
pub fn sighup_in_child(command: &mut Command, disposition: libc::sighandler_t) -> &mut Command {
    use std::os::unix::process::CommandExt;
    unsafe {
        command.pre_exec(move || {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = disposition;
            let ok = libc::sigaction(libc::SIGHUP, &act, std::ptr::null_mut()) == 0;
            ok.then_some(()).ok_or_else(std::io::Error::last_os_error)
        })
    }
}

#[cfg(unix)]
pub fn watcher(record: &Path) -> Option<i32> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let needle = record.to_string_lossy();
    loop {
        let out = Command::new("ps")
            .args(["-A", "-ww", "-o", "pid=", "-o", "args="])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let pid = text
            .lines()
            .filter(|l| l.contains(&*needle))
            .find_map(|l| l.split_whitespace().next()?.parse().ok());
        if pid.is_some() || Instant::now() >= deadline {
            return pid;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[cfg(unix)]
pub fn alive(pid: i32) -> bool {
    kill(pid, 0) == 0
}

#[cfg(unix)]
pub fn wait_dead(pids: &[i32], bound: Duration) -> Vec<i32> {
    wait_for(bound, || !pids.iter().any(|&p| alive(p)));
    let surv: Vec<i32> = pids.iter().copied().filter(|&p| alive(p)).collect();
    for &p in &surv {
        kill(p, libc::SIGKILL);
    }
    surv
}
