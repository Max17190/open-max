use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use open_max_core::state::{canonical_root, Core};
use open_max_core::text::one_line;
use open_max_core::types::{AgentEvent, AgentEventEnvelope};
use open_max_core::{agent, config, doctor, providers, registry, sessions, templates, trust};
use tokio::sync::{mpsc, Notify};

pub struct HeadlessArgs {
    pub prompts: Vec<String>,
    pub project: PathBuf,
    pub continue_session: bool,
    pub session: Option<String>,
    pub json: bool,
    pub second_look: bool,
    pub check_options: crate::check::CheckOptions,
    pub(crate) internal_checker: bool,
    pub quit: Arc<Notify>,
}

#[derive(Default, Clone, Copy)]
pub(crate) struct RunOptions {
    pub(crate) defer_done: bool,
}

pub async fn run(
    core: Arc<Core>,
    mut core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: HeadlessArgs,
) -> i32 {
    // Polled on this task rather than spawned to keep peak RSS bounded.
    let quit = args.quit.clone();
    let watch = async {
        reader_gone().await;
        output_gone(&quit);
    };
    let run = async {
        if args.second_look {
            crate::check::run(core, core_rx, args).await
        } else {
            run_session(&core, &mut core_rx, &args, None).await
        }
    };
    tokio::pin!(watch, run);
    let mut watching = true;
    loop {
        tokio::select! {
            code = &mut run => return code,
            () = &mut watch, if watching => watching = false,
        }
    }
}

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
    let setup = {
        let (core, cont, named) = (core.clone(), args.continue_session, args.session.clone());
        move || open_session(&core, project_key, cont, named)
    };
    let mut stop_by = None;
    let session_id = match crate::until_stopped(args.quit.notified(), &mut stop_by, setup).await {
        Some(Ok(id)) => id,
        Some(Err(code)) => return (code, None),
        None => return (crate::quit_status(), None),
    };
    if let Some(slot) = opened {
        *slot = Some(session_id.clone());
    }
    let result = if stop_by.is_some() {
        (crate::quit_status(), None)
    } else {
        run_prompts(
            core,
            core_rx,
            &session_id,
            args,
            &mut stop_by,
            &mut capture,
            opts,
        )
        .await
    };
    if !args.continue_session {
        crate::discard_empty_session(core, &session_id, &args.quit, stop_by).await;
    }
    result
}

pub(crate) fn open_session(
    core: &Core,
    project_key: String,
    continue_session: bool,
    named: Option<String>,
) -> Result<String, i32> {
    let (opened, failed) = match named {
        Some(id) => return named_session(core, &project_key, &id),
        None if continue_session => (
            sessions::latest(core, &project_key).map(|m| m.map(|m| m.id)),
            "",
        ),
        None => (
            sessions::create(core, project_key).map(|m| Some(m.id)),
            "failed to create session: ",
        ),
    };
    match opened {
        Ok(Some(id)) => Ok(id),
        Ok(None) => {
            eprintln!("openmax: no prior session in this directory to continue");
            Err(2)
        }
        Err(e) => {
            eprintln!(
                "openmax: {failed}{}",
                one_line(&sessions::refusal_with_repair(core, e))
            );
            Err(1)
        }
    }
}

fn named_session(core: &Core, project: &str, id: &str) -> Result<String, i32> {
    let why = match sessions::list(core, project) {
        Err(e) => {
            eprintln!(
                "openmax: {}",
                one_line(&sessions::refusal_with_repair(core, e))
            );
            return Err(1);
        }
        Ok(here) if here.iter().any(|m| m.id == id) => match sessions::load_messages(core, id) {
            Ok(Some(_)) => return Ok(id.to_string()),
            Ok(None) => "has no saved transcript to resume".into(),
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
    let (mut exit_code, mut last_stop_reason) = (0i32, None);
    for prompt in &args.prompts {
        if reader_gone_now() {
            output_gone(&args.quit);
        }
        if crate::signalled() {
            return (crate::quit_status(), last_stop_reason);
        }
        let start = {
            let (core, id, project, prompt) = (
                core.clone(),
                session_id.to_string(),
                args.project.clone(),
                prompt.clone(),
            );
            move || {
                let text = templates::expand_user_input(&core.data_dir, &project, &prompt);
                if stop_known() {
                    return Err(String::new());
                }
                agent::start_turn(core, id, project, text)
            }
        };
        match crate::until_stopped(args.quit.notified(), stop_by, start).await {
            Some(Ok(())) => {}
            Some(Err(e)) if !e.is_empty() => {
                eprintln!("openmax: {e}");
                return (1, last_stop_reason);
            }
            _ => return (crate::quit_status(), last_stop_reason),
        }
        let (turn_exit, stop) =
            run_turn_events(core, core_rx, session_id, args, stop_by, capture, opts).await;
        if stop.is_some() {
            last_stop_reason = stop;
        }
        if turn_exit != 0 {
            exit_code = turn_exit;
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

pub(crate) fn format_cap_stop_line(core: &Core, stop_reason: &str) -> Option<String> {
    match stop_reason {
        "max_iterations" => {
            let cap = core.settings.lock().unwrap().max_agent_iterations;
            let how = if core.run_only("max_agent_iterations") {
                "--max-agent-iterations set it for this run. Run openmax --continue -p \"<follow-up>\" to continue"
            } else {
                "Run openmax --continue -p \"<follow-up>\" to continue, after raising max_agent_iterations in settings.json if it needs more rounds"
            };
            Some(format!("openmax: stopped (max_iterations): {}", iteration_cap_note(cap, how)))
        }
        "budget_exhausted" => {
            let s = core.settings.lock().unwrap();
            if let Some((cap, _)) = s.max_agent_output_tokens.as_ref().filter(|_| s.max_agent_tokens.is_none()) {
                Some(format!("openmax: stopped (budget_exhausted): the turn reached its output ceiling of {cap} completion tokens"))
            } else {
                let by = if core.run_only("max_agent_tokens") {
                    "--max-agent-tokens for this run"
                } else {
                    "max_agent_tokens in settings.json"
                };
                Some(format!(
                    "openmax: stopped (budget_exhausted): the next request would not fit in the turn's ceiling of {} tokens, set by {by}. Run openmax --continue -p \"<follow-up>\" to continue, with a higher ceiling if it needs more",
                    s.max_agent_tokens.unwrap_or_default()
                ))
            }
        }
        "length" => Some(format!(
            "openmax: stopped (length): {}",
            reply_limit_note(core, "Run openmax --continue -p \"<follow-up>\" to continue, after raising it if replies need more room")
        )),
        "unverified" => Some("openmax: stopped (unverified)".to_string()),
        _ => None,
    }
}

async fn run_turn_events(
    core: &Arc<Core>,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    session_id: &str,
    args: &HeadlessArgs,
    stop_by: &mut Option<Instant>,
    capture: &mut Option<&mut OutputSpool>,
    opts: RunOptions,
) -> (i32, Option<String>) {
    let json = args.json;
    let (mut stdout, mut stderr) = (io::stdout(), io::stderr());
    let (mut saw_tokens, mut error_printed, mut declined, mut lost) = (false, false, 0usize, false);
    let (mut stopping, mut settle): (Option<i32>, Option<tokio::sync::oneshot::Receiver<()>>) =
        (None, None);
    let quit = args.quit.notified();
    tokio::pin!(quit);

    loop {
        if lost {
            output_gone(&args.quit);
        }
        if let (None, Some(by)) = (stopping, *stop_by) {
            core.cancel(session_id);
            stopping = Some(crate::quit_status());
            settle = Some(crate::deadline(by));
        }
        let env = tokio::select! {
            event = core_rx.recv() => match event {
                Some(event) => event,
                None => {
                    let _ = writeln!(stderr, "openmax: event channel closed");
                    return (1, None);
                }
            },
            _ = &mut quit, if stop_by.is_none() => {
                *stop_by = Some(Instant::now() + crate::stop_settle());
                continue;
            }
            _ = crate::wait_opt(&mut settle), if settle.is_some() => return (stopping.unwrap_or(1), None),
        };
        if env.session_id != session_id {
            continue;
        }
        if json
            && !((args.internal_checker || opts.defer_done)
                && matches!(&env.event, AgentEvent::Done { .. }))
        {
            if let Ok(line) = env.to_json_line() {
                lost |= !put_out(&mut stdout, capture, format_args!("{line}\n"));
            }
        }

        match &env.event {
            AgentEvent::ApprovalRequest {
                approval_id,
                name,
                summary,
                ..
            } => {
                declined += 1;
                let _ = writeln!(stderr, "openmax: declining {}", call_line(name, summary));
                core.respond_approval(approval_id, false);
            }
            AgentEvent::Error { message } => error_printed |= print_error(&mut stderr, message),
            AgentEvent::Done { stop_reason } => {
                if !json {
                    if !args.internal_checker {
                        lost |= !put_out(&mut stdout, capture, format_args!("\n"));
                    }
                    let reported = stop_reason == "error" && error_printed;
                    if let Some(cap_line) = format_cap_stop_line(core, stop_reason) {
                        if !args.internal_checker && !opts.defer_done {
                            let _ = writeln!(stderr, "{cap_line}");
                        }
                    } else if stop_reason != "stop" && stop_reason != "tool_calls" && !reported {
                        let _ = writeln!(stderr, "openmax: stopped ({stop_reason})");
                    }
                }
                if declined > 0 {
                    let s = if declined == 1 { "" } else { "s" };
                    let _ = writeln!(
                        stderr,
                        "openmax: declined {declined} approval request{s}: {}",
                        select_auto(core, &args.project)
                    );
                }
                let exit_code = match stop_reason.as_str() {
                    "length" | "max_iterations" | "budget_exhausted" | "unverified" => 4,
                    "stop" | "tool_calls" | "cancelled" if declined > 0 => 3,
                    "stop" | "tool_calls" | "cancelled" => 0,
                    _ => 1,
                };
                let code = if lost && stopping.is_none() {
                    output_gone(&args.quit);
                    crate::quit_status()
                } else {
                    stopping.unwrap_or(exit_code)
                };
                return (code, Some(stop_reason.clone()));
            }
            _ if json => {}
            AgentEvent::Token { text } => {
                saw_tokens = true;
                lost |= !put_out(&mut stdout, capture, format_args!("{text}"));
            }
            AgentEvent::MessageDone { text } if !text.is_empty() => {
                let unprinted = if saw_tokens { "" } else { text.as_str() };
                let end = if text.ends_with('\n') { "" } else { "\n" };
                lost |= !put_out(&mut stdout, capture, format_args!("{unprinted}{end}"));
                saw_tokens = false;
            }
            AgentEvent::ToolStart {
                name,
                args: tool_args,
                ..
            } => {
                let summary = registry::summarize_call(name, tool_args);
                let _ = writeln!(stderr, "→ {}", call_line(name, &summary))
                    .and_then(|()| stderr.flush());
            }
            AgentEvent::ToolEnd { ok, output, .. } => {
                let _ = writeln!(
                    stderr,
                    "← {}: {}",
                    if *ok { "ok" } else { "err" },
                    truncate_line(output, 120)
                )
                .and_then(|()| stderr.flush());
            }
            AgentEvent::Refrozen {
                tools,
                skills,
                changes,
                ..
            } => {
                let what = if changes.is_empty() {
                    String::new()
                } else {
                    format!(": {}", changes.join(", "))
                };
                let _ = writeln!(
                    stderr,
                    "openmax: re-frozen ({tools} tools, {skills} skills){what}"
                );
            }
            AgentEvent::Compacted {
                tokens_before,
                tokens_after,
                compacted_messages,
            } => {
                let _ = writeln!(stderr, "openmax: compacted ~{tokens_before} to ~{tokens_after} tokens ({compacted_messages} messages archived)");
            }
            AgentEvent::Retry {
                attempt,
                max_attempts,
                reason,
            } => {
                if std::mem::take(&mut saw_tokens) {
                    lost |= !put_out(&mut stdout, capture, format_args!("\n"));
                }
                let _ = writeln!(
                    stderr,
                    "openmax: {}; retrying ({attempt} of {max_attempts})",
                    one_line(reason)
                );
            }
            AgentEvent::CompactionSkipped { reason } => {
                let _ = writeln!(
                    stderr,
                    "openmax: no notes for the context cut: {}",
                    one_line(reason)
                );
            }
            AgentEvent::SchemasOverBudget {
                schema_tokens,
                budget_tokens,
            } => {
                let _ = writeln!(
                    stderr,
                    "openmax: tool schemas cost ~{schema_tokens} tokens of the ~{budget_tokens} this context window can spend; history is compacted early and turns may not fit at all. Remove tools (openmax --spec usage) for the next session, or raise context_tokens"
                );
            }
            AgentEvent::HookFailed {
                hook,
                event,
                detail,
            } => {
                let _ = writeln!(
                    stderr,
                    "openmax: hook '{hook}' failed on {event}: {}",
                    one_line(detail)
                );
            }
            AgentEvent::TurnRefused {
                hook,
                reason,
                continuation,
                continuations_left,
            } => {
                let _ = writeln!(
                    stderr,
                    "openmax: turn_end gate '{hook}' refused completion (refusal {} of this turn; this gate may refuse {} more): {}",
                    continuation + 1,
                    continuations_left.saturating_sub(1),
                    one_line(reason),
                );
            }
            _ => {}
        }
    }
}

fn output_gone(quit: &Notify) {
    if crate::output_closed() {
        let _ = writeln!(
            io::stderr(),
            "openmax: stdout was closed; stopping the work left"
        );
        quit.notify_one();
    }
}

// Keep out of line to avoid inflating the turn-start stack frame.
#[inline(never)]
fn stop_known() -> bool {
    crate::signalled()
}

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
        Ok(Self {
            path,
            writer: io::BufWriter::with_capacity(64 << 10, file),
            write_error: None,
        })
    }

    fn write_fmt(&mut self, args: std::fmt::Arguments) {
        if self.write_error.is_none() {
            if let Err(e) = self.writer.write_fmt(args) {
                self.write_error = Some(e.to_string());
            }
        }
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn flush_to<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if let Some(why) = &self.write_error {
            return Err(io::Error::other(why.clone()));
        }
        self.writer.flush()?;
        io::copy(&mut std::fs::File::open(&self.path)?, out)?;
        out.flush()
    }

    #[cold]
    #[inline(never)]
    pub(crate) fn write_to_stdout(&mut self) -> io::Result<bool> {
        let mut stdout = io::stdout();
        match self.flush_to(&mut Waiting(&mut stdout)) {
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

fn put_out(
    stdout: &mut io::Stdout,
    capture: &mut Option<&mut OutputSpool>,
    text: std::fmt::Arguments,
) -> bool {
    if let Some(spool) = capture.as_deref_mut() {
        spool.write_fmt(text);
        return true;
    }
    let mut out = Waiting(stdout);
    out.write_fmt(text)
        .and_then(|()| out.flush())
        .map_or_else(|e| !reader_left(&e), |()| true)
}

struct Waiting<'a>(&'a mut io::Stdout);

fn retry_would_block<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && wait_for_room() => {}
            res => return res,
        }
    }
}

impl Write for Waiting<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        retry_would_block(|| self.0.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        retry_would_block(|| self.0.flush())
    }
}

fn reader_left(e: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionReset, NotConnected};
    #[cfg(unix)]
    if e.raw_os_error() == Some(libc::EIO) {
        // SAFETY: isatty only inspects fd 1's type.
        return unsafe { libc::isatty(1) } == 1;
    }
    matches!(e.kind(), BrokenPipe | ConnectionReset | NotConnected)
}

fn wait_for_room() -> bool {
    #[cfg(unix)]
    {
        let mut out = libc::pollfd {
            fd: 1,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid pollfd; Interrupted is retried by the caller.
        unsafe {
            libc::poll(&mut out, 1, -1) >= 0
                || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
        }
    }
    #[cfg(not(unix))]
    false
}

fn reader_gone_now() -> bool {
    #[cfg(unix)]
    {
        let mut out = libc::pollfd {
            fd: 1,
            events: libc::POLLOUT,
            revents: 0,
        };
        // SAFETY: one valid pollfd with zero timeout.
        unsafe {
            libc::poll(&mut out, 1, 0) > 0 && out.revents & (libc::POLLHUP | libc::POLLERR) != 0
        }
    }
    #[cfg(not(unix))]
    false
}

async fn reader_gone() {
    #[cfg(unix)]
    if let Ok(out) = tokio::io::unix::AsyncFd::with_interest(1, tokio::io::Interest::WRITABLE) {
        while let Ok(mut ready) = out.writable().await {
            if ready.ready().is_write_closed() {
                return;
            }
            ready.clear_ready();
        }
    }
    std::future::pending().await
}

fn call_line(name: &str, summary: &str) -> String {
    if summary.is_empty() || summary == name {
        name.into()
    } else {
        format!("{name} {summary}")
    }
}

fn truncate_line(s: &str, max: usize) -> String {
    let flat = one_line(&crate::ui::text::strip_escapes(s));
    let trimmed = flat.trim();
    if trimmed.chars().count() <= max {
        trimmed.to_string()
    } else {
        format!(
            "{}…",
            trimmed
                .chars()
                .take(max.saturating_sub(1))
                .collect::<String>()
        )
    }
}

fn select_auto(core: &Core, project: &Path) -> String {
    let ask = |dir: &Path| {
        core.approval_mode(dir) == config::ApprovalMode::Ask
            && trust::is_trusted(&core.data_dir, dir) == Ok(true)
    };
    let here = canonical_root(&std::env::current_dir().unwrap_or_default());
    let store: serde_json::Value = std::fs::read(core.data_dir.join("trust.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let inner = canonical_root(project)
        .ancestors()
        .take_while(|dir| *dir != here)
        .find(|dir| {
            store["approval_modes"]
                .get(dir.to_string_lossy().as_ref())
                .is_some()
        })
        .filter(|dir| ask(dir))
        .map(Path::to_path_buf);
    let dirs: Vec<PathBuf> = (ask(&here) || inner.is_none())
        .then(|| here.clone())
        .into_iter()
        .chain(inner)
        .collect();
    let cmds: Vec<String> = dirs
        .iter()
        .map(|d| {
            let q = doctor::shell_quote(d);
            if *d == here {
                format!("cd {q} && openmax --permissions auto")
            } else {
                format!("(mkdir -p {q} && cd {q} && openmax --permissions auto)")
            }
        })
        .collect();
    let named = match dirs.as_slice() {
        [only] if *only == here => String::new(),
        _ => format!(
            " for {}, whose saved {} this run",
            dirs.iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(" and "),
            if dirs.len() > 1 {
                "modes govern"
            } else {
                "mode governs"
            }
        ),
    };
    format!(
        "this run's approval mode is ask, and a print run cannot ask. To let unattended runs do this work, select auto once{named}: {}",
        cmds.join(" && ")
    )
}

pub(crate) fn iteration_cap_note(cap: usize, how_to_continue: &str) -> String {
    let cap = cap.max(1);
    let rounds = if cap == 1 { "round" } else { "rounds" };
    format!("reached the limit of {cap} tool-call {rounds} for one turn. {how_to_continue}")
}

pub(crate) fn reply_limit_note(core: &Core, how_to_continue: &str) -> String {
    let now = providers::resolve(&core.settings.lock().unwrap(), &core.data_dir).map_or(
        String::new(),
        |e| {
            if e.reply_ceiling > e.max_tokens {
                format!(
                    " (now {}, raised up to {} while replies are cut in a row)",
                    e.max_tokens, e.reply_ceiling
                )
            } else {
                format!(" (now {})", e.max_tokens)
            }
        },
    );
    format!(
        "the reply reached its output limit before it finished; reasoning counts toward it. \
         The limit is max_tokens{now}, on the model's providers.json entry, else in settings.json. {how_to_continue}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_args(project: PathBuf, json: bool) -> HeadlessArgs {
        HeadlessArgs {
            prompts: Vec::new(),
            project,
            continue_session: false,
            session: None,
            json,
            second_look: false,
            check_options: Default::default(),
            internal_checker: false,
            quit: Arc::new(Notify::new()),
        }
    }

    #[tokio::test]
    async fn an_incomplete_turn_exits_four_in_print_mode() {
        let dir = crate::test_temp_dir("openmax-headless");
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        let args = test_args(dir.clone(), true);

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
            core.send_agent(
                "s",
                AgentEvent::Done {
                    stop_reason: stop_reason.to_string(),
                },
            );
            let (code, last_stop) = run_turn_events(
                &core,
                &mut rx,
                "s",
                &args,
                &mut None,
                &mut None,
                RunOptions::default(),
            )
            .await;
            assert_eq!(code, expected, "stop reason {stop_reason}");
            assert_eq!(last_stop.as_deref(), Some(stop_reason));
        }

        for stop_reason in ["truncated", "blocked", "empty"] {
            core.send_agent(
                "s",
                AgentEvent::Error {
                    message: "boom".into(),
                },
            );
            core.send_agent(
                "s",
                AgentEvent::Done {
                    stop_reason: stop_reason.to_string(),
                },
            );
            let (code, last_stop) = run_turn_events(
                &core,
                &mut rx,
                "s",
                &args,
                &mut None,
                &mut None,
                RunOptions::default(),
            )
            .await;
            assert_eq!(code, 1, "stop reason {stop_reason}");
            assert_eq!(last_stop.as_deref(), Some(stop_reason));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn print_mode_waits_out_a_quiet_turn() {
        let dir = crate::test_temp_dir("openmax-headless-quiet");
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        let (mut stop_by, mut capture) = (None, None);
        let args = test_args(dir.clone(), true);

        let turn = run_turn_events(
            &core,
            &mut rx,
            "s",
            &args,
            &mut stop_by,
            &mut capture,
            RunOptions::default(),
        );
        tokio::pin!(turn);
        let quiet = tokio::time::timeout(std::time::Duration::from_secs(3600), &mut turn).await;
        assert!(
            quiet.is_err(),
            "print mode ended a quiet turn with exit {:?}",
            quiet.ok()
        );

        core.send_agent(
            "s",
            AgentEvent::Done {
                stop_reason: "stop".to_string(),
            },
        );
        assert_eq!(turn.await.0, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn truncate_line_flattens_and_caps_on_char_boundaries() {
        assert_eq!(truncate_line("a\nb\rc", 10), "a b c");
        assert_eq!(truncate_line("a\u{1b}[31mb", 20), "ab");
        assert_eq!(
            truncate_line("\u{1b}[1m\u{1b}[31merror\u{1b}(B\u{1b}[m: x", 20),
            "error: x"
        );
        assert_eq!(truncate_line("a\u{1b}[31", 20), "a [31");
        assert_eq!(truncate_line("a\u{2028}b\u{2029}c", 20), "a b c");
        assert_eq!(truncate_line("  padded  ", 10), "padded");
        let cut = truncate_line(&"é".repeat(200), 20);
        assert_eq!(cut.chars().count(), 20);
        assert!(cut.ends_with('…'));
    }

    #[tokio::test]
    async fn output_spool_preserves_multi_mib_jsonl_and_final_done_record() {
        let dir = crate::test_temp_dir("openmax-spool");
        std::fs::create_dir_all(&dir).unwrap();
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        let spool_path = dir.join("recovery-stdout.spool");
        let args = test_args(dir.clone(), true);

        let chunk = "x".repeat(18 * 1024);
        let token_events = 320usize;
        for _ in 0..token_events {
            core.send_agent(
                "s",
                AgentEvent::Token {
                    text: chunk.clone(),
                },
            );
        }
        core.send_agent(
            "s",
            AgentEvent::Done {
                stop_reason: "stop".to_string(),
            },
        );

        let mut spool = OutputSpool::create(spool_path.clone()).unwrap();
        let (code, last_stop) = run_turn_events(
            &core,
            &mut rx,
            "s",
            &args,
            &mut None,
            &mut Some(&mut spool),
            RunOptions::default(),
        )
        .await;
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
        assert!(!spool_path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn defer_done_suppresses_json_done_and_preserves_text_newline() {
        let dir = crate::test_temp_dir("openmax-defer-done");
        std::fs::create_dir_all(&dir).unwrap();
        let (core, mut rx) = Core::new(dir.clone()).unwrap();

        let json_args = test_args(dir.clone(), true);
        core.send_agent(
            "s",
            AgentEvent::Token {
                text: "fixed".into(),
            },
        );
        core.send_agent(
            "s",
            AgentEvent::Done {
                stop_reason: "max_iterations".into(),
            },
        );

        let mut json_spool = OutputSpool::create(dir.join("json.spool")).unwrap();
        let (code, last_stop) = run_turn_events(
            &core,
            &mut rx,
            "s",
            &json_args,
            &mut None,
            &mut Some(&mut json_spool),
            RunOptions { defer_done: true },
        )
        .await;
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

        let text_args = HeadlessArgs {
            json: false,
            ..json_args
        };
        core.send_agent(
            "s",
            AgentEvent::Token {
                text: "repaired".into(),
            },
        );
        core.send_agent(
            "s",
            AgentEvent::Done {
                stop_reason: "budget_exhausted".into(),
            },
        );
        let mut text_spool = OutputSpool::create(dir.join("text.spool")).unwrap();
        let (code, last_stop) = run_turn_events(
            &core,
            &mut rx,
            "s",
            &text_args,
            &mut None,
            &mut Some(&mut text_spool),
            RunOptions { defer_done: true },
        )
        .await;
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
            s.max_agent_output_tokens = Some((
                16_384,
                Arc::new(std::sync::atomic::AtomicUsize::new(16_384)),
            ));
        }

        let iter_line = format_cap_stop_line(&core, "max_iterations").unwrap();
        assert!(
            iter_line.contains("openmax: stopped (max_iterations):")
                && iter_line.contains("8 tool-call rounds"),
            "{iter_line}"
        );

        let out_budget = format_cap_stop_line(&core, "budget_exhausted").unwrap();
        assert!(
            out_budget.contains("openmax: stopped (budget_exhausted):")
                && out_budget.contains("16384 completion tokens"),
            "{out_budget}"
        );

        core.settings.lock().unwrap().max_agent_tokens = Some(50_000);
        let tok_budget = format_cap_stop_line(&core, "budget_exhausted").unwrap();
        assert!(tok_budget.contains("50000 tokens"), "{tok_budget}");

        let len_line = format_cap_stop_line(&core, "length").unwrap();
        assert!(
            len_line.starts_with("openmax: stopped (length):"),
            "{len_line}"
        );
        assert_eq!(
            format_cap_stop_line(&core, "unverified").as_deref(),
            Some("openmax: stopped (unverified)")
        );

        for non_cap in ["stop", "tool_calls", "cancelled", "error", "content_filter"] {
            assert!(format_cap_stop_line(&core, non_cap).is_none());
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
