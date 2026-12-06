use std::io::{IsTerminal, Write};
use std::path::Path;

use crossterm::{
    cursor,
    event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};
use futures_util::StreamExt;
use open_max_core::{client::is_credential_header, providers, text::one_line};
use serde_json::{json, Map, Value};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Login,
    Logout,
}

const OPENAI: &str = "https://api.openai.com/v1";
const ANTHROPIC: &str = "https://api.anthropic.com/v1";
const LIMIT: usize = 1024 * 1024;

/// What a sign-out says where no connection exists to sign out of.
pub(crate) const NOTHING_CONFIGURED: &str = "no configured providers; use /login or openmax --login first";

pub(crate) type Selection = (String, String);

/// A question's title as its label and the hint after it: "API key (hidden)" is "API key" and "hidden".
pub(crate) fn label(title: &str) -> (&str, &str) {
    title.split_once(" (").map_or((title, ""), |(label, hint)| (label, hint.strip_suffix(')').unwrap_or(hint)))
}
pub(crate) type Choice = (String, String);

/// What the wizard sends the app's panel, which draws it and sends each answer back.
pub(crate) enum PanelMsg {
    /// Something to know, shown while the panel is open.
    Note(String),
    /// What the wizard is waiting on; the next message replaces it.
    Progress(String),
    /// What the answer to the question labelled `.0` was taken as, where that is not what was typed.
    Took(String, String),
    /// An outcome the user keeps once the panel closes.
    Outcome(String),
    Ask(Ask),
    /// The wizard is about to save. It saves once the panel answers, and the
    /// panel then stays open until the save is done, so a cancel never
    /// crosses a save.
    Commit(tokio::sync::oneshot::Sender<()>),
}

pub(crate) struct Ask {
    pub title: String,
    pub secret: bool,
    pub choices: Option<Vec<Choice>>,
    /// Why the answer before this one was refused.
    pub error: Option<String>,
    /// What the answer starts as: a refused answer to correct.
    pub initial: Option<String>,
    /// What an empty answer stands for.
    pub offer: Option<String>,
    pub reply: tokio::sync::oneshot::Sender<String>,
}

type Panel = tokio::sync::mpsc::UnboundedSender<PanelMsg>;

/// The choices `typed` keeps, as both front ends filter them.
pub(crate) fn matching<'a>(choices: &'a [Choice], typed: &str) -> Vec<&'a Choice> {
    let needle = typed.to_lowercase();
    choices
        .iter()
        .filter(|(id, shown)| format!("{id} {}", label(shown).0).to_lowercase().contains(&needle))
        .collect()
}

/// Whether `c` is forbidden in a single-line setup field (control chars plus
/// Unicode Line/Paragraph Separators).
pub(crate) fn is_disallowed_line_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')
}

/// Whether the wizard takes `pasted` into an answer `held` bytes long.
pub(crate) fn pastes(held: usize, pasted: &str) -> bool {
    held + pasted.trim().len() <= 4096
        && !pasted.trim().chars().any(is_disallowed_line_char)
        && !pasted.chars().any(|c| matches!(c, '\u{2028}' | '\u{2029}'))
}

pub(crate) fn has_terminal() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// The wizard on the shell, a line prompt at a time.
pub async fn run(
    dir: &Path,
    action: Action,
    target: Option<&str>,
) -> Result<Option<Selection>, String> {
    if !has_terminal() {
        return Err("provider setup needs an interactive terminal".into());
    }
    flow(dir, action, target, Prompts { events: None, panel: None, cancel: None, error: None, offer: None, replay: Default::default() }).await
}

/// The wizard in the app's panel: every question and line goes to `panel`.
pub(crate) async fn run_in_panel(
    dir: std::path::PathBuf,
    action: Action,
    target: Option<String>,
    panel: Panel,
    cancel: Cancel,
    replay: Vec<(String, String)>,
) -> Result<Option<Selection>, String> {
    let prompts = Prompts { events: None, panel: Some(panel), cancel: Some(cancel), error: None, offer: None, replay: replay.into() };
    flow(&dir, action, target.as_deref(), prompts).await
}

/// The panel's request to stop: true once asked, and a panel that is gone has asked.
pub(crate) type Cancel = tokio::sync::watch::Receiver<bool>;

/// Ends once the panel asks the wizard to stop; never for the shell, where
/// the terminal's own keys do that. The wizard races only its waits against
/// this (an answer, a check, the browser, a model list's request), never a
/// save: a cancel lands before a write or after it, not inside one.
async fn cancelled(cancel: &mut Option<Cancel>) {
    match cancel {
        Some(cancel) => drop(cancel.wait_for(|asked| *asked).await),
        None => std::future::pending().await,
    }
}

async fn flow(
    dir: &Path,
    action: Action,
    target: Option<&str>,
    mut prompts: Prompts,
) -> Result<Option<Selection>, String> {
    let login = action == Action::Login;
    let snapshot = providers::read_catalog(dir)?;
    let name = match target.filter(|s| !s.is_empty()) {
        Some(n) => n.to_owned(),
        None => {
            let mut choices: Vec<(String, String)> = if login {
                [
                    ("chatgpt", "OpenAI: ChatGPT plan (browser sign-in)"),
                    ("openai", "OpenAI API (API key, separate billing)"),
                    ("anthropic", "Anthropic API (API key, separate billing)"),
                    ("custom", "Other compatible API (any OpenAI-compatible URL, local or hosted)"),
                ]
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect()
            } else {
                Vec::new()
            };
            for k in snapshot.keys() {
                if !choices.iter().any(|(id, _)| id == k) {
                    choices.push((k.clone(), format!("{k} (configured)")));
                }
            }
            let title = if login {
                "Connect a provider"
            } else {
                "Disconnect a provider"
            };
            prompts.pick(title, &choices).await?
        }
    };
    let existing = snapshot.get(&name);
    let is_chatgpt = existing.is_some_and(|p| p["chatgpt_account"].is_string());
    if name == "chatgpt" && existing.is_some() && !is_chatgpt {
        return Err("the reserved chatgpt alias conflicts with an existing connection; rename that connection in providers.json".into());
    }
    if name == "chatgpt" || is_chatgpt {
        let acct = existing
            .and_then(|e| e["chatgpt_account"].as_str())
            .unwrap_or("main");
        let verb = if login { "login" } else { "logout" };
        let result = match prompts.panel.clone() {
            Some(panel) => {
                // A sign-out revokes at the provider and then clears here: once begun it runs to its end.
                if !login {
                    prompts.commit().await?;
                }
                let mut out = move |line: String, kept: bool| {
                    let _ = panel.send(match kept {
                        true => PanelMsg::Outcome(line),
                        false if line == crate::chatgpt::LOADING => PanelMsg::Progress(line),
                        false => PanelMsg::Note(line),
                    });
                };
                let stop = std::pin::pin!(cancelled(&mut prompts.cancel));
                crate::chatgpt::run(dir, verb, acct, &mut out, &mut { stop }).await
            }
            None => crate::chatgpt::run(dir, verb, acct, &mut crate::chatgpt::print, &mut std::future::pending()).await,
        };
        return result.map(|()| None);
    }
    if !login {
        let previous = existing.ok_or("provider is not configured")?.clone();
        let shown = one_line(&name);
        let q = format!("Disconnect {shown}? Its local connection and catalog will be removed.");
        let choices = [
            ("cancel".into(), "Cancel".into()),
            ("disconnect".into(), "Disconnect".into()),
        ];
        if prompts.pick(&q, &choices).await? != "disconnect" {
            return Err("Cancelled".into());
        }
        prompts.commit().await?;
        providers::edit_catalog(dir, |entries| {
            unchanged(entries.get(&name), Some(&previous))?;
            entries.remove(&name);
            Ok(())
        })
        .await?;
        prompts.line(format!("Disconnected {shown} locally."), true);
        let ok_str = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
        let env = &previous["api_key_env"];
        let has_hdr = previous["headers"]
            .as_object()
            .is_some_and(|h| h.iter().any(|(k, v)| is_credential_header(k) && ok_str(v)));
        if ok_str(&previous["api_key"])
            || ok_str(env)
            || env.as_array().is_some_and(|a| a.iter().any(ok_str))
            || has_hdr
        {
            prompts.line("The credentials remain valid at the provider; revoke them there if needed.".into(), true);
        }
        return Ok(None);
    }
    const ASK_URL: &str = "API base URL (including /v1 when required, such as http://localhost:11434/v1)";
    let checked_url = |b: String| {
        let b = with_scheme(b.trim_end_matches('/'));
        validate_url(&b).map(|_| b)
    };
    // A new connection gives its URL first: the name it is then offered comes from the host.
    let (name, asked) = if name == "custom" {
        let base = prompts.ask_until(ASK_URL, false, None, checked_url).await?;
        prompts.took(ASK_URL, &base);
        let offer = suggested_name(&base, &snapshot);
        let ask_name = format!("Connection name (letters, digits, hyphens or underscores; Enter accepts {offer})");
        prompts.offer = Some(offer);
        let name = prompts
            .ask_until(&ask_name, false, None, |n| {
                let valid = (1..=64).contains(&n.len())
                    && n.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'));
                let elsewhere = snapshot.get(&n).is_some_and(|old| old["base_url"].as_str().map(|s| s.trim_end_matches('/')) != Some(base.as_str()));
                if matches!(n.as_str(), "chatgpt" | "openai" | "anthropic" | "custom") {
                    Err("choose a connection name other than chatgpt, openai, anthropic, or custom")
                } else if elsewhere {
                    Err("a connection with this name uses another URL; choose another name")
                } else if snapshot.contains_key(&n) || valid {
                    Ok(n)
                } else {
                    Err("a connection name is 1 to 64 letters, digits, hyphens or underscores")
                }
            })
            .await?;
        (name, Some(base))
    } else {
        (name, None)
    };
    let previous = snapshot.get(&name).cloned();
    let (preset, env) = match name.as_str() {
        "openai" => (Some(OPENAI), Some("OPENAI_API_KEY")),
        "anthropic" => (Some(ANTHROPIC), Some("ANTHROPIC_API_KEY")),
        _ => (None, None),
    };
    if preset.is_none() && previous.is_none() && target.is_some_and(|t| t != "custom") {
        return Err("unknown provider; choose openai, chatgpt, anthropic, custom, or a configured connection".into());
    }
    let mut entry = previous.clone().unwrap_or_else(|| json!({}));
    if !entry.is_object() || entry["chatgpt_account"].is_string() {
        return Err("this connection cannot be replaced with API-key authentication".into());
    }
    if let (Some(base), Some(old)) = (preset, previous.as_ref()) {
        if old["base_url"].as_str().map(|s| s.trim_end_matches('/')) != Some(base) {
            return Err(
                "a different endpoint already uses this connection name; choose a custom name"
                    .into(),
            );
        }
    }
    let stored = preset.or_else(|| entry["base_url"].as_str()).map(|base| base.trim_end_matches('/').to_owned());
    let mut base = match asked.or(stored) {
        Some(base) => base,
        None => {
            let base = prompts.ask_until(ASK_URL, false, None, checked_url).await?;
            prompts.took(ASK_URL, &base);
            base
        }
    };
    let mut local = validate_url(&base)?;
    let billed = if local {
        ""
    } else {
        " API usage is billed by this provider."
    };
    let (shown, shown_base) = (one_line(&name), one_line(&base));
    // The panel lists the name and the URL as answers already.
    match prompts.panel {
        Some(_) if billed.is_empty() => {}
        Some(_) => prompts.say(billed.trim().into()),
        None => prompts.say(format!("Connecting {shown} to {shown_base}.{billed}")),
    }
    let native = entry["wire_api"] == "anthropic" || (name == "anthropic" && previous.is_none());
    if native {
        prompts.say("This connection uses the native Messages API with model-dependent reasoning effort.".into());
    } else if name == "anthropic" {
        prompts.say("This connection uses the compatible API, which does not provide prompt caching.".into());
    }
    // A connection given again keeps its key unless another is typed: the one written
    // in it, or else the one in the first set variable it names.
    let named = &entry["api_key_env"];
    let named = named.as_array().map_or_else(|| vec![named], |names| names.iter().collect());
    let saved = entry["api_key"]
        .as_str()
        .and_then(|raw| providers::expand_headers(&[(String::from("k"), raw.to_owned())].into()).pop().map(|(_, key)| key))
        .or_else(|| named.iter().find_map(|name| std::env::var(name.as_str()?).ok().map(|key| key.trim().to_owned()).filter(|key| !key.is_empty())))
        .filter(|key| !key.is_empty());
    let prompt = match env.filter(|k| std::env::var(k).is_ok_and(|v| !v.trim().is_empty())) {
        _ if saved.is_some() => "API key (hidden; Enter keeps the saved key)".into(),
        Some(k) => format!("API key (hidden; Enter copies {k} into this connection)"),
        None if local => "API key (hidden; leave empty if the server does not require one)".into(),
        None if name == "openai" => "API key (hidden; create one at https://platform.openai.com/api-keys)".into(),
        None if name == "anthropic" => "API key (hidden; create one at https://platform.claude.com/settings/keys)".into(),
        None => "API key (hidden)".into(),
    };
    let mut key = prompts.ask_key(&prompt, saved.as_deref(), env, local).await?;
    let headers = ensure_obj_mut(&mut entry, "headers", "provider headers must be an object")?;
    if headers.keys().any(|k| is_credential_header(k)) {
        return Err(
            "this provider uses credential headers; manage its authentication in providers.json"
                .into(),
        );
    }
    if name == "anthropic" {
        headers.insert("anthropic-version".into(), json!("2023-06-01"));
        let ws = prompts
            .ask(
                "Workspace ID (optional; only for a key that spans workspaces)",
                false,
            )
            .await?;
        if ws.is_empty() {
            headers.remove("anthropic-workspace-id");
        } else {
            headers.insert("anthropic-workspace-id".into(), json!(ws));
        }
    }
    let models = loop {
        prompts.progress("Checking access and loading available models...");
        let mut found = tokio::select! {
            biased;
            found = discover(&base, &key, headers, base == OPENAI, native) => found,
            () = cancelled(&mut prompts.cancel) => return Err("Cancelled".into()),
        };
        // A URL given without its /v1 has no catalog where one was looked for: the one under /v1 says so.
        if preset.is_none() && !base.ends_with("/v1") && matches!(&found, Ok(models) if models.is_empty()) {
            let deeper = format!("{base}/v1");
            let under = tokio::select! {
                biased;
                under = discover(&deeper, &key, headers, false, native) => under,
                () = cancelled(&mut prompts.cancel) => return Err("Cancelled".into()),
            };
            let answers = match &under {
                Ok(models) => !models.is_empty(),
                Err(e) => e.starts_with("model discovery returned HTTP 401") || e.starts_with("model discovery returned HTTP 403"),
            };
            if answers {
                prompts.say(format!("Using {}: this server's API is under /v1.", one_line(&deeper)));
                prompts.took(ASK_URL, &deeper);
                (base, found) = (deeper, under);
            }
        }
        match found {
            Ok(models) => {
                if !models.is_empty() {
                    let count = models.len();
                    prompts.say(format!("Connected: {count} model{} available.", if count == 1 { "" } else { "s" }));
                }
                break models;
            }
            Err(e) => match e
                .strip_prefix("model discovery returned HTTP ")
                .and_then(|s| s.split(';').next())
            {
                Some(s @ ("401" | "403")) => {
                    prompts.fail(if key.is_empty() {
                        format!("This server requires an API key (HTTP {s}).")
                    } else {
                        format!("The provider rejected this key (HTTP {s}). Enter the API key again.")
                    });
                    key = prompts.ask_key("API key (hidden)", None, None, local).await?;
                }
                // The panel keeps the answers given so far: the check runs again, or the URL changes.
                _ if prompts.panel.is_some() => {
                    let mut next = vec![("retry".to_owned(), "Try again".to_owned())];
                    if preset.is_none() {
                        next.push(("url".into(), "Change the URL".into()));
                    }
                    next.push(("cancel".into(), "Cancel".into()));
                    prompts.fail(e);
                    match prompts.pick("The check did not pass", &next).await?.as_str() {
                        "retry" => {}
                        "url" => {
                            base = prompts.ask_until(ASK_URL, false, Some(base.clone()), checked_url).await?;
                            prompts.took(ASK_URL, &base);
                            local = validate_url(&base)?;
                            if key.is_empty() && !local {
                                key = prompts.ask_key("API key (hidden)", None, None, local).await?;
                            }
                        }
                        _ => return Err("Cancelled".into()),
                    }
                }
                _ => return Err(e),
            },
        }
    };
    let model = if models.is_empty() {
        prompts.say("This endpoint does not expose a model catalog, so access could not be verified. Enter its exact model ID.".into());
        prompts
            .ask_until("Model ID", false, None, |id| {
                (1..=256)
                    .contains(&id.len())
                    .then_some(id)
                    .ok_or("a model ID is 1 to 256 characters")
            })
            .await?
    } else {
        let choices: Vec<_> = models
            .iter()
            .filter_map(|m| {
                let id = m["id"].as_str()?;
                Some((id.to_owned(), reported_window(m).map_or_else(|| id.to_owned(), |n| format!("{id} ({} context)", compact_tokens(n)))))
            })
            .collect();
        prompts
            .pick("Choose a model (type to filter)", &choices)
            .await?
    };
    let metadata = models
        .iter()
        .find(|m| m["id"] == model)
        .unwrap_or(&Value::Null);
    let window = reported_window(metadata);
    let window = match window {
        Some(n) => n,
        None => {
            prompts.say("The API did not report this model's context window. Use the value from its documentation.".into());
            prompts
                .ask_until("Context window in tokens (such as 128000 or 128k)", false, None, |t| {
                    context_window(&t).ok_or("a context window is a positive number of tokens, such as 128000 or 128k")
                })
                .await?
        }
    };
    api_defaults(&mut entry, &name, previous.is_none())?;
    let inherited = entry
        .get("wire_api")
        .is_none_or(|w| w == "chat_completions")
        .then(|| open_max_core::config::load(dir).map_or(4096, |s| s.max_tokens) as u64);
    let obj = entry.as_object_mut().unwrap();
    let catalog = obj
        .entry("models")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .ok_or("provider models must be an array")?;
    record_model(catalog, &model, window, metadata, inherited);
    obj.insert("base_url".into(), json!(base));
    let keyless = key.is_empty();
    if saved.as_deref() == Some(key.as_str()) {
        // The saved key stays as it is written, which may name a variable.
    } else if keyless {
        obj.remove("api_key");
        obj.remove("api_key_env");
    } else {
        obj.remove("api_key_env");
        let stored = if key.starts_with('$') {
            format!("${key}")
        } else {
            key
        };
        obj.insert("api_key".into(), json!(stored));
    }
    prompts.commit().await?;
    providers::edit_catalog(dir, |entries| {
        unchanged(entries.get(&name), previous.as_ref())?;
        entries.insert(name.clone(), entry);
        Ok(())
    })
    .await?;
    let tail = if keyless {
        " without an API key."
    } else {
        ". Credentials are stored locally with owner-only permissions."
    };
    prompts.line(format!("Saved connection {shown}{tail}"), true);
    Ok(Some((name, model)))
}

fn ensure_obj_mut<'a>(
    entry: &'a mut Value,
    key: &str,
    err: &'static str,
) -> Result<&'a mut Map<String, Value>, String> {
    entry
        .as_object_mut()
        .unwrap()
        .entry(key)
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .ok_or_else(|| err.into())
}

pub fn has_selection(settings: &open_max_core::config::Settings) -> bool {
    settings
        .provider
        .as_deref()
        .is_some_and(|p| !p.trim().is_empty())
        || !settings.base_url.trim().is_empty()
}

pub fn select_unless_chosen(dir: &Path, provider: &str, model: &str) -> Result<(), String> {
    let mut settings = open_max_core::config::load(dir)?;
    if has_selection(&settings) {
        let p = open_max_core::doctor::shell_quote(Path::new(provider));
        let m = open_max_core::doctor::shell_quote(Path::new(model));
        eprintln!("Choose it with /model, or run openmax --provider {p} --model {m}");
        return Ok(());
    }
    settings.provider = Some(provider.into());
    settings.model = model.into();
    open_max_core::config::save(dir, &settings)?;
    let (m, p) = (one_line(model), one_line(provider));
    eprintln!("{m} from {p} is now the default model; change it with /model.");
    Ok(())
}

fn context_window(text: &str) -> Option<u64> {
    let (digits, scale) = match text.as_bytes().last().map(u8::to_ascii_lowercase) {
        Some(b'k') => (&text[..text.len() - 1], 1_000u64),
        Some(b'm') => (&text[..text.len() - 1], 1_000_000),
        _ => (text, 1),
    };
    digits
        .trim()
        .parse::<u64>()
        .ok()?
        .checked_mul(scale)
        .filter(|&n| n > 0 && usize::try_from(n).is_ok())
}

fn record_model(
    catalog: &mut Vec<Value>,
    model: &str,
    window: u64,
    metadata: &Value,
    inherited: Option<u64>,
) {
    let most = ["max_completion_tokens", "max_output_tokens", "max_tokens"]
        .iter()
        .find_map(|k| metadata[*k].as_u64())
        .or_else(|| metadata["top_provider"]["max_completion_tokens"].as_u64())
        .filter(|&n| n > 0 && inherited.is_none_or(|limit| n < limit));
    let i = catalog
        .iter()
        .position(|m| m["id"] == model)
        .unwrap_or_else(|| {
            catalog.push(json!({"id": model}));
            catalog.len() - 1
        });
    catalog[i]["context_tokens"] = json!(window);
    if let (Some(most), None) = (most, catalog[i].get("max_tokens")) {
        catalog[i]["max_tokens"] = json!(most.min((window / 4).max(4096)));
    }
}

fn api_defaults(entry: &mut Value, name: &str, new: bool) -> Result<(), String> {
    if !new {
        return Ok(());
    }
    if matches!(name, "openai" | "anthropic") {
        ensure_obj_mut(entry, "compat", "provider compat must be an object")?
            .insert("omit_temperature".into(), json!(true));
    }
    let wire = match name {
        "openai" => "responses",
        "anthropic" => "anthropic",
        _ => "chat_completions",
    };
    entry
        .as_object_mut()
        .unwrap()
        .entry("wire_api")
        .or_insert_with(|| json!(wire));
    Ok(())
}

fn unchanged(current: Option<&Value>, previous: Option<&Value>) -> Result<(), String> {
    if current == previous {
        Ok(())
    } else {
        Err("connection changed during setup; retry without overwriting the other change".into())
    }
}

/// The context window a model's catalog entry reports.
fn reported_window(model: &Value) -> Option<u64> {
    ["context_window", "context_length", "max_input_tokens"]
        .iter()
        .find_map(|k| model[*k].as_u64())
        .filter(|&n| n > 0 && usize::try_from(n).is_ok())
}

/// A token count as a person reads it: 200k, 1M, and 32k for 32768.
fn compact_tokens(n: u64) -> String {
    match n {
        n if n >= 1_000_000 && n % 100_000 == 0 => format!("{}M", n as f64 / 1e6),
        n if n >= 1 << 20 && n % (1 << 20) == 0 => format!("{}M", n >> 20),
        n if n >= 1000 && n % 1000 == 0 => format!("{}k", n / 1000),
        n if n >= 1024 && n % 1024 == 0 => format!("{}k", n / 1024),
        n => n.to_string(),
    }
}

/// Whether `host` names this machine.
fn is_loopback(host: &str) -> bool {
    host == "localhost" || host.trim_matches(['[', ']']).parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// `typed` with `http://` in front where it names a server on this machine
/// and gives no scheme, as `localhost:11434/v1` does.
fn with_scheme(typed: &str) -> String {
    let host = typed.split('/').next().unwrap_or("");
    let host = host.rsplit_once(':').filter(|(h, port)| !h.is_empty() && port.bytes().all(|b| b.is_ascii_digit())).map_or(host, |(h, _)| h);
    if !typed.contains("://") && is_loopback(host) {
        format!("http://{typed}")
    } else {
        typed.to_owned()
    }
}

/// A name to offer for a new connection to `base`: `local` for this machine,
/// otherwise the host's own name (`api.example.com` gives `example`), with a
/// number where a connection already has it.
fn suggested_name(base: &str, taken: &Map<String, Value>) -> String {
    let host = reqwest::Url::parse(base).ok().and_then(|url| url.host_str().map(str::to_owned)).unwrap_or_default();
    let labels: Vec<&str> = host.split('.').collect();
    let stem = match labels.as_slice() {
        _ if is_loopback(&host) => "local",
        [.., name, _tld] => name,
        _ => host.as_str(),
    };
    let stem: String = stem.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_')).take(48).collect();
    let stem = if stem.is_empty() || matches!(stem.as_str(), "chatgpt" | "openai" | "anthropic" | "custom") { "api".to_owned() } else { stem };
    (1..).map(|n| if n == 1 { stem.clone() } else { format!("{stem}-{n}") }).find(|name| !taken.contains_key(name)).unwrap_or(stem)
}

fn validate_url(base: &str) -> Result<bool, String> {
    if base.chars().any(char::is_whitespace) {
        return Err("a URL has no spaces".into());
    }
    if !base.contains("://") {
        return Err("start the URL with https://, or http:// for a server on this machine, such as http://localhost:11434/v1".into());
    }
    let url = reqwest::Url::parse(base).map_err(|_| "invalid API base URL")?;
    let local = url.host_str().is_some_and(is_loopback);
    if url.scheme() == "http" && !local && url.host_str().is_some() {
        return Err("plain HTTP is allowed only for a server on this machine; use HTTPS for other hosts".into());
    }
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || (url.scheme() == "http" && !local)
    {
        return Err("use an HTTPS API URL without credentials, query, or fragment; plain HTTP is allowed only on loopback".into());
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
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|_| "cannot initialize model discovery")?;
    let mut req = client.get(format!("{base}/models"));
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
    let mut raw = std::collections::BTreeMap::new();
    for (k, v) in headers {
        if is_credential_header(k) {
            return Err("provider defines additional credentials; manage its authentication in providers.json".into());
        }
        let s = v.as_str().ok_or("provider headers must contain strings")?;
        raw.insert(k.clone(), s.to_owned());
    }
    for (k, v) in providers::expand_headers(&raw) {
        req = req.header(k, v);
    }
    let mut resp = req
        .send()
        .await
        .map_err(|_| "could not reach the provider; connection was not saved")?;
    let status = resp.status().as_u16();
    if matches!(status, 404 | 405) {
        return Ok(Vec::new());
    }
    if !resp.status().is_success() {
        return Err(format!(
            "model discovery returned HTTP {status}; connection was not saved"
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| "model catalog read failed")?
    {
        if bytes.len().saturating_add(chunk.len()) > LIMIT {
            return Err("model catalog exceeds its size limit".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    parse_catalog(&bytes, openai)
}

fn parse_catalog(bytes: &[u8], openai: bool) -> Result<Vec<Value>, String> {
    let value: Value =
        serde_json::from_slice(bytes).map_err(|_| "provider returned an invalid model catalog")?;
    let models: Vec<_> = value["data"]
        .as_array()
        .ok_or("provider returned no model catalog")?
        .iter()
        .filter(|m| {
            m["id"].as_str().is_some_and(|id| {
                (1..=256).contains(&id.len())
                    && !id.chars().any(is_disallowed_line_char)
                    && (!openai || openai_response_model(id))
            })
        })
        .cloned()
        .collect();
    if models.is_empty() {
        return Err("provider returned no available models; connection was not saved".into());
    }
    Ok(models)
}

fn openai_response_model(id: &str) -> bool {
    const NON_CHAT: &str = "text-embedding omni-moderation text-moderation tts dall-e gpt-image \
        gpt-realtime gpt-live gpt-transcribe gpt-4o-transcribe gpt-4o-mini-transcribe \
        gpt-4o-mini-tts whisper";
    let base = id
        .strip_prefix("ft:")
        .unwrap_or(id)
        .split(':')
        .next()
        .unwrap_or(id);
    !NON_CHAT
        .split_whitespace()
        .any(|f| base == f || base.strip_prefix(f).is_some_and(|s| s.starts_with('-')))
}

#[cfg(test)]
#[path = "setup_tests.rs"]
mod tests;

static INPUT_ACTIVE: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

// Guard stays locked until forced process exit so another prompt cannot enter behind it.
pub(crate) fn restore_input() -> std::sync::MutexGuard<'static, bool> {
    let mut active = INPUT_ACTIVE.lock().unwrap_or_else(|e| e.into_inner());
    if *active {
        let _ = terminal::disable_raw_mode();
        let _ = crossterm::execute!(std::io::stderr(), crossterm::event::DisableBracketedPaste);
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
            crossterm::execute!(std::io::stderr(), crossterm::event::EnableBracketedPaste)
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
    text: &str,
    secret: bool,
    filtered: Option<&[&(String, String)]>,
    selected: usize,
) -> std::io::Result<u16> {
    let mut out = std::io::stderr();
    if rows > 0 {
        crossterm::queue!(out, cursor::MoveUp(rows))?;
    }
    crossterm::queue!(
        out,
        cursor::MoveToColumn(0),
        terminal::Clear(terminal::ClearType::FromCursorDown)
    )?;
    let width = terminal::size()
        .map_or(80, |(w, _)| w as usize)
        .saturating_sub(5);
    let shown: String = if secret {
        "*".repeat(text.chars().count().min(width))
    } else {
        one_line(text).chars().take(width).collect()
    };
    let mark = if filtered.is_some() { "filter: " } else { "> " };
    write!(out, "{mark}{shown}\r\n")?;
    let mut written = 1u16;
    if let Some(items) = filtered {
        for (i, (_, label)) in items
            .iter()
            .enumerate()
            .skip(selected.saturating_sub(6))
            .take(7)
        {
            let mark = if i == selected { '>' } else { ' ' };
            let line: String = one_line(label).chars().take(width).collect();
            writeln!(out, "{mark} {line}\r")?;
            written += 1;
        }
    }
    write!(out, "Enter confirms; Esc cancels\r\n")?;
    out.flush()?;
    Ok(written + 1)
}

/// The wizard's front end: the shell's line prompts, or the app's panel where `panel` is set.
struct Prompts {
    events: Option<EventStream>,
    panel: Option<Panel>,
    cancel: Option<Cancel>,
    error: Option<String>,
    /// What an empty answer to the next question stands for.
    offer: Option<String>,
    /// Answers the panel already has, each with its question's label, given
    /// again without asking: a step back is the wizard run again up to the
    /// question before. An answer is given only to the question it was for,
    /// and none once the run parts from the one that took them.
    replay: std::collections::VecDeque<(String, String)>,
}
impl Prompts {
    /// A line for the user; `kept` marks an outcome that outlives the panel.
    fn line(&self, text: String, kept: bool) {
        match &self.panel {
            Some(panel) => drop(panel.send(if kept { PanelMsg::Outcome(text) } else { PanelMsg::Note(text) })),
            None => eprintln!("{text}"),
        }
    }

    fn say(&self, text: String) {
        self.line(text, false);
    }

    /// What the wizard waits on next.
    fn progress(&self, text: &str) {
        match &self.panel {
            Some(panel) => drop(panel.send(PanelMsg::Progress(text.to_owned()))),
            None => self.say(text.to_owned()),
        }
    }

    /// Tells the panel what the answer to `title` was taken as.
    fn took(&self, title: &str, value: &str) {
        if let Some(panel) = &self.panel {
            let _ = panel.send(PanelMsg::Took(label(title).0.to_owned(), value.to_owned()));
        }
    }

    /// Waits for the panel's leave to save; a panel that closed first cancels.
    async fn commit(&self) -> Result<(), String> {
        let Some(panel) = &self.panel else { return Ok(()) };
        let (go, gone) = tokio::sync::oneshot::channel();
        let _ = panel.send(PanelMsg::Commit(go));
        gone.await.map_err(|_| "Cancelled".into())
    }

    /// Why an answer was refused, shown with the question that follows.
    fn fail(&mut self, why: String) {
        self.replay.clear();
        match self.panel {
            Some(_) => self.error = Some(why),
            None => eprintln!("{why}"),
        }
    }

    async fn ask(&mut self, title: &str, secret: bool) -> Result<String, String> {
        self.input(title, secret, None, None).await
    }

    /// Asks until `check` takes the answer, which starts as `initial`; a
    /// refused answer that is no secret comes back to be corrected.
    async fn ask_until<T, E: std::fmt::Display>(
        &mut self,
        title: &str,
        secret: bool,
        mut initial: Option<String>,
        check: impl Fn(String) -> Result<T, E>,
    ) -> Result<T, String> {
        let offer = self.offer.take();
        loop {
            self.offer.clone_from(&offer);
            let typed = self.input(title, secret, None, initial.take()).await?;
            match check(typed.clone()) {
                Ok(ans) => return Ok(ans),
                Err(why) => {
                    self.fail(why.to_string());
                    initial = (!secret).then_some(typed);
                }
            }
        }
    }

    /// Asks for a key; an empty answer stands for the `saved` one, or else the one in `env`.
    async fn ask_key(
        &mut self,
        prompt: &str,
        saved: Option<&str>,
        env: Option<&str>,
        local: bool,
    ) -> Result<String, String> {
        let held = saved.map(str::to_owned).or_else(|| env.and_then(|k| std::env::var(k).ok())).filter(|k| !k.trim().is_empty());
        self.offer.clone_from(&held);
        self.ask_until(prompt, true, None, |typed| {
            let key = if typed.is_empty() { held.clone().unwrap_or_default() } else { typed };
            match reqwest::header::HeaderValue::from_str(&key) {
                Ok(_) if !key.is_empty() || local => Ok(key),
                _ => Err("enter a valid API key; only a server on this machine may take none"),
            }
        })
        .await
    }

    async fn pick(&mut self, title: &str, choices: &[(String, String)]) -> Result<String, String> {
        if choices.is_empty() {
            return Err(NOTHING_CONFIGURED.into());
        }
        self.input(title, false, Some(choices), None).await
    }

    async fn input(
        &mut self,
        title: &str,
        secret: bool,
        choices: Option<&[(String, String)]>,
        initial: Option<String>,
    ) -> Result<String, String> {
        let offer = self.offer.take();
        if let Some(panel) = &self.panel {
            match self.replay.pop_front() {
                Some((asked, answer)) if asked == label(title).0 && self.error.is_none() => return Ok(answer),
                _ => self.replay.clear(),
            }
            let (reply, answer) = tokio::sync::oneshot::channel();
            let ask = Ask {
                title: title.to_owned(),
                secret,
                choices: choices.map(<[Choice]>::to_vec),
                error: self.error.take(),
                initial,
                offer,
                reply,
            };
            // A panel that closed, or that dropped the question, cancelled the wizard.
            let _ = panel.send(PanelMsg::Ask(ask));
            return answer.await.map_err(|_| "Cancelled".into());
        }
        let events = self.events.get_or_insert_with(EventStream::new);
        let _mode = InputMode::enter()?;
        eprint!("{}\r\n", one_line(title));
        let (mut text, mut selected, mut rows) = (initial.unwrap_or_default(), 0usize, 0u16);
        loop {
            let filtered = matching(choices.unwrap_or_default(), &text);
            let max_sel = filtered.len().saturating_sub(1);
            selected = selected.min(max_sel);
            let shown_items = choices.map(|_| filtered.as_slice());
            rows = draw_prompt(rows, &text, secret, shown_items, selected)
                .map_err(|_| "terminal write failed")?;
            let event = events
                .next()
                .await
                .ok_or("terminal input closed")?
                .map_err(|_| "terminal input failed")?;
            match event {
                Event::Key(k) if k.kind != KeyEventKind::Release => {
                    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                    let plain = !k
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                    match k.code {
                        KeyCode::Esc => return Err("Cancelled".into()),
                        KeyCode::Char('c' | 'd') if ctrl => return Err("Cancelled".into()),
                        KeyCode::Enter if choices.is_none() => {
                            let typed = text.trim();
                            return Ok(if typed.is_empty() { offer.unwrap_or_default() } else { typed.to_owned() });
                        }
                        KeyCode::Enter => {
                            if let Some((id, _)) = filtered.get(selected) {
                                return Ok(id.to_string());
                            }
                        }
                        KeyCode::Up => selected = selected.saturating_sub(1),
                        KeyCode::Down => selected = (selected + 1).min(max_sel),
                        KeyCode::Backspace => {
                            text.pop();
                            selected = 0;
                        }
                        KeyCode::Char(c) if plain && !is_disallowed_line_char(c) && text.len() < 4096 => {
                            text.push(c);
                            selected = 0;
                        }
                        _ => {}
                    }
                }
                Event::Paste(v) if pastes(text.len(), &v) => {
                    text.push_str(v.trim());
                    selected = 0;
                }
                _ => {}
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
}
