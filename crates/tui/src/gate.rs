use std::path::{Path, PathBuf};

use open_max_core::config::ApprovalMode;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;

pub const NAME: &str = "done-gate";
const MANIFEST: &str = ".openmax/hooks/done-gate.toml";
const SCRIPT_PATH: &str = ".openmax/hooks/done-gate.sh";
pub(crate) const SCRIPT: &str = include_str!("../assets/done-gate/done-gate.sh");
const EXAMPLE: &str = include_str!("../assets/done-gate/done-gate.toml");
const EXAMPLE_ARGS: &str = "args = [\".openmax/hooks/done-gate.sh\", \"cargo test\"]";
const ARGS: &str = "args = [\".openmax/hooks/done-gate.sh\", ";
const HEADER: &str = "\
# A completion gate: Open Max refuses the end of a turn while the check fails.
# /gate wrote this file and done-gate.sh from examples/done-gate. /gate <check>
# replaces the check below, and /gate off removes both files. The check runs
# with sh -c in the project root.
";

pub struct Context {
    pub project: PathBuf,
    pub data_dir: PathBuf,
    pub mode: ApprovalMode,
    pub last: Option<&'static str>,
}

pub fn manifest(check: &str) -> String {
    let body: String = EXAMPLE
        .lines()
        .skip_while(|line| line.starts_with('#'))
        .map(|line| format!("{line}\n"))
        .collect();
    // JSON strings are valid TOML basic strings.
    let quoted = serde_json::to_string(check).unwrap_or_default();
    format!(
        "{HEADER}{}",
        body.replacen(EXAMPLE_ARGS, &format!("{ARGS}{quoted}]"), 1)
    )
}

pub(crate) fn check_of(text: &str) -> Option<String> {
    let line = text.lines().find(|line| line.starts_with(ARGS))?;
    let check: String = serde_json::from_str(line.strip_prefix(ARGS)?.strip_suffix(']')?).ok()?;
    (manifest(&check) == text).then_some(check)
}

pub fn run(ctx: &Context, arg: &str) -> Vec<Line<'static>> {
    let result = match arg {
        "" => Ok(status(ctx)),
        "off" => off(ctx),
        check => install(ctx, check),
    };
    match result {
        Ok(lines) => crate::app::note_lines(lines.iter().map(String::as_str)),
        Err(why) => vec![Line::from(Span::styled(
            format!("✗ {why}"),
            Style::default().fg(theme::ERR),
        ))],
    }
}

fn read(path: &Path) -> Result<Option<String>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

fn not_ours(path: &str) -> String {
    format!("{path} is a hook file /gate did not write, or one edited since; /gate leaves it as it is (edit it, or remove it and run /gate again)")
}

fn install(ctx: &Context, check: &str) -> Result<Vec<String>, String> {
    let (manifest_path, script_path) = (ctx.project.join(MANIFEST), ctx.project.join(SCRIPT_PATH));
    let text = manifest(check);
    if read(&manifest_path)?
        .as_deref()
        .is_some_and(|c| check_of(c).is_none())
    {
        return Err(not_ours(MANIFEST));
    }
    let script = read(&script_path)?;
    if script.as_deref().is_some_and(|t| t != SCRIPT) {
        return Err(not_ours(SCRIPT_PATH));
    }
    let hooks = manifest_path.parent().unwrap_or(&ctx.project);
    std::fs::create_dir_all(hooks)
        .map_err(|e| format!("cannot create {}: {e}", hooks.display()))?;
    // Write script before manifest so the manifest never points to a missing file.
    if script.is_none() {
        open_max_core::sessions::write_atomic(&script_path, SCRIPT)?;
    }
    open_max_core::sessions::write_atomic(&manifest_path, &text)?;
    Ok(vec![
        format!("completion gate set: each turn's end now waits for `{check}` to pass"),
        format!("{MANIFEST} and done-gate.sh run it with sh -c in the project root; while it fails, its output goes back to the model, up to 3 times in a turn (max_refusals)"),
        "runs from the next turn; /gate off removes it".into(),
    ])
}

fn off(ctx: &Context) -> Result<Vec<String>, String> {
    let (manifest_path, script_path) = (ctx.project.join(MANIFEST), ctx.project.join(SCRIPT_PATH));
    let Some(text) = read(&manifest_path)? else {
        return Ok(vec![
            "no completion gate from /gate in this project; nothing was removed".into(),
        ]);
    };
    let Some(check) = check_of(&text) else {
        return Err(not_ours(MANIFEST));
    };
    std::fs::remove_file(&manifest_path).map_err(|e| format!("cannot remove {MANIFEST}: {e}"))?;
    let mut lines = vec![format!(
        "completion gate removed: turns from the next one end without `{check}`"
    )];
    let hook_dirs = [
        manifest_path.parent().unwrap_or(&ctx.project).to_path_buf(),
        ctx.data_dir.join("hooks"),
    ];
    let named_elsewhere = hook_dirs
        .iter()
        .flat_map(std::fs::read_dir)
        .flatten()
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "toml"))
        .any(|e| std::fs::read_to_string(e.path()).is_ok_and(|t| t.contains("done-gate.sh")));
    match read(&script_path)? {
        Some(script) if script == SCRIPT && !named_elsewhere => {
            std::fs::remove_file(&script_path)
                .map_err(|e| format!("cannot remove {SCRIPT_PATH}: {e}"))?;
            lines.push(format!("removed {MANIFEST} and done-gate.sh"));
        }
        Some(_) => lines.push(format!(
            "removed {MANIFEST}; {SCRIPT_PATH} stays, since another hook runs it or it was edited"
        )),
        None => lines.push(format!("removed {MANIFEST}")),
    }
    Ok(lines)
}

fn status(ctx: &Context) -> Vec<String> {
    let manifest_path = ctx.project.join(MANIFEST);
    let text = match read(&manifest_path) {
        Ok(Some(text)) => text,
        Ok(None) => return vec!["no completion gate from /gate in this project; /gate <check> installs one, such as /gate cargo test".into()],
        Err(why) => return vec![why],
    };
    let mut lines = vec![match check_of(&text) {
        Some(check) => {
            format!("completion gate: each turn's end waits for `{check}` to pass ({MANIFEST})")
        }
        None => not_ours(MANIFEST),
    }];
    let canon = manifest_path.canonicalize().ok();
    let state = open_max_core::doctor::check(&ctx.project, &ctx.data_dir)
        .into_iter()
        .find(|f| f.path.canonicalize().ok() == canon)
        .map(|f| format!("{}: {}", f.status.as_str(), f.status.summary()));
    lines.push(format!(
        "mode {}; openmax --check reports it as {}",
        ctx.mode.as_str(),
        state.as_deref().unwrap_or("nothing (no hook row)")
    ));
    if let Some(last) = ctx.last {
        lines.push(last.into());
    }
    lines.push("/gate <check> replaces the check, /gate off removes the gate".into());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Context {
        let r = crate::test_temp_dir("openmax-gate");
        let (project, data_dir) = (r.join("project"), r.join("data"));
        std::fs::create_dir_all(&project).unwrap();
        Context { project, data_dir, mode: ApprovalMode::Auto, last: None }
    }
    fn text(ls: &[Line<'_>]) -> String {
        ls.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>() + "\n").collect()
    }

    #[tokio::test]
    async fn gate_manifest_foreign_protection_and_hook_cap() {
        let w = manifest("make test && echo \"ok\"");
        assert_eq!(check_of(&w).as_deref(), Some("make test && echo \"ok\""));
        assert_eq!(check_of(EXAMPLE), None);
        assert_eq!(check_of(&w.replace("max_refusals = 3", "max_refusals = 5")), None);
        let ex = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/done-gate");
        if ex.is_dir() {
            assert_eq!(SCRIPT, std::fs::read_to_string(ex.join("done-gate.sh")).unwrap());
            assert_eq!(EXAMPLE, std::fs::read_to_string(ex.join("done-gate.toml")).unwrap());
        }

        let c = ctx();
        let hooks = c.project.join(".openmax/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let own = EXAMPLE.replace("\"cargo test\"", "\"make check\"");
        open_max_core::sessions::write_atomic(&hooks.join("done-gate.toml"), &own).unwrap();
        for arg in ["npm test", "off", ""] { assert!(text(&run(&c, arg)).contains("/gate did not write")); }
        std::fs::remove_file(hooks.join("done-gate.toml")).unwrap();
        open_max_core::sessions::write_atomic(&hooks.join("done-gate.sh"), "exit 0\n").unwrap();
        assert!(text(&run(&c, "npm test")).contains("/gate did not write"));
        std::fs::remove_file(hooks.join("done-gate.sh")).unwrap();

        assert!(text(&run(&c, "npm test")).contains("completion gate set"));
        let g = c.data_dir.join("hooks");
        std::fs::create_dir_all(&g).unwrap();
        let other = "event = \"turn_end\"\nblocking = true\ncommand = \"sh\"\nargs = [\".openmax/hooks/done-gate.sh\", \"lint\"]\n";
        open_max_core::sessions::write_atomic(&g.join("lint.toml"), other).unwrap();
        assert!(text(&run(&c, "off")).contains("done-gate.sh stays") && hooks.join("done-gate.sh").exists());
        std::fs::remove_file(g.join("lint.toml")).unwrap();
        assert!(text(&run(&c, "npm test")).contains("completion gate set") && text(&run(&c, "off")).contains("removed") && !hooks.join("done-gate.sh").exists());

        #[cfg(unix)]
        {
            std::fs::write(c.project.join("fail.sh"), "printf 'FIRST_ERR\\n'\ni=0; while [ $i -lt 80 ]; do printf 'mid %03d\\n' \"$i\"; i=$((i+1)); done\nprintf 'FINAL_SUMMARY\\n'\nexit 1\n").unwrap();
            assert!(text(&run(&c, "sh fail.sh")).contains("done-gate"));
            let hd = open_max_core::hooks::Hooks::discover_for_mode(&c.project, &c.data_dir, ApprovalMode::Auto);
            let refu = hd.turn_end("s1", &c.project, "stop", open_max_core::hooks::TurnEndAttempt { blockable: true, refused: &[] }, None).await.refusal.unwrap();
            assert!(refu.reason.chars().count() <= 500 && !refu.reason.ends_with('…'));
            assert!(refu.reason.contains("FIRST_ERR") && refu.reason.contains("\n...\n") && refu.reason.contains("FINAL_SUMMARY"));
        }
        let _ = std::fs::remove_dir_all(c.project.parent().unwrap());
    }
}
