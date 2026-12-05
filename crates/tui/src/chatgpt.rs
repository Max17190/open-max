use std::path::Path;
use std::process::{Command, Stdio};

use open_max_core::{chatgpt, text::one_line};

/// What `out` does with a line: the shell prints each one; the app's panel
/// shows each and keeps for the transcript the ones marked kept.
pub type Out<'a> = &'a mut (dyn FnMut(String, bool) + Send);

/// Said while the model list loads; the app's panel shows it as what it waits on.
pub const LOADING: &str = "Loading the model list...";

pub fn print(line: String, _kept: bool) {
    println!("{line}");
}

/// Ends when the user asks to stop waiting; raced against the browser sign-in and the model list's request, never a save.
pub type Stop<'a> = &'a mut (dyn std::future::Future<Output = ()> + Send + Unpin);

pub async fn run(dir: &Path, action: &str, account: &str, out: Out<'_>, stop: Stop<'_>) -> Result<(), String> {
    match action {
        "status" => {
            let lines = chatgpt::status(dir)?;
            if lines.is_empty() {
                out("No ChatGPT accounts. Run openmax --chatgpt login".into(), true);
            }
            for line in lines {
                out(line, true);
            }
        }
        "logout" => out(chatgpt::logout(dir, account).await?, true),
        "login" => {
            let open = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            // The sign-in saves in its last step, with no wait after it: a stop lands before the save or loses to it.
            let login = chatgpt::login(dir, account, |url| {
                out(format!("Sign in with ChatGPT in your browser. If it did not open, use this link:\n{url}"), false);
                let mut cmd = Command::new(open);
                cmd.arg(url)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                if let Ok(mut child) = cmd.spawn() {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
            });
            let result = tokio::select! {
                biased;
                result = login => result?,
                () = &mut *stop => return Err("Cancelled".into()),
            };
            out(result.message, true);
            if result.plan_enabled {
                refresh_models(dir, account, out, stop).await?;
            }
        }
        "models" => refresh_models(dir, account, out, stop).await?,
        _ => return Err("unknown ChatGPT operation".into()),
    }
    Ok(())
}

async fn refresh_models(dir: &Path, account: &str, out: Out<'_>, stop: Stop<'_>) -> Result<(), String> {
    // Loading the list can be given up; saving it cannot. The sign-in before it is already saved, so a stop here says what is left to do.
    out(LOADING.into(), false);
    let catalog = tokio::select! {
        biased;
        catalog = chatgpt::models(dir, account) => catalog?,
        () = stop => return Err(format!("signed in, but the model list was not loaded; run openmax --chatgpt models --account {account} to load it")),
    };
    let models = chatgpt::save_catalog(dir, account, &catalog).await?;
    out(format!("Available models for chatgpt-{account}:"), false);
    for m in &models {
        let ctx = m
            .context_tokens
            .map_or_else(|| "not reported".into(), |n| n.to_string());
        let (id, name) = (one_line(&m.id), one_line(m.name.as_deref().unwrap_or("")));
        out(format!("  {id}  {name}  context: {ctx}"), false);
    }
    out(format!("Select chatgpt-{account} with /model, or run openmax --provider chatgpt-{account} --model <model-id>."), false);
    if models.iter().any(|m| m.context_tokens.is_none()) {
        out("For models without a reported window, supply --context-tokens from the model's documentation.".into(), true);
    }
    out("Using ChatGPT plan. Manage usage: https://chatgpt.com/settings/usage".into(), true);
    Ok(())
}
