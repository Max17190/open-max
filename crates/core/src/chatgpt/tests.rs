use super::*;
use std::sync::{Arc, Mutex};

struct Scratch(PathBuf);
impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("omx-oauth-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for Scratch {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

fn fields(q: &str) -> BTreeMap<String, String> {
    reqwest::Url::parse(&format!("http://127.0.0.1/?{q}")).unwrap().query_pairs().into_owned().collect()
}

fn signed(claims: &Value) -> String {
    let key = signature::RsaKeyPair::from_pkcs8(include_bytes!("test-key.der")).unwrap();
    let input = format!("{}.{}", B64.encode(br#"{"alg":"RS256","kid":"fixture"}"#), B64.encode(claims.to_string()));
    let mut sig = vec![0; key.public().modulus_len()];
    key.sign(&signature::RSA_PKCS1_SHA256, &SystemRandom::new(), input.as_bytes(), &mut sig).unwrap();
    format!("{input}.{}", B64.encode(sig))
}

fn keys() -> Value {
    let hex = "C0A906F336EC6E65DA1306CA7D59739CC140EB5A5C6A093AAAC6CE4085D77EE0A9FA52D3CBA69CC2D4287CF98195CBE5E752AE142AC30591865E0F0644C83AC998582C5A302EF5488495757EF2216C134A4D005A04A3FE1BB65EC80366E2D301DCD1643CE029AF51B814EAB625F71887EFCF5D8EFB73DCF92E7A465723E491D44795F54A573EBD699B1A892D79119692D87FF1977ABF15231CE2CB7A6865895502777D8C57A7D4FEE9F47C89BDC768DD0F11F15D5CB569A710DA57E509237AF82C5A418F8B24DC02B30C314BF5183A157736B9253768BD1F4614CC5FC5EEBB3CC8099D243B0B671359C9B53C55307FB2B9A57AD2A81B912F10857BB8E6016043";
    let n: Vec<_> = (0..hex.len()).step_by(2).map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap()).collect();
    json!({"keys":[{"kty":"RSA","kid":"fixture","alg":"RS256","use":"sig","n":B64.encode(n),"e":"AQAB"}]})
}

fn claims(nonce: &str) -> Value {
    json!({"iss":ISSUER,"aud":"issued-client","sub":"user-1","iat":now(),"exp":now()+3600,"nonce":nonce,"email":"f@example.invalid"})
}

fn token_body(id: &str) -> Value {
    json!({"token_type":"Bearer","access_token":"new-access","refresh_token":"rotated-refresh","id_token":id,"expires_in":3600,"scope":SCOPES})
}

async fn write_json(sock: &mut tokio::net::TcpStream, status: u16, body: &Value) {
    let s = body.to_string();
    let msg = format!("HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{s}", s.len());
    sock.write_all(msg.as_bytes()).await.unwrap();
}

async fn read_http(sock: &mut tokio::net::TcpStream) -> (String, String) {
    let mut bytes = Vec::new();
    loop {
        let mut buf = [0; 4096];
        let n = sock.read(&mut buf).await.unwrap();
        assert!(n > 0);
        bytes.extend_from_slice(&buf[..n]);
        if let Some(end) = bytes.windows(4).position(|w| w == b"\r\n\r\n") {
            let head = String::from_utf8(bytes[..end].to_vec()).unwrap();
            let len: usize = head.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse().unwrap())).unwrap_or(0);
            if bytes.len() >= end + 4 + len {
                return (head, String::from_utf8(bytes[end + 4..end + 4 + len].to_vec()).unwrap());
            }
        }
    }
}

async fn serve(count: usize, reply: impl Fn(&str, &str, &str) -> (u16, Value) + Send + 'static) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let origin = base.clone();
    let job = tokio::spawn(async move {
        tokio::time::timeout(Duration::from_secs(10), async move {
            for _ in 0..count {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (head, body) = read_http(&mut sock).await;
                let (st, val) = reply(head.split_whitespace().nth(1).unwrap(), &body, &origin);
                write_json(&mut sock, st, &val).await;
            }
        }).await.unwrap();
    });
    (base, job)
}

pub(crate) fn seeded(dir: &Path) -> Connection {
    let tokens = Tokens { access: "old-access".into(), refresh: "old-refresh".into(), id: "old-id".into(), scopes: SCOPES.into(), expires: 0 };
    let account = Account { client_id: "issued-client".into(), subject: "user-1".into(), email: "f@example.invalid".into(), tokens: Some(tokens) };
    save(dir, &Store { host: "urn:uuid:fixture".into(), accounts: BTreeMap::from([("main".into(), account)]) }).unwrap();
    connection(dir, "main").unwrap()
}

#[tokio::test]
async fn store_guards_jwt_and_callback_validation() {
    let s = Scratch::new();
    for bad in ["", "../main", "with space", &"x".repeat(65)] { assert!(connection(&s.0, bad).is_err()); }
    for url in ["https://wrong.invalid/r", "http://auth.openai.com/r", "https://auth.openai.com:8443/r", "https://u@auth.openai.com/r", "https://auth.openai.com/r#f"] {
        assert!(auth_endpoint(url, DISCOVERY).is_err());
    }

    // 1 MiB store size limit + mode 600 + no-symlink + redaction.
    let mut store = Store::default();
    store.host = "x".repeat(1_048_576 - serde_json::to_vec(&store).unwrap().len());
    save(&s.0, &store).unwrap();
    store.host.push('x');
    assert!(save(&s.0, &store).is_err());
    seeded(&s.0);
    assert_eq!(stored_tokens(&s.0).len(), 3);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        let p = s.0.join("chatgpt.json");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(connection(&s.0, "main").unwrap_err().contains("mode 600"));
        std::fs::rename(&p, s.0.join("moved")).unwrap();
        symlink(s.0.join("moved"), &p).unwrap();
        assert!(connection(&s.0, "main").is_err());
    }

    // Lock deadline (35s).
    let ld = Scratch::new();
    let _held = lock(&ld.0).await.unwrap();
    tokio::time::pause();
    let mut w = Box::pin(lock(&ld.0));
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    assert!(std::future::Future::poll(w.as_mut(), &mut cx).is_pending());
    tokio::time::advance(Duration::from_secs(35)).await;
    assert!(matches!(std::future::Future::poll(w.as_mut(), &mut cx), std::task::Poll::Ready(Err(_))));

    // JWT claims, key metadata, signature tamper, and OAuth callback guards.
    let valid = claims("nonce");
    assert!(validate_id(&signed(&valid), &keys(), "issued-client", "nonce").is_ok());
    for (k, v) in [
        ("iss", json!("https://x")), ("aud", json!("wrong")), ("nonce", json!("wrong")),
        ("exp", json!(now() - 1)), ("sub", json!("")), ("iat", json!(now() + 120)),
        ("nbf", json!(now() + 60)), ("azp", json!("wrong")), ("aud", json!(["issued-client", "other"])),
    ] {
        let mut bad = valid.clone();
        bad[k] = v;
        assert!(validate_id(&signed(&bad), &keys(), "issued-client", "nonce").is_err(), "{k}");
    }
    let mut multi = valid.clone();
    multi["aud"] = json!(["issued-client", "other"]);
    multi["azp"] = json!("issued-client");
    assert!(validate_id(&signed(&multi), &keys(), "issued-client", "nonce").is_ok());
    for (k, v) in [("kty", "EC"), ("kid", "other"), ("use", "enc"), ("alg", "RS512")] {
        let mut bk = keys();
        bk["keys"][0][k] = json!(v);
        assert!(validate_id(&signed(&valid), &bk, "issued-client", "nonce").is_err());
    }
    let mut raw = signed(&valid).into_bytes();
    let idx = raw.len() - 10;
    raw[idx] ^= 1;
    assert!(validate_id(std::str::from_utf8(&raw).unwrap(), &keys(), "issued-client", "nonce").is_err());
    for q in ["state=x&code=c&client_id=issued-client", "state=s&state=s&code=c&client_id=issued-client", "state=s&code=c&client_id=dynamic_agent_client", "state=s&error=access_denied"] {
        assert!(callback(&format!("/auth/callback?{q}"), "s", Some("issued-client")).is_err());
    }
    assert_eq!(callback("/auth/callback?state=s&code=c", "s", Some("issued-client")).unwrap().1, "issued-client");
}

#[tokio::test]
async fn oauth_login_pkce_and_failed_returning_login() {
    let s = Scratch::new();
    let captured = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
    let cap = captured.clone();
    let (base, srv) = serve(3, move |path, body, origin| (200, match path {
        "/token" => {
            let (form, auth) = (fields(body), cap.lock().unwrap());
            assert_eq!((form["client_id"].as_str(), form["grant_type"].as_str(), form["resource"].as_str()), ("issued-client", "authorization_code", API));
            assert_eq!(auth["code_challenge"], B64.encode(digest::digest(&digest::SHA256, form["code_verifier"].as_bytes())));
            assert!(!form.contains_key("client_secret"));
            token_body(&signed(&claims(&auth["nonce"])))
        }
        "/discovery" => json!({"issuer":ISSUER,"jwks_uri":format!("{origin}/keys")}),
        "/keys" => keys(),
        _ => panic!("{path}"),
    })).await;

    let cb = Arc::new(Mutex::new(None));
    let task = cb.clone();
    let res = tokio::time::timeout(Duration::from_secs(5), login_at(&s.0, "main", |url| {
        let auth = fields(reqwest::Url::parse(url).unwrap().query().unwrap());
        *captured.lock().unwrap() = auth.clone();
        *task.lock().unwrap() = Some(tokio::spawn(async move {
            let c = reqwest::Client::builder().no_proxy().build().unwrap();
            let mut r = reqwest::Url::parse(&auth["redirect_uri"]).unwrap();
            let mut big = tokio::net::TcpStream::connect(("127.0.0.1", r.port().unwrap())).await.unwrap();
            big.write_all(&vec![b'x'; 17000]).await.unwrap();
            let mut rep = [0; 32];
            let n = big.read(&mut rep).await.unwrap();
            assert!(String::from_utf8_lossy(&rep[..n]).starts_with("HTTP/1.1 400"));
            r.query_pairs_mut().extend_pairs([("state", "wrong"), ("code", "x"), ("client_id", "issued-client")]);
            assert_eq!(c.get(r.clone()).send().await.unwrap().status(), 400);
            r.set_query(None);
            r.query_pairs_mut().extend_pairs([("state", auth["state"].as_str()), ("code", "ok"), ("client_id", "issued-client")]);
            assert_eq!(c.get(r).send().await.unwrap().status(), 200);
        }));
    }, &format!("{base}/token"), &format!("{base}/discovery"))).await.unwrap().unwrap();
    assert!(res.plan_enabled);
    let handle = cb.lock().unwrap().take().unwrap();
    handle.await.unwrap();
    srv.await.unwrap();
    assert!(!status(&s.0).unwrap().join(" ").contains("new-access"));

    // Failed returning login (changed subject / wrong nonce / declined) leaves credentials unchanged.
    for scen in ["changed-sub", "wrong-nonce", "declined"] {
        let rs = Scratch::new();
        seeded(&rs.0);
        let before = std::fs::read(rs.0.join("chatgpt.json")).unwrap();
        let am = Arc::new(Mutex::new(BTreeMap::<String, String>::new()));
        let cap = am.clone();
        let (base, srv) = serve(if scen == "declined" { 0 } else { 3 }, move |path, _, origin| (200, match path {
            "/token" => {
                let nonce = if scen == "changed-sub" { cap.lock().unwrap()["nonce"].clone() } else { "bad".into() };
                let mut id = claims(&nonce);
                if scen == "changed-sub" { id["sub"] = json!("other"); }
                token_body(&signed(&id))
            }
            "/discovery" => json!({"issuer":ISSUER,"jwks_uri":format!("{origin}/keys")}),
            "/keys" => keys(),
            _ => panic!("{path}"),
        })).await;
        let cb = Arc::new(Mutex::new(None));
        let task = cb.clone();
        let out = tokio::time::timeout(Duration::from_secs(5), login_at(&rs.0, "main", |url| {
            let auth = fields(reqwest::Url::parse(url).unwrap().query().unwrap());
            *am.lock().unwrap() = auth.clone();
            *task.lock().unwrap() = Some(tokio::spawn(async move {
                let mut r = reqwest::Url::parse(&auth["redirect_uri"]).unwrap();
                r.query_pairs_mut().append_pair("state", &auth["state"]);
                if scen == "declined" { r.query_pairs_mut().append_pair("error", "access_denied"); }
                else { r.query_pairs_mut().append_pair("code", "ok"); }
                let _ = reqwest::Client::builder().no_proxy().build().unwrap().get(r).send().await;
            }));
        }, &format!("{base}/token"), &format!("{base}/discovery"))).await.unwrap();
        assert!(out.is_err() && std::fs::read(rs.0.join("chatgpt.json")).unwrap() == before);
        let handle = cb.lock().unwrap().take().unwrap();
    handle.await.unwrap();
        srv.await.unwrap();
    }
}

#[tokio::test]
async fn refresh_rotation_errors_abort_and_logout() {
    let client = http().unwrap();
    let s = Scratch::new();
    let auth = seeded(&s.0);
    let (url, srv) = serve(1, |_, body, _| {
        assert_eq!(fields(body)["refresh_token"], "old-refresh");
        (200, token_body("renewed-id"))
    }).await;
    let (a, b, c) = tokio::join!(auth.access_at(&client, &url), auth.access_at(&client, &url), auth.access_at(&client, &url));
    assert_eq!((a.unwrap(), b.unwrap(), c.unwrap()), ("new-access".into(), "new-access".into(), "new-access".into()));
    srv.await.unwrap();
    assert_eq!(load(&s.0).unwrap().accounts["main"].tokens.as_ref().unwrap().refresh, "rotated-refresh");

    // 503 retains tokens; invalid_grant clears without leaking description; missing plan scope blocks.
    for (code, err, retains) in [(503, "temporarily_unavailable", true), (400, "invalid_grant", false)] {
        let auth = seeded(&s.0);
        let (url, srv) = serve(1, move |_, _, _| (code, json!({"error":err,"description":"secret"}))).await;
        assert!(!auth.access_at(&client, &url).await.unwrap_err().contains("secret"));
        assert_eq!(load(&s.0).unwrap().accounts["main"].tokens.is_some(), retains);
        srv.await.unwrap();
    }
    let pa = seeded(&s.0);
    let (url, srv) = serve(1, |_, _, _| { let mut b = token_body("id"); b["scope"] = json!("openid"); (200, b) }).await;
    assert_eq!(pa.access_at(&client, &url).await.unwrap_err(), PLAN_DISABLED);
    assert_eq!(connection(&s.0, "main").unwrap_err(), PLAN_DISABLED);
    srv.await.unwrap();

    // Bad lifetimes / oversized refresh response preserve credentials.
    for scen in ["zero", "long", "over"] {
        let is = Scratch::new();
        let ia = seeded(&is.0);
        let before = std::fs::read(is.0.join("chatgpt.json")).unwrap();
        let (url, srv) = serve(1, move |_, _, _| {
            let mut b = token_body("id");
            match scen {
                "zero" => b["expires_in"] = json!(0),
                "long" => b["expires_in"] = json!(86401),
                _ => b["padding"] = json!("x".repeat(LIMIT)),
            }
            (200, b)
        }).await;
        assert!(ia.access_at(&client, &url).await.is_err() && std::fs::read(is.0.join("chatgpt.json")).unwrap() == before);
        srv.await.unwrap();
    }

    // Aborting a waiter still persists rotated credentials.
    let cs = Scratch::new();
    let ca = seeded(&cs.0);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let curl = format!("http://{}", listener.local_addr().unwrap());
    let ((rtx, rrx), (gtx, grx)) = (tokio::sync::oneshot::channel(), tokio::sync::oneshot::channel());
    let srv = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = read_http(&mut sock).await;
        rtx.send(()).unwrap();
        grx.await.unwrap();
        write_json(&mut sock, 200, &token_body("renewed-id")).await;
    });
    let (a2, c2, u2) = (ca.clone(), client.clone(), curl.clone());
    let waiter = tokio::spawn(async move { a2.access_at(&c2, &u2).await });
    rrx.await.unwrap();
    waiter.abort();
    let _ = waiter.await;
    gtx.send(()).unwrap();
    assert_eq!(ca.access_at(&client, &curl).await.unwrap(), "new-access");
    srv.await.unwrap();

    // Logout clears local tokens while retaining client registration, both when revocation succeeds (200)
    // and when remote revocation fails after retry delay (503 -> `not confirmed` warning).
    for succeeds in [true, false] {
        let ls = Scratch::new();
        let la = seeded(&ls.0);
        let prev = Arc::new(Mutex::new(None::<std::time::Instant>));
        let prev_c = prev.clone();
        let (base, srv) = serve(if succeeds { 2 } else { 3 }, move |path, body, origin| match path {
            "/discovery" => (200, json!({"issuer":ISSUER,"revocation_endpoint":format!("{origin}/revoke")})),
            "/revoke" => {
                let mut last = prev_c.lock().unwrap();
                if let Some(t0) = *last {
                    assert!(std::time::Instant::now().duration_since(t0) >= Duration::from_millis(250));
                }
                *last = Some(std::time::Instant::now());
                assert_eq!(fields(body)["token"], "old-refresh");
                (if succeeds { 200 } else { 503 }, json!({}))
            }
            _ => panic!("{path}"),
        }).await;
        let msg = logout_at(&ls.0, "main", &format!("{base}/discovery")).await.unwrap();
        assert_eq!(msg.contains("not confirmed"), !succeeds, "{msg}");
        let st = load(&ls.0).unwrap();
        assert!(st.accounts["main"].tokens.is_none() && identity(&st.accounts["main"]) == la.identity);
        srv.await.unwrap();
    }
}

#[cfg(unix)]
#[test]
#[ignore = "child process for refresh_shutdown_waits_for_rotated_credentials"]
fn refresh_shutdown_child() {
    let dir = PathBuf::from(std::env::var_os("OPENMAX_REFRESH_TEST_DIR").unwrap());
    let url = std::env::var("OPENMAX_REFRESH_TEST_URL").unwrap();
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).unwrap();
        let auth = seeded(&dir);
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let waiter = tokio::spawn(async move { auth.access_at(&client, &url).await });
        sig.recv().await;
        waiter.abort();
        let _ = waiter.await;
        finish_refreshes().await;
        assert!(connection(&dir, "main").unwrap().access().await.unwrap_err().contains("shutting down"));
        std::process::exit(0);
    });
}

#[cfg(unix)]
#[tokio::test]
async fn refresh_shutdown_waits_for_rotated_credentials() {
    let s = Scratch::new();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "chatgpt::tests::refresh_shutdown_child", "--ignored"])
        .env("OPENMAX_REFRESH_TEST_DIR", &s.0)
        .env("OPENMAX_REFRESH_TEST_URL", url)
        .stdout(std::process::Stdio::null())
        .spawn().unwrap();
    let check = tokio::time::timeout(Duration::from_secs(5), async {
        let (mut sock, _) = listener.accept().await.unwrap();
        let (_, body) = read_http(&mut sock).await;
        assert!(body.contains("old-refresh"));
        assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGINT) }, 0);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(child.try_wait().unwrap().is_none());
        write_json(&mut sock, 200, &token_body("renewed-id")).await;
        while child.try_wait().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(load(&s.0).unwrap().accounts["main"].tokens.as_ref().unwrap().refresh, "rotated-refresh");
    }).await;
    let _ = child.kill();
    let _ = child.wait();
    check.unwrap();
}

#[tokio::test]
async fn catalog_limits_and_fixed_endpoint_guards() {
    use crate::{config::Settings, providers};
    let s = Scratch::new();
    seeded(&s.0);
    let local = json!({"base_url":"http://127.0.0.1:9000","api_key":"separate-key","models":[{"id":"local"}]});
    let ppath = s.0.join("providers.json");
    std::fs::write(&ppath, json!({"providers":{"local":local}}).to_string()).unwrap();

    let catalog = json!({"models":[{"slug":"m1","visibility":"list","context_window":0},{"slug":"m2","visibility":"list","context_window":1},{"slug":"hide","visibility":"hide"}]});
    let models = save_catalog(&s.0, "main", &catalog).await.unwrap();
    assert_eq!((models.len(), models[0].context_tokens, models[1].context_tokens), (2, None, Some(1)));
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&ppath).unwrap()).unwrap();
    assert_eq!(file["providers"]["local"], local);
    file["providers"]["chatgpt-main"]["models"][0]["context_tokens"] = json!(4096);
    std::fs::write(&ppath, file.to_string()).unwrap();
    assert_eq!(save_catalog(&s.0, "main", &catalog).await.unwrap()[0].context_tokens, Some(4096));

    let settings = Settings { provider: Some("chatgpt-main".into()), model: "m1".into(), api_key: Some("no-inherit".into()), context_tokens: Some(32768), ..Default::default() };
    let ep = providers::resolve(&settings, &s.0).unwrap();
    assert!(ep.api_key.is_none() && ep.chatgpt.is_some());
    let mut store = load(&s.0).unwrap();
    store.accounts.get_mut("main").unwrap().tokens.as_mut().unwrap().expires = now() + 3600;
    save(&s.0, &store).unwrap();
    for guard in ["headers", "api_key", "base_url", "wire_api"] {
        let mut ep = ep.clone();
        if guard == "wire_api" { ep.wire_api = providers::WireApi::ChatCompletions; }
        let mut c = crate::client::ChatClient::from_endpoint(&ep);
        match guard {
            "headers" => c.headers.push(("X-T".into(), "1".into())),
            "api_key" => c.api_key = Some("k".into()),
            "base_url" => c.base_url = "https://wrong.invalid/v1".into(),
            _ => {}
        }
        let tok = Arc::new(crate::state::CancelToken::default());
        tok.cancel();
        let err = c.stream_chat(&[], c.reply_reserve, "[]", tok, |_| {}).await.err().unwrap();
        assert!(err.contains("fixed OpenAI endpoint"), "{guard}");
    }

    for (k, v) in [("chatgpt_account", json!("other")), ("base_url", json!("https://x")), ("headers", json!({"X":"1"})), ("api_key", json!("k")), ("wire_api", json!("chat_completions"))] {
        let mut bad = file.clone();
        bad["providers"]["chatgpt-main"][k] = v;
        std::fs::write(&ppath, bad.to_string()).unwrap();
        assert!(providers::resolve(&settings, &s.0).is_err(), "{k}");
    }
}
