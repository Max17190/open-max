//! `/gate`: the project completion gate of `examples/done-gate`, installed,
//! shown and removed from the terminal UI. The command writes that example's
//! two files, its script byte for byte and its manifest with the check in the
//! `args` line, so the example and the command are one mechanism.

use std::path::{Path, PathBuf};

use open_max_core::config::ApprovalMode;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;

/// The hook's name, as the refusal note and `turn_verified` give it.
pub const NAME: &str = "done-gate";
const MANIFEST: &str = ".openmax/hooks/done-gate.toml";
const SCRIPT_PATH: &str = ".openmax/hooks/done-gate.sh";
const SCRIPT: &str = include_str!("../assets/done-gate/done-gate.sh");
const EXAMPLE: &str = include_str!("../assets/done-gate/done-gate.toml");
/// The example's check, which the command replaces with the one it is given.
const EXAMPLE_ARGS: &str = "args = [\".openmax/hooks/done-gate.sh\", \"cargo test\"]";
const ARGS: &str = "args = [\".openmax/hooks/done-gate.sh\", ";
/// What the command's manifest says in place of the example's opening
/// comment, which tells a reader to copy the files by hand. It is also how the
/// command knows a manifest is its own.
const HEADER: &str = "\
# A completion gate: Open Max refuses the end of a turn while the check fails.
# /gate wrote this file and done-gate.sh from examples/done-gate. /gate <check>
# replaces the check below, and /gate off removes both files. The check runs
# with sh -c in the project root.
";

/// What `/gate` needs from the app, read before the work leaves the event
/// loop for a blocking thread.
pub struct Context {
    pub project: PathBuf,
    pub data_dir: PathBuf,
    pub mode: ApprovalMode,
    /// How the gate judged this session's latest end of a turn, if it did.
    pub last: Option<&'static str>,
}

/// The manifest `/gate <check>` writes: the example's, under the command's
/// own header, with `check` in place of the example's.
pub fn manifest(check: &str) -> String {
    let body: String = EXAMPLE.lines().skip_while(|line| line.starts_with('#')).map(|line| format!("{line}\n")).collect();
    // A JSON string is a TOML basic string for every value serde_json writes.
    let quoted = serde_json::to_string(check).unwrap_or_default();
    format!("{HEADER}{}", body.replacen(EXAMPLE_ARGS, &format!("{ARGS}{quoted}]"), 1))
}

/// The check of a manifest the command wrote, None for any other bytes: a
/// file someone wrote or edited by hand is theirs, and the command leaves it.
fn check_of(text: &str) -> Option<String> {
    let line = text.lines().find(|line| line.starts_with(ARGS))?;
    let check: String = serde_json::from_str(line.strip_prefix(ARGS)?.strip_suffix(']')?).ok()?;
    (manifest(&check) == text).then_some(check)
}

/// Run `/gate` with `arg`: show the gate, install one for a check, or
/// remove the one the command installed.
pub fn run(ctx: &Context, arg: &str) -> Vec<Line<'static>> {
    let result = match arg {
        "" => Ok(status(ctx)),
        "off" => off(ctx),
        check => install(ctx, check),
    };
    match result {
        Ok(lines) => note(&lines),
        Err(why) => vec![Line::from(Span::styled(format!("✗ {why}"), Style::default().fg(theme::ERR)))],
    }
}

fn note(lines: &[String]) -> Vec<Line<'static>> {
    lines
        .iter()
        .enumerate()
        .map(|(i, line)| {
            let mark = if i == 0 { "• " } else { "  " };
            Line::from(vec![
                Span::styled(mark, Style::default().fg(theme::ACCENT)),
                Span::styled(line.clone(), theme::DIM_ITALIC),
            ])
        })
        .collect()
}

/// What is at `path`: None when nothing is, the bytes when they read.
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

/// Install the gate for `check`.
fn install(ctx: &Context, check: &str) -> Result<Vec<String>, String> {
    let (manifest_path, script_path) = (ctx.project.join(MANIFEST), ctx.project.join(SCRIPT_PATH));
    let text = manifest(check);
    let current = read(&manifest_path)?;
    if current.as_deref().is_some_and(|current| check_of(current).is_none()) {
        return Err(not_ours(MANIFEST));
    }
    let script = read(&script_path)?;
    if script.as_deref().is_some_and(|text| text != SCRIPT) {
        return Err(not_ours(SCRIPT_PATH));
    }
    let hooks = manifest_path.parent().unwrap_or(&ctx.project);
    std::fs::create_dir_all(hooks).map_err(|e| format!("cannot create {}: {e}", hooks.display()))?;
    // The script first, so the manifest never names a file that is not there.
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
        return Ok(vec!["no completion gate from /gate in this project; nothing was removed".into()]);
    };
    let Some(check) = check_of(&text) else {
        return Err(not_ours(MANIFEST));
    };
    std::fs::remove_file(&manifest_path).map_err(|e| format!("cannot remove {MANIFEST}: {e}"))?;
    let mut lines = vec![format!("completion gate removed: turns from the next one end without `{check}`")];
    // The script goes too unless another hook, in the project or global,
    // still runs it.
    let hook_dirs = [manifest_path.parent().unwrap_or(&ctx.project).to_path_buf(), ctx.data_dir.join("hooks")];
    let named_elsewhere = hook_dirs
        .iter()
        .flat_map(std::fs::read_dir)
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "toml"))
        .any(|entry| std::fs::read_to_string(entry.path()).is_ok_and(|text| text.contains("done-gate.sh")));
    match read(&script_path)? {
        Some(script) if script == SCRIPT && !named_elsewhere => {
            std::fs::remove_file(&script_path).map_err(|e| format!("cannot remove {SCRIPT_PATH}: {e}"))?;
            lines.push(format!("removed {MANIFEST} and done-gate.sh"));
        }
        Some(_) => lines.push(format!("removed {MANIFEST}; {SCRIPT_PATH} stays, since another hook runs it or it was edited")),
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
    let mut lines = match check_of(&text) {
        Some(check) => vec![format!("completion gate: each turn's end waits for `{check}` to pass ({MANIFEST})")],
        None => vec![not_ours(MANIFEST)],
    };
    // The state `openmax --check` reports for the file, word for word.
    let same = |path: &Path| path.canonicalize().ok() == manifest_path.canonicalize().ok();
    let state = open_max_core::doctor::check(&ctx.project, &ctx.data_dir)
        .into_iter()
        .find(|finding| same(&finding.path))
        .map(|finding| format!("{}: {}", finding.status.as_str(), finding.status.summary()));
    lines.push(format!("mode {}; openmax --check reports it as {}", ctx.mode.as_str(), state.as_deref().unwrap_or("nothing (no hook row)")));
    if let Some(last) = ctx.last {
        lines.push(last.into());
    }
    lines.push("/gate <check> replaces the check, /gate off removes the gate".into());
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The command writes the example's manifest: the same keys and values,
    /// with the check in the one line that names it.
    #[test]
    fn the_command_writes_the_examples_manifest_with_its_check() {
        assert_eq!(EXAMPLE.matches(EXAMPLE_ARGS).count(), 1, "{EXAMPLE}");
        // The note the command prints names the example's cap.
        assert!(EXAMPLE.contains("\nmax_refusals = 3\n"), "{EXAMPLE}");
        let written = manifest("make test && echo \"ok\"");
        let keys = |text: &str| text.lines().filter(|line| !line.starts_with('#') && !line.starts_with(ARGS)).map(str::to_string).collect::<Vec<_>>();
        assert_eq!(keys(&written), keys(EXAMPLE));
        assert!(written.contains(r#"args = [".openmax/hooks/done-gate.sh", "make test && echo \"ok\""]"#), "{written}");
        assert_eq!(check_of(&written).as_deref(), Some("make test && echo \"ok\""));
        // The example itself, copied by hand, is not the command's.
        assert_eq!(check_of(EXAMPLE), None);
        assert_eq!(check_of(&written.replace("max_refusals = 3", "max_refusals = 5")), None);
    }

    fn context(mode: ApprovalMode) -> Context {
        let root = crate::test_temp_dir("openmax-gate");
        let (project, data_dir) = (root.join("project"), root.join("data"));
        std::fs::create_dir_all(&project).unwrap();
        Context { project, data_dir, mode, last: None }
    }

    fn text(lines: &[Line<'_>]) -> String {
        lines.iter().map(|line| line.spans.iter().map(|span| span.content.as_ref()).collect::<String>() + "\n").collect()
    }

    /// A hook file the command did not write is the person's: a copy of the
    /// example edited by hand is neither replaced nor removed, and neither is
    /// a script that is not the example's.
    #[test]
    fn gate_never_replaces_or_removes_a_hook_file_it_did_not_write() {
        let ctx = context(ApprovalMode::Auto);
        let hooks = ctx.project.join(".openmax/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let own = EXAMPLE.replace("\"cargo test\"", "\"make check\"");
        open_max_core::sessions::write_atomic(&hooks.join("done-gate.toml"), &own).unwrap();
        for arg in ["npm test", "off"] {
            let shown = text(&run(&ctx, arg));
            assert!(shown.starts_with("✗ .openmax/hooks/done-gate.toml is a hook file /gate did not write"), "{shown}");
        }
        assert!(text(&run(&ctx, "")).contains("/gate did not write"));
        assert_eq!(std::fs::read_to_string(hooks.join("done-gate.toml")).unwrap(), own);
        assert!(!hooks.join("done-gate.sh").exists());
        std::fs::remove_file(hooks.join("done-gate.toml")).unwrap();
        open_max_core::sessions::write_atomic(&hooks.join("done-gate.sh"), "exit 0\n").unwrap();
        assert!(text(&run(&ctx, "npm test")).contains("done-gate.sh is a hook file /gate did not write"));
        assert!(!hooks.join("done-gate.toml").exists());
        std::fs::remove_dir_all(ctx.project.parent().unwrap()).unwrap();
    }

    /// /gate off removes the manifest it wrote, and the script only when no
    /// other hook here still runs it.
    #[test]
    fn gate_off_keeps_the_script_another_hook_runs() {
        let ctx = context(ApprovalMode::Auto);
        let hooks = ctx.project.join(".openmax/hooks");
        assert!(text(&run(&ctx, "npm test")).contains("completion gate set"));
        let other = "event = \"turn_end\"\nblocking = true\ncommand = \"sh\"\nargs = [\".openmax/hooks/done-gate.sh\", \"make lint\"]\n";
        let global = ctx.data_dir.join("hooks");
        std::fs::create_dir_all(&global).unwrap();
        open_max_core::sessions::write_atomic(&global.join("lint-gate.toml"), other).unwrap();
        let shown = text(&run(&ctx, "off"));
        assert!(shown.contains("done-gate.sh stays, since another hook runs it"), "{shown}");
        assert!(!hooks.join("done-gate.toml").exists() && hooks.join("done-gate.sh").exists());
        assert!(text(&run(&ctx, "off")).contains("nothing was removed"));
        std::fs::remove_file(global.join("lint-gate.toml")).unwrap();
        assert!(text(&run(&ctx, "npm test")).contains("completion gate set"));
        assert!(text(&run(&ctx, "off")).contains("removed .openmax/hooks/done-gate.toml and done-gate.sh"));
        assert!(!hooks.join("done-gate.sh").exists());
        std::fs::remove_dir_all(ctx.project.parent().unwrap()).unwrap();
    }

    #[test]
    fn vendored_done_gate_matches_workspace_example() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/done-gate");
        if !dir.is_dir() {
            return;
        }
        assert_eq!(SCRIPT, std::fs::read_to_string(dir.join("done-gate.sh")).unwrap());
        assert_eq!(EXAMPLE, std::fs::read_to_string(dir.join("done-gate.toml")).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn done_gate_script_keeps_head_and_tail_of_long_failures() {
        use std::process::{Command, Stdio};
        let root = crate::test_temp_dir("openmax-done-gate-script");
        std::fs::create_dir_all(&root).unwrap();
        let script = root.join("done-gate.sh");
        std::fs::write(&script, SCRIPT).unwrap();

        let run_script = |check: &str| {
            Command::new("/bin/sh")
                .arg(&script)
                .arg(check)
                .stdin(Stdio::null())
                .output()
                .unwrap()
        };

        // Passing check exits 0 with no output.
        let ok = run_script("echo all good; exit 0");
        assert_eq!(ok.status.code(), Some(0));
        assert!(ok.stdout.is_empty(), "{}", String::from_utf8_lossy(&ok.stdout));

        // Short failing output (<= 460 bytes) is preserved verbatim without ellipsis.
        let short = run_script("printf 'short failure output\\n'; exit 2");
        assert_eq!(short.status.code(), Some(1));
        let short_out = String::from_utf8_lossy(&short.stdout);
        assert!(short_out.contains("exits 2"), "{short_out}");
        assert!(short_out.contains("short failure output"), "{short_out}");
        assert!(!short_out.contains("\n...\n"), "{short_out}");

        // Long failing output bounds the complete message (header + head + \n...\n + tail)
        // to <= 495 bytes so run_hook's 500-char limit never cuts the final summary.
        let long = run_script(
            "printf 'FIRST_COMPILER_ERROR: missing semicolon\\n'; \
             i=0; while [ $i -lt 80 ]; do printf 'middle verbose diagnostic line %03d\\n' \"$i\"; i=$((i+1)); done; \
             printf 'FINAL_SUMMARY: 1 failed, 0 passed\\n'; exit 1",
        );
        assert_eq!(long.status.code(), Some(1));
        let long_out = String::from_utf8_lossy(&long.stdout);
        assert!(long_out.len() <= 495, "complete output must fit in 495 bytes, got {}: {long_out:?}", long_out.len());
        let (_, body) = long_out.split_once('\n').expect("header newline");
        assert!(body.contains("FIRST_COMPILER_ERROR: missing semicolon"), "{body}");
        assert!(body.contains("\n...\n"), "{body}");
        assert!(body.contains("FINAL_SUMMARY: 1 failed, 0 passed"), "{body}");

        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn done_gate_hook_reason_preserves_head_and_tail_inside_500_char_cap() {
        let ctx = context(ApprovalMode::Auto);
        std::fs::write(
            ctx.project.join("fail.sh"),
            "printf 'FIRST_COMPILER_ERROR: missing semicolon\\n'\n\
             i=0; while [ $i -lt 80 ]; do printf 'middle verbose diagnostic line %03d\\n' \"$i\"; i=$((i+1)); done\n\
             printf 'FINAL_SUMMARY: 1 failed, 0 passed\\n'\n\
             exit 1\n",
        )
        .unwrap();
        let shown = text(&run(&ctx, "sh fail.sh"));
        assert!(shown.contains("done-gate"), "{shown}");

        let hooks = open_max_core::hooks::Hooks::discover_for_mode(
            &ctx.project,
            &ctx.data_dir,
            ApprovalMode::Auto,
        );
        let result = hooks
            .turn_end(
                "s1",
                &ctx.project,
                "stop",
                open_max_core::hooks::TurnEndAttempt { blockable: true, refused: &[] },
                None,
            )
            .await;
        let refusal = result.refusal.expect("blocking done-gate should refuse failing check");
        assert!(
            refusal.reason.chars().count() <= 500,
            "reason exceeded 500 chars ({}): {}",
            refusal.reason.chars().count(),
            refusal.reason
        );
        assert!(
            !refusal.reason.ends_with('…'),
            "run_hook truncated the gate's output and lost the tail: {}",
            refusal.reason
        );
        assert!(
            refusal.reason.contains("FIRST_COMPILER_ERROR: missing semicolon"),
            "missing head error: {}",
            refusal.reason
        );
        assert!(refusal.reason.contains("\n...\n"), "missing head/tail separator: {}", refusal.reason);
        assert!(
            refusal.reason.contains("FINAL_SUMMARY: 1 failed, 0 passed"),
            "missing final summary: {}",
            refusal.reason
        );

        let _ = std::fs::remove_dir_all(ctx.project.parent().unwrap());
    }
}
