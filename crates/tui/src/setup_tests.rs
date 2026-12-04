use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

async fn server(status: u16, headers: &str, body: String) -> (String, tokio::task::JoinHandle<String>) {
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", ln.local_addr().unwrap());
    let hdr = headers.to_owned();
    let task = tokio::spawn(async move {
        tokio::time::timeout(std::time::Duration::from_secs(5), async move {
            let (mut s, _) = ln.accept().await.unwrap();
            let (mut req, mut buf) = (Vec::new(), [0; 2048]);
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = s.read(&mut buf).await.unwrap();
                assert!(n > 0);
                req.extend_from_slice(&buf[..n]);
            }
            let r = format!("HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n{hdr}\r\n{body}", body.len());
            let _ = s.write_all(r.as_bytes()).await;
            String::from_utf8(req).unwrap()
        }).await.unwrap()
    });
    (base, task)
}

#[tokio::test]
async fn discovery_security_bounds_limits_and_reconnect_compat() {
    let empty = serde_json::Map::new();
    for (native, explicit) in [(false, false), (true, false), (true, true)] {
        let (base, t) = server(200, "", json!({"data":[{"id":"m","max_input_tokens":65536}]}).to_string()).await;
        let mut h = json!({"x-organization":"$$org"}).as_object().unwrap().clone();
        if explicit { h.insert("AnThRoPiC-VeRsIoN".into(), json!("custom-v")); }
        assert_eq!(discover(&base, "secret", &h, false, native).await.unwrap()[0]["max_input_tokens"], 65536);
        let req = t.await.unwrap().to_ascii_lowercase();
        assert_eq!(req.contains("authorization: bearer secret\r\n"), !native);
        assert_eq!(req.contains("x-api-key: secret\r\n"), native);
        assert!(req.contains("x-organization: $org\r\n"));
        assert_eq!(req.contains("anthropic-version: custom-v\r\n"), explicit);
        assert_eq!(req.contains("anthropic-version: 2023-06-01\r\n"), native && !explicit);
    }

    let body = json!({"data":[{"id":"gpt-4.1"},{"id":"text-embedding-3-small"},{"id":"whisper-1"},{"id":"ft:gpt-4o-mini-transcribe:x"}]}).to_string();
    assert_eq!((parse_catalog(body.as_bytes(), true).unwrap().len(), parse_catalog(body.as_bytes(), false).unwrap().len()), (1, 4));
    assert!(parse_catalog(br#"{"data":[{"id":"text-embedding-3-small"}]}"#, true).is_err());

    let trap = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let loc = format!("Location: http://{}/stolen\r\n", trap.local_addr().unwrap());
    for st in [302, 401] {
        let (base, t) = server(st, &loc, "fixture-secret".into()).await;
        let err = discover(&base, "fixture-secret", &empty, false, false).await.unwrap_err().to_string();
        assert!(err.contains(&format!("HTTP {st}")) && !err.contains("fixture-secret"));
        t.await.unwrap();
    }
    assert!(tokio::time::timeout(std::time::Duration::from_millis(30), trap.accept()).await.is_err());

    for (b, want) in [
        ("fixture-secret".into(), "invalid model catalog"),
        (r#"{"data":[]}"#.into(), "no available models"),
        (r#"{"x":[]}"#.into(), "no model catalog"),
        ("x".repeat(1_048_577), "exceeds its size limit"),
    ] {
        let (base, t) = server(200, "", b).await;
        let err = discover(&base, "fixture-secret", &empty, false, false).await.unwrap_err().to_string();
        assert!(err.contains(want) && !err.contains("fixture-secret"));
        t.await.unwrap();
    }
    let mut exact = r#"{"data":[{"id":"m"}]}"#.to_string();
    exact.extend(std::iter::repeat_n(' ', 1_048_576 - exact.len()));
    let (base, t) = server(200, "", exact).await;
    assert_eq!(discover(&base, "s", &empty, false, false).await.unwrap()[0]["id"], "m");
    t.await.unwrap();

    let longest = "m".repeat(256);
    let ids = json!({"data":[{"id":""},{"id":"m".repeat(257)},{"id":"a\nb"},{"id":42},{"id":longest}]}).to_string();
    assert_eq!(parse_catalog(ids.as_bytes(), false).unwrap(), vec![json!({"id":longest})]);

    for st in [404, 405] {
        let (base, t) = server(st, "", String::new()).await;
        assert!(discover(&base, "s", &empty, false, false).await.unwrap().is_empty());
        t.await.unwrap();
    }
    for hdr in ["Cookie", "X-Auth-Token", "X-Secret", "X-Password", "X-Credential"] {
        let mut h = empty.clone();
        h.insert(hdr.into(), json!("old-secret"));
        let err = discover("http://127.0.0.1:9", "s", &h, false, false).await.unwrap_err().to_string();
        assert!(err.contains("additional credentials") && !err.contains("old-secret"));
    }
    for bad in ["http://example.com/v1", "https://u:secret@example.com/v1", "https://example.com/v1?k=secret", "file:///tmp/secret"] {
        let err = validate_url(bad).unwrap_err();
        assert!(err.contains("HTTPS") && !err.contains("secret"));
    }
    for ok in ["https://example.com/v1", "http://localhost/v1", "http://127.0.0.1/v1", "http://[::1]/v1"] {
        validate_url(ok).unwrap();
    }

    for meta in [json!({"max_completion_tokens":32768}), json!({"max_output_tokens":32768}), json!({"max_tokens":32768}), json!({"top_provider":{"max_completion_tokens":32768}})] {
        for (win, want) in [(1_048_576, 32768), (65536, 16384), (8192, 4096)] {
            let mut cat = Vec::new();
            record_model(&mut cat, "m", win, &meta, None);
            assert_eq!(cat[0]["max_tokens"], want);
        }
    }
    let mut cat = vec![json!({"id":"m","context_tokens":1,"max_tokens":2048})];
    record_model(&mut cat, "m", 131072, &json!({"max_tokens":65536}), None);
    assert_eq!(cat[0]["max_tokens"], 2048);
    let mut c2 = Vec::new();
    record_model(&mut c2, "m", 131072, &json!({"max_completion_tokens":32768}), Some(4096));
    assert!(c2[0].get("max_tokens").is_none());

    for (name, wire) in [("openai", "responses"), ("anthropic", "anthropic"), ("fixture", "chat_completions")] {
        let mut ex = json!({"models":[{"id":"x"}],"compat":{"omit_temperature":false},"wire_api":"chat_completions"});
        let orig = ex.clone();
        api_defaults(&mut ex, name, false).unwrap();
        assert_eq!(ex, orig);
        let mut fr = json!({});
        api_defaults(&mut fr, name, true).unwrap();
        assert_eq!(fr["wire_api"], wire);
    }
}

#[cfg(unix)]
#[test]
fn forced_setup_exit_restores_terminal_input() {
    use std::io::Read;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::process::CommandExt;
    use std::process::Command;
    const TEST: &str = "setup::tests::forced_setup_exit_restores_terminal_input";
    const ROLE: &str = "OPENMAX_SETUP_SIGNAL_PROBE";
    const FLAGS: libc::tcflag_t = libc::ECHO | libc::ICANON;
    fn mode() -> libc::tcflag_t {
        let mut t = std::mem::MaybeUninit::<libc::termios>::uninit();
        assert_eq!(unsafe { libc::tcgetattr(0, t.as_mut_ptr()) }, 0);
        unsafe { t.assume_init().c_lflag }
    }
    match std::env::var(ROLE).as_deref() {
        Ok(role @ ("worker" | "worker-tui")) => {
            let _q = crate::watch_quit_signals(role == "worker-tui");
            let _i = InputMode::enter().unwrap();
            println!("SETUP_READY={}", std::process::id());
            loop { std::thread::park(); }
        }
        Ok("owner") => {
            let orig = mode();
            let inp = InputMode::enter().unwrap();
            assert_eq!(mode() & FLAGS, 0);
            drop(inp);
            assert_eq!(mode() & FLAGS, orig & FLAGS);
            for role in ["worker", "worker-tui"] {
                let mut w = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", TEST, "--nocapture"]).env(ROLE, role)
                    .stdout(std::process::Stdio::piped()).spawn().unwrap();
                let mut rd = std::io::BufReader::new(w.stdout.take().unwrap());
                loop {
                    let mut l = String::new();
                    assert!(std::io::BufRead::read_line(&mut rd, &mut l).unwrap() > 0);
                    if l.contains("SETUP_READY=") {
                        print!("{l}");
                        std::io::stdout().flush().unwrap();
                        break;
                    }
                }
                let st = w.wait().unwrap();
                assert!(st.code().is_some_and(|c| [128 + libc::SIGTERM, 128 + libc::SIGUSR1].contains(&c)));
                assert_eq!(mode() & FLAGS, orig & FLAGS);
            }
            return;
        }
        _ => {}
    }
    let (mut m, mut s) = (-1, -1);
    assert_eq!(unsafe { libc::openpty(&mut m, &mut s, std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) }, 0);
    let (mut master, slave) = unsafe { (std::fs::File::from_raw_fd(m), std::fs::File::from_raw_fd(s)) };
    for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) }, 0);
    }
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", TEST, "--nocapture"]).env(ROLE, "owner")
        .stdin(slave.try_clone().unwrap()).stdout(slave.try_clone().unwrap()).stderr(slave);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut owner = cmd.spawn().unwrap();
    drop(cmd);
    let dl = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let (mut out, mut worker, mut status, mut closed) = (Vec::new(), None, None, false);
    let mut drain = |ms, out: &mut Vec<u8>, closed: &mut bool| {
        let mut pfd = libc::pollfd { fd: master.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if !*closed && unsafe { libc::poll(&mut pfd, 1, ms) } > 0 {
            let mut b = [0; 8192];
            match master.read(&mut b) {
                Ok(n) if n > 0 => out.extend_from_slice(&b[..n]),
                _ => *closed = true,
            }
        }
    };
    while std::time::Instant::now() < dl {
        drain(10, &mut out, &mut closed);
        if closed { std::thread::sleep(std::time::Duration::from_millis(5)); }
        if let Some((_, l)) = String::from_utf8_lossy(&out).rsplit_once("SETUP_READY=") {
            if let Some((pid, _)) = l.split_once('\n') {
                let pid = pid.trim().parse::<libc::pid_t>().unwrap();
                if worker != Some(pid) {
                    worker = Some(pid);
                    assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
                    assert_eq!(unsafe { libc::kill(pid, libc::SIGUSR1) }, 0);
                }
            }
        }
        status = owner.try_wait().unwrap();
        if status.is_some() {
            while !closed {
                let prev = out.len();
                drain(0, &mut out, &mut closed);
                if out.len() == prev { break; }
            }
            break;
        }
    }
    if status.is_none() {
        unsafe { libc::kill(-(owner.id() as libc::pid_t), libc::SIGKILL); }
        drop(master);
    }
    let _ = owner.wait();
    assert!(status.is_some_and(|s| s.success()), "{}", String::from_utf8_lossy(&out));
    assert_eq!(out.windows(8).filter(|b| *b == b"\x1b[?2004l").count(), 3);
}
