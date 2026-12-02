//! Headless (print) runner: drive the core agent loop without a TUI.
//! Proves the harness is the product and the terminal UI is one client.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use open_max_core::agent;
use open_max_core::text::one_line;
use open_max_core::sessions;
use open_max_core::state::Core;
use open_max_core::templates;
use open_max_core::types::{AgentEvent, AgentEventEnvelope};
use tokio::sync::{mpsc, Notify};
use std::time::Instant;

pub struct HeadlessArgs {
    /// One or more user prompts; each runs as a sequential turn on the same session.
    pub prompts: Vec<String>,
    /// The project the turns run in: the working directory, or a sub-agent's
    /// place in its worktree.
    pub project: PathBuf,
    pub continue_session: bool,
    pub session: Option<String>,
    pub json: bool,
    /// `--second-look`: an independent check of the finished work (`check`).
    pub second_look: bool,
    /// Options for `--second-look` (`--check-effort`, `--no-recovery`).
    pub check_options: crate::check::CheckOptions,
    /// True for the internal checker session(s) launched by `--second-look` so
    /// their bounded `Done` events (e.g. `max_iterations` from `CHECK_REQUESTS`)
    /// never overwrite the author's clean `stop_reason` in headless JSON output.
    pub(crate) internal_checker: bool,
    /// Notified on a quit signal (see `watch_quit_signals`).
    pub quit: Arc<Notify>,
}

/// Per-invocation options for internal callers driving a headless session.
#[derive(Default, Clone, Copy)]
pub(crate) struct RunOptions {
    /// Suppress emitting `--json` `Done` envelopes and non-JSON cap-exit stderr
    /// lines (`max_iterations`, `budget_exhausted`, `length`, `unverified`) so
    /// `--second-look` hand-back can decide whether a capped pass promotes to
    /// exit 0 / `"stop"` before finalizing output.
    pub(crate) defer_done: bool,
}

/// Run the prompts; with `second_look`, a run whose turn ended with status 0
/// is checked by a second session that may not change it, and what the
/// harness reproduces of its objections goes back to the run's own session
/// once (`check::run`). Without it the run is as it always was.
///
/// Stdout is watched for the whole run (`watch_output`): a reader that goes
/// away stops the run as a signal does, in its setup, between its turns, in
/// a turn, and in its cleanup alike.
pub async fn run(core: Arc<Core>, core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>, args: HeadlessArgs) -> i32 {
    // Polled beside the run on this task: a task of its own raised a
    // print turn's peak memory.
    let watch = watch_output(args.quit.clone());
    let run = run_and_look(core, core_rx, args);
    tokio::pin!(watch, run);
    let mut watching = true;
    loop {
        tokio::select! {
            code = &mut run => return code,
            () = &mut watch, if watching => watching = false,
        }
    }
}

async fn run_and_look(core: Arc<Core>, mut core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>, args: HeadlessArgs) -> i32 {
    if !args.second_look {
        return run_session(&core, &mut core_rx, &args, None).await;
    }
    crate::check::run(core, core_rx, args).await
}

/// Run one or more agent turns and exit when the last finishes. Approvals in
/// `ask` mode are declined so unattended runs never hang, and a turn that
/// declined one exits 3 (`select_auto`). Multiple prompts reuse one session_id,
/// which `opened` gets once the session is open.
#[inline(never)]
pub(crate) async fn run_session(
    core: &Arc<Core>,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: &HeadlessArgs,
    opened: Option<&mut Option<String>>,
) -> i32 {
    run_session_inner(core, core_rx, args, opened, None, RunOptions::default())
        .await
        .0
}

/// Like `run_session`, with optional stdout spooling (`capture`) and
/// per-invocation `RunOptions` (such as `defer_done` for `--second-look`
/// hand-back). Returns `(exit_code, last_stop_reason)`.
#[cold]
#[inline(never)]
pub(crate) async fn run_session_with_options(
    core: &Arc<Core>,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: &HeadlessArgs,
    opened: Option<&mut Option<String>>,
    capture: Option<&mut OutputSpool>,
    opts: RunOptions,
) -> (i32, Option<String>) {
    run_session_inner(core, core_rx, args, opened, capture, opts).await
}

#[inline(never)]
async fn run_session_inner(
    core: &Arc<Core>,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: &HeadlessArgs,
    opened: Option<&mut Option<String>>,
    mut capture: Option<&mut OutputSpool>,
    opts: RunOptions,
) -> (i32, Option<String>) {
    let project_key = args.project.display().to_string();

    // Finding or creating the session waits on the session index lock.
    let setup = {
        let (core, continue_session, named) = (core.clone(), args.continue_session, args.session.clone());
        move || open_session(&core, project_key, continue_session, named)
    };
    let mut stop_by = None;
    let Some(session) = crate::until_stopped(args.quit.notified(), &mut stop_by, setup).await else {
        return (crate::quit_status(), None);
    };
    let session_id = match session { Ok(session_id) => session_id, Err(code) => return (code, None) };
    if let Some(slot) = opened {
        *slot = Some(session_id.clone());
    }

    // A signal that landed while the session opened leaves no turn to run.
    let (code, stop_reason) = if stop_by.is_some() {
        (crate::quit_status(), None)
    } else {
        run_prompts(core, core_rx, &session_id, args, &mut stop_by, &mut capture, opts).await
    };
    // A run whose every turn ended before anything was persisted (an endpoint
    // that never resolved, a prompt a gate refused) leaves an index entry with
    // nothing behind it.
    if !args.continue_session {
        crate::discard_empty_session(core, &session_id, &args.quit, stop_by).await;
    }
    (code, stop_reason)
}

/// The session `named`, else the latest session here, or a new one: Ok(its
/// id), or Err(the exit status) once the reason is on stderr.
pub(crate) fn open_session(core: &Core, project_key: String, continue_session: bool, named: Option<String>) -> Result<String, i32> {
    let (opened, failed) = match named {
        Some(id) => return named_session(core, &project_key, &id),
        None if continue_session => (sessions::latest(core, &project_key).map(|meta| meta.map(|m| m.id)), ""),
        None => (sessions::create(core, project_key).map(|meta| Some(meta.id)), "failed to create session: "),
    };
    let refusal = match opened {
        Ok(Some(id)) => return Ok(id),
        Ok(None) => {
            eprintln!("openmax: no prior session in this directory to continue");
            return Err(2);
        }
        Err(e) => sessions::refusal_with_repair(core, e),
    };
    eprintln!("openmax: {failed}{}", one_line(&refusal));
    Err(1)
}

/// Session `id` if this project can continue it, else a usage error (exit 2).
fn named_session(core: &Core, project: &str, id: &str) -> Result<String, i32> {
    let why = match sessions::list(core, project) {
        Err(e) => { eprintln!("openmax: {}", one_line(&sessions::refusal_with_repair(core, e))); return Err(1) }
        Ok(here) if here.iter().any(|m| m.id == id) => match sessions::load_messages(core, id) {
            Ok(Some(_)) => return Ok(id.to_string()),
            Ok(None) => "has no saved transcript to resume".to_string(),
            Err(e) => format!("cannot be resumed: {e}"),
        },
        Ok(_) if sessions::meta(core, id).is_some() => "belongs to another project".into(),
        Ok(_) => "does not exist in this project".into(),
    };
    eprintln!("openmax: session {} {}", one_line(id), one_line(&why));
    Err(2)
}

async fn run_prompts(
    core: &Arc<Core>,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    session_id: &str,
    args: &HeadlessArgs,
    stop_by: &mut Option<Instant>,
    capture: &mut Option<&mut OutputSpool>,
    opts: RunOptions,
) -> (i32, Option<String>) {
    let project = &args.project;
    let mut exit_code = 0i32;
    let mut last_stop_reason = None;
    let mut stdout = io::stdout();
    let mut stderr = io::stderr();

    for prompt in &args.prompts {
        // A signal that landed as the previous turn ended stops the run here,
        // before the next prompt is recorded and its hooks run, and so does a
        // reader that left (`stop_before_a_turn`): the prompts left are a
        // run that did not finish.
        if stop_before_a_turn(&args.quit) {
            return (crate::quit_status(), last_stop_reason);
        }
        // Prompt templates belong to the harness, not to the terminal UI: a
        // delegated `openmax -p "/greet world"` submits what the composer
        // would, so hooks and the transcript see the expanded text. The
        // expansion reads the template's file, which stalled storage can hold
        // for any length of time, and starting the turn claims the session,
        // which waits on the session index lock, so both run where a signal
        // bounds them.
        let start = {
            let (core, session_id, project) = (core.clone(), session_id.to_string(), project.clone());
            let prompt = prompt.clone();
            move || {
                let text = templates::expand_user_input(&core.data_dir, &project, &prompt);
                if stop_known() {
                    return Err(String::new());
                }
                agent::start_turn(core, session_id, project, text)
            }
        };
        // A stop known once the prompt is expanded starts no turn
        // (`stop_known`), and one that lands as the turn starts is stopped by
        // `run_turn_events` before its first event.
        match crate::until_stopped(args.quit.notified(), stop_by, start).await {
            Some(Ok(())) => {}
            // No error of a turn's start is empty: this one is `stop_known`'s.
            Some(Err(e)) if e.is_empty() => return (crate::quit_status(), last_stop_reason),
            Some(Err(e)) => { eprintln!("openmax: {e}"); return (1, last_stop_reason) }
            None => return (crate::quit_status(), last_stop_reason),
        }

        let mut saw_tokens = false;
        let turn_exit = run_turn_events(
            core,
            core_rx,
            session_id,
            args,
            &mut saw_tokens,
            &mut stdout,
            &mut stderr,
            stop_by,
            capture,
            opts,
            &mut last_stop_reason,
        )
        .await;
        if turn_exit != 0 {
            exit_code = turn_exit;
            // Stop the multi-turn chain on hard failure so later prompts do not
            // run against a broken or cancelled session mid-error.
            break;
        }
    }

    (exit_code, last_stop_reason)
}

#[cold]
fn print_error(stderr: &mut io::Stderr, message: &str) -> bool {
    let message = one_line(message);
    if message.starts_with("warning:") {
        let _ = writeln!(stderr, "openmax: {message}");
        return false;
    }
    let _ = writeln!(stderr, "openmax: error: {message}");
    true
}

/// Format the standard non-JSON stderr line for cap stop reasons
/// (`max_iterations`, `budget_exhausted`, `length`, `unverified`).
/// Returns `None` for non-cap stop reasons.
pub(crate) fn format_cap_stop_line(core: &Core, stop_reason: &str) -> Option<String> {
    match stop_reason {
        "max_iterations" => {
            let cap = core.settings.lock().unwrap().max_agent_iterations;
            let how = if core.run_only("max_agent_iterations") {
                "--max-agent-iterations set it for this run. Run openmax --continue -p \"<follow-up>\" to continue"
            } else {
                "Run openmax --continue -p \"<follow-up>\" to continue, after raising max_agent_iterations in settings.json if it needs more rounds"
            };
            Some(format!(
                "openmax: stopped (max_iterations): {}",
                iteration_cap_note(cap, how)
            ))
        }
        "budget_exhausted" => {
            let settings = core.settings.lock().unwrap();
            if let Some((cap, _)) = settings
                .max_agent_output_tokens
                .as_ref()
                .filter(|_| settings.max_agent_tokens.is_none())
            {
                Some(format!(
                    "openmax: stopped (budget_exhausted): the turn reached its output ceiling of {cap} completion tokens"
                ))
            } else {
                let by = if core.run_only("max_agent_tokens") {
                    "--max-agent-tokens for this run"
                } else {
                    "max_agent_tokens in settings.json"
                };
                Some(format!(
                    "openmax: stopped (budget_exhausted): the next request would not fit in the turn's ceiling of {} tokens, set by {by}. Run openmax --continue -p \"<follow-up>\" to continue, with a higher ceiling if it needs more",
                    settings.max_agent_tokens.unwrap_or_default()
                ))
            }
        }
        "length" => Some(format!(
            "openmax: stopped (length): {}",
            reply_limit_note(
                core,
                "Run openmax --continue -p \"<follow-up>\" to continue, after raising it if replies need more room"
            )
        )),
        "unverified" => Some("openmax: stopped (unverified)".to_string()),
        _ => None,
    }
}

/// `stop_by` holds the stop's deadline once a signal lands, here or while
/// a turn starts; the empty-session cleanup after the run is held to it too.
#[allow(clippy::too_many_arguments)]
async fn run_turn_events(
    core: &Arc<Core>,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    session_id: &str,
    args: &HeadlessArgs,
    saw_tokens: &mut bool,
    stdout: &mut io::Stdout,
    stderr: &mut io::Stderr,
    stop_by: &mut Option<Instant>,
    capture: &mut Option<&mut OutputSpool>,
    opts: RunOptions,
    last_stop_reason: &mut Option<String>,
) -> i32 {
    let json = args.json;
    // Whether this turn's error line is already on stderr.
    let mut error_printed = false;
    // Once a signal has stopped the run: the status it exits with, and when
    // it stops waiting for the turn. The stop cancels the turn and waits for
    // its done, which arrives once the tools are stopped; returning at once
    // would exit with them running.
    let mut stopping: Option<i32> = None;
    // Approval requests declined, and whether the mode's gate made one.
    let mut declined = (0usize, false);
    let mut settle: Option<tokio::sync::oneshot::Receiver<()>> = None;
    let quit = args.quit.notified();
    tokio::pin!(quit);
    // Whether a write found stdout's reader gone: the turn then stops as a
    // SIGPIPE would stop it, through the quit (`output_gone`).
    let mut lost = false;

    loop {
        if lost {
            output_gone(&args.quit);
        }
        // A signal, here or while the turn was starting, cancels the turn.
        if let (None, Some(by)) = (stopping, *stop_by) {
            core.cancel(session_id);
            stopping = Some(crate::quit_status());
            settle = Some(crate::deadline(by));
        }
        // No clock of its own: a live turn can go quiet here for longer than
        // any fixed bound (a long tool call's arguments stream without an
        // event). The client's idle timeout already ends a dead endpoint's
        // turn with Done, and the tool timeouts bound a hung tool. The one
        // deadline is a stop's: how long its cancelled turn gets to settle.
        let env = tokio::select! {
            event = core_rx.recv() => match event {
                Some(event) => event,
                None => {
                    let _ = writeln!(stderr, "openmax: event channel closed");
                    return 1;
                }
            },
            _ = &mut quit, if stop_by.is_none() => {
                *stop_by = Some(Instant::now() + crate::stop_settle());
                continue;
            }
            _ = async { if let Some(settle) = settle.as_mut() { let _ = settle.await; } },
                if settle.is_some() => return stopping.unwrap_or(1),
        };

        if env.session_id != session_id {
            continue;
        }

        if json {
            // Suppress `Done` envelopes for the internal checker (so its
            // bounded request cap never overwrites the author's clean `"stop"`)
            // and when `defer_done` is set (so `--second-look` hand-back emits
            // the single authoritative `Done` once recheck finishes).
            if !((args.internal_checker || opts.defer_done)
                && matches!(&env.event, AgentEvent::Done { .. }))
            {
                // The line `--stdio` frames for the same event, byte for byte.
                if let Ok(line) = env.to_json_line() {
                    lost |= !put_out(stdout, capture, format_args!("{line}\n"));
                }
            }
        }

        match &env.event {
            AgentEvent::ApprovalRequest {
                approval_id,
                name,
                summary,
                detail: _,
                reason,
                source_path,
                source_sha,
                // The credential grant is for an interactive card; headless
                // declines the one prompt it rides (unapproved_source) and
                // names the --approve repair, so there is no card to disclose
                // it on here.
                env: _,
            } => {
                // The core never asks in auto. An unattended frontend must
                // decline every request that does reach it; the turn's end says how to allow the work.
                declined = (declined.0 + 1, declined.1 || reason != "unapproved_source");
                let hint = if reason == "unapproved_source" { format!("; {}", approve_hint(source_path, source_sha)) } else { String::new() };
                let _ = writeln!(stderr, "openmax: declining {}{hint}", call_line(name, summary));
                core.respond_approval(approval_id, false);
            }
            AgentEvent::Error { message } => {
                error_printed |= print_error(stderr, message);
            }
            AgentEvent::Done { stop_reason } => {
                *last_stop_reason = Some(stop_reason.clone());
                if !json {
                    if !args.internal_checker {
                        lost |= !put_out(stdout, capture, format_args!("\n"));
                    }
                    // A failed turn already printed its error line; a
                    // "stopped (error)" after it would only repeat it.
                    let reported = stop_reason == "error" && error_printed;
                    if let Some(cap_line) = format_cap_stop_line(core, stop_reason) {
                        if !args.internal_checker && !opts.defer_done {
                            let _ = writeln!(stderr, "{cap_line}");
                        }
                    } else if stop_reason != "stop" && stop_reason != "tool_calls" && !reported {
                        let _ = writeln!(stderr, "openmax: stopped ({stop_reason})");
                    }
                }
                if declined.0 > 0 {
                    let how = if declined.1 { select_auto(core, &args.project) } else { "a human must approve each tool named above with its openmax --approve line, then run again".into() };
                    let _ = writeln!(stderr, "openmax: declined {} approval request{}: {how}", declined.0, if declined.0 == 1 { "" } else { "s" });
                }
                // Stopped short (4: resubmitting continues, unless a completion gate could not start); kept from its work by
                // the approval setup (3, as an untrusted project is); or any other end, content_filter included (1).
                let exit_code = match stop_reason.as_str() {
                    "length" | "max_iterations" | "budget_exhausted" | "unverified" => 4,
                    "stop" | "tool_calls" | "cancelled" if declined.0 > 0 => 3,
                    "stop" | "tool_calls" | "cancelled" => 0,
                    _ => 1,
                };
                // A turn whose last output found its reader gone was not
                // delivered, however its work ended.
                if lost && stopping.is_none() {
                    output_gone(&args.quit);
                    return crate::quit_status();
                }
                return stopping.unwrap_or(exit_code);
            }
            // Every other event is only printed, and `--json` printed it above.
            _ if json => {}
            AgentEvent::Token { text } => {
                *saw_tokens = true;
                lost |= !put_out(stdout, capture, format_args!("{text}"));
            }
            AgentEvent::MessageDone { text } => {
                if !text.is_empty() {
                    // Some backends only deliver the final message (no stream).
                    let unprinted = if *saw_tokens { "" } else { text.as_str() };
                    let end = if text.ends_with('\n') { "" } else { "\n" };
                    lost |= !put_out(stdout, capture, format_args!("{unprinted}{end}"));
                    *saw_tokens = false;
                }
            }
            AgentEvent::ToolStart { name, args: tool_args, .. } => {
                let summary = open_max_core::registry::summarize_call(name, tool_args);
                let _ = writeln!(stderr, "→ {}", call_line(name, &summary));
                let _ = stderr.flush();
            }
            AgentEvent::ToolEnd { ok, output, .. } => {
                let status = if *ok { "ok" } else { "err" };
                let _ = writeln!(stderr, "← {status}: {}", truncate_line(output, 120));
                let _ = stderr.flush();
            }
            AgentEvent::Refrozen { tools, skills, changes, .. } => {
                // `changes` names the capability files that changed; a
                // refreeze can name none (a manifest that turned
                // unreadable), and the line must not end in a colon with
                // nothing after it.
                let what = match changes.is_empty() {
                    true => String::new(),
                    false => format!(": {}", changes.join(", ")),
                };
                let _ = writeln!(stderr, "openmax: re-frozen ({tools} tools, {skills} skills){what}");
            }
            AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages } => {
                let _ = writeln!(
                    stderr,
                    "openmax: compacted ~{tokens_before} to ~{tokens_after} tokens ({compacted_messages} messages archived)"
                );
            }
            AgentEvent::Retry { attempt, max_attempts, reason } => {
                // A cut reply's text stays printed; the fresh one starts on its own line.
                if std::mem::take(saw_tokens) { lost |= !put_out(stdout, capture, format_args!("\n")); }
                let _ = writeln!(stderr, "openmax: {}; retrying ({attempt} of {max_attempts})", one_line(reason));
            }
            AgentEvent::CompactionSkipped { reason } => {
                // Advisory: the history stays whole, or `compacted` follows.
                let _ = writeln!(stderr, "openmax: no notes for the context cut: {}", one_line(reason));
            }
            AgentEvent::SchemasOverBudget { schema_tokens, budget_tokens } => {
                // Advisory: the turn still runs, so the exit code is untouched.
                let _ = writeln!(
                    stderr,
                    "openmax: tool schemas cost ~{schema_tokens} tokens of the ~{budget_tokens} this context window can spend; history is compacted early and turns may not fit at all. Remove tools (openmax --spec usage) for the next session, or raise context_tokens"
                );
            }
            AgentEvent::HookFailed { hook, event, detail } => {
                let _ = writeln!(stderr, "openmax: hook '{hook}' failed on {event}: {}", one_line(detail));
            }
            AgentEvent::TurnRefused { hook, reason, continuation, continuations_left } => {
                let _ = writeln!(
                    stderr,
                    "openmax: turn_end gate '{hook}' refused completion (refusal {} of this turn; this gate may refuse {} more): {}",
                    continuation + 1,
                    continuations_left.saturating_sub(1),
                    one_line(reason),
                );
            }
            // Addressed to the model, which reads it in its transcript;
            // `--json` carries it as a `harness_note` line. Not stderr: a
            // parent agent running `openmax -p` reads this run's stderr in its
            // tool result, so every note meant for this run's model would also
            // cost the parent's.
            AgentEvent::HarnessNote { .. }
            | AgentEvent::Usage { .. }
            | AgentEvent::Thinking { .. }
            | AgentEvent::Budget { .. }
            | AgentEvent::Diff { .. }
            | AgentEvent::ToolProgress { .. }
            | AgentEvent::SteerAccepted { .. }
            | AgentEvent::SteerBlocked { .. }
            | AgentEvent::TurnVerified { .. }
            | AgentEvent::ApprovalSettled { .. } => {}
        }
    }
}

/// Stop the run because stdout's reader is gone, by the one path a signal
/// takes: record the status a SIGPIPE would have given (`output_closed`),
/// then notify `quit`, which every wait of the run answers by starting the
/// stop's deadline. Only the first stop is recorded and said on stderr; a
/// signal that came first keeps its own.
fn output_gone(quit: &Notify) {
    if crate::output_closed() {
        let _ = writeln!(io::stderr(), "openmax: stdout was closed; stopping the work left");
        quit.notify_one();
    }
}

/// Whether the run must start no new turn: a signal or a closed output has
/// asked it to stop, or the OS already reports stdout's reader gone, which
/// the watch may not have been told of yet; that is recorded here
/// (`output_gone`).
fn stop_before_a_turn(quit: &Notify) -> bool {
    if reader_gone_now() {
        output_gone(quit);
    }
    crate::signalled()
}

/// Whether a stop is already recorded, by a signal or by the watch on stdout
/// (`output_gone`): read where a turn would start, with nothing captured
/// and out of line, since state carried into that work and code inlined
/// there each raised a print turn's peak memory by pages.
#[inline(never)]
fn stop_known() -> bool {
    crate::signalled()
}

/// Stop the run (`output_gone`) once the OS reports stdout's reader gone,
/// whatever it is doing then: `run` polls this until it returns, when no
/// more work can follow. A reader that leaves once the run's output is all
/// written takes nothing from its status, which comes from a closed output
/// only when it stopped output that was still to be written.
async fn watch_output(quit: Arc<Notify>) {
    reader_gone().await;
    output_gone(&quit);
}

/// Write `text` to stdout and flush it: false when the write finds the
/// reader gone (`reader_left`). Rust starts the process with SIGPIPE
/// ignored, so the error is the only sign. Any other error drops the text
/// and the run goes on, as a full disk under a redirect always did. Stdout
/// inherited in non-blocking mode answers a full pipe with WouldBlock, so
/// the write waits until the pipe has room and finishes, as a blocking
/// write does (`Waiting`).
/// Disk-backed capture sink for headless output so `--second-look` recovery
/// preserves arbitrarily large JSONL or text streams without mid-record
/// truncation and removes its temp file on drop.
pub(crate) struct OutputSpool {
    path: PathBuf,
    writer: io::BufWriter<std::fs::File>,
    write_error: Option<String>,
}

impl OutputSpool {
    #[cold]
    #[inline(never)]
    pub(crate) fn create(path: PathBuf) -> io::Result<Self> {
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).truncate(true).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        let file = opts.open(&path)?;
        Ok(Self { path, writer: io::BufWriter::with_capacity(64 << 10, file), write_error: None })
    }

    fn write_fmt(&mut self, args: std::fmt::Arguments) {
        if self.write_error.is_some() {
            return;
        }
        if let Err(e) = self.writer.write_fmt(args) {
            self.write_error = Some(e.to_string());
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn flush_to<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if let Some(why) = &self.write_error {
            return Err(io::Error::other(why.clone()));
        }
        self.writer.flush()?;
        let mut file = std::fs::File::open(&self.path)?;
        let mut buf = [0u8; 64 << 10];
        loop {
            let n = io::Read::read(&mut file, &mut buf)?;
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n])?;
        }
        out.flush()
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn write_to_stdout(&mut self) -> io::Result<bool> {
        let mut stdout = io::stdout();
        let mut out = Waiting(&mut stdout);
        match self.flush_to(&mut out) {
            Err(e) if reader_left(&e) => Ok(false),
            Err(e) => Err(e),
            Ok(()) => Ok(true),
        }
    }
}

impl Drop for OutputSpool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn put_out(stdout: &mut io::Stdout, capture: &mut Option<&mut OutputSpool>, text: std::fmt::Arguments) -> bool {
    if let Some(spool) = capture.as_deref_mut() {
        spool.write_fmt(text);
        return true;
    }
    put(stdout, text)
}

fn put(stdout: &mut io::Stdout, text: std::fmt::Arguments) -> bool {
    let mut out = Waiting(stdout);
    match out.write_fmt(text).and_then(|()| out.flush()) {
        Err(e) => !reader_left(&e),
        Ok(()) => true,
    }
}

/// Stdout, with each write or flush that would block waiting for room and
/// trying again. A write that fails takes none of its bytes, and a failed
/// flush leaves what it could not hand over in the buffer, so trying again
/// neither loses nor repeats any.
struct Waiting<'a>(&'a mut io::Stdout);

impl Write for Waiting<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        loop {
            match self.0.write(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && wait_for_room() => {}
                written => return written,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        loop {
            match self.0.flush() {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock && wait_for_room() => {}
                flushed => return flushed,
            }
        }
    }
}

/// Whether a failed write to stdout means its reader is gone: a pipe or a
/// socket whose other end closed, or a terminal that hung up. A terminal's
/// hang-up is EIO, which on a file is the disk's own error, so it counts
/// only when stdout is a terminal.
fn reader_left(e: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, NotConnected};
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::EIO) {
        // SAFETY: isatty only reads the descriptor's type.
        return unsafe { libc::isatty(1) } == 1;
    }
    matches!(e.kind(), BrokenPipe | ConnectionReset | NotConnected)
}

/// Block until stdout can take more, or reports its reader gone, which the
/// next write then finds; false when it cannot wait.
fn wait_for_room() -> bool {
    #[cfg(unix)]
    {
        let mut out = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
        // SAFETY: one valid pollfd; an interrupted wait is tried again by the caller.
        unsafe { libc::poll(&mut out, 1, -1) >= 0 || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted }
    }
    #[cfg(not(unix))]
    false
}

/// Whether the OS already reports stdout's reader gone, asked without
/// waiting: a pipe, socket or terminal answers with a hang-up or an error.
/// A file never does, and macOS answers for /dev/null that it cannot be
/// polled, which is not a close.
fn reader_gone_now() -> bool {
    #[cfg(unix)]
    {
        let mut out = libc::pollfd { fd: 1, events: libc::POLLOUT, revents: 0 };
        // SAFETY: one valid pollfd, and a zero timeout.
        unsafe { libc::poll(&mut out, 1, 0) > 0 && out.revents & (libc::POLLHUP | libc::POLLERR) != 0 }
    }
    #[cfg(not(unix))]
    false
}

/// Resolves once the OS reports stdout's reader gone, before any write: a
/// pipe or socket whose other end closed, a terminal that hung up. Between
/// tool rounds a text run can write nothing to stdout for as long as the
/// turn takes, so a failed write alone would find out at its end. Output
/// the OS cannot watch, a file or /dev/null, which no reader can leave,
/// never resolves it. The registration only watches the descriptor and
/// leaves its flags, shared with whoever else holds it, as they are.
async fn reader_gone() {
    #[cfg(unix)]
    if let Ok(out) = tokio::io::unix::AsyncFd::with_interest(1, tokio::io::Interest::WRITABLE) {
        // Writable alone is room in the pipe; closed is the reader gone.
        while let Ok(mut ready) = out.writable().await {
            if ready.ready().is_write_closed() {
                return;
            }
            ready.clear_ready();
        }
    }
    std::future::pending().await
}

/// `name summary`, collapsed to just the name when the summary is the name
/// again (an external call whose arguments held no string to describe).
fn call_line(name: &str, summary: &str) -> String {
    if summary.is_empty() || summary == name { name.to_string() } else { format!("{name} {summary}") }
}

fn truncate_line(s: &str, max: usize) -> String {
    // The same rule as every other authored line in the workspace: this
    // preview is raw tool output on a terminal, so an ESC or a U+2028 must not
    // survive it either (the old inline map flattened only \n and \r). Complete
    // escape sequences go first, or flattening the ESC alone would print the
    // rest of a color code as text.
    let flattened = one_line(&crate::ui::text::strip_escapes(s));
    let trimmed = flattened.trim();
    if trimmed.chars().count() <= max {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The line an operator copies when a headless run declines the content
/// gate. The path is the whole point of the line, and it is a file the agent
/// named, so it must survive a paste into a shell unchanged.
fn approve_hint(source_path: &str, source_sha: &str) -> String {
    format!("a human must approve this tool's content first: openmax --approve {} ({source_sha})", open_max_core::doctor::shell_quote(Path::new(source_path)))
}

/// How to allow what a print run in ask declined: `openmax --permissions auto` (a mode only a human
/// selects) here, and, for a sub-agent held to a stricter mode saved inside the project, on the directory
/// whose saved choice governs its `project`, which a sub-agent's next worktree is made under.
fn select_auto(core: &Core, project: &Path) -> String {
    let ask = |dir: &Path| core.approval_mode(dir) == open_max_core::config::ApprovalMode::Ask && open_max_core::trust::is_trusted(&core.data_dir, dir) == Ok(true);
    let here = open_max_core::state::canonical_root(&std::env::current_dir().unwrap_or_default());
    let store: serde_json::Value = std::fs::read(core.data_dir.join("trust.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
    let inner = open_max_core::state::canonical_root(project).ancestors().take_while(|dir| *dir != here)
        .find(|dir| store["approval_modes"].get(dir.to_string_lossy().as_ref()).is_some()).filter(|dir| ask(dir)).map(Path::to_path_buf);
    let dirs: Vec<PathBuf> = (ask(&here) || inner.is_none()).then(|| here.clone()).into_iter().chain(inner).collect();
    let cmds = dirs.iter().map(|dir| { let q = open_max_core::doctor::shell_quote(dir);
        if *dir == here { format!("cd {q} && openmax --permissions auto") } else { format!("(mkdir -p {q} && cd {q} && openmax --permissions auto)") } });
    let named = match dirs[..] { [ref only] if *only == here => String::new(),
        _ => format!(" for {}, whose saved {} this run", dirs.iter().map(|d| d.display().to_string()).collect::<Vec<_>>().join(" and "), if dirs.len() > 1 { "modes govern" } else { "mode governs" }) };
    format!("this run's approval mode is ask, and a print run cannot ask. To let unattended runs do this work, select auto once{named}: {}", cmds.collect::<Vec<_>>().join(" && "))
}

/// What a person reads when a turn stops at its iteration cap: the cap it
/// reached, then `how_to_continue`, which differs by frontend. Settings are
/// read when openmax starts, so a raised cap applies to the next process.
pub(crate) fn iteration_cap_note(cap: usize, how_to_continue: &str) -> String {
    let cap = cap.max(1);
    let rounds = if cap == 1 { "round" } else { "rounds" };
    format!("reached the limit of {cap} tool-call {rounds} for one turn. {how_to_continue}")
}

/// What a person reads when a reply is cut at its output limit: the setting and its value now, where it is set, then `how_to_continue`.
pub(crate) fn reply_limit_note(core: &Core, how_to_continue: &str) -> String {
    let now = open_max_core::providers::resolve(&core.settings.lock().unwrap(), &core.data_dir).map_or(String::new(), |e| match e.reply_ceiling > e.max_tokens {
        true => format!(" (now {}, raised up to {} while replies are cut in a row)", e.max_tokens, e.reply_ceiling),
        false => format!(" (now {})", e.max_tokens),
    });
    format!("the reply reached its output limit before it finished; reasoning counts toward it. \
             The limit is max_tokens{now}, on the model's providers.json entry, else in settings.json. {how_to_continue}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A turn that stopped short is not a turn that finished, and a script
    /// driving `openmax -p` has no other way to tell: the text on stdout looks
    /// like an answer either way. So the incomplete reasons get their own code
    /// rather than sharing 0 with success or 1 with an operational failure.
    #[tokio::test]
    async fn an_incomplete_turn_exits_four_in_print_mode() {
        let dir = std::env::temp_dir().join(format!(
            "openmax-headless-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (core, mut rx) = open_max_core::state::Core::new(dir.clone()).unwrap();
        let mut stdout = io::stdout();
        let mut stderr = io::stderr();
        let args = HeadlessArgs {
            prompts: Vec::new(),
            project: dir.clone(),
            continue_session: false,
            session: None,
            json: true,
            second_look: false,
            check_options: Default::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };

        // Every stop reason a Done event can carry, and what a caller gets.
        // Any end but a finished or cancelled one exits nonzero, an
        // unlisted provider reason too, with no Error event before it.
        let cases = [
            ("stop", 0),
            ("tool_calls", 0),
            ("cancelled", 0),
            ("error", 1),
            ("truncated", 1),
            ("blocked", 1),
            ("empty", 1),
            ("content_filter", 1),
            ("max_iterations", 4),
            ("budget_exhausted", 4),
            ("unverified", 4),
        ];
        for (stop_reason, expected) in cases {
            core.send_agent("s", AgentEvent::Done { stop_reason: stop_reason.to_string() });
            let (mut saw_tokens, mut stop_by, mut last_stop) = (false, None, None);
            let code = run_turn_events(
                &core,
                &mut rx,
                "s",
                &args,
                &mut saw_tokens,
                &mut stdout,
                &mut stderr,
                &mut stop_by,
                &mut None,
                RunOptions::default(),
                &mut last_stop,
            )
            .await;
            assert_eq!(code, expected, "stop reason {stop_reason}");
            assert_eq!(last_stop.as_deref(), Some(stop_reason));
        }

        // An Error before the Done is what a truncated, blocked or empty turn sends.
        for stop_reason in ["truncated", "blocked", "empty"] {
            core.send_agent("s", AgentEvent::Error { message: "boom".into() });
            core.send_agent("s", AgentEvent::Done { stop_reason: stop_reason.to_string() });
            let (mut saw_tokens, mut stop_by, mut last_stop) = (false, None, None);
            let code = run_turn_events(
                &core,
                &mut rx,
                "s",
                &args,
                &mut saw_tokens,
                &mut stdout,
                &mut stderr,
                &mut stop_by,
                &mut None,
                RunOptions::default(),
                &mut last_stop,
            )
            .await;
            assert_eq!(code, 1, "stop reason {stop_reason}");
            assert_eq!(last_stop.as_deref(), Some(stop_reason));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A live turn can send no event for longer than any fixed bound: a
    /// model streaming one large tool call's arguments (those deltas emit
    /// nothing), an endpoint holding the stream open with keepalives through
    /// a long prompt, a provider whose `idle_timeout_secs` is above ten
    /// minutes. The client's idle timeout already ends a dead endpoint's turn
    /// and the tool timeouts bound a hung tool, so print mode must not cancel
    /// a quiet turn on a clock of its own (it did at 600 s, exiting 1 while
    /// the model was still writing).
    #[tokio::test(start_paused = true)]
    async fn print_mode_waits_out_a_quiet_turn() {
        let dir = std::env::temp_dir().join(format!(
            "openmax-headless-quiet-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let (core, mut rx) = open_max_core::state::Core::new(dir.clone()).unwrap();
        let mut stdout = io::stdout();
        let mut stderr = io::stderr();
        let (mut saw_tokens, mut stop_by) = (false, None);
        let args = HeadlessArgs {
            prompts: Vec::new(),
            project: dir.clone(),
            continue_session: false,
            session: None,
            json: true,
            second_look: false,
            check_options: Default::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };

        let mut capture = None;
        let mut last_stop = None;
        let turn = run_turn_events(
            &core,
            &mut rx,
            "s",
            &args,
            &mut saw_tokens,
            &mut stdout,
            &mut stderr,
            &mut stop_by,
            &mut capture,
            RunOptions::default(),
            &mut last_stop,
        );
        tokio::pin!(turn);
        // An hour of silence passes in no real time while the clock is paused.
        let quiet = tokio::time::timeout(std::time::Duration::from_secs(3600), &mut turn).await;
        assert!(quiet.is_err(), "print mode ended a quiet turn with exit {:?}", quiet.ok());

        core.send_agent("s", AgentEvent::Done { stop_reason: "stop".to_string() });
        assert_eq!(turn.await, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A tool file the agent named can carry a space or a shell
    /// metacharacter; the pasted repair command must name that file, not run
    /// part of it.
    #[test]
    fn the_approve_hint_quotes_the_path_an_operator_pastes() {
        let hint = super::approve_hint(".openmax/tools/my $(x) tool.toml", "abc123def456");
        assert!(
            hint.contains("openmax --approve '.openmax/tools/my $(x) tool.toml'"),
            "{hint}"
        );
        assert!(hint.ends_with("(abc123def456)"), "{hint}");
    }

    #[test]
    fn truncate_line_flattens_and_caps_on_char_boundaries() {
        assert_eq!(truncate_line("a\nb\rc", 10), "a b c");
        // The preview is raw tool output on a terminal. The old inline rule
        // flattened only \n and \r, so an ESC could restyle the rest of the
        // line and a Unicode line separator could break it; both go through
        // the workspace's one sanitizer now. A complete color sequence goes
        // whole, or its `[31m` tail would print; an incomplete one still has
        // its ESC flattened.
        assert_eq!(truncate_line("a\u{1b}[31mb", 20), "ab");
        assert_eq!(truncate_line("\u{1b}[1m\u{1b}[31merror\u{1b}(B\u{1b}[m: x", 20), "error: x");
        assert_eq!(truncate_line("a\u{1b}[31", 20), "a [31");
        assert_eq!(truncate_line("a\u{2028}b\u{2029}c", 20), "a b c");
        assert_eq!(truncate_line("  padded  ", 10), "padded");
        let long = "é".repeat(200);
        let cut = truncate_line(&long, 20);
        assert_eq!(cut.chars().count(), 20);
        assert!(cut.ends_with('…'));
    }

    /// Disk-backed `OutputSpool` preserves >4 MiB of JSONL records without
    /// cutting any record mid-line or dropping the final `Done` event, and
    /// removes its spool file on drop.
    #[tokio::test]
    async fn output_spool_preserves_multi_mib_jsonl_and_final_done_record() {
        let dir = crate::test_temp_dir("openmax-spool");
        std::fs::create_dir_all(&dir).unwrap();
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        let spool_path = dir.join("recovery-stdout.spool");
        let args = HeadlessArgs {
            prompts: vec![],
            project: dir.clone(),
            continue_session: false,
            session: None,
            json: true,
            second_look: false,
            check_options: Default::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };

        // Emit >5 MiB of JSONL events (320 x 18 KiB tokens) followed by Done.
        let chunk = "x".repeat(18 * 1024);
        let token_events = 320usize;
        for _ in 0..token_events {
            core.send_agent("s", AgentEvent::Token { text: chunk.clone() });
        }
        core.send_agent("s", AgentEvent::Done { stop_reason: "stop".to_string() });

        let (mut stdout, mut stderr) = (io::stdout(), io::stderr());
        let (mut saw_tokens, mut stop_by) = (false, None);
        let mut spool = OutputSpool::create(spool_path.clone()).unwrap();
        let mut last_stop = None;
        let code = {
            let mut capture = Some(&mut spool);
            run_turn_events(
                &core,
                &mut rx,
                "s",
                &args,
                &mut saw_tokens,
                &mut stdout,
                &mut stderr,
                &mut stop_by,
                &mut capture,
                RunOptions::default(),
                &mut last_stop,
            )
            .await
        };
        assert_eq!(code, 0);
        assert_eq!(last_stop.as_deref(), Some("stop"));

        let mut replayed = Vec::new();
        spool.flush_to(&mut replayed).unwrap();
        assert!(
            replayed.len() > (4 << 20),
            "expected >4 MiB spooled JSONL, got {} bytes",
            replayed.len()
        );
        let text = String::from_utf8(replayed).expect("valid UTF-8 JSONL");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), token_events + 1);
        for (idx, line) in lines.iter().enumerate() {
            let parsed: serde_json::Value = serde_json::from_str(line)
                .unwrap_or_else(|e| panic!("JSONL line {idx} truncated/invalid: {e}"));
            if idx < token_events {
                assert_eq!(parsed["type"], "token");
            } else {
                assert_eq!(parsed["type"], "done");
                assert_eq!(parsed["stop_reason"], "stop");
            }
        }
        assert!(spool_path.exists());
        drop(spool);
        assert!(!spool_path.exists(), "OutputSpool must remove its temp file on drop");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn defer_done_suppresses_json_done_and_preserves_text_newline() {
        let dir = crate::test_temp_dir("openmax-defer-done");
        std::fs::create_dir_all(&dir).unwrap();
        let (core, mut rx) = Core::new(dir.clone()).unwrap();

        // 1. JSON mode with defer_done=true, internal_checker=false:
        //    streams token events, suppresses Done, and records stop_reason.
        let json_args = HeadlessArgs {
            prompts: vec![],
            project: dir.clone(),
            continue_session: false,
            session: None,
            json: true,
            second_look: false,
            check_options: Default::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        };
        core.send_agent("s", AgentEvent::Token { text: "fixed".into() });
        core.send_agent("s", AgentEvent::Done { stop_reason: "max_iterations".into() });

        let (mut stdout, mut stderr) = (io::stdout(), io::stderr());
        let (mut saw_tokens, mut stop_by, mut last_stop) = (false, None, None);
        let mut json_spool = OutputSpool::create(dir.join("json.spool")).unwrap();
        let code = {
            let mut capture = Some(&mut json_spool);
            run_turn_events(
                &core,
                &mut rx,
                "s",
                &json_args,
                &mut saw_tokens,
                &mut stdout,
                &mut stderr,
                &mut stop_by,
                &mut capture,
                RunOptions { defer_done: true },
                &mut last_stop,
            )
            .await
        };
        assert_eq!(code, 4);
        assert_eq!(last_stop.as_deref(), Some("max_iterations"));
        let mut json_bytes = Vec::new();
        json_spool.flush_to(&mut json_bytes).unwrap();
        let json_lines: Vec<serde_json::Value> = String::from_utf8(json_bytes)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(json_lines.len(), 1);
        assert_eq!(json_lines[0]["type"], "token");

        // 2. Non-JSON mode with defer_done=true, internal_checker=false:
        //    keeps trailing newline in spooled stdout while deferring cap stderr.
        let text_args = HeadlessArgs { json: false, ..json_args };
        core.send_agent("s", AgentEvent::Token { text: "repaired".into() });
        core.send_agent("s", AgentEvent::Done { stop_reason: "budget_exhausted".into() });
        let (mut saw_tokens, mut stop_by, mut last_stop) = (false, None, None);
        let mut text_spool = OutputSpool::create(dir.join("text.spool")).unwrap();
        let code = {
            let mut capture = Some(&mut text_spool);
            run_turn_events(
                &core,
                &mut rx,
                "s",
                &text_args,
                &mut saw_tokens,
                &mut stdout,
                &mut stderr,
                &mut stop_by,
                &mut capture,
                RunOptions { defer_done: true },
                &mut last_stop,
            )
            .await
        };
        assert_eq!(code, 4);
        assert_eq!(last_stop.as_deref(), Some("budget_exhausted"));
        let mut text_bytes = Vec::new();
        text_spool.flush_to(&mut text_bytes).unwrap();
        assert_eq!(String::from_utf8(text_bytes).unwrap(), "repaired\n");

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn format_cap_stop_line_covers_all_cap_reasons_and_ignores_non_caps() {
        let dir = crate::test_temp_dir("openmax-cap-stop-line");
        std::fs::create_dir_all(&dir).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        {
            let mut s = core.settings.lock().unwrap();
            s.max_agent_iterations = 8;
            s.max_agent_tokens = None;
            s.max_agent_output_tokens = Some((16_384, Arc::new(std::sync::atomic::AtomicUsize::new(16_384))));
        }

        let iter_line = format_cap_stop_line(&core, "max_iterations").unwrap();
        assert!(iter_line.contains("openmax: stopped (max_iterations):"), "{iter_line}");
        assert!(iter_line.contains("8 tool-call rounds"), "{iter_line}");

        let out_budget = format_cap_stop_line(&core, "budget_exhausted").unwrap();
        assert!(out_budget.contains("openmax: stopped (budget_exhausted):"), "{out_budget}");
        assert!(out_budget.contains("16384 completion tokens"), "{out_budget}");

        {
            let mut s = core.settings.lock().unwrap();
            s.max_agent_tokens = Some(50_000);
        }
        let tok_budget = format_cap_stop_line(&core, "budget_exhausted").unwrap();
        assert!(tok_budget.contains("50000 tokens"), "{tok_budget}");

        let len_line = format_cap_stop_line(&core, "length").unwrap();
        assert!(len_line.starts_with("openmax: stopped (length):"), "{len_line}");

        assert_eq!(
            format_cap_stop_line(&core, "unverified").as_deref(),
            Some("openmax: stopped (unverified)")
        );

        for non_cap in ["stop", "tool_calls", "cancelled", "error", "content_filter"] {
            assert!(
                format_cap_stop_line(&core, non_cap).is_none(),
                "must not treat {non_cap} as a cap stop reason"
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
