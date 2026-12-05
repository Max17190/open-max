use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD as B64, Engine};
use futures_util::StreamExt;
use ring::{digest, rand::{SecureRandom, SystemRandom}, signature};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::providers::ProviderModel;
use crate::sessions::unix_now as now;

pub const API: &str = "https://api.openai.com/v1";
const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const DISCOVERY: &str = "https://auth.openai.com/.well-known/openid-configuration";
const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const DIRECT: &str = "chatgpt.tokens.use.direct";
const LIMIT: usize = 1024 * 1024;
const PLAN_DISABLED: &str = "ChatGPT plan use is disabled; run openmax --chatgpt login with this account label to enable it, or select an API-key provider";

static STOPPING: AtomicBool = AtomicBool::new(false);
static PENDING: AtomicUsize = AtomicUsize::new(0);
static SETTLED: tokio::sync::Notify = tokio::sync::Notify::const_new();
struct Pending;
impl Drop for Pending {
    fn drop(&mut self) {
        PENDING.fetch_sub(1, Ordering::SeqCst);
        SETTLED.notify_waiters();
    }
}

pub async fn finish_refreshes() {
    STOPPING.store(true, Ordering::SeqCst);
    while PENDING.load(Ordering::SeqCst) != 0 {
        let settled = SETTLED.notified();
        tokio::pin!(settled);
        settled.as_mut().enable();
        if PENDING.load(Ordering::SeqCst) == 0 { return; }
        settled.await;
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Store { host: String, accounts: BTreeMap<String, Account> }
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Account {
    client_id: String,
    subject: String,
    email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tokens: Option<Tokens>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Tokens { access: String, refresh: String, id: String, scopes: String, expires: u64 }
#[derive(Clone, Debug)]
pub struct Connection { dir: PathBuf, account: String, pub identity: String }
pub struct Login { pub message: String, pub plan_enabled: bool }

fn plan_enabled(t: &Tokens) -> bool { t.scopes.split_whitespace().any(|s| s == DIRECT) }
fn identity(a: &Account) -> String { format!("{}:{}", a.client_id, a.subject) }
fn label(account: &str) -> Result<(), String> {
    if account.is_empty() || account.len() > 64 || !account.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return Err("account label must be 1 to 64 letters, digits, hyphens or underscores".into());
    }
    Ok(())
}

fn http() -> Result<reqwest::Client, String> {
    static HTTP: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
    if let Some(c) = HTTP.get() { return Ok(c.clone()); }
    let b = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30));
    #[cfg(test)]
    let b = b.no_proxy();
    let client = b.build().map_err(|_| "cannot initialize ChatGPT authentication client")?;
    let _ = HTTP.set(client.clone());
    Ok(client)
}

type ChatGptCache = HashMap<PathBuf, (crate::tools::StatStamp, Arc<Store>)>;
static CHATGPT_CACHE: OnceLock<Mutex<ChatGptCache>> = OnceLock::new();
static EMPTY_STORE: OnceLock<Arc<Store>> = OnceLock::new();

fn empty_store() -> Arc<Store> {
    Arc::clone(EMPTY_STORE.get_or_init(|| Arc::new(Store::default())))
}

fn invalidate_cache(dir: &Path) {
    if let Some(m) = CHATGPT_CACHE.get() {
        m.lock().unwrap_or_else(|e| e.into_inner()).remove(&dir.join("chatgpt.json"));
    }
}

fn check_meta(meta: &std::fs::Metadata) -> Result<(), String> {
    if !meta.file_type().is_file() { return Err("ChatGPT credentials must be a regular file".into()); }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.permissions().mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err("ChatGPT credentials must be owned by this user with mode 600".into());
        }
    }
    Ok(())
}

fn load_cached(dir: &Path) -> Result<Arc<Store>, String> {
    let path = dir.join("chatgpt.json");
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            if let Some(m) = CHATGPT_CACHE.get() {
                let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
                if g.contains_key(&path) { g.remove(&path); }
            }
            return Ok(empty_store());
        }
        Ok(meta) => {
            check_meta(&meta)?;
            if let Some(cur) = crate::tools::stat_stamp(&meta) {
                let g = CHATGPT_CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
                if let Some((_, store)) = g.get(&path).filter(|(st, _)| *st == cur) {
                    return Ok(Arc::clone(store));
                }
            }
        }
        Err(_) => return Err("cannot read ChatGPT credential file".into()),
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(&path) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(empty_store()),
        Err(_) => return Err("cannot read ChatGPT credential file".into()),
    };
    let meta = file.metadata().map_err(|_| "cannot inspect ChatGPT credential file")?;
    check_meta(&meta)?;
    let pre = crate::tools::stat_stamp(&meta);
    let mut bytes = Vec::new();
    let mut reader = file.take(LIMIT as u64 + 1);
    reader.read_to_end(&mut bytes).map_err(|_| "cannot read ChatGPT credentials")?;
    let file = reader.into_inner();
    if bytes.len() > LIMIT { return Err("ChatGPT credential file exceeds its size limit".into()); }
    let store: Arc<Store> = Arc::new(serde_json::from_slice(&bytes).map_err(|_| "invalid ChatGPT credential file")?);
    let post = pre.filter(|s| file.metadata().ok().as_ref().and_then(crate::tools::stat_stamp) == Some(*s));
    let mut g = CHATGPT_CACHE.get_or_init(Default::default).lock().unwrap_or_else(|e| e.into_inner());
    if let Some(st) = post {
        if g.len() >= 32 && !g.contains_key(&path) { g.clear(); }
        g.insert(path, (st, Arc::clone(&store)));
    } else {
        g.remove(&path);
    }
    Ok(store)
}

fn load(dir: &Path) -> Result<Store, String> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = match opts.open(dir.join("chatgpt.json")) {
        Ok(f) => f,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Store::default()),
        Err(_) => return Err("cannot read ChatGPT credential file".into()),
    };
    let meta = file.metadata().map_err(|_| "cannot inspect ChatGPT credential file")?;
    check_meta(&meta)?;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes).map_err(|_| "cannot read ChatGPT credentials")?;
    if bytes.len() > LIMIT { return Err("ChatGPT credential file exceeds its size limit".into()); }
    serde_json::from_slice(&bytes).map_err(|_| "invalid ChatGPT credential file".into())
}

fn save(dir: &Path, store: &Store) -> Result<(), String> {
    let bytes = serde_json::to_vec(store).map_err(|_| "cannot encode ChatGPT credentials")?;
    if bytes.len() > LIMIT { return Err("ChatGPT credentials exceed their size limit".into()); }
    crate::sessions::replace_atomic(&dir.join("chatgpt.json"), &bytes, 0o600, |_| Ok(()))
        .map_err(|_| "cannot save ChatGPT credentials")?;
    invalidate_cache(dir);
    if let Ok(d) = File::open(dir) { let _ = d.sync_all(); }
    Ok(())
}

async fn lock(dir: &Path) -> Result<File, String> {
    std::fs::create_dir_all(dir).map_err(|_| "cannot create credential directory")?;
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts.open(dir.join("chatgpt.lock")).map_err(|_| "cannot open credential lock")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(35);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(20)).await
            }
            _ => return Err("ChatGPT credentials are busy; retry after the other operation finishes".into()),
        }
    }
}

pub fn connection(dir: &Path, account: &str) -> Result<Connection, String> {
    label(account)?;
    let store = load_cached(dir)?;
    let entry = store.accounts.get(account).filter(|a| a.tokens.is_some()).ok_or_else(|| {
        format!("ChatGPT account '{account}' is signed out; run openmax --chatgpt login --account {account}")
    })?;
    if !entry.tokens.as_ref().is_some_and(plan_enabled) { return Err(PLAN_DISABLED.into()); }
    Ok(Connection { dir: dir.into(), account: account.into(), identity: identity(entry) })
}

async fn read_json(response: reqwest::Response) -> Result<Value, String> {
    let status = response.status();
    let (mut bytes, mut stream) = (Vec::new(), response.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "ChatGPT response interrupted")?;
        if chunk.len() > LIMIT.saturating_sub(bytes.len()) {
            return Err("ChatGPT response exceeds its size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes)
        .map_err(|_| format!("ChatGPT returned HTTP {status} without valid JSON"))?;
    if !status.is_success() {
        let code = value["error"].as_str().or_else(|| value["error"]["code"].as_str()).unwrap_or("");
        let terminal = matches!(
            code,
            "invalid_grant" | "invalid_refresh_token" | "token_expired"
                | "refresh_token_expired" | "refresh_token_invalidated" | "refresh_token_reused"
        );
        return Err(if terminal {
            "ChatGPT session expired or was revoked; sign in again".into()
        } else {
            format!("ChatGPT request failed (HTTP {status}); check account access and retry")
        });
    }
    Ok(value)
}

async fn token_request(http: &reqwest::Client, url: &str, fields: &[(&str, &str)]) -> Result<Value, String> {
    let r = http.post(url).form(fields).send().await.map_err(|_| "ChatGPT token request failed; credentials retained")?;
    read_json(r).await
}

fn tokens(value: &Value, previous_id: Option<&str>) -> Result<Tokens, String> {
    let field = |k: &str| {
        value[k].as_str().filter(|s| !s.is_empty()).map(str::to_string)
            .ok_or_else(|| format!("ChatGPT token response lacks {k}"))
    };
    let scopes = field("scope")?;
    if !value["token_type"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("Bearer")) {
        return Err("ChatGPT returned an unsupported token type".into());
    }
    let lifetime = value["expires_in"].as_u64().filter(|&n| n > 0 && n <= 86400)
        .ok_or("ChatGPT returned an invalid token lifetime")?;
    Ok(Tokens {
        access: field("access_token")?,
        refresh: field("refresh_token")?,
        id: value["id_token"].as_str().or(previous_id).ok_or("ChatGPT response lacks ID token")?.into(),
        scopes,
        expires: now().saturating_add(lifetime),
    })
}

impl Connection {
    pub async fn access(&self) -> Result<String, String> { self.access_at(&http()?, TOKEN).await }
    async fn access_at(&self, http: &reqwest::Client, token_url: &str) -> Result<String, String> {
        // Detached task completes rotation even if waiting turn cancels.
        let (conn, http, url) = (self.clone(), http.clone(), token_url.to_string());
        PENDING.fetch_add(1, Ordering::SeqCst);
        let pending = Pending;
        if STOPPING.load(Ordering::SeqCst) { return Err("ChatGPT authentication is shutting down".into()); }
        tokio::spawn(async move {
            let _pending = pending;
            conn.renew(&http, &url).await
        }).await.map_err(|_| "ChatGPT credential refresh task failed")?
    }
    async fn renew(&self, http: &reqwest::Client, token_url: &str) -> Result<String, String> {
        let _lock = lock(&self.dir).await?;
        let mut store = load(&self.dir)?;
        let account = store.accounts.get_mut(&self.account).ok_or("ChatGPT account no longer exists")?;
        if identity(account) != self.identity { return Err("ChatGPT account changed; start a new turn".into()); }
        let old = account.tokens.as_ref().ok_or("ChatGPT account is signed out")?;
        if !plan_enabled(old) { return Err(PLAN_DISABLED.into()); }
        if old.expires > now() + 60 { return Ok(old.access.clone()); }
        let fields = [
            ("grant_type", "refresh_token"), ("client_id", account.client_id.as_str()),
            ("refresh_token", old.refresh.as_str()), ("resource", API),
        ];
        let value = match token_request(http, token_url, &fields).await {
            Ok(v) => v,
            Err(e) => {
                if e.contains("expired or was revoked") {
                    account.tokens = None;
                    save(&self.dir, &store)?;
                }
                return Err(e);
            }
        };
        let renewed = tokens(&value, Some(&old.id))?;
        let (enabled, access) = (plan_enabled(&renewed), renewed.access.clone());
        account.tokens = Some(renewed);
        save(&self.dir, &store)?;
        if !enabled { return Err(PLAN_DISABLED.into()); }
        Ok(access)
    }
}

fn random() -> Result<String, String> {
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| "secure random source unavailable")?;
    Ok(B64.encode(bytes))
}

fn auth_endpoint<'a>(url: &'a str, discovery_url: &str) -> Result<&'a str, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "invalid authentication endpoint")?;
    let origin = reqwest::Url::parse(discovery_url).map_err(|_| "invalid discovery endpoint")?.origin();
    if parsed.origin() != origin || !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return Err("authentication endpoint is outside the trusted issuer".into());
    }
    Ok(url)
}

async fn discovery(http: &reqwest::Client, url: &str) -> Result<Value, String> {
    let r = http.get(url).send().await.map_err(|_| "cannot load OpenAI identity configuration")?;
    let v = read_json(r).await?;
    if v["issuer"] != ISSUER { return Err("unexpected OpenAI identity issuer".into()); }
    Ok(v)
}

fn validate_id(token: &str, keys: &Value, client: &str, nonce: &str) -> Result<Value, String> {
    let invalid = || "ChatGPT ID token failed identity validation".to_string();
    let parts: Vec<_> = token.split('.').collect();
    if parts.len() != 3 { return Err(invalid()); }
    let decode = |part: &str| B64.decode(part).map_err(|_| invalid());
    let header: Value = serde_json::from_slice(&decode(parts[0])?).map_err(|_| invalid())?;
    if header["alg"] != "RS256" { return Err(invalid()); }
    let kid = header["kid"].as_str().ok_or_else(invalid)?;
    let key = keys["keys"].as_array().and_then(|ks| ks.iter().find(|k| k["kid"] == kid && k["kty"] == "RSA")).ok_or_else(invalid)?;
    if key.get("use").is_some_and(|u| u != "sig") || key.get("alg").is_some_and(|a| a != "RS256") { return Err(invalid()); }
    let (n, e) = (decode(key["n"].as_str().ok_or_else(invalid)?)?, decode(key["e"].as_str().ok_or_else(invalid)?)?);
    let signed = format!("{}.{}", parts[0], parts[1]);
    signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(&signature::RSA_PKCS1_2048_8192_SHA256, signed.as_bytes(), &decode(parts[2])?)
        .map_err(|_| invalid())?;
    let claims: Value = serde_json::from_slice(&decode(parts[1])?).map_err(|_| invalid())?;
    let aud = claims["aud"] == client || claims["aud"].as_array().is_some_and(|a| a.iter().any(|v| v == client));
    let multi = claims["aud"].as_array().is_some_and(|a| a.len() > 1);
    let t = now();
    if claims["iss"] != ISSUER || !aud || claims["nonce"] != nonce
        || claims["exp"].as_u64().is_none_or(|exp| exp <= t)
        || claims["iat"].as_u64().is_none_or(|iat| iat > t + 60)
        || claims.get("nbf").is_some_and(|v| v.as_u64().is_none_or(|n| n > t))
        || claims["sub"].as_str().is_none_or(str::is_empty)
        || ((multi || claims.get("azp").is_some()) && claims["azp"] != client)
    {
        return Err(invalid());
    }
    Ok(claims)
}

fn callback(target: &str, state: &str, saved_client: Option<&str>) -> Result<(String, String), String> {
    if !target.starts_with("/auth/callback?") { return Err("invalid callback path".into()); }
    let url = reqwest::Url::parse(&format!("http://127.0.0.1{target}")).map_err(|_| "invalid callback")?;
    if url.path() != "/auth/callback" { return Err("invalid callback path".into()); }
    let pairs: Vec<_> = url.query_pairs().collect();
    let get = |key: &str| -> Result<Option<String>, String> {
        let vals: Vec<_> = pairs.iter().filter(|(k, _)| k == key).collect();
        if vals.len() > 1 { return Err("duplicate OAuth callback parameter".into()); }
        Ok(vals.first().map(|(_, v)| v.to_string()))
    };
    if get("state")?.as_deref() != Some(state) { return Err("OAuth state mismatch".into()); }
    if get("error")?.is_some() { return Err("ChatGPT authorization was declined".into()); }
    let issued = get("client_id")?;
    if saved_client.is_some_and(|s| issued.as_deref().is_some_and(|id| id != s)) {
        return Err("ChatGPT registration changed during sign-in".into());
    }
    let client = issued.or_else(|| saved_client.map(str::to_string))
        .filter(|s| !s.is_empty() && s != "dynamic_agent_client").ok_or("callback lacks issued client ID")?;
    let code = get("code")?.filter(|s| !s.is_empty()).ok_or("callback lacks authorization code")?;
    Ok((code, client))
}

pub async fn login(dir: &Path, name: &str, announce: impl FnOnce(&str)) -> Result<Login, String> {
    login_at(dir, name, announce, TOKEN, DISCOVERY).await
}

async fn login_at(dir: &Path, name: &str, announce: impl FnOnce(&str), token_url: &str, discovery_url: &str) -> Result<Login, String> {
    label(name)?;
    let (host, previous) = {
        let _lock = lock(dir).await?;
        let mut store = load(dir)?;
        if store.host.is_empty() {
            store.host = format!("urn:uuid:{}", uuid::Uuid::new_v4());
            save(dir, &store)?;
        }
        (store.host, store.accounts.get(name).cloned())
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.map_err(|_| "cannot start sign-in callback")?;
    let port = listener.local_addr().map_err(|_| "cannot read callback address")?.port();
    let redirect = format!("http://127.0.0.1:{port}/auth/callback");
    let (verifier, state, nonce) = (random()?, random()?, random()?);
    let challenge = B64.encode(digest::digest(&digest::SHA256, verifier.as_bytes()));
    let mut url = reqwest::Url::parse(AUTHORIZE).expect("static OAuth URL");
    let client = previous.as_ref().map(|a| a.client_id.as_str());
    url.query_pairs_mut().extend_pairs([
        ("client_id", client.unwrap_or("dynamic_agent_client")), ("ext_agent_host_id", &host),
        ("response_type", "code"), ("redirect_uri", &redirect), ("resource", API), ("scope", SCOPES),
        ("state", &state), ("nonce", &nonce), ("code_challenge", &challenge), ("code_challenge_method", "S256"),
    ]);
    if client.is_none() { url.query_pairs_mut().append_pair("agent_name_hint", "Open Max"); }
    if previous.as_ref().and_then(|a| a.tokens.as_ref()).is_some_and(|t| !plan_enabled(t)) {
        url.query_pairs_mut().append_pair("prompt", "consent");
    }
    announce(url.as_str());
    let received = timeout(Duration::from_secs(300), async {
        loop {
            let (mut socket, _) = listener.accept().await.map_err(|_| "sign-in callback failed")?;
            let req = timeout(Duration::from_secs(3), async {
                let mut bytes = Vec::new();
                loop {
                    let mut buf = [0; 1024];
                    let n = socket.read(&mut buf).await.map_err(|_| "callback read failed")?;
                    if n == 0 || bytes.len() + n > 16384 { return Err("invalid callback request"); }
                    bytes.extend_from_slice(&buf[..n]);
                    if bytes.windows(4).any(|w| w == b"\r\n\r\n") { return Ok(bytes); }
                }
            }).await;
            let result = match req {
                Ok(Ok(bytes)) => {
                    let text = String::from_utf8_lossy(&bytes);
                    let mut words = text.lines().next().unwrap_or("").split_whitespace();
                    if words.next() == Some("GET") { callback(words.next().unwrap_or(""), &state, client) }
                    else { Err("invalid callback method".into()) }
                }
                _ => Err("invalid callback request".into()),
            };
            let (status, msg) = if result.is_ok() {
                ("200 OK", "Sign-in received. Return to the terminal to complete validation.")
            } else {
                ("400 Bad Request", "Sign-in callback rejected. Return to the terminal.")
            };
            let reply = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}", msg.len());
            let _ = timeout(Duration::from_secs(1), socket.write_all(reply.as_bytes())).await;
            match result {
                Ok(v) => return Ok(v),
                Err(e) if e == "ChatGPT authorization was declined" => return Err(e),
                _ => {}
            }
        }
    }).await.map_err(|_| "ChatGPT sign-in timed out; run login again")??;
    let http = http()?;
    let fields = [
        ("grant_type", "authorization_code"), ("client_id", received.1.as_str()), ("code", received.0.as_str()),
        ("code_verifier", verifier.as_str()), ("redirect_uri", redirect.as_str()), ("resource", API),
    ];
    let credentials = tokens(&token_request(&http, token_url, &fields).await?, None)?;
    let enabled = plan_enabled(&credentials);
    let doc = discovery(&http, discovery_url).await?;
    let jwks = auth_endpoint(doc["jwks_uri"].as_str().ok_or("missing identity keys endpoint")?, discovery_url)?;
    let keys = read_json(http.get(jwks).send().await.map_err(|_| "cannot load OpenAI identity keys")?).await?;
    let claims = validate_id(&credentials.id, &keys, &received.1, &nonce)?;
    let subject = claims["sub"].as_str().ok_or("missing account identity")?.to_string();
    if previous.as_ref().is_some_and(|a| a.subject != subject) {
        return Err("signed-in identity differs from the selected account; use another account label".into());
    }
    let _lock = lock(dir).await?;
    let mut store = load(dir)?;
    if store.accounts.get(name) != previous.as_ref() {
        return Err("account changed during sign-in; retry".into());
    }
    store.accounts.insert(name.into(), Account {
        client_id: received.1, subject, email: claims["email"].as_str().unwrap_or("").into(), tokens: Some(credentials),
    });
    save(dir, &store)?;
    let message = if enabled {
        format!("ChatGPT account '{name}' connected. Eligible requests use your ChatGPT plan. Manage usage: https://chatgpt.com/settings/usage")
    } else {
        format!("ChatGPT account '{name}' signed in. {PLAN_DISABLED}")
    };
    Ok(Login { message, plan_enabled: enabled })
}

pub(crate) fn stored_tokens(dir: &Path) -> Vec<(String, String)> {
    let Ok(store) = load_cached(dir) else { return Vec::new() };
    store.accounts.iter()
        .filter_map(|(name, a)| Some((format!("ChatGPT {name} token"), a.tokens.as_ref()?)))
        .flat_map(|(label, t)| [&t.access, &t.refresh, &t.id].into_iter().map(move |tok| (label.clone(), tok.clone())))
        .collect()
}

pub fn status(dir: &Path) -> Result<Vec<String>, String> {
    Ok(load_cached(dir)?.accounts.iter().map(|(name, a)| {
        let state = match &a.tokens {
            Some(t) if plan_enabled(t) => "signed in",
            Some(_) => "signed in; ChatGPT plan disabled",
            None => "signed out",
        };
        let email = if a.email.is_empty() { String::new() } else { format!(" ({})", crate::text::one_line(&a.email)) };
        format!("{}: {state}{email}", crate::text::one_line(name))
    }).collect())
}

pub async fn logout(dir: &Path, name: &str) -> Result<String, String> { logout_at(dir, name, DISCOVERY).await }

async fn logout_at(dir: &Path, name: &str, discovery_url: &str) -> Result<String, String> {
    label(name)?;
    let _lock = lock(dir).await?;
    let mut store = load(dir)?;
    let account = store.accounts.get_mut(name).ok_or("unknown ChatGPT account")?;
    let mut revoked = account.tokens.is_none();
    if let Some(tokens) = &account.tokens {
        if let Ok(http) = http() {
            if let Ok(doc) = discovery(&http, discovery_url).await {
                if let Some(url) = doc["revocation_endpoint"].as_str().and_then(|u| auth_endpoint(u, discovery_url).ok()) {
                    let form = [("token", tokens.refresh.as_str()), ("token_type_hint", "refresh_token"), ("client_id", account.client_id.as_str())];
                    for attempt in 0..2 {
                        if attempt > 0 { tokio::time::sleep(Duration::from_millis(250)).await; }
                        if http.post(url).form(&form).send().await.is_ok_and(|r| r.status().as_u16() == 200) {
                            revoked = true;
                            break;
                        }
                    }
                }
            }
        }
    }
    account.tokens = None;
    save(dir, &store)?;
    Ok(if revoked {
        format!("ChatGPT account '{name}' signed out")
    } else {
        format!("ChatGPT account '{name}' signed out locally. Remote revocation was not confirmed; disconnect the app in ChatGPT Settings.")
    })
}

pub async fn models(dir: &Path, name: &str) -> Result<Value, String> {
    let token = connection(dir, name)?.access().await?;
    let r = http()?.get(format!("{API}/models")).bearer_auth(token).send().await.map_err(|_| "ChatGPT model discovery failed")?;
    read_json(r).await
}

pub async fn save_catalog(dir: &Path, name: &str, catalog: &Value) -> Result<Vec<ProviderModel>, String> {
    label(name)?;
    let pos = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0);
    let raw = catalog["models"].as_array().ok_or("ChatGPT returned no model catalog")?;
    crate::providers::edit_catalog(dir, |providers| {
        let key = format!("chatgpt-{name}");
        if let Some(ex) = providers.get(&key) {
            if ex["chatgpt_account"] != name || ex["base_url"] != API || ex["wire_api"] != "responses" {
                return Err(format!("provider '{key}' already exists; catalog was not overwritten"));
            }
        }
        let entry = providers.entry(key).or_insert_with(|| json!({"base_url": API, "wire_api": "responses", "chatgpt_account": name}));
        let prev = entry["models"].as_array().cloned().unwrap_or_default();
        let models: Vec<_> = raw.iter().filter(|m| m["visibility"] == "list").filter_map(|m| {
            let id = m["slug"].as_str()?;
            let old = prev.iter().find(|o| o["id"] == id);
            Some(ProviderModel {
                id: id.into(),
                name: m["display_name"].as_str().map(str::to_string),
                context_tokens: pos(&m["context_window"]).or_else(|| old.and_then(|o| pos(&o["context_tokens"]))),
                max_tokens: old.and_then(|o| pos(&o["max_tokens"])),
                compaction_tokens: old.and_then(|o| o["compaction_tokens"].as_u64()).and_then(|n| usize::try_from(n).ok()),
                image_input: old.and_then(|o| o["image_input"].as_bool()).unwrap_or(false),
                prices: old.and_then(|o| o.get("prices")).and_then(|v| serde_json::from_value(v.clone()).ok()),
            })
        }).collect();
        entry["models"] = json!(models);
        Ok(models)
    }).await
}

#[cfg(test)]
pub(crate) mod tests;
