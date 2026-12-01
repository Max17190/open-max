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
    /// The session a person approves the gate in, if one exists yet.
    pub session: Option<String>,
    /// Whether a person may approve here: the walls `openmax --approve`
    /// stands behind, or why this process cannot.
    pub human: Result<(), String>,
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

/// The command a person runs in a terminal to approve the gate.
pub fn approve_command(project: &Path) -> String {
    format!("cd {} && openmax --approve {MANIFEST}", open_max_core::doctor::shell_quote(project))
}

fn forget_command(project: &Path) -> String {
    format!("cd {} && openmax --forget {MANIFEST}", open_max_core::doctor::shell_quote(project))
}

/// Run `/gate` with `arg`: show the gate, install one for a check, or
/// remove the one the command installed.
pub fn run(ctx: &Context, arg: &str) -> Vec<Line<'static>> {
    let result = match arg {
        "" => Ok(status(ctx)),
        "off" => off(ctx),
        check => install(ctx, check, |manifest, bytes, vouched| {
            crate::approve_file(&ctx.data_dir, &ctx.project, manifest, bytes, vouched, ctx.session.as_deref())
        }),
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

/// Whether a person approved a hook at `path`, so that outside auto its
/// absence or a change to it fails closed.
fn was_approved(ctx: &Context, path: &Path) -> Result<bool, String> {
    open_max_core::ledger::approvals(&ctx.data_dir, &ctx.project)
        .map(|approvals| approvals.was_live(path))
        .map_err(|why| format!("cannot read the capability ledger, so /gate cannot tell what changing the gate would do; nothing was changed: {why}"))
}

/// Install the gate for `check`. `approve` is the approval a person's
/// `/gate` takes outside auto, given the manifest, its bytes and the script
/// it vouches for, as `openmax --approve` takes them; a test passes one that
/// fails after the manifest is written.
fn install(
    ctx: &Context,
    check: &str,
    approve: impl FnOnce(&Path, &[u8], Option<(&Path, &str)>) -> Result<Vec<String>, String>,
) -> Result<Vec<String>, String> {
    let (manifest_path, script_path) = (ctx.project.join(MANIFEST), ctx.project.join(SCRIPT_PATH));
    let text = manifest(check);
    let current = read(&manifest_path)?;
    if current.as_deref().is_some_and(|current| check_of(current).is_none()) {
        return Err(not_ours(MANIFEST));
    }
    // An approved gate whose bytes change fails closed outside auto, so it
    // is changed only where the change can be approved in the same act.
    let changes = current.as_deref().is_some_and(|current| current != text);
    let replaces_approved = ctx.mode != ApprovalMode::Auto && changes && was_approved(ctx, &manifest_path)?;
    if let (Err(why), true) = (&ctx.human, replaces_approved) {
        return Err(format!("the gate here is approved and this process cannot approve a change to it, which would make every tool call fail closed; nothing was changed: {why}"));
    }
    // Every file the check names must be readable to be approved with it,
    // so a check that names one that is not is refused before anything is
    // written, as `openmax --approve` would refuse it after.
    if ctx.mode != ApprovalMode::Auto && ctx.human.is_ok() {
        let code = open_max_core::ledger::manifest_code_source(&manifest_path, &text, &ctx.project);
        let same = |at: &Path| at == script_path || at.canonicalize().ok() == script_path.canonicalize().ok();
        if let Some(missing) = code.iter().find(|entry| entry.sha256.is_none() && !same(&entry.path)) {
            return Err(format!("the check runs {}, which cannot be read; create it, then run /gate again; nothing was changed", missing.path.display()));
        }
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
    let mut lines = vec![
        format!("completion gate set: each turn's end now waits for `{check}` to pass"),
        format!("{MANIFEST} and done-gate.sh run it with sh -c in the project root; while it fails, its output goes back to the model, up to 3 times in a turn (max_refusals)"),
    ];
    if ctx.mode == ApprovalMode::Auto {
        lines.push("in auto it runs from the next turn without approval; /gate off removes it".into());
        return Ok(lines);
    }
    // Outside auto a hook is inert until a person approves its bytes. Typing
    // /gate here is that act when `openmax --approve` would take it as one,
    // and the approval goes through the same code.
    let approved = ctx.human.clone().and_then(|()| {
        let script = open_max_core::ledger::sha256_hex(SCRIPT.as_bytes());
        let vouched = Some((script_path.as_path(), script.as_str()));
        approve(&manifest_path, text.as_bytes(), vouched)
    });
    match approved {
        Ok(approved) => {
            lines.push("approved its exact content, as openmax --approve would; it runs from the next turn".into());
            lines.extend(approved);
        }
        // The approved gate it replaced stands again: the new bytes no one
        // approved would otherwise fail every tool call closed.
        Err(why) if replaces_approved => {
            let restored = current.as_deref().map(|bytes| open_max_core::sessions::write_atomic(&manifest_path, bytes));
            return Err(match restored {
                Some(Ok(())) => format!("not approved: {why}; the approved gate was put back, so nothing changed"),
                _ => format!("not approved: {why}; and the approved gate could not be put back, so tool calls fail closed until `{}` runs in a terminal", approve_command(&ctx.project)),
            });
        }
        Err(why) => {
            lines.push(format!("not approved: {why}"));
            lines.push(format!("in {} it is inert until a person runs `{}` in a terminal", ctx.mode.as_str(), approve_command(&ctx.project)));
        }
    }
    Ok(lines)
}

fn off(ctx: &Context) -> Result<Vec<String>, String> {
    let (manifest_path, script_path) = (ctx.project.join(MANIFEST), ctx.project.join(SCRIPT_PATH));
    let Some(text) = read(&manifest_path)? else {
        return Ok(vec!["no completion gate from /gate in this project; nothing was removed".into()]);
    };
    let Some(check) = check_of(&text) else {
        return Err(not_ours(MANIFEST));
    };
    let approved = was_approved(ctx, &manifest_path)?;
    // A deleted gate a person approved fails closed outside auto: every tool
    // call is refused and every turn ends unverified until its approval is
    // retired, which only `openmax --forget` does.
    if approved && ctx.mode != ApprovalMode::Auto {
        return Err(format!(
            "the gate's approval is on record, and deleting an approved gate makes every tool call fail closed in {}; retire it first with `{}` in a terminal, then run /gate off",
            ctx.mode.as_str(),
            forget_command(&ctx.project)
        ));
    }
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
    if approved {
        lines.push(format!(
            "its approval is still on record: outside auto every tool call would fail closed until `{}` retires it",
            forget_command(&ctx.project)
        ));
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
        let human = Err("this process was started from an agent session".to_string());
        Context { project, data_dir, mode, session: None, human, last: None }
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

    /// Outside auto, where no person can approve (a session an agent
    /// started), the gate is written inert with the command that approves it,
    /// and a gate a person approved is not changed, since a change no one can
    /// approve fails every tool call closed.
    #[test]
    fn without_a_person_the_gate_is_written_inert_and_an_approved_one_is_left_alone() {
        let ctx = context(ApprovalMode::Ask);
        let manifest_path = ctx.project.join(MANIFEST);
        let shown = text(&run(&ctx, "npm test"));
        assert!(shown.contains("not approved: this process was started from an agent session"), "{shown}");
        assert!(shown.contains(&format!("in ask it is inert until a person runs `{}`", approve_command(&ctx.project))), "{shown}");
        let approvals = open_max_core::ledger::approvals(&ctx.data_dir, &ctx.project).unwrap();
        assert!(!approvals.was_live(&manifest_path), "nothing may be approved here");
        // A person approves it at a terminal; this process still cannot.
        let script = open_max_core::ledger::sha256_hex(SCRIPT.as_bytes());
        let written = std::fs::read(&manifest_path).unwrap();
        let shas = [open_max_core::ledger::sha256_hex(&written), script];
        open_max_core::ledger::approve_capability(&ctx.data_dir, &ctx.project, &manifest_path, &shas, None).unwrap();
        let shown = text(&run(&ctx, "true"));
        assert!(shown.contains("the gate here is approved and this process cannot approve a change"), "{shown}");
        assert_eq!(std::fs::read(&manifest_path).unwrap(), written);
        // Nor is it deleted, which would fail closed the same way.
        let shown = text(&run(&ctx, "off"));
        assert!(shown.contains("retire it first with `cd ") && shown.contains("openmax --forget .openmax/hooks/done-gate.toml"), "{shown}");
        assert!(manifest_path.exists());
        std::fs::remove_dir_all(ctx.project.parent().unwrap()).unwrap();
    }

    /// Where a person may approve, a check that is a project file is
    /// approved with the gate, as `openmax --approve` binds every file a
    /// manifest runs, and the gate's own script is held to the bytes the
    /// command wrote: other bytes there are refused, not approved.
    #[test]
    fn a_person_approves_the_gate_with_the_check_file_it_runs() {
        let mut ctx = context(ApprovalMode::Ask);
        ctx.human = Ok(());
        std::fs::write(ctx.project.join("test.sh"), "exit 0\n").unwrap();
        let shown = text(&run(&ctx, "./test.sh"));
        assert!(shown.contains("approved its exact content, as openmax --approve would"), "{shown}");
        assert!(shown.contains("and the code it runs: ") && shown.contains("test.sh ("), "{shown}");
        let manifest_path = ctx.project.join(MANIFEST);
        let approvals = open_max_core::ledger::approvals(&ctx.data_dir, &ctx.project).unwrap();
        assert!(approvals.was_live(&manifest_path));
        // A script that is not the example's is never approved in its place.
        let vouched = Some((Path::new("/nonexistent/done-gate.sh"), "0"));
        let bytes = std::fs::read(&manifest_path).unwrap();
        let refused = crate::approve_file(&ctx.data_dir, &ctx.project, &manifest_path, &bytes, vouched, None);
        assert!(refused.is_err_and(|why| why.contains("is not the file just written")));
        std::fs::remove_dir_all(ctx.project.parent().unwrap()).unwrap();
    }

    /// Replacing an approved gate either approves the new check or leaves
    /// the approved one standing: a check that runs a file that cannot be
    /// read, or a ledger that cannot record the change, is refused before
    /// anything is written.
    #[cfg(unix)]
    #[test]
    fn a_change_to_an_approved_gate_is_approved_or_undone() {
        let mut ctx = context(ApprovalMode::Ask);
        ctx.human = Ok(());
        let manifest_path = ctx.project.join(MANIFEST);
        assert!(text(&run(&ctx, "npm test")).contains("approved its exact content"));
        let approved = std::fs::read(&manifest_path).unwrap();
        let unreadable = ctx.project.join("check.sh");
        std::fs::write(&unreadable, "exit 0\n").unwrap();
        std::fs::set_permissions(&unreadable, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
        let shown = text(&run(&ctx, "./check.sh"));
        assert!(shown.contains("the check runs ") && shown.contains("check.sh, which cannot be read"), "{shown}");
        assert_eq!(std::fs::read(&manifest_path).unwrap(), approved);
        // A ledger that cannot be read could not record the change either,
        // so the approved gate is not touched.
        let log = std::fs::read_dir(ctx.data_dir.join("ledger")).unwrap().next().unwrap().unwrap().path().join("log.jsonl");
        std::fs::write(&log, "not a record\n").unwrap();
        let shown = text(&run(&ctx, "make test"));
        assert!(shown.contains("cannot read the capability ledger") && shown.contains("nothing was changed"), "{shown}");
        assert_eq!(std::fs::read(&manifest_path).unwrap(), approved);
        std::fs::remove_dir_all(ctx.project.parent().unwrap()).unwrap();
    }

    /// A gate a person approved here, and the bytes of its manifest.
    fn approved_gate() -> (Context, Vec<u8>) {
        let mut ctx = context(ApprovalMode::Ask);
        ctx.human = Ok(());
        assert!(text(&run(&ctx, "npm test")).contains("approved its exact content"));
        let approved = std::fs::read(ctx.project.join(MANIFEST)).unwrap();
        (ctx, approved)
    }

    /// What `openmax --check` reports for the gate's manifest, as /gate shows it.
    fn check_state(ctx: &Context) -> String {
        let shown = text(&run(ctx, ""));
        shown.split("openmax --check reports it as ").nth(1).and_then(|rest| rest.lines().next()).unwrap_or_default().to_string()
    }

    /// When approving a change to an approved gate fails after the new
    /// manifest is written, the approved one is written back: its bytes are
    /// on disk again, still approved, and the change is not.
    #[test]
    fn a_failed_approval_puts_the_approved_gate_back() {
        let (ctx, approved) = approved_gate();
        let manifest_path = ctx.project.join(MANIFEST);
        assert!(check_state(&ctx).starts_with("ok: "), "{}", check_state(&ctx));
        let mut written = None;
        let why = install(&ctx, "make test", |at, bytes, _| {
            written = Some((at.to_path_buf(), std::fs::read(at).unwrap(), bytes.to_vec()));
            Err("the ledger refused it".into())
        })
        .unwrap_err();
        // The approval saw the new manifest on disk, then it was undone.
        let (at, on_disk, bytes) = written.unwrap();
        assert_eq!((at, on_disk.as_slice()), (manifest_path.clone(), manifest("make test").as_bytes()));
        assert_eq!(bytes, on_disk);
        assert_eq!(why, "not approved: the ledger refused it; the approved gate was put back, so nothing changed");
        assert_eq!(std::fs::read(&manifest_path).unwrap(), approved);
        assert_eq!(std::fs::read_to_string(ctx.project.join(SCRIPT_PATH)).unwrap(), SCRIPT);
        let approvals = open_max_core::ledger::approvals(&ctx.data_dir, &ctx.project).unwrap();
        assert!(approvals.contains(&open_max_core::ledger::sha256_hex(&approved)));
        assert!(!approvals.contains(&open_max_core::ledger::sha256_hex(manifest("make test").as_bytes())));
        assert!(check_state(&ctx).starts_with("ok: "), "{}", check_state(&ctx));
        std::fs::remove_dir_all(ctx.project.parent().unwrap()).unwrap();
    }

    /// When the approved gate cannot be written back either, the person is
    /// told the gate now fails closed and the command that approves it, and
    /// the unapproved manifest is what is on disk.
    #[cfg(unix)]
    #[test]
    fn a_gate_that_cannot_be_put_back_says_tool_calls_fail_closed() {
        use std::os::unix::fs::PermissionsExt;
        let (ctx, approved) = approved_gate();
        let (manifest_path, hooks) = (ctx.project.join(MANIFEST), ctx.project.join(".openmax/hooks"));
        let mode = |mode| std::fs::set_permissions(&hooks, std::fs::Permissions::from_mode(mode)).unwrap();
        // A directory without write permission refuses the write back, except
        // to a user the permissions do not bind, such as root.
        mode(0o555);
        let bound = std::fs::write(hooks.join("probe"), "").is_err();
        mode(0o755);
        if !bound {
            eprintln!("skipped: a directory without write permission is still written to here");
            let _ = std::fs::remove_dir_all(ctx.project.parent().unwrap());
            return;
        }
        let why = install(&ctx, "make test", |_, _, _| {
            mode(0o555);
            Err("the ledger refused it".into())
        })
        .unwrap_err();
        mode(0o755);
        assert_eq!(
            why,
            format!(
                "not approved: the ledger refused it; and the approved gate could not be put back, so tool calls fail closed until `{}` runs in a terminal",
                approve_command(&ctx.project)
            )
        );
        let changed = std::fs::read(&manifest_path).unwrap();
        assert_eq!(changed, manifest("make test").as_bytes());
        assert_ne!(changed, approved);
        let mut files: Vec<_> = std::fs::read_dir(&hooks).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        files.sort();
        assert_eq!(files, ["done-gate.sh", "done-gate.toml"], "the failed write back left a file behind");
        let approvals = open_max_core::ledger::approvals(&ctx.data_dir, &ctx.project).unwrap();
        assert!(approvals.was_live(&manifest_path) && !approvals.contains(&open_max_core::ledger::sha256_hex(&changed)));
        let state = check_state(&ctx);
        assert!(state.starts_with("err: "), "{state}");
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
