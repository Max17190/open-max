use std::collections::{BTreeMap, VecDeque};
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};

use crossterm::event::{
    DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyCode, KeyEventKind,
    KeyModifiers,
};
use crossterm::{cursor, terminal};
use futures_util::StreamExt;
use open_max_core::{
    client::is_credential_header, config, doctor, providers, text::one_line, util::plural,
};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, watch};

use crate::ui::picker::FilterPicker;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Login,
    Logout,
}
const OPENAI: &str = "https://api.openai.com/v1";
const ANTHROPIC: &str = "https://api.anthropic.com/v1";
const LIMIT: usize = 1024 * 1024;
const ASK_URL: &str =
    "API base URL (including /v1 when required, such as http://localhost:11434/v1)";
pub(crate) const NOTHING_CONFIGURED: &str =
    "no configured providers; use /login or openmax --login first";
pub(crate) type Selection = (String, String);
pub(crate) type Choice = (String, String);
pub(crate) type Cancel = watch::Receiver<bool>;
type Panel = mpsc::UnboundedSender<PanelMsg>;

macro_rules! bail_if {
    ($($c:expr => $m:expr;)*) => { $(if $c { return Err($m.into()); })* };
}
fn mk_choices(xs: &[(&str, &str)]) -> Vec<Choice> {
    xs.iter().map(|&(k, v)| (k.into(), v.into())).collect()
}
pub(crate) fn label(title: &str) -> (&str, &str) {
    title
        .split_once(" (")
        .map_or((title, ""), |(l, h)| (l, h.strip_suffix(')').unwrap_or(h)))
}
pub(crate) enum PanelMsg {
    Note(String),
    Progress(String),
    Took(String, String),
    Outcome(String),
    Ask(Ask),
    Commit(oneshot::Sender<()>),
}
pub(crate) struct Ask {
    pub title: String,
    pub secret: bool,
    pub choices: Option<Vec<Choice>>,
    pub error: Option<String>,
    pub initial: Option<String>,
    pub offer: Option<String>,
    pub reply: oneshot::Sender<String>,
}
pub(crate) fn refilter_choices(p: &mut FilterPicker<Choice>) {
    let q = p.query.text.to_lowercase();
    p.refilter_by(|(id, s), _| {
        format!("{id} {}", label(s).0)
            .to_lowercase()
            .contains(&q)
            .then_some(())
    });
}
pub(crate) fn is_disallowed_line_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}
pub(crate) fn pastes(held: usize, pasted: &str) -> bool {
    let t = pasted.trim();
    let sep = |c| matches!(c, '\u{2028}' | '\u{2029}');
    held + t.len() <= 4096 && !t.chars().any(is_disallowed_line_char) && !pasted.chars().any(sep)
}
pub(crate) fn has_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}
pub async fn run(
    dir: &Path,
    action: Action,
    target: Option<&str>,
) -> Result<Option<Selection>, String> {
    bail_if! { !has_terminal() => "provider setup needs an interactive terminal"; }
    flow(dir, action, target, Prompts::default()).await
}
pub(crate) async fn run_in_panel(
    dir: PathBuf,
    action: Action,
    target: Option<String>,
    panel: Panel,
    cancel: Cancel,
    replay: Vec<(String, String)>,
) -> Result<Option<Selection>, String> {
    let p = Prompts {
        panel: Some(panel),
        cancel: Some(cancel),
        replay: replay.into(),
        ..Default::default()
    };
    flow(&dir, action, target.as_deref(), p).await
}
async fn cancelled(cancel: &mut Option<Cancel>) {
    match cancel {
        Some(c) => drop(c.wait_for(|a| *a).await),
        None => std::future::pending().await,
    }
}
async fn flow(
    dir: &Path,
    action: Action,
    target: Option<&str>,
    mut p: Prompts,
) -> Result<Option<Selection>, String> {
    let (login, snap) = (action == Action::Login, providers::read_catalog(dir)?);
    let name = match target.filter(|s| !s.is_empty()) {
        Some(n) => n.to_owned(),
        None => {
            let mut cs = if login {
                mk_choices(&[
                    ("chatgpt", "OpenAI: ChatGPT plan (browser sign-in)"),
                    ("openai", "OpenAI API (API key, separate billing)"),
                    ("anthropic", "Anthropic API (API key, separate billing)"),
                    (
                        "custom",
                        "Other compatible API (any OpenAI-compatible URL, local or hosted)",
                    ),
                ])
            } else {
                Vec::new()
            };
            for k in snap.keys() {
                if !cs.iter().any(|(id, _)| id == k) {
                    cs.push((k.clone(), format!("{k} (configured)")));
                }
            }
            let title = ["Disconnect a provider", "Connect a provider"][usize::from(login)];
            p.pick(title, &cs).await?
        }
    };
    let ex = snap.get(&name);
    let is_cg = ex.is_some_and(|e| e["chatgpt_account"].is_string());
    bail_if! {
        name == "chatgpt" && ex.is_some() && !is_cg =>
            "the reserved chatgpt alias conflicts with an existing connection; rename that connection in providers.json";
    }
    if name == "chatgpt" || is_cg {
        let acct = ex
            .and_then(|e| e["chatgpt_account"].as_str())
            .unwrap_or("main");
        if !login {
            p.commit().await?;
        }
        let panel = p.panel.clone();
        let mut out = move |l: String, kept: bool| match &panel {
            Some(tx) => {
                let m = match kept {
                    true => PanelMsg::Outcome(l),
                    false if l == crate::chatgpt::LOADING => PanelMsg::Progress(l),
                    false => PanelMsg::Note(l),
                };
                let _ = tx.send(m);
            }
            None => crate::chatgpt::print(l, kept),
        };
        let mut stop = std::pin::pin!(cancelled(&mut p.cancel));
        let verb = ["logout", "login"][usize::from(login)];
        return crate::chatgpt::run(dir, verb, acct, &mut out, &mut stop)
            .await
            .map(|()| None);
    }
    if !login {
        return disconnect(dir, &name, ex, &mut p).await;
    }
    let (name, asked) =
        if name == "custom" {
            let base = p.ask_url(None).await?;
            let offer = suggested_name(&base, &snap);
            let q = format!(
                "Connection name (letters, digits, hyphens or underscores; Enter accepts {offer})"
            );
            p.offer = Some(offer);
            let ok_b = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
            let n = p.ask_until(&q, false, None, |n| {
            let valid = (1..=64).contains(&n.len()) && n.bytes().all(ok_b);
            let diff = snap.get(&n).is_some_and(|o| base_of(o) != Some(&base));
            bail_if! {
                matches!(n.as_str(), "chatgpt" | "openai" | "anthropic" | "custom") =>
                    "choose a connection name other than chatgpt, openai, anthropic, or custom";
                diff => "a connection with this name uses another URL; choose another name";
                !(snap.contains_key(&n) || valid) =>
                    "a connection name is 1 to 64 letters, digits, hyphens or underscores";
            }
            Ok::<_, &str>(n)
        }).await?;
            (n, Some(base))
        } else {
            (name, None)
        };
    let prev = snap.get(&name).cloned();
    let (preset, env) = match name.as_str() {
        "openai" => (Some(OPENAI), Some("OPENAI_API_KEY")),
        "anthropic" => (Some(ANTHROPIC), Some("ANTHROPIC_API_KEY")),
        _ => (None, None),
    };
    let mut entry = prev.clone().unwrap_or_else(|| json!({}));
    let diff = preset
        .zip(prev.as_ref())
        .is_some_and(|(b, o)| base_of(o) != Some(b));
    bail_if! {
        preset.is_none() && prev.is_none() && target.is_some_and(|t| t != "custom") =>
            "unknown provider; choose openai, chatgpt, anthropic, custom, or a configured connection";
        !entry.is_object() || entry["chatgpt_account"].is_string() =>
            "this connection cannot be replaced with API-key authentication";
        diff => "a different endpoint already uses this connection name; choose a custom name";
    }
    let stored = preset.or_else(|| base_of(&entry)).map(str::to_owned);
    let mut base = match asked.or(stored) {
        Some(b) => b,
        None => p.ask_url(None).await?,
    };
    let mut local = validate_url(&base)?;
    let billed = [" API usage is billed by this provider.", ""][usize::from(local)];
    let shown = one_line(&name);
    match p.panel {
        Some(_) if billed.is_empty() => {}
        Some(_) => p.say(billed.trim()),
        None => p.say(format!(
            "Connecting {shown} to {}.{billed}",
            one_line(&base)
        )),
    }
    let native = entry["wire_api"] == "anthropic" || (name == "anthropic" && prev.is_none());
    if native {
        p.say(
            "This connection uses the native Messages API with model-dependent reasoning effort.",
        );
    } else if name == "anthropic" {
        p.say("This connection uses the compatible API, which does not provide prompt caching.");
    }
    let saved = saved_key(&entry);
    let has_env = env.filter(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()));
    let prompt = match has_env {
        _ if saved.is_some() => "API key (hidden; Enter keeps the saved key)".into(),
        Some(k) => format!("API key (hidden; Enter copies {k} into this connection)"),
        None if local => "API key (hidden; leave empty if the server does not require one)".into(),
        None if name == "openai" => {
            "API key (hidden; create one at https://platform.openai.com/api-keys)".into()
        }
        None if name == "anthropic" => {
            "API key (hidden; create one at https://platform.claude.com/settings/keys)".into()
        }
        None => "API key (hidden)".into(),
    };
    let mut key = p.ask_key(&prompt, saved.as_deref(), env, local).await?;
    let hdrs = ensure_obj_mut(&mut entry, "headers", "provider headers must be an object")?;
    bail_if! { hdrs.keys().any(|k| is_credential_header(k)) => "this provider uses credential headers; manage its authentication in providers.json"; }
    if name == "anthropic" {
        hdrs.insert("anthropic-version".into(), json!("2023-06-01"));
        let q = "Workspace ID (optional; only for a key that spans workspaces)";
        let ws = p.input(q, false, None, None).await?;
        if ws.is_empty() {
            hdrs.remove("anthropic-workspace-id");
        } else {
            hdrs.insert("anthropic-workspace-id".into(), json!(ws));
        }
    }
    let models = loop {
        p.progress("Checking access and loading available models...");
        let mut found = p
            .race(discover(&base, &key, hdrs, base == OPENAI, native))
            .await?;
        if preset.is_none() && !base.ends_with("/v1") && matches!(&found, Ok(m) if m.is_empty()) {
            let deeper = format!("{base}/v1");
            let under = p.race(discover(&deeper, &key, hdrs, false, native)).await?;
            let auth = |e: &String| {
                e.starts_with("model discovery returned HTTP 401")
                    || e.starts_with("model discovery returned HTTP 403")
            };
            if under.as_ref().map_or_else(auth, |m| !m.is_empty()) {
                p.say(format!(
                    "Using {}: this server's API is under /v1.",
                    one_line(&deeper)
                ));
                p.took(ASK_URL, &deeper);
                (base, found) = (deeper, under);
            }
        }
        match found {
            Ok(ms) => {
                if !ms.is_empty() {
                    let n = ms.len();
                    p.say(format!(
                        "Connected: {n} model{} available.",
                        plural(n, "", "s")
                    ));
                }
                break ms;
            }
            Err(e) => {
                match e
                    .strip_prefix("model discovery returned HTTP ")
                    .and_then(|s| s.split(';').next())
                {
                    Some(s @ ("401" | "403")) => {
                        let m = if key.is_empty() {
                            format!("This server requires an API key (HTTP {s}).")
                        } else {
                            format!("The provider rejected this key (HTTP {s}). Enter the API key again.")
                        };
                        p.fail(m);
                        key = p.ask_key("API key (hidden)", None, None, local).await?;
                    }
                    _ if p.panel.is_some() => {
                        let mut next = mk_choices(&[("retry", "Try again")]);
                        if preset.is_none() {
                            next.push(("url".into(), "Change the URL".into()));
                        }
                        next.push(("cancel".into(), "Cancel".into()));
                        p.fail(e);
                        match p.pick("The check did not pass", &next).await?.as_str() {
                            "retry" => {}
                            "url" => {
                                base = p.ask_url(Some(base)).await?;
                                local = validate_url(&base)?;
                                if key.is_empty() && !local {
                                    key = p.ask_key("API key (hidden)", None, None, local).await?;
                                }
                            }
                            _ => return Err("Cancelled".into()),
                        }
                    }
                    _ => return Err(e),
                }
            }
        }
    };
    let model = if models.is_empty() {
        p.say("This endpoint does not expose a model catalog, so access could not be verified. Enter its exact model ID.");
        let chk = |id: String| {
            (1..=256)
                .contains(&id.len())
                .then_some(id)
                .ok_or("a model ID is 1 to 256 characters")
        };
        p.ask_until("Model ID", false, None, chk).await?
    } else {
        let mk = |m: &Value| {
            let id = m["id"].as_str()?;
            let s = reported_window(m).map_or_else(
                || id.into(),
                |n| format!("{id} ({} context)", compact_tokens(n)),
            );
            Some((id.into(), s))
        };
        let cs: Vec<_> = models.iter().filter_map(mk).collect();
        p.pick("Choose a model (type to filter)", &cs).await?
    };
    let meta = models
        .iter()
        .find(|m| m["id"] == model)
        .unwrap_or(&Value::Null);
    let win = match reported_window(meta) {
        Some(n) => n,
        None => {
            p.say("The API did not report this model's context window. Use the value from its documentation.");
            let err = "a context window is a positive number of tokens, such as 128000 or 128k";
            p.ask_until(
                "Context window in tokens (such as 128000 or 128k)",
                false,
                None,
                |t| context_window(&t).ok_or(err),
            )
            .await?
        }
    };
    api_defaults(&mut entry, &name, prev.is_none())?;
    let chat = entry
        .get("wire_api")
        .is_none_or(|w| w == "chat_completions");
    let inh = chat.then(|| config::load(dir).map_or(4096, |s| s.max_tokens) as u64);
    let obj = entry.as_object_mut().unwrap();
    let cat = obj
        .entry("models")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or("provider models must be an array")?;
    record_model(cat, &model, win, meta, inh);
    for other in &models {
        if let (Some(id), Some(w)) = (other["id"].as_str(), reported_window(other)) {
            if !cat.iter().any(|kept| kept["id"] == id) {
                record_model(cat, id, w, other, inh);
            }
        }
    }
    obj.insert("base_url".into(), json!(base));
    let keyless = key.is_empty();
    if saved.as_deref() != Some(key.as_str()) {
        obj.remove("api_key_env");
        if keyless {
            obj.remove("api_key");
        } else {
            let stored = if key.starts_with('$') {
                format!("${key}")
            } else {
                key
            };
            obj.insert("api_key".into(), json!(stored));
        }
    }
    p.commit().await?;
    providers::edit_catalog(dir, |es| {
        unchanged(es.get(&name), prev.as_ref())?;
        es.insert(name.clone(), entry);
        Ok(())
    })
    .await?;
    let tail = [
        ". Credentials are stored locally with owner-only permissions.",
        " without an API key.",
    ][usize::from(keyless)];
    p.line(format!("Saved connection {shown}{tail}"), true);
    Ok(Some((name, model)))
}
fn base_of(v: &Value) -> Option<&str> {
    v["base_url"].as_str().map(|s| s.trim_end_matches('/'))
}
async fn disconnect(
    dir: &Path,
    name: &str,
    ex: Option<&Value>,
    p: &mut Prompts,
) -> Result<Option<Selection>, String> {
    let prev = ex.ok_or("provider is not configured")?.clone();
    let shown = one_line(name);
    let q = format!("Disconnect {shown}? Its local connection and catalog will be removed.");
    let ch = mk_choices(&[("cancel", "Cancel"), ("disconnect", "Disconnect")]);
    bail_if! { p.pick(&q, &ch).await? != "disconnect" => "Cancelled"; }
    p.commit().await?;
    providers::edit_catalog(dir, |es| {
        unchanged(es.get(name), Some(&prev))?;
        es.remove(name);
        Ok(())
    })
    .await?;
    p.line(format!("Disconnected {shown} locally."), true);
    let ok = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
    let env = &prev["api_key_env"];
    let hdr = prev["headers"]
        .as_object()
        .is_some_and(|h| h.iter().any(|(k, v)| is_credential_header(k) && ok(v)));
    if ok(&prev["api_key"]) || ok(env) || env.as_array().is_some_and(|a| a.iter().any(ok)) || hdr {
        p.line(
            "The credentials remain valid at the provider; revoke them there if needed.",
            true,
        );
    }
    Ok(None)
}
fn saved_key(entry: &Value) -> Option<String> {
    let named = &entry["api_key_env"];
    let envs = named
        .as_array()
        .map_or_else(|| vec![named], |a| a.iter().collect());
    let from_env = |v: &&Value| {
        std::env::var(v.as_str()?)
            .ok()
            .map(|k| k.trim().into())
            .filter(|k: &String| !k.is_empty())
    };
    let exp = |r: &str| {
        providers::expand_headers(&[(String::from("k"), r.into())].into())
            .pop()
            .map(|(_, k)| k)
    };
    entry["api_key"]
        .as_str()
        .and_then(exp)
        .or_else(|| envs.iter().find_map(from_env))
        .filter(|k| !k.is_empty())
}
fn ensure_obj_mut<'a>(
    entry: &'a mut Value,
    k: &str,
    err: &'static str,
) -> Result<&'a mut Map<String, Value>, String> {
    let o = entry.as_object_mut().unwrap();
    o.entry(k)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| err.into())
}
pub fn has_selection(s: &config::Settings) -> bool {
    s.provider.as_deref().is_some_and(|p| !p.trim().is_empty()) || !s.base_url.trim().is_empty()
}
pub fn select_unless_chosen(dir: &Path, prov: &str, model: &str) -> Result<(), String> {
    let mut s = config::load(dir)?;
    if has_selection(&s) {
        let (p, m) = (
            doctor::shell_quote(Path::new(prov)),
            doctor::shell_quote(Path::new(model)),
        );
        eprintln!("Choose it with /model, or run openmax --provider {p} --model {m}");
        return Ok(());
    }
    (s.provider, s.model) = (Some(prov.into()), model.into());
    config::save(dir, &s)?;
    let (m, p) = (one_line(model), one_line(prov));
    eprintln!("{m} from {p} is now the default model; change it with /model.");
    Ok(())
}
fn context_window(text: &str) -> Option<u64> {
    let (d, scale) = match text.as_bytes().last().map(u8::to_ascii_lowercase) {
        Some(b'k') => (&text[..text.len() - 1], 1_000u64),
        Some(b'm') => (&text[..text.len() - 1], 1_000_000),
        _ => (text, 1),
    };
    let n = d.trim().parse::<u64>().ok()?.checked_mul(scale)?;
    (n > 0 && usize::try_from(n).is_ok()).then_some(n)
}
fn record_model(cat: &mut Vec<Value>, model: &str, win: u64, meta: &Value, inh: Option<u64>) {
    let ks = ["max_completion_tokens", "max_output_tokens", "max_tokens"];
    let raw = ks
        .iter()
        .find_map(|k| meta[*k].as_u64())
        .or_else(|| meta["top_provider"]["max_completion_tokens"].as_u64());
    let most = raw.filter(|&n| n > 0 && inh.is_none_or(|lim| n < lim));
    let i = cat
        .iter()
        .position(|m| m["id"] == model)
        .unwrap_or_else(|| {
            cat.push(json!({"id": model}));
            cat.len() - 1
        });
    cat[i]["context_tokens"] = json!(win);
    if let (Some(m), None) = (most, cat[i].get("max_tokens")) {
        cat[i]["max_tokens"] = json!(m.min((win / 4).max(4096)));
    }
}
fn api_defaults(entry: &mut Value, name: &str, new: bool) -> Result<(), String> {
    if !new {
        return Ok(());
    }
    if matches!(name, "openai" | "anthropic") {
        let c = ensure_obj_mut(entry, "compat", "provider compat must be an object")?;
        c.insert("omit_temperature".into(), json!(true));
    }
    let wire = match name {
        "openai" => "responses",
        "anthropic" => "anthropic",
        _ => "chat_completions",
    };
    let o = entry.as_object_mut().unwrap();
    o.entry("wire_api").or_insert_with(|| json!(wire));
    Ok(())
}
fn unchanged(cur: Option<&Value>, prev: Option<&Value>) -> Result<(), String> {
    bail_if! { cur != prev => "connection changed during setup; retry without overwriting the other change"; }
    Ok(())
}
fn reported_window(m: &Value) -> Option<u64> {
    let ks = [
        "context_window",
        "context_length",
        "max_input_tokens",
        "loaded_context_length",
    ];
    ks.iter()
        .find_map(|k| m[*k].as_u64())
        .filter(|&n| n > 0 && usize::try_from(n).is_ok())
}
fn compact_tokens(n: u64) -> String {
    match n {
        n if n >= 1_000_000 && n % 100_000 == 0 => format!("{}M", n as f64 / 1e6),
        n if n >= 1 << 20 && n % (1 << 20) == 0 => format!("{}M", n >> 20),
        n if n >= 1000 && n % 1000 == 0 => format!("{}k", n / 1000),
        n if n >= 1024 && n % 1024 == 0 => format!("{}k", n / 1024),
        n => n.to_string(),
    }
}
fn is_loopback(host: &str) -> bool {
    let ip = host.trim_matches(['[', ']']).parse::<std::net::IpAddr>();
    host == "localhost" || ip.is_ok_and(|ip| ip.is_loopback())
}
fn with_scheme(typed: &str) -> String {
    let host = typed.split('/').next().unwrap_or("");
    let ok = |(h, p): &(&str, &str)| !h.is_empty() && p.bytes().all(|b| b.is_ascii_digit());
    let host = host.rsplit_once(':').filter(ok).map_or(host, |(h, _)| h);
    if !typed.contains("://") && is_loopback(host) {
        format!("http://{typed}")
    } else {
        typed.into()
    }
}
fn suggested_name(base: &str, taken: &Map<String, Value>) -> String {
    let u = reqwest::Url::parse(base).ok();
    let host = u.as_ref().and_then(|u| u.host_str()).unwrap_or_default();
    let ls: Vec<_> = host.split('.').collect();
    let raw = match ls.as_slice() {
        _ if is_loopback(host) => "local",
        [.., n, _] => n,
        _ => host,
    };
    let ok = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '-' | '_');
    let s: String = raw.chars().filter(ok).take(48).collect();
    let bad = s.is_empty() || matches!(s.as_str(), "chatgpt" | "openai" | "anthropic" | "custom");
    let s = if bad { "api".into() } else { s };
    let cand = (1..).map(|n| {
        if n == 1 {
            s.clone()
        } else {
            format!("{s}-{n}")
        }
    });
    cand.into_iter()
        .find(|n| !taken.contains_key(n))
        .unwrap_or(s)
}
fn validate_url(base: &str) -> Result<bool, String> {
    bail_if! {
        base.chars().any(char::is_whitespace) => "a URL has no spaces";
        !base.contains("://") =>
            "start the URL with https://, or http:// for a server on this machine, such as http://localhost:11434/v1";
    }
    let u = reqwest::Url::parse(base).map_err(|_| "invalid API base URL")?;
    let local = u.host_str().is_some_and(is_loopback);
    let bad = !matches!(u.scheme(), "http" | "https")
        || u.host_str().is_none()
        || !u.username().is_empty()
        || u.password().is_some()
        || u.query().is_some()
        || u.fragment().is_some();
    bail_if! {
        u.scheme() == "http" && !local && u.host_str().is_some() =>
            "plain HTTP is allowed only for a server on this machine; use HTTPS for other hosts";
        bad => "use an HTTPS API URL without credentials, query, or fragment; plain HTTP is allowed only on loopback";
    }
    Ok(local)
}
async fn discover(
    base: &str,
    key: &str,
    headers: &Map<String, Value>,
    openai: bool,
    native: bool,
) -> Result<Vec<Value>, String> {
    validate_url(base)?;
    let cli = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| "cannot initialize model discovery")?;
    let mut req = cli.get(format!("{base}/models"));
    if !key.is_empty() {
        req = if native {
            req.header("x-api-key", key)
        } else {
            req.bearer_auth(key)
        };
    }
    if native
        && !headers
            .keys()
            .any(|n| n.eq_ignore_ascii_case("anthropic-version"))
    {
        req = req.header("anthropic-version", "2023-06-01");
    }
    if base == ANTHROPIC {
        req = req.query(&[("limit", "1000")]);
    }
    let mut raw = BTreeMap::new();
    for (k, v) in headers {
        bail_if! { is_credential_header(k) => "provider defines additional credentials; manage its authentication in providers.json"; }
        let s = v.as_str().ok_or("provider headers must contain strings")?;
        raw.insert(k.clone(), s.into());
    }
    for (k, v) in providers::expand_headers(&raw) {
        req = req.header(k, v);
    }
    let mut resp = req
        .send()
        .await
        .map_err(|_| "could not reach the provider; connection was not saved")?;
    let st = resp.status().as_u16();
    if matches!(st, 404 | 405) {
        return Ok(Vec::new());
    }
    bail_if! { !resp.status().is_success() => format!("model discovery returned HTTP {st}; connection was not saved"); }
    let mut bytes = Vec::new();
    while let Some(c) = resp
        .chunk()
        .await
        .map_err(|_| "model catalog read failed")?
    {
        bail_if! { bytes.len().saturating_add(c.len()) > LIMIT => "model catalog exceeds its size limit"; }
        bytes.extend_from_slice(&c);
    }
    parse_catalog(&bytes, openai)
}
fn parse_catalog(bytes: &[u8], openai: bool) -> Result<Vec<Value>, String> {
    let val: Value =
        serde_json::from_slice(bytes).map_err(|_| "provider returned an invalid model catalog")?;
    let arr = val["data"]
        .as_array()
        .ok_or("provider returned no model catalog")?;
    let ok = |m: &&Value| {
        m["id"].as_str().is_some_and(|id| {
            (1..=256).contains(&id.len())
                && !id.chars().any(is_disallowed_line_char)
                && (!openai || openai_response_model(id))
        })
    };
    let ms: Vec<_> = arr.iter().filter(ok).cloned().collect();
    bail_if! { ms.is_empty() => "provider returned no available models; connection was not saved"; }
    Ok(ms)
}
fn openai_response_model(id: &str) -> bool {
    const NON_CHAT: &str = "text-embedding omni-moderation text-moderation tts dall-e gpt-image gpt-realtime gpt-live gpt-transcribe gpt-4o-transcribe gpt-4o-mini-transcribe gpt-4o-mini-tts whisper";
    let b = id
        .strip_prefix("ft:")
        .unwrap_or(id)
        .split(':')
        .next()
        .unwrap_or(id);
    !NON_CHAT
        .split(' ')
        .any(|f| b == f || b.strip_prefix(f).is_some_and(|s| s.starts_with('-')))
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;

static INPUT_ACTIVE: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
pub(crate) fn restore_input() -> std::sync::MutexGuard<'static, bool> {
    let mut active = INPUT_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if *active {
        let _ = terminal::disable_raw_mode();
        let _ = crossterm::execute!(std::io::stderr(), DisableBracketedPaste);
        *active = false;
    }
    active
}
struct InputMode;
impl InputMode {
    fn enter() -> Result<Self, String> {
        let res = {
            let mut active = INPUT_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
            terminal::enable_raw_mode().map_err(|_| "cannot read terminal input")?;
            *active = true;
            crossterm::execute!(std::io::stderr(), EnableBracketedPaste)
                .map_err(|_| "cannot prepare terminal input")
        };
        res.map(|_| Self).map_err(|e| {
            drop(restore_input());
            e.into()
        })
    }
}
impl Drop for InputMode {
    fn drop(&mut self) {
        drop(restore_input());
    }
}
fn draw_prompt(
    rows: u16,
    p: &FilterPicker<Choice>,
    secret: bool,
    listed: bool,
) -> std::io::Result<u16> {
    let mut out = std::io::stderr();
    if rows > 0 {
        crossterm::queue!(out, cursor::MoveUp(rows))?;
    }
    let clr = terminal::Clear(terminal::ClearType::FromCursorDown);
    crossterm::queue!(out, cursor::MoveToColumn(0), clr)?;
    let w = terminal::size()
        .map_or(80, |(w, _)| w as usize)
        .saturating_sub(5);
    let txt = &p.query.text;
    let shown: String = if secret {
        "*".repeat(txt.chars().count().min(w))
    } else {
        one_line(txt).chars().take(w).collect()
    };
    write!(
        out,
        "{}{shown}\r\n",
        ["> ", "filter: "][usize::from(listed)]
    )?;
    let mut n = 1u16;
    if listed {
        for r in p.visible_window(7) {
            let mk = [' ', '>'][usize::from(r == p.selected)];
            let l: String = one_line(&p.items[p.filtered[r]].1)
                .chars()
                .take(w)
                .collect();
            writeln!(out, "{mk} {l}\r")?;
            n += 1;
        }
    }
    write!(out, "Enter confirms; Esc cancels\r\n")?;
    out.flush()?;
    Ok(n + 1)
}
#[derive(Default)]
struct Prompts {
    events: Option<EventStream>,
    panel: Option<Panel>,
    cancel: Option<Cancel>,
    error: Option<String>,
    offer: Option<String>,
    replay: VecDeque<(String, String)>,
}
impl Prompts {
    fn line(&self, t: impl Into<String>, kept: bool) {
        let t = t.into();
        match &self.panel {
            Some(p) => {
                let m = if kept {
                    PanelMsg::Outcome(t)
                } else {
                    PanelMsg::Note(t)
                };
                let _ = p.send(m);
            }
            None => eprintln!("{t}"),
        }
    }
    fn say(&self, t: impl Into<String>) {
        self.line(t, false);
    }
    fn progress(&self, t: &str) {
        match &self.panel {
            Some(p) => drop(p.send(PanelMsg::Progress(t.into()))),
            None => self.say(t),
        }
    }
    fn took(&self, title: &str, val: &str) {
        if let Some(p) = &self.panel {
            let _ = p.send(PanelMsg::Took(label(title).0.into(), val.into()));
        }
    }
    async fn commit(&self) -> Result<(), String> {
        let Some(p) = &self.panel else { return Ok(()) };
        let (go, gone) = oneshot::channel();
        let _ = p.send(PanelMsg::Commit(go));
        gone.await.map_err(|_| "Cancelled".into())
    }
    async fn race<T>(&mut self, fut: impl std::future::Future<Output = T>) -> Result<T, String> {
        tokio::select! {
            biased;
            res = fut => Ok(res),
            () = cancelled(&mut self.cancel) => Err("Cancelled".into()),
        }
    }
    fn fail(&mut self, why: String) {
        self.replay.clear();
        match self.panel {
            Some(_) => self.error = Some(why),
            None => eprintln!("{why}"),
        }
    }
    async fn ask_url(&mut self, init: Option<String>) -> Result<String, String> {
        let chk = |b: String| {
            let b = with_scheme(b.trim_end_matches('/'));
            validate_url(&b).map(|_| b)
        };
        let base = self.ask_until(ASK_URL, false, init, chk).await?;
        self.took(ASK_URL, &base);
        Ok(base)
    }
    async fn ask_until<T, E: std::fmt::Display>(
        &mut self,
        title: &str,
        secret: bool,
        mut init: Option<String>,
        check: impl Fn(String) -> Result<T, E>,
    ) -> Result<T, String> {
        let offer = self.offer.take();
        loop {
            self.offer.clone_from(&offer);
            let typed = self.input(title, secret, None, init.take()).await?;
            match check(typed.clone()) {
                Ok(ans) => return Ok(ans),
                Err(why) => {
                    self.fail(why.to_string());
                    init = (!secret).then_some(typed);
                }
            }
        }
    }
    async fn ask_key(
        &mut self,
        prompt: &str,
        saved: Option<&str>,
        env: Option<&str>,
        local: bool,
    ) -> Result<String, String> {
        let from_env = || env.and_then(|k| std::env::var(k).ok());
        let held = saved
            .map(str::to_owned)
            .or_else(from_env)
            .filter(|k| !k.trim().is_empty());
        self.offer.clone_from(&held);
        self.ask_until(prompt, true, None, |typed| {
            let k = if typed.is_empty() {
                held.clone().unwrap_or_default()
            } else {
                typed
            };
            match reqwest::header::HeaderValue::from_str(&k) {
                Ok(_) if !k.is_empty() || local => Ok(k),
                _ => Err("enter a valid API key; only a server on this machine may take none"),
            }
        })
        .await
    }
    async fn pick(&mut self, title: &str, cs: &[Choice]) -> Result<String, String> {
        bail_if! { cs.is_empty() => NOTHING_CONFIGURED; }
        self.input(title, false, Some(cs), None).await
    }
    async fn input(
        &mut self,
        title: &str,
        secret: bool,
        cs: Option<&[Choice]>,
        initial: Option<String>,
    ) -> Result<String, String> {
        let offer = self.offer.take();
        if let Some(panel) = &self.panel {
            match self.replay.pop_front() {
                Some((a, v)) if a == label(title).0 && self.error.is_none() => return Ok(v),
                _ => self.replay.clear(),
            }
            let (reply, ans) = oneshot::channel();
            let ask = Ask {
                title: title.into(),
                secret,
                choices: cs.map(<[Choice]>::to_vec),
                error: self.error.take(),
                initial,
                offer,
                reply,
            };
            let _ = panel.send(PanelMsg::Ask(ask));
            return ans.await.map_err(|_| "Cancelled".into());
        }
        let events = self.events.get_or_insert_with(EventStream::new);
        let _mode = InputMode::enter()?;
        eprint!("{}\r\n", one_line(title));
        let mut p = FilterPicker::new(cs.map(<[Choice]>::to_vec).unwrap_or_default());
        p.query.max_bytes = Some(4096);
        if let Some(t) = initial {
            p.query.set(t);
            refilter_choices(&mut p);
        }
        let (listed, mut rows) = (cs.is_some(), 0u16);
        loop {
            rows = draw_prompt(rows, &p, secret, listed).map_err(|_| "terminal write failed")?;
            let next = events.next().await.ok_or("terminal input closed")?;
            let ev = next.map_err(|_| "terminal input failed")?;
            let ed = match ev {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                    let plain = !k
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                    match k.code {
                        KeyCode::Esc => return Err("Cancelled".into()),
                        KeyCode::Char('c' | 'd') if ctrl => return Err("Cancelled".into()),
                        KeyCode::Enter if !listed => {
                            let t = p.query.text.trim();
                            return Ok(if t.is_empty() {
                                offer.unwrap_or_default()
                            } else {
                                t.into()
                            });
                        }
                        KeyCode::Enter => {
                            if let Some((id, _)) = p.selected_item() {
                                return Ok(id.clone());
                            }
                            false
                        }
                        KeyCode::Up => {
                            p.move_up();
                            false
                        }
                        KeyCode::Down => {
                            p.move_down();
                            false
                        }
                        KeyCode::Backspace => p.backspace(),
                        KeyCode::Char(c) if plain && !is_disallowed_line_char(c) => p.push_char(c),
                        _ => false,
                    }
                }
                Event::Paste(v) if pastes(p.query.text.len(), &v) => p.query.insert_str(v.trim()),
                _ => false,
            };
            if ed {
                refilter_choices(&mut p);
            }
        }
    }
}

#[cfg(test)]
mod line_separator_tests {
    use super::*;

    #[test]
    fn rejects_unicode_line_and_paragraph_separators_in_single_line_fields() {
        assert!(is_disallowed_line_char('\u{2028}'));
        assert!(is_disallowed_line_char('\u{2029}'));
        assert!(!is_disallowed_line_char(' '));

        for bad in [
            "a\u{2028}b",
            "a\u{2029}b",
            "\u{2028}",
            "\u{2029}",
            "abc\u{2028}",
            "abc\u{2029}",
        ] {
            assert!(!pastes(0, bad), "expected pastes to reject {bad:?}");
        }
        assert!(pastes(0, "  https://api.example.com/v1\n"));

        let catalog = json!({
            "data": [
                {"id": "bad\u{2028}model"},
                {"id": "bad\u{2029}model"},
                {"id": "good-model"},
            ]
        })
        .to_string();
        assert_eq!(
            parse_catalog(catalog.as_bytes(), false).unwrap(),
            vec![json!({"id": "good-model"})]
        );
    }

    #[test]
    fn reported_window_reads_loaded_window_and_ignores_training_capacity() {
        assert_eq!(
            reported_window(&json!({"id": "lfm3", "loaded_context_length": 32_768, "max_context_length": 262_144})),
            Some(32_768)
        );
        assert_eq!(
            reported_window(&json!({"id": "lfm3", "max_context_length": 262_144})),
            None
        );
        assert_eq!(
            reported_window(&json!({"id": "lfm3", "meta": {"n_ctx_train": 262_144}})),
            None
        );
        assert_eq!(
            reported_window(
                &json!({"id": "lfm3", "context_length": 65_536, "meta": {"n_ctx_train": 262_144}})
            ),
            Some(65_536)
        );
    }
}
