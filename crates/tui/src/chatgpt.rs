use std::path::Path;
use std::process::{Command, Stdio};

use open_max_core::{chatgpt, text::one_line};

pub async fn run(dir: &Path, action: &str, account: &str) -> Result<(), String> {
    match action {
        "status" => {
            let lines = chatgpt::status(dir)?;
            if lines.is_empty() {
                println!("No ChatGPT accounts. Run openmax --chatgpt login");
            }
            for line in lines {
                println!("{line}");
            }
        }
        "logout" => println!("{}", chatgpt::logout(dir, account).await?),
        "login" => {
            let open = if cfg!(target_os = "macos") {
                "open"
            } else {
                "xdg-open"
            };
            let result = chatgpt::login(dir, account, |url| {
                println!("Continue with ChatGPT in your browser:\n{url}");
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
            })
            .await?;
            println!("{}", result.message);
            if result.plan_enabled {
                refresh_models(dir, account).await?;
            }
        }
        "models" => refresh_models(dir, account).await?,
        _ => return Err("unknown ChatGPT operation".into()),
    }
    Ok(())
}

async fn refresh_models(dir: &Path, account: &str) -> Result<(), String> {
    let catalog = chatgpt::models(dir, account).await?;
    let models = chatgpt::save_catalog(dir, account, &catalog).await?;
    println!("Available models for chatgpt-{account}:");
    for m in &models {
        let ctx = m
            .context_tokens
            .map_or_else(|| "not reported".into(), |n| n.to_string());
        let (id, name) = (one_line(&m.id), one_line(m.name.as_deref().unwrap_or("")));
        println!("  {id}  {name}  context: {ctx}");
    }
    println!("Select chatgpt-{account} with /model, or run openmax --provider chatgpt-{account} --model <model-id>.");
    if models.iter().any(|m| m.context_tokens.is_none()) {
        println!("For models without a reported window, supply --context-tokens from the model's documentation.");
    }
    println!("Using ChatGPT plan. Manage usage: https://chatgpt.com/settings/usage");
    Ok(())
}
