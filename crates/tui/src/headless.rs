use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use open_max_core::state::{canonical_root, Core};
use open_max_core::types::{AgentEvent, AgentEventEnvelope};
use open_max_core::{
    agent, config, doctor, providers, registry, sessions, templates, text::one_line, trust,
    util::plural,
};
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
    let q = args.quit.clone();
    let watch = async {
        reader_gone().await;
        output_gone(&q);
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
    let key = args.project.display().to_string();
    let (c, cont, named) = (core.clone(), args.continue_session, args.session.clone());
    let mut stop_by = None;
    let job = move || open_session(&c, key, cont, named);
    let id = match crate::until_stopped(args.quit.notified(), &mut stop_by, job).await {
        Some(Ok(id)) => id,
        Some(Err(code)) => return (code, None),
        None => return (crate::quit_status(), None),
    };
    if let Some(slot) = opened {
        *slot = Some(id.clone());
    }
    let res = if stop_by.is_some() {
        (crate::quit_status(), None)
    } else {
        run_prompts(core, core_rx, &id, args, &mut stop_by, &mut capture, opts).await
    };
    if !args.continue_session {
        crate::discard_empty_session(core, &id, &args.quit, stop_by).await;
    }
    res
}
pub(crate) fn open_session(
    core: &Core,
    key: String,
    cont: bool,
    named: Option<String>,
) -> Result<String, i32> {
    if let Some(id) = named {
        return named_session(core, &key, &id);
    }
    let (opened, failed) = if cont {
        (sessions::latest(core, &key).map(|m| m.map(|m| m.id)), "")
    } else {
        (
            sessions::create(core, key).map(|m| Some(m.id)),
            "failed to create session: ",
        )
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
            Ok(Some(_)) => return Ok(id.into()),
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
    sid: &str,
    args: &HeadlessArgs,
    stop_by: &mut Option<Instant>,
    capture: &mut Option<&mut OutputSpool>,
    opts: RunOptions,
) -> (i32, Option<String>) {
    let (mut code, mut last_stop) = (0i32, None);
    for prompt in &args.prompts {
        if reader_gone_now() {
            output_gone(&args.quit);
        }
        if crate::signalled() {
            return (crate::quit_status(), last_stop);
        }
        let (c, id, proj, pr) = (
            core.clone(),
            sid.to_string(),
            args.project.clone(),
            prompt.clone(),
        );
        let start = move || {
            let text = templates::expand_user_input(&c.data_dir, &proj, &pr);
            if stop_known() {
                Err(String::new())
            } else {
                agent::start_turn(c, id, proj, text)
            }
        };
        match crate::until_stopped(args.quit.notified(), stop_by, start).await {
            Some(Ok(())) => {}
            Some(Err(e)) if !e.is_empty() => {
                eprintln!("openmax: {e}");
                return (1, last_stop);
            }
            _ => return (crate::quit_status(), last_stop),
        }
        let (turn_exit, stop) =
            run_turn_events(core, core_rx, sid, args, stop_by, capture, opts).await;
        if stop.is_some() {
            last_stop = stop;
        }
        if turn_exit != 0 {
            code = turn_exit;
            break;
        }
    }
    (code, last_stop)
}
#[cold]
fn clean(s: &str) -> String {
    one_line(&crate::ui::text::strip_escapes(s))
}
fn print_error(stderr: &mut io::Stderr, message: &str) -> bool {
    let m = clean(message);
    let warn = m.starts_with("warning:");
    let _ = writeln!(stderr, "openmax: {}{m}", ["error: ", ""][usize::from(warn)]);
    !warn
}
pub(crate) fn format_cap_stop_line(core: &Core, stop_reason: &str) -> Option<String> {
    match stop_reason {
        "max_iterations" => {
            let cap = core.settings.lock().unwrap().max_agent_iterations;
            let how = [
                "Run openmax --continue -p \"<follow-up>\" to continue, after raising max_agent_iterations in settings.json if it needs more rounds",
                "--max-agent-iterations set it for this run. Run openmax --continue -p \"<follow-up>\" to continue",
            ][usize::from(core.run_only("max_agent_iterations"))];
            Some(format!(
                "openmax: stopped (max_iterations): {}",
                iteration_cap_note(cap, how)
            ))
        }
        "budget_exhausted" => {
            let s = core.settings.lock().unwrap();
            if s.max_agent_tokens.is_none() {
                if let Some((cap, _)) = &s.max_agent_output_tokens {
                    return Some(format!("openmax: stopped (budget_exhausted): the turn reached its output ceiling of {cap} completion tokens"));
                }
            }
            let by = [
                "max_agent_tokens in settings.json",
                "--max-agent-tokens for this run",
            ][usize::from(core.run_only("max_agent_tokens"))];
            let cap = s.max_agent_tokens.unwrap_or_default();
            Some(format!("openmax: stopped (budget_exhausted): the next request would not fit in the turn's ceiling of {cap} tokens, set by {by}. Run openmax --continue -p \"<follow-up>\" to continue, with a higher ceiling if it needs more"))
        }
        "length" => {
            let how = "Run openmax --continue -p \"<follow-up>\" to continue, after raising it if replies need more room";
            Some(format!(
                "openmax: stopped (length): {}",
                reply_limit_note(core, how)
            ))
        }
        "unverified" => Some("openmax: stopped (unverified)".into()),
        _ => None,
    }
}
fn print_event(err: &mut io::Stderr, ev: &AgentEvent) {
    let (line, flush) = match ev {
        AgentEvent::ToolStart { name, args, .. } => (format!("→ {}", call_line(name, &registry::summarize_call(name, args))), true),
        AgentEvent::ToolEnd { ok, output, .. } => (format!("← {}: {}", ["err", "ok"][usize::from(*ok)], truncate_line(output, 120)), true),
        AgentEvent::Refrozen { tools, skills, changes, .. } => {
            let w = if changes.is_empty() { String::new() } else { format!(": {}", clean(&changes.join(", "))) };
            (format!("openmax: re-frozen ({tools} tools, {skills} skills){w}"), false)
        }
        AgentEvent::Compacted { tokens_before: b, tokens_after: a, compacted_messages: n } =>
            (format!("openmax: compacted ~{b} to ~{a} tokens ({n} messages archived)"), false),
        AgentEvent::CompactionSkipped { reason } => (format!("openmax: no notes for the context cut: {}", clean(reason)), false),
        AgentEvent::SchemasOverBudget { schema_tokens: s, budget_tokens: b } => (
            format!("openmax: tool schemas cost ~{s} tokens of the ~{b} this context window can spend; history is compacted early and turns may not fit at all. Remove tools (openmax --spec usage) for the next session, or raise context_tokens"),
            false,
        ),
        AgentEvent::HookFailed { hook, event, detail } => (format!("openmax: hook '{}' failed on {}: {}", clean(hook), clean(event), clean(detail)), false),
        AgentEvent::TurnRefused { hook, reason, continuation: c, continuations_left: l } => (
            format!("openmax: turn_end gate '{}' refused completion (refusal {} of this turn; this gate may refuse {} more): {}", clean(hook), c + 1, l.saturating_sub(1), clean(reason)),
            false,
        ),
        _ => return,
    };
    let _ = writeln!(err, "{line}");
    if flush {
        let _ = err.flush();
    }
}
async fn run_turn_events(
    core: &Arc<Core>,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    sid: &str,
    args: &HeadlessArgs,
    stop_by: &mut Option<Instant>,
    capture: &mut Option<&mut OutputSpool>,
    opts: RunOptions,
) -> (i32, Option<String>) {
    let json = args.json;
    let (mut out, mut err) = (
        io::BufWriter::with_capacity(16 * 1024, Waiting(io::stdout())),
        io::stderr(),
    );
    let (mut saw_tok, mut err_printed, mut declined, mut lost) = (false, false, 0usize, false);
    let (mut stopping, mut settle) = (None, None);
    let quit = args.quit.notified();
    tokio::pin!(quit);
    loop {
        if lost {
            output_gone(&args.quit);
        }
        if let (None, Some(by)) = (stopping, *stop_by) {
            core.cancel(sid);
            (stopping, settle) = (Some(crate::quit_status()), Some(crate::deadline(by)));
        }
        let first = tokio::select! {
            ev = core_rx.recv() => match ev {
                Some(ev) => ev,
                None => {
                    let _ = flush_out(&mut out);
                    let _ = writeln!(err, "openmax: event channel closed");
                    return (1, None);
                }
            },
            _ = &mut quit, if stop_by.is_none() => {
                *stop_by = Some(Instant::now() + crate::stop_settle());
                continue;
            }
            _ = crate::wait_opt(&mut settle), if settle.is_some() => {
                let _ = flush_out(&mut out);
                return (stopping.unwrap_or(1), None);
            }
        };
        let mut next = Some(first);
        for _ in 0..256 {
            let Some(env) = next.take().or_else(|| core_rx.try_recv().ok()) else {
                break;
            };
            if env.session_id != sid {
                continue;
            }
            let hide_done = (args.internal_checker || opts.defer_done)
                && matches!(&env.event, AgentEvent::Done { .. });
            if json && !hide_done {
                if let Ok(line) = env.to_json_line() {
                    lost |= !put_out(&mut out, capture, format_args!("{line}\n"));
                }
            }
            let buf_ev = matches!(
                &env.event,
                AgentEvent::Token { .. }
                    | AgentEvent::MessageDone { .. }
                    | AgentEvent::Done { .. }
                    | AgentEvent::Retry { .. }
            );
            if !buf_ev {
                lost |= !flush_out(&mut out);
            }
            match &env.event {
                AgentEvent::ApprovalRequest {
                    approval_id,
                    name,
                    summary,
                    ..
                } => {
                    declined += 1;
                    let _ = writeln!(err, "openmax: declining {}", call_line(name, summary));
                    core.respond_approval(approval_id, false);
                }
                AgentEvent::Error { message } => err_printed |= print_error(&mut err, message),
                AgentEvent::Done { stop_reason: sr } => {
                    if !json && !args.internal_checker {
                        lost |= !put_out(&mut out, capture, format_args!("\n"));
                    }
                    lost |= !flush_out(&mut out);
                    if !json {
                        if let Some(cap_line) = format_cap_stop_line(core, sr) {
                            if !args.internal_checker && !opts.defer_done {
                                let _ = writeln!(err, "{cap_line}");
                            }
                        } else if !matches!(sr.as_str(), "stop" | "tool_calls")
                            && !(sr == "error" && err_printed)
                        {
                            let _ = writeln!(err, "openmax: stopped ({sr})");
                        }
                    }
                    if declined > 0 {
                        let (s, auto) =
                            (plural(declined, "", "s"), select_auto(core, &args.project));
                        let _ = writeln!(
                            err,
                            "openmax: declined {declined} approval request{s}: {auto}"
                        );
                    }
                    let exit = match sr.as_str() {
                        "length" | "max_iterations" | "budget_exhausted" | "unverified" => 4,
                        "stop" | "tool_calls" | "cancelled" => {
                            if declined > 0 {
                                3
                            } else {
                                0
                            }
                        }
                        _ => 1,
                    };
                    let code = if lost && stopping.is_none() {
                        output_gone(&args.quit);
                        crate::quit_status()
                    } else {
                        stopping.unwrap_or(exit)
                    };
                    return (code, Some(sr.clone()));
                }
                _ if json => {}
                AgentEvent::Token { text } if !text.is_empty() => {
                    saw_tok = true;
                    lost |= !put_out(&mut out, capture, format_args!("{text}"));
                }
                AgentEvent::MessageDone { text } if !text.is_empty() => {
                    let unp = [text.as_str(), ""][usize::from(saw_tok)];
                    let end = ["\n", ""][usize::from(text.ends_with('\n'))];
                    lost |= !put_out(&mut out, capture, format_args!("{unp}{end}"));
                    saw_tok = false;
                }
                AgentEvent::Retry {
                    attempt,
                    max_attempts,
                    reason,
                } => {
                    if std::mem::take(&mut saw_tok) {
                        lost |= !put_out(&mut out, capture, format_args!("\n"));
                    }
                    lost |= !flush_out(&mut out);
                    let _ = writeln!(
                        err,
                        "openmax: {}; retrying ({attempt} of {max_attempts})",
                        one_line(reason)
                    );
                }
                ev => print_event(&mut err, ev),
            }
        }
        lost |= !flush_out(&mut out);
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
        let writer = io::BufWriter::with_capacity(64 << 10, opts.open(&path)?);
        Ok(Self {
            path,
            writer,
            write_error: None,
        })
    }
    pub(crate) fn write_fmt(&mut self, args: std::fmt::Arguments) {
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
        match self.flush_to(&mut Waiting(io::stdout())) {
            Err(e) if reader_left(&e) => Ok(false),
            res => res.map(|()| true),
        }
    }
}
impl Drop for OutputSpool {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}
fn put_out(
    out: &mut io::BufWriter<Waiting>,
    cap: &mut Option<&mut OutputSpool>,
    text: std::fmt::Arguments,
) -> bool {
    if let Some(sp) = cap.as_deref_mut() {
        sp.write_fmt(text);
        return true;
    }
    out.write_fmt(text)
        .map_or_else(|e| !reader_left(&e), |()| true)
}
fn flush_out(out: &mut io::BufWriter<Waiting>) -> bool {
    out.buffer().is_empty() || out.flush().map_or_else(|e| !reader_left(&e), |()| true)
}
struct Waiting(io::Stdout);
fn retry_wb<T>(mut f: impl FnMut() -> io::Result<T>) -> io::Result<T> {
    loop {
        match f() {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock && wait_for_room() => {}
            res => return res,
        }
    }
}
impl Write for Waiting {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        retry_wb(|| self.0.write(buf))
    }
    fn flush(&mut self) -> io::Result<()> {
        retry_wb(|| self.0.flush())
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
#[cfg(unix)]
fn poll_stdout(timeout: libc::c_int) -> (libc::c_int, libc::c_short) {
    let mut out = libc::pollfd {
        fd: 1,
        events: libc::POLLOUT,
        revents: 0,
    };
    // SAFETY: one valid pollfd.
    (unsafe { libc::poll(&mut out, 1, timeout) }, out.revents)
}
fn wait_for_room() -> bool {
    #[cfg(unix)]
    {
        poll_stdout(-1).0 >= 0 || io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    }
    #[cfg(not(unix))]
    false
}
fn reader_gone_now() -> bool {
    #[cfg(unix)]
    {
        let (rc, rev) = poll_stdout(0);
        rc > 0 && rev & (libc::POLLHUP | libc::POLLERR) != 0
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
    let (name, summary) = (clean(name), clean(summary));
    if summary.is_empty() || summary == name {
        name
    } else {
        format!("{name} {summary}")
    }
}
fn truncate_line(s: &str, max: usize) -> String {
    let flat = one_line(&crate::ui::text::strip_escapes(s));
    let t = flat.trim();
    match t.char_indices().nth(max) {
        Some(_) => format!(
            "{}…",
            t.chars().take(max.saturating_sub(1)).collect::<String>()
        ),
        None => t.into(),
    }
}
fn select_auto(core: &Core, project: &Path) -> String {
    let ask = |d: &Path| {
        core.approval_mode(d) == config::ApprovalMode::Ask
            && trust::is_trusted(&core.data_dir, d) == Ok(true)
    };
    let here = canonical_root(&std::env::current_dir().unwrap_or_default());
    let raw = std::fs::read(core.data_dir.join("trust.json")).ok();
    let store: serde_json::Value = raw
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let has = |d: &&Path| {
        store["approval_modes"]
            .get(d.to_string_lossy().as_ref())
            .is_some()
    };
    let root = canonical_root(project);
    let inner = root
        .ancestors()
        .take_while(|d| *d != here)
        .find(has)
        .filter(|d| ask(d))
        .map(Path::to_path_buf);
    let mut dirs = Vec::new();
    if ask(&here) || inner.is_none() {
        dirs.push(here.clone());
    }
    dirs.extend(inner);
    let cmds: Vec<_> = dirs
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
        _ => {
            let names = dirs
                .iter()
                .map(|d| d.display().to_string())
                .collect::<Vec<_>>()
                .join(" and ");
            let verb = ["mode governs", "modes govern"][usize::from(dirs.len() > 1)];
            format!(" for {names}, whose saved {verb} this run")
        }
    };
    format!("this run's approval mode is ask, and a print run cannot ask. To let unattended runs do this work, select auto once{named}: {}", cmds.join(" && "))
}
pub(crate) fn iteration_cap_note(cap: usize, how: &str) -> String {
    let cap = cap.max(1);
    format!(
        "reached the limit of {cap} tool-call {} for one turn. {how}",
        plural(cap, "round", "rounds")
    )
}
pub(crate) fn reply_limit_note(core: &Core, how: &str) -> String {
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
    format!("the reply reached its output limit before it finished; reasoning counts toward it. The limit is max_tokens{now}, on the model's providers.json entry, else in settings.json. {how}")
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
    async fn exit_codes_truncate_spool_and_defer_done() {
        assert_eq!(truncate_line("a\nb\rc", 10), "a b c");
        assert_eq!(
            truncate_line("\u{1b}[1m\u{1b}[31merr\u{1b}(B\u{1b}[m: x", 20),
            "err: x"
        );
        assert_eq!(truncate_line("a\u{1b}[31", 20), "a [31");
        assert_eq!(truncate_line("a\u{2028}b\u{2029}c", 20), "a b c");
        let cut = truncate_line(&"é".repeat(200), 20);
        assert!(cut.chars().count() == 20 && cut.ends_with('…'));

        let dir = crate::test_temp_dir("openmax-headless");
        std::fs::create_dir_all(&dir).unwrap();
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        let jargs = test_args(dir.clone(), true);
        for (stop, want) in [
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
        ] {
            core.send_agent(
                "s",
                AgentEvent::Done {
                    stop_reason: stop.into(),
                },
            );
            let (code, last) = run_turn_events(
                &core,
                &mut rx,
                "s",
                &jargs,
                &mut None,
                &mut None,
                RunOptions::default(),
            )
            .await;
            assert_eq!((code, last.as_deref()), (want, Some(stop)));
        }

        let chunk = "x".repeat(18 * 1024);
        for _ in 0..260 {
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
                stop_reason: "stop".into(),
            },
        );
        let sp = dir.join("out.spool");
        let mut spool = OutputSpool::create(sp.clone()).unwrap();
        assert_eq!(
            run_turn_events(
                &core,
                &mut rx,
                "s",
                &jargs,
                &mut None,
                &mut Some(&mut spool),
                RunOptions::default()
            )
            .await
            .0,
            0
        );
        let mut buf = Vec::new();
        spool.flush_to(&mut buf).unwrap();
        assert!(buf.len() > (4 << 20));
        let ls: Vec<serde_json::Value> = String::from_utf8(buf)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!((ls.len(), ls[260]["type"].as_str()), (261, Some("done")));
        drop(spool);
        assert!(!sp.exists());

        for (json, stop, want) in [(true, "max_iterations", 1), (false, "budget_exhausted", 1)] {
            core.send_agent("s", AgentEvent::Token { text: "ok".into() });
            core.send_agent(
                "s",
                AgentEvent::Done {
                    stop_reason: stop.into(),
                },
            );
            let mut d = OutputSpool::create(dir.join(format!("{json}.spool"))).unwrap();
            let a = HeadlessArgs {
                json,
                ..test_args(dir.clone(), json)
            };
            assert_eq!(
                run_turn_events(
                    &core,
                    &mut rx,
                    "s",
                    &a,
                    &mut None,
                    &mut Some(&mut d),
                    RunOptions { defer_done: true }
                )
                .await
                .0,
                4
            );
            let mut b = Vec::new();
            d.flush_to(&mut b).unwrap();
            assert_eq!(String::from_utf8(b).unwrap().lines().count(), want);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(start_paused = true)]
    async fn print_mode_waits_out_a_quiet_turn() {
        let dir = crate::test_temp_dir("openmax-headless-quiet");
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        let (mut sb, mut cap, args) = (None, None, test_args(dir.clone(), true));
        let turn = run_turn_events(
            &core,
            &mut rx,
            "s",
            &args,
            &mut sb,
            &mut cap,
            RunOptions::default(),
        );
        tokio::pin!(turn);
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(3600), &mut turn)
                .await
                .is_err()
        );
        core.send_agent(
            "s",
            AgentEvent::Done {
                stop_reason: "stop".into(),
            },
        );
        assert_eq!(turn.await.0, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn empty_token_does_not_suppress_message_done_text() {
        let dir = crate::test_temp_dir("openmax-headless-empty-tok");
        std::fs::create_dir_all(&dir).unwrap();
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        let args = test_args(dir.clone(), false);
        core.send_agent(
            "s",
            AgentEvent::Token {
                text: String::new(),
            },
        );
        core.send_agent(
            "s",
            AgentEvent::MessageDone {
                text: "final reply".into(),
            },
        );
        core.send_agent(
            "s",
            AgentEvent::Done {
                stop_reason: "stop".into(),
            },
        );
        let mut spool = OutputSpool::create(dir.join("out.spool")).unwrap();
        let (code, stop) = run_turn_events(
            &core,
            &mut rx,
            "s",
            &args,
            &mut None,
            &mut Some(&mut spool),
            RunOptions::default(),
        )
        .await;
        assert_eq!((code, stop.as_deref()), (0, Some("stop")));
        let mut buf = Vec::new();
        spool.flush_to(&mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap(), "final reply\n\n");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn call_line_and_clean_strip_terminal_escapes() {
        let s = call_line("tool\x1b[31m", "arg\x1b]52;c;abc\x07\nnext");
        assert!(!s.contains('\x1b') && !s.contains('\n') && !s.contains("52;c;"), "{s:?}");
        assert_eq!(s, "tool arg next");
    }
}
