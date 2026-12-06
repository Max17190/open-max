use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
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
const ERR_TOK: &str = "ChatGPT token request failed; credentials retained";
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
        let mut settled = std::pin::pin!(SETTLED.notified());
        settled.as_mut().enable();
        if PENDING.load(Ordering::SeqCst) == 0 {
            return;
        }
        settled.await;
    }
}
#[derive(Clone, Default, Serialize, Deserialize)]
struct Store {
    host: String,
    accounts: BTreeMap<String, Account>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Account {
    client_id: String,
    subject: String,
    email: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tokens: Option<Tokens>,
}
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Tokens {
    access: String,
    refresh: String,
    id: String,
    scopes: String,
    expires: u64,
}
#[derive(Clone, Debug)]
pub struct Connection {
    dir: PathBuf,
    account: String,
    pub identity: String,
}
pub struct Login {
    pub message: String,
    pub plan_enabled: bool,
}
fn plan_enabled(t: &Tokens) -> bool {
    t.scopes.split_whitespace().any(|s| s == DIRECT)
}
fn identity(a: &Account) -> String {
    format!("{}:{}", a.client_id, a.subject)
}
fn label(a: &str) -> Result<(), String> {
    let ok = !a.is_empty() && a.len() <= 64 && a.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then_some(()).ok_or_else(|| "account label must be 1 to 64 letters, digits, hyphens or underscores".into())
}
fn http() -> Result<reqwest::Client, String> {
    static HTTP: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(c) = HTTP.get() {
        return Ok(c.clone());
    }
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

static CHATGPT_CACHE: OnceLock<crate::util::StatCachedJson<Store>> = OnceLock::new();
fn cache() -> &'static crate::util::StatCachedJson<Store> {
    CHATGPT_CACHE.get_or_init(|| {
        let mut c = crate::util::StatCachedJson::new(32, LIMIT as u64);
        c.no_follow = true;
        c.check_meta = Some(check_meta);
        c
    })
}
fn check_meta(meta: &std::fs::Metadata) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if meta.permissions().mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
            return Err("ChatGPT credentials must be owned by this user with mode 600".into());
        }
    }
    let _ = meta;
    Ok(())
}
fn load_store(dir: &Path) -> Result<Option<Arc<Store>>, String> {
    let parse = |b: &[u8]| serde_json::from_slice(b).map_err(|_| "invalid ChatGPT credential file".into());
    Ok(cache().load_with(&dir.join("chatgpt.json"), parse)?.map(|(s, _)| s))
}
fn load(dir: &Path) -> Result<Store, String> {
    Ok(load_store(dir)?.map_or_else(Store::default, |s| (*s).clone()))
}
fn save(dir: &Path, store: &Store) -> Result<(), String> {
    let b = serde_json::to_vec(store).map_err(|_| "cannot encode ChatGPT credentials")?;
    if b.len() > LIMIT {
        return Err("ChatGPT credentials exceed their size limit".into());
    }
    crate::providers::save_private(dir, "chatgpt.json", &b, "cannot save ChatGPT credentials")?;
    cache().invalidate(&dir.join("chatgpt.json"));
    Ok(())
}
async fn lock(dir: &Path) -> Result<std::fs::File, String> {
    crate::providers::acquire_lock(dir, "chatgpt.lock", 35, "ChatGPT credential store").await
}
pub fn connection(dir: &Path, acct: &str) -> Result<Connection, String> {
    label(acct)?;
    let store = load_store(dir)?;
    let entry = store.as_deref().and_then(|s| s.accounts.get(acct)).filter(|a| a.tokens.is_some())
        .ok_or_else(|| format!("ChatGPT account '{acct}' is signed out; run openmax --chatgpt login --account {acct}"))?;
    if !entry.tokens.as_ref().is_some_and(plan_enabled) {
        return Err(PLAN_DISABLED.into());
    }
    Ok(Connection { dir: dir.into(), account: acct.into(), identity: identity(entry) })
}

async fn fetch_json(req: reqwest::RequestBuilder, err: &str) -> Result<Value, String> {
    let r = req.send().await.map_err(|_| err)?;
    let (st, mut bytes, mut stream) = (r.status(), Vec::new(), r.bytes_stream());
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| "ChatGPT response interrupted")?;
        if chunk.len() > LIMIT.saturating_sub(bytes.len()) {
            return Err("ChatGPT response exceeds its size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    let val: Value = serde_json::from_slice(&bytes).map_err(|_| format!("ChatGPT returned HTTP {st} without valid JSON"))?;
    if !st.is_success() {
        let code = val["error"].as_str().or_else(|| val["error"]["code"].as_str()).unwrap_or("");
        const TERM: &str = "invalid_grant|invalid_refresh_token|token_expired|refresh_token_expired|refresh_token_invalidated|refresh_token_reused";
        return Err(if TERM.split('|').any(|c| c == code) {
            "ChatGPT session expired or was revoked; sign in again".into()
        } else {
            format!("ChatGPT request failed (HTTP {st}); check account access and retry")
        });
    }
    Ok(val)
}
fn tokens(v: &Value, prev_id: Option<&str>) -> Result<Tokens, String> {
    let req = |k: &str| v[k].as_str().filter(|s| !s.is_empty()).ok_or_else(|| format!("ChatGPT token response lacks {k}"));
    let scopes = req("scope")?.into();
    if !v["token_type"].as_str().is_some_and(|s| s.eq_ignore_ascii_case("Bearer")) {
        return Err("ChatGPT returned an unsupported token type".into());
    }
    let ttl = v["expires_in"].as_u64().filter(|&n| (1..=86400).contains(&n)).ok_or("ChatGPT returned an invalid token lifetime")?;
    Ok(Tokens {
        access: req("access_token")?.into(),
        refresh: req("refresh_token")?.into(),
        id: v["id_token"].as_str().or(prev_id).ok_or("ChatGPT response lacks ID token")?.into(),
        scopes,
        expires: now().saturating_add(ttl),
    })
}
impl Connection {
    pub async fn access(&self) -> Result<String, String> {
        self.access_at(&http()?, TOKEN).await
    }
    async fn access_at(&self, h: &reqwest::Client, url: &str) -> Result<String, String> {
        // Detached task completes rotation even if waiting turn cancels.
        let (conn, h, url) = (self.clone(), h.clone(), url.to_string());
        PENDING.fetch_add(1, Ordering::SeqCst);
        let pending = Pending;
        if STOPPING.load(Ordering::SeqCst) {
            return Err("ChatGPT authentication is shutting down".into());
        }
        tokio::spawn(async move {
            let _pending = pending;
            conn.renew(&h, &url).await
        })
        .await
        .map_err(|_| "ChatGPT credential refresh task failed")?
    }
    async fn renew(&self, h: &reqwest::Client, url: &str) -> Result<String, String> {
        let _lock = lock(&self.dir).await?;
        let mut store = load(&self.dir)?;
        let acct = store.accounts.get_mut(&self.account).ok_or("ChatGPT account no longer exists")?;
        if identity(acct) != self.identity {
            return Err("ChatGPT account changed; start a new turn".into());
        }
        let old = acct.tokens.as_ref().ok_or("ChatGPT account is signed out")?;
        if !plan_enabled(old) {
            return Err(PLAN_DISABLED.into());
        }
        if old.expires > now() + 60 {
            return Ok(old.access.clone());
        }
        let form = [("grant_type", "refresh_token"), ("client_id", &acct.client_id), ("refresh_token", &old.refresh), ("resource", API)];
        let val = match fetch_json(h.post(url).form(&form), ERR_TOK).await {
            Ok(v) => v,
            Err(e) => {
                if e.contains("expired or was revoked") {
                    acct.tokens = None;
                    save(&self.dir, &store)?;
                }
                return Err(e);
            }
        };
        let renewed = tokens(&val, Some(&old.id))?;
        let (ok, access) = (plan_enabled(&renewed), renewed.access.clone());
        acct.tokens = Some(renewed);
        save(&self.dir, &store)?;
        if ok { Ok(access) } else { Err(PLAN_DISABLED.into()) }
    }
}

fn random() -> Result<String, String> {
    let mut b = [0; 32];
    SystemRandom::new().fill(&mut b).map_err(|_| "secure random source unavailable")?;
    Ok(B64.encode(b))
}
fn auth_endpoint<'a>(url: &'a str, disc: &str) -> Result<&'a str, String> {
    let p = reqwest::Url::parse(url).map_err(|_| "invalid authentication endpoint")?;
    let origin = reqwest::Url::parse(disc).map_err(|_| "invalid discovery endpoint")?.origin();
    let ok = p.origin() == origin && p.username().is_empty() && p.password().is_none() && p.fragment().is_none();
    ok.then_some(url).ok_or_else(|| "authentication endpoint is outside the trusted issuer".into())
}
async fn discovery(h: &reqwest::Client, url: &str) -> Result<Value, String> {
    let v = fetch_json(h.get(url), "cannot load OpenAI identity configuration").await?;
    (v["issuer"] == ISSUER).then_some(v).ok_or_else(|| "unexpected OpenAI identity issuer".into())
}
fn validate_id(token: &str, keys: &Value, client: &str, nonce: &str) -> Result<Value, String> {
    let dec = |p: &str| B64.decode(p).ok();
    (|| -> Option<Value> {
        let [h, p, s] = token.split('.').collect::<Vec<_>>()[..] else { return None };
        let hdr: Value = serde_json::from_slice(&dec(h)?).ok()?;
        let kid = (hdr["alg"] == "RS256").then(|| hdr["kid"].as_str())??;
        let k = keys["keys"].as_array()?.iter().find(|k| k["kid"] == kid && k["kty"] == "RSA")?;
        if k.get("use").is_some_and(|u| u != "sig") || k.get("alg").is_some_and(|a| a != "RS256") {
            return None;
        }
        let (n, e) = (dec(k["n"].as_str()?)?, dec(k["e"].as_str()?)?);
        signature::RsaPublicKeyComponents { n: &n, e: &e }
            .verify(&signature::RSA_PKCS1_2048_8192_SHA256, format!("{h}.{p}").as_bytes(), &dec(s)?)
            .ok()?;
        let c: Value = serde_json::from_slice(&dec(p)?).ok()?;
        let (t, arr) = (now(), c["aud"].as_array());
        let aud = c["aud"] == client || arr.is_some_and(|a| a.iter().any(|v| v == client));
        let multi = arr.is_some_and(|a| a.len() > 1);
        let ok = c["iss"] == ISSUER
            && aud
            && c["nonce"] == nonce
            && c["exp"].as_u64().is_some_and(|x| x > t)
            && c["iat"].as_u64().is_some_and(|x| x <= t + 60)
            && c.get("nbf").is_none_or(|v| v.as_u64().is_some_and(|n| n <= t))
            && !c["sub"].as_str().unwrap_or("").is_empty()
            && (!(multi || c.get("azp").is_some()) || c["azp"] == client);
        ok.then_some(c)
    })()
    .ok_or_else(|| "ChatGPT ID token failed identity validation".into())
}
fn callback(target: &str, state: &str, saved: Option<&str>) -> Result<(String, String), String> {
    let url = target
        .starts_with("/auth/callback?")
        .then(|| reqwest::Url::parse(&format!("http://127.0.0.1{target}")).ok())
        .flatten()
        .filter(|u| u.path() == "/auth/callback")
        .ok_or("invalid callback path")?;
    let pairs: Vec<_> = url.query_pairs().collect();
    let get = |key: &str| {
        let mut it = pairs.iter().filter(|(k, _)| k == key).map(|(_, v)| v.as_ref());
        let first = it.next().map(str::to_string);
        if it.next().is_some() { Err("duplicate OAuth callback parameter") } else { Ok(first) }
    };
    if get("state")?.as_deref() != Some(state) {
        return Err("OAuth state mismatch".into());
    }
    if get("error")?.is_some() {
        return Err("ChatGPT authorization was declined".into());
    }
    let issued = get("client_id")?;
    if saved.is_some_and(|s| issued.as_deref().is_some_and(|id| id != s)) {
        return Err("ChatGPT registration changed during sign-in".into());
    }
    let cid = issued.or_else(|| saved.map(str::to_string))
        .filter(|s| !s.is_empty() && s != "dynamic_agent_client")
        .ok_or("callback lacks issued client ID")?;
    let code = get("code")?.filter(|s| !s.is_empty()).ok_or("callback lacks authorization code")?;
    Ok((code, cid))
}
async fn read_callback(sock: &mut tokio::net::TcpStream) -> Option<String> {
    let (mut bytes, mut buf) = (Vec::new(), [0; 1024]);
    loop {
        let n = sock.read(&mut buf).await.ok()?;
        if n == 0 || bytes.len() + n > 16384 {
            return None;
        }
        bytes.extend_from_slice(&buf[..n]);
        if bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let text = String::from_utf8_lossy(&bytes);
            let mut w = text.lines().next()?.split_whitespace();
            return (w.next() == Some("GET")).then(|| w.next().unwrap_or("").to_string());
        }
    }
}

pub async fn login(dir: &Path, name: &str, announce: impl FnOnce(&str)) -> Result<Login, String> {
    login_at(dir, name, announce, TOKEN, DISCOVERY).await
}
async fn login_at(dir: &Path, name: &str, announce: impl FnOnce(&str), token_url: &str, disc: &str) -> Result<Login, String> {
    label(name)?;
    let (host, prev) = {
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
    let client = prev.as_ref().map(|a| a.client_id.as_str());
    {
        let mut q = url.query_pairs_mut();
        q.extend_pairs([
            ("client_id", client.unwrap_or("dynamic_agent_client")), ("ext_agent_host_id", &host),
            ("response_type", "code"), ("redirect_uri", &redirect), ("resource", API), ("scope", SCOPES),
            ("state", &state), ("nonce", &nonce), ("code_challenge", &challenge), ("code_challenge_method", "S256"),
        ]);
        if client.is_none() {
            q.append_pair("agent_name_hint", "Open Max");
        }
        if prev.as_ref().and_then(|a| a.tokens.as_ref()).is_some_and(|t| !plan_enabled(t)) {
            q.append_pair("prompt", "consent");
        }
    }
    announce(url.as_str());
    let (code, cid) = timeout(Duration::from_secs(300), async {
        loop {
            let (mut sock, _) = listener.accept().await.map_err(|_| "sign-in callback failed")?;
            let tgt = timeout(Duration::from_secs(3), read_callback(&mut sock)).await.ok().flatten();
            let res = tgt.as_deref().map_or(Err(String::new()), |t| callback(t, &state, client));
            let (st, msg) = if res.is_ok() {
                ("200 OK", "Sign-in received. Return to the terminal to complete validation.")
            } else {
                ("400 Bad Request", "Sign-in callback rejected. Return to the terminal.")
            };
            let rep = format!("HTTP/1.1 {st}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}", msg.len());
            let _ = timeout(Duration::from_secs(1), sock.write_all(rep.as_bytes())).await;
            match res {
                Ok(v) => return Ok(v),
                Err(e) if e == "ChatGPT authorization was declined" => return Err(e),
                _ => {}
            }
        }
    })
    .await
    .map_err(|_| "ChatGPT sign-in timed out; run login again")??;
    let h = http()?;
    let form = [
        ("grant_type", "authorization_code"), ("client_id", &cid), ("code", &code),
        ("code_verifier", &verifier), ("redirect_uri", &redirect), ("resource", API),
    ];
    let creds = tokens(&fetch_json(h.post(token_url).form(&form), ERR_TOK).await?, None)?;
    let enabled = plan_enabled(&creds);
    let doc = discovery(&h, disc).await?;
    let jwks = auth_endpoint(doc["jwks_uri"].as_str().ok_or("missing identity keys endpoint")?, disc)?;
    let keys = fetch_json(h.get(jwks), "cannot load OpenAI identity keys").await?;
    let claims = validate_id(&creds.id, &keys, &cid, &nonce)?;
    let subject = claims["sub"].as_str().ok_or("missing account identity")?.to_string();
    if prev.as_ref().is_some_and(|a| a.subject != subject) {
        return Err("signed-in identity differs from the selected account; use another account label".into());
    }
    let _lock = lock(dir).await?;
    let mut store = load(dir)?;
    if store.accounts.get(name) != prev.as_ref() {
        return Err("account changed during sign-in; retry".into());
    }
    store.accounts.insert(name.into(), Account {
        client_id: cid,
        subject,
        email: claims["email"].as_str().unwrap_or("").into(),
        tokens: Some(creds),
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
    let Ok(Some(store)) = load_store(dir) else { return Vec::new() };
    store.accounts.iter()
        .filter_map(|(n, a)| Some((format!("ChatGPT {n} token"), a.tokens.as_ref()?)))
        .flat_map(|(lbl, t)| [&t.access, &t.refresh, &t.id].into_iter().map(move |tok| (lbl.clone(), tok.clone())))
        .collect()
}
pub fn status(dir: &Path) -> Result<Vec<String>, String> {
    let Some(store) = load_store(dir)? else { return Ok(Vec::new()) };
    Ok(store.accounts.iter().map(|(name, a)| {
        let st = match &a.tokens {
            Some(t) if plan_enabled(t) => "signed in",
            Some(_) => "signed in; ChatGPT plan disabled",
            None => "signed out",
        };
        let email = if a.email.is_empty() { String::new() } else { format!(" ({})", crate::text::one_line(&a.email)) };
        format!("{}: {st}{email}", crate::text::one_line(name))
    }).collect())
}
pub async fn logout(dir: &Path, name: &str) -> Result<String, String> {
    logout_at(dir, name, DISCOVERY).await
}
async fn logout_at(dir: &Path, name: &str, disc: &str) -> Result<String, String> {
    label(name)?;
    let _lock = lock(dir).await?;
    let mut store = load(dir)?;
    let acct = store.accounts.get_mut(name).ok_or("unknown ChatGPT account")?;
    let revoked = match &acct.tokens {
        None => true,
        Some(t) => revoke_remote(disc, &t.refresh, &acct.client_id).await,
    };
    acct.tokens = None;
    save(dir, &store)?;
    Ok(if revoked {
        format!("ChatGPT account '{name}' signed out")
    } else {
        format!("ChatGPT account '{name}' signed out locally. Remote revocation was not confirmed; disconnect the app in ChatGPT Settings.")
    })
}
async fn revoke_remote(disc: &str, refresh: &str, cid: &str) -> bool {
    let Ok(h) = http() else { return false };
    let Ok(doc) = discovery(&h, disc).await else { return false };
    let ep = doc["revocation_endpoint"].as_str();
    let Some(u) = ep.and_then(|u| auth_endpoint(u, disc).ok()) else { return false };
    let form = [("token", refresh), ("token_type_hint", "refresh_token"), ("client_id", cid)];
    for i in 0..2 {
        if i > 0 {
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
        let req = h.post(u).form(&form).send().await;
        if req.is_ok_and(|r| r.status().as_u16() == 200) {
            return true;
        }
    }
    false
}
pub async fn models(dir: &Path, name: &str) -> Result<Value, String> {
    let tok = connection(dir, name)?.access().await?;
    fetch_json(http()?.get(format!("{API}/models")).bearer_auth(tok), "ChatGPT model discovery failed").await
}
pub async fn save_catalog(dir: &Path, name: &str, catalog: &Value) -> Result<Vec<ProviderModel>, String> {
    label(name)?;
    let pos = |v: &Value| v.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|&n| n > 0);
    let raw = catalog["models"].as_array().ok_or("ChatGPT returned no model catalog")?;
    crate::providers::edit_catalog(dir, |provs| {
        let key = format!("chatgpt-{name}");
        if provs.get(&key).is_some_and(|e| e["chatgpt_account"] != name || e["base_url"] != API || e["wire_api"] != "responses") {
            return Err(format!("provider '{key}' already exists; catalog was not overwritten"));
        }
        let ent = provs.entry(key).or_insert_with(|| json!({"base_url": API, "wire_api": "responses", "chatgpt_account": name}));
        let prev = ent["models"].as_array().cloned().unwrap_or_default();
        let models: Vec<_> = raw.iter().filter(|m| m["visibility"] == "list").filter_map(|m| {
            let id = m["slug"].as_str()?;
            let o = prev.iter().find(|o| o["id"] == id);
            let f = |k| o.and_then(|v| v.get(k));
            Some(ProviderModel {
                id: id.into(),
                name: m["display_name"].as_str().map(str::to_string),
                context_tokens: pos(&m["context_window"]).or_else(|| f("context_tokens").and_then(pos)),
                max_tokens: f("max_tokens").and_then(pos),
                compaction_tokens: f("compaction_tokens").and_then(Value::as_u64).and_then(|n| n.try_into().ok()),
                image_input: f("image_input").and_then(Value::as_bool).unwrap_or(false),
                prices: f("prices").and_then(|v| serde_json::from_value(v.clone()).ok()),
            })
        }).collect();
        ent["models"] = json!(models);
        Ok(models)
    }).await
}
#[cfg(test)]
pub(crate) mod tests;
