use std::collections::HashSet;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use open_max_core::config::ApprovalMode;
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use open_max_core::{agent, sessions, templates};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, Notify};

pub const PROTO: &str = "openmax-stdio/14";
pub const PROTO_VERSION: u32 = 14;

#[derive(Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum Command {
    User { text: String },
    Approve { approval_id: String, approved: bool },
    ApprovalMode { mode: String },
    Reload,
    Fork,
    Rewind { turn: usize },
    Cancel,
    Quit,
}

pub struct StdioArgs {
    pub continue_session: bool,
    pub session: Option<String>,
    pub quit: Arc<Notify>,
}

pub async fn run(
    core: Arc<Core>,
    core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    args: StdioArgs,
) -> i32 {
    let project = crate::cwd();
    let project_key = project.display().to_string();
    let setup = {
        let (core, key, cont, named) = (
            core.clone(),
            project_key.clone(),
            args.continue_session,
            args.session.clone(),
        );
        move || open_session(&core, &key, cont, named)
    };
    let mut stop_by = None;
    let (session_id, history) =
        match crate::until_stopped(args.quit.notified(), &mut stop_by, setup).await {
            Some(Ok(opened)) => opened,
            Some(Err(code)) => return code,
            None => return crate::quit_status(),
        };
    let continued = args.continue_session;
    if stop_by.is_some() {
        if !continued {
            crate::discard_empty_session(&core, &session_id, &args.quit, stop_by).await;
        }
        return crate::quit_status();
    }
    let mut stdout = std::io::stdout();
    emit_own(&mut stdout, &hello(&session_id, &project_key, continued));
    if continued {
        emit_own(&mut stdout, &transcript(&session_id, &history));
    }
    drive(
        core,
        core_rx,
        session_id,
        project,
        spawn_stdin_reader(),
        &args.quit,
        &mut stdout,
        !continued,
    )
    .await
}

fn open_session(
    core: &Core,
    project_key: &str,
    continue_session: bool,
    named: Option<String>,
) -> Result<(String, Vec<ChatMessage>), i32> {
    let id = crate::headless::open_session(core, project_key.to_string(), continue_session, named)?;
    let fail = |e: String| {
        eprintln!("openmax: {e}");
        1
    };
    sessions::attach(core, &id).map_err(fail)?;
    let history = if continue_session {
        sessions::load_messages(core, &id)
            .map_err(fail)?
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok((id, history))
}

fn spawn_stdin_reader() -> mpsc::Receiver<Result<Command, String>> {
    // Bounded so a flooding peer hits backpressure instead of queuing unbounded replies.
    let (stdin_tx, stdin_rx) = mpsc::channel::<Result<Command, String>>(64);
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let mut reader = stdin.lock();
        let mut buf = Vec::new();
        loop {
            let parsed = match read_line_capped(&mut reader, &mut buf) {
                Ok(LineRead::Eof) => break,
                Ok(LineRead::TooLong) => Err(format!(
                    "command line exceeds {MAX_LINE_BYTES} bytes and was discarded"
                )),
                Ok(LineRead::Line) => match std::str::from_utf8(&buf) {
                    Err(e) => Err(format!("command line is not valid UTF-8: {e}")),
                    Ok(line) if line.trim().is_empty() => continue,
                    Ok(line) => serde_json::from_str::<Command>(line)
                        .map_err(|e| format!("bad command line: {e}")),
                },
                Err(e) => {
                    let _ = stdin_tx.blocking_send(Err(format!("stdin read failed: {e}")));
                    break;
                }
            };
            if stdin_tx.blocking_send(parsed).is_err() {
                break;
            }
        }
    });
    stdin_rx
}

fn decline_all(core: &Core, open: &mut HashSet<String>) {
    for id in open.drain() {
        core.respond_approval(&id, false);
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive<W: Write>(
    core: Arc<Core>,
    mut core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    mut session_id: String,
    project: PathBuf,
    mut stdin_rx: mpsc::Receiver<Result<Command, String>>,
    quit: &Notify,
    out: &mut W,
    fresh: bool,
) -> i32 {
    let initial_id = session_id.clone();
    let (mut running, mut closing, mut exit_code) = (false, false, 0i32);
    let mut open_approvals = HashSet::new();
    let mut stop_by: Option<Instant> = None;
    let (mut stopping, mut settle): (Option<i32>, Option<tokio::sync::oneshot::Receiver<()>>) =
        (None, None);
    let notified = quit.notified();
    tokio::pin!(notified);

    let code = loop {
        if let (None, Some(by)) = (stopping, stop_by) {
            closing = true;
            decline_all(&core, &mut open_approvals);
            core.cancel(&session_id);
            stopping = Some(crate::quit_status());
            settle = Some(crate::deadline(by));
        }
        if closing && !running {
            break stopping.unwrap_or(exit_code);
        }
        tokio::select! {
            _ = &mut notified, if stop_by.is_none() => stop_by = Some(Instant::now() + crate::stop_settle()),
            _ = crate::wait_opt(&mut settle), if settle.is_some() => break stopping.unwrap_or(exit_code),
            cmd = stdin_rx.recv(), if !closing => match cmd {
                None | Some(Ok(Command::Quit)) => {
                    closing = true;
                    decline_all(&core, &mut open_approvals);
                }
                Some(Err(message)) => protocol_error(out, &message),
                Some(Ok(Command::Cancel)) => core.cancel(&session_id),
                Some(Ok(Command::Approve { approval_id, approved })) => {
                    if open_approvals.remove(&approval_id) {
                        core.respond_approval(&approval_id, approved);
                    } else {
                        protocol_error(out, &format!("unknown or already settled approval_id '{approval_id}'"));
                    }
                }
                Some(Ok(Command::ApprovalMode { mode })) => {
                    let Some(parsed) = ApprovalMode::parse(&mode) else {
                        protocol_error(out, &format!("unknown approval mode '{mode}': auto|ask|readonly"));
                        continue;
                    };
                    let save = tokio::task::spawn_blocking({
                        let (core, project) = (core.clone(), project.clone());
                        move || core.set_project_approval_mode(&project, parsed)
                    });
                    let saved = tokio::select! {
                        biased;
                        saved = save => saved.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())),
                        _ = &mut notified, if stop_by.is_none() => {
                            stop_by = Some(Instant::now() + crate::stop_settle());
                            continue;
                        }
                    };
                    match saved {
                        Ok(()) => emit_own(out, &StdioLine::ApprovalMode { mode: parsed.as_str() }),
                        Err(e) => protocol_error(out, &format!("approval mode unchanged; persisting it failed: {e}")),
                    }
                }
                Some(Ok(Command::Reload | Command::Fork | Command::Rewind { .. })) if running => {
                    protocol_error(out, "a turn is in flight; wait for done");
                }
                Some(Ok(Command::Reload)) => {
                    let mut reload = tokio::spawn({
                        let (core, id, project) = (core.clone(), session_id.clone(), project.clone());
                        async move { agent::reload_session(&core, &id, &project).await }
                    });
                    let reloaded = tokio::select! {
                        biased;
                        reloaded = &mut reload => reloaded.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())),
                        _ = &mut notified, if stop_by.is_none() => {
                            reload.abort();
                            stop_by = Some(Instant::now() + crate::stop_settle());
                            break crate::quit_status();
                        }
                    };
                    match reloaded {
                        Ok((tools, skills, changes, _)) => emit_event(out, &AgentEventEnvelope {
                            session_id: session_id.clone(),
                            event: AgentEvent::Refrozen { tools, skills, changes, runs: Vec::new() },
                        }),
                        Err(e) => protocol_error(out, &e),
                    }
                }
                Some(Ok(cmd @ (Command::Fork | Command::Rewind { .. }))) => {
                    let at = match cmd {
                        Command::Rewind { turn } => sessions::ForkAt::Turn(turn),
                        _ => sessions::ForkAt::End,
                    };
                    let branch = {
                        let (core, parent) = (core.clone(), session_id.clone());
                        move || fork_session(&core, &parent, at)
                    };
                    match crate::until_stopped(&mut notified, &mut stop_by, branch).await {
                        Some(Ok(child)) => {
                            emit_own(out, &StdioLine::Forked {
                                session_id: &child.id,
                                parent_id: &session_id,
                                message_index: child.forked_from.as_ref().map_or(0, |f| f.message_index),
                            });
                            session_id = child.id;
                        }
                        Some(Err(e)) => protocol_error(out, &e),
                        None => break crate::quit_status(),
                    }
                }
                Some(Ok(Command::User { text })) => {
                    let reject = |out: &mut W, msg: &str| {
                        if running { protocol_error(out, msg) } else { refuse(out, &session_id, msg) }
                    };
                    if text.trim().is_empty() {
                        reject(out, "user text is empty");
                        continue;
                    }
                    let (core, id, project) = (core.clone(), session_id.clone(), project.clone());
                    let res = crate::until_stopped(&mut notified, &mut stop_by, move || {
                        let text = templates::expand_user_input(&core.data_dir, &project, &text);
                        if running { core.steer(&id, text) } else { agent::start_turn(core, id, project, text) }
                    })
                    .await;
                    match res {
                        Some(Ok(())) => running = true,
                        Some(Err(e)) => reject(out, &e),
                        None => break crate::quit_status(),
                    }
                }
            },
            event = core_rx.recv() => {
                let Some(env) = event else {
                    eprintln!("openmax: event channel closed");
                    break 1;
                };
                if env.session_id != session_id {
                    continue;
                }
                emit_event(out, &env);
                match &env.event {
                    AgentEvent::ApprovalRequest { approval_id, .. } if closing => core.respond_approval(approval_id, false),
                    AgentEvent::ApprovalRequest { approval_id, .. } => { open_approvals.insert(approval_id.clone()); }
                    AgentEvent::ApprovalSettled { approval_id, .. } => { open_approvals.remove(approval_id); }
                    AgentEvent::Done { stop_reason } => {
                        running = false;
                        if stop_reason == "error" {
                            exit_code = 1;
                        }
                    }
                    _ => {}
                }
            }
        }
    };
    if fresh {
        crate::discard_empty_session(&core, &initial_id, quit, stop_by).await;
    }
    code
}

// Field order matches docs/stdio-protocol.md.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StdioLine<'a> {
    Hello {
        proto: &'static str,
        protocol_version: u32,
        session_id: &'a str,
        version: &'static str,
        project: &'a str,
        continued: bool,
    },
    Transcript {
        session_id: &'a str,
        messages: Vec<TranscriptMessage<'a>>,
        truncated: bool,
    },
    ProtocolError {
        message: &'a str,
    },
    ApprovalMode {
        mode: &'a str,
    },
    Forked {
        session_id: &'a str,
        parent_id: &'a str,
        message_index: u64,
    },
}

fn fork_session(
    core: &Core,
    parent: &str,
    at: sessions::ForkAt,
) -> Result<sessions::SessionMeta, String> {
    let child =
        sessions::fork(core, parent, at).map_err(|e| sessions::refusal_with_repair(core, e))?;
    let made = |e: String| {
        format!(
            "{e}; the branch {} was made and is listed in /resume",
            child.id
        )
    };
    sessions::detach(core, parent).map_err(made)?;
    if let Err(e) = sessions::attach(core, &child.id) {
        return Err(made(match sessions::attach(core, parent) {
            Ok(()) => e,
            Err(back) => format!("{e}; reclaiming this session failed too: {back}"),
        }));
    }
    Ok(child)
}

#[derive(Serialize)]
struct TranscriptMessage<'a> {
    role: &'a str,
    content: String,
}

fn emit<W: Write>(stdout: &mut W, line: &str) {
    let _ = writeln!(stdout, "{line}");
    let _ = stdout.flush();
}

fn emit_event<W: Write>(stdout: &mut W, env: &AgentEventEnvelope) {
    if let Ok(line) = env.to_json_line() {
        emit(stdout, &line);
    }
}

fn emit_own<W: Write>(stdout: &mut W, line: &StdioLine) {
    if let Ok(text) = serde_json::to_string(line) {
        emit(stdout, &text);
    }
}

fn protocol_error<W: Write>(stdout: &mut W, message: &str) {
    emit_own(stdout, &StdioLine::ProtocolError { message });
}

fn refuse<W: Write>(stdout: &mut W, session_id: &str, message: &str) {
    protocol_error(stdout, message);
    emit_event(
        stdout,
        &AgentEventEnvelope {
            session_id: session_id.to_string(),
            event: AgentEvent::Done {
                stop_reason: "refused".into(),
            },
        },
    );
}

const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;

enum LineRead {
    Line,
    TooLong,
    Eof,
}

fn read_line_capped<R: BufRead>(reader: &mut R, buf: &mut Vec<u8>) -> std::io::Result<LineRead> {
    const LIMIT: u64 = MAX_LINE_BYTES as u64 + 1;
    buf.clear();
    let read = (&mut *reader).take(LIMIT).read_until(b'\n', buf)?;
    if read == 0 {
        return Ok(LineRead::Eof);
    }
    if buf.last() == Some(&b'\n') || read <= MAX_LINE_BYTES {
        return Ok(LineRead::Line);
    }
    let mut sink = Vec::new();
    loop {
        sink.clear();
        let more = (&mut *reader).take(LIMIT).read_until(b'\n', &mut sink)?;
        if more == 0 || sink.last() == Some(&b'\n') {
            return Ok(LineRead::TooLong);
        }
    }
}

fn hello<'a>(session_id: &'a str, project: &'a str, continued: bool) -> StdioLine<'a> {
    StdioLine::Hello {
        proto: PROTO,
        protocol_version: PROTO_VERSION,
        session_id,
        version: env!("CARGO_PKG_VERSION"),
        project,
        continued,
    }
}

const TRANSCRIPT_MSG_CHARS: usize = 4_096;
const TRANSCRIPT_TOTAL_CHARS: usize = 262_144;

fn transcript<'a>(session_id: &'a str, messages: &'a [ChatMessage]) -> StdioLine<'a> {
    let (mut out, mut total, mut truncated) = (Vec::new(), 0usize, false);
    for m in messages {
        if m.role != "user" && m.role != "assistant" {
            continue;
        }
        let Some(content) = m.content.as_deref().filter(|c| !c.trim().is_empty()) else {
            continue;
        };
        if total >= TRANSCRIPT_TOTAL_CHARS {
            truncated = true;
            break;
        }
        let mut text: String = content.chars().take(TRANSCRIPT_MSG_CHARS).collect();
        if text.len() < content.len() {
            text.push('…');
            truncated = true;
        }
        total += text.chars().count();
        out.push(TranscriptMessage {
            role: &m.role,
            content: text,
        });
    }
    StdioLine::Transcript {
        session_id,
        messages: out,
        truncated,
    }
}

pub fn validate_line(line: &str) -> Result<String, String> {
    let value: Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {e}"))?;
    let obj = value
        .as_object()
        .ok_or_else(|| "not a JSON object".to_string())?;
    if let Some(cmd) = obj.get("cmd") {
        let name = cmd.as_str().unwrap_or_default().to_string();
        serde_json::from_value::<Command>(value).map_err(|e| format!("bad command: {e}"))?;
        return Ok(format!("cmd {name}"));
    }
    let ty = obj
        .get("type")
        .and_then(|v| v.as_str())
        .ok_or_else(|| "object has neither 'cmd' nor 'type'".to_string())?;
    match ty {
        "hello" => {
            require_strings(obj, ty, &["proto", "session_id", "version", "project"])?;
            if obj.get("proto").and_then(Value::as_str) != Some(PROTO) {
                return Err(format!("unsupported proto; expected '{PROTO}'"));
            }
            if obj.get("protocol_version").and_then(Value::as_u64) != Some(u64::from(PROTO_VERSION))
            {
                return Err(format!(
                    "unsupported protocol_version; expected {PROTO_VERSION}"
                ));
            }
        }
        "protocol_error" => require_strings(obj, ty, &["message"])?,
        "approval_mode" => require_strings(obj, ty, &["mode"])?,
        "forked" => {
            require_strings(obj, ty, &["session_id", "parent_id"])?;
            if !obj.get("message_index").is_some_and(Value::is_u64) {
                return Err("forked missing integer 'message_index'".to_string());
            }
        }
        "transcript" => {
            require_strings(obj, ty, &["session_id"])?;
            let Some(messages) = obj.get("messages").and_then(Value::as_array) else {
                return Err("transcript missing array 'messages'".to_string());
            };
            if messages.iter().any(|m| {
                m.as_object()
                    .is_none_or(|m| require_strings(m, ty, &["role", "content"]).is_err())
            }) {
                return Err("transcript message missing string 'role'/'content'".to_string());
            }
        }
        _ => {
            require_strings(obj, &format!("event '{ty}'"), &["session_id"])?;
            serde_json::from_value::<AgentEvent>(value.clone())
                .map_err(|e| format!("bad event '{ty}': {e}"))?;
            return Ok(format!("event {ty}"));
        }
    }
    Ok(ty.to_string())
}

fn require_strings(
    obj: &serde_json::Map<String, Value>,
    line: &str,
    fields: &[&str],
) -> Result<(), String> {
    match fields
        .iter()
        .find(|field| !obj.get(**field).is_some_and(Value::is_string))
    {
        Some(field) => Err(format!("{line} missing string '{field}'")),
        None => Ok(()),
    }
}

pub fn run_conformance() -> i32 {
    let stdin = std::io::stdin();
    let (mut seen, mut errors) = (0usize, 0usize);
    for line in stdin.lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(e) => {
                println!("err  failed to read stdin: {e}");
                return 1;
            }
        };
        if line.trim().is_empty() {
            continue;
        }
        seen += 1;
        match validate_line(&line) {
            Ok(label) => println!("ok   {label}"),
            Err(reason) => {
                errors += 1;
                println!("err  {reason}");
            }
        }
    }
    if seen == 0 {
        println!("no protocol lines on stdin");
    }
    i32::from(errors > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_parse_and_reject_unknowns() {
        assert!(
            matches!(serde_json::from_str::<Command>(r#"{"cmd":"user","text":"hi"}"#).unwrap(), Command::User { text } if text == "hi")
        );
        assert!(matches!(
            serde_json::from_str::<Command>(
                r#"{"cmd":"approve","approval_id":"a1","approved":false}"#
            )
            .unwrap(),
            Command::Approve {
                approved: false,
                ..
            }
        ));
        assert!(matches!(
            serde_json::from_str::<Command>(r#"{"cmd":"cancel"}"#).unwrap(),
            Command::Cancel
        ));
        assert!(matches!(
            serde_json::from_str::<Command>(r#"{"cmd":"quit"}"#).unwrap(),
            Command::Quit
        ));
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"reboot"}"#).is_err());
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"cancel","note":"annotated"}"#).is_ok());
    }

    #[test]
    fn hello_line_carries_protocol_version() {
        let line = serde_json::to_string(&hello("sess-1", "/tmp/proj", false)).unwrap();
        assert_eq!(
            line,
            format!(
                r#"{{"type":"hello","proto":"{PROTO}","protocol_version":{PROTO_VERSION},"session_id":"sess-1","version":"{}","project":"/tmp/proj","continued":false}}"#,
                env!("CARGO_PKG_VERSION")
            )
        );
        assert_eq!(validate_line(&line).unwrap(), "hello");
    }

    #[test]
    fn proto_string_and_version_agree() {
        assert_eq!(PROTO, format!("openmax-stdio/{PROTO_VERSION}"));
    }

    #[test]
    fn validate_line_classifies_the_contract() {
        assert_eq!(
            validate_line(r#"{"cmd":"user","text":"hi"}"#).unwrap(),
            "cmd user"
        );
        assert_eq!(validate_line(r#"{"cmd":"cancel"}"#).unwrap(), "cmd cancel");
        assert_eq!(
            validate_line(r#"{"cmd":"approve","approval_id":"a","approved":true}"#).unwrap(),
            "cmd approve"
        );
        assert_eq!(
            validate_line(r#"{"session_id":"s1","type":"token","text":"hi"}"#).unwrap(),
            "event token"
        );
        assert_eq!(
            validate_line(r#"{"session_id":"s1","type":"done","stop_reason":"stop"}"#).unwrap(),
            "event done"
        );
        assert_eq!(
            validate_line(r#"{"session_id":"s1","type":"steer_accepted","text":"use v2"}"#)
                .unwrap(),
            "event steer_accepted"
        );
        assert_eq!(validate_line(r#"{"session_id":"s1","type":"steer_blocked","text":"use v2","reason":"no v2 here"}"#).unwrap(), "event steer_blocked");
        assert!(validate_line(
            r#"{"session_id":"s1","type":"steer_blocked","reason":"no v2 here"}"#
        )
        .is_err());
        assert_eq!(
            validate_line(r#"{"type":"protocol_error","message":"nope"}"#).unwrap(),
            "protocol_error"
        );
        assert_eq!(
            validate_line(
                r#"{"type":"forked","session_id":"s2","parent_id":"s1","message_index":3}"#
            )
            .unwrap(),
            "forked"
        );
        assert!(validate_line(r#"{"type":"forked","session_id":"s2","message_index":3}"#).is_err());
        assert!(validate_line(
            r#"{"type":"forked","session_id":"s2","parent_id":"s1","message_index":"3"}"#
        )
        .is_err());
        assert!(validate_line(r#"{"type":"hello","proto":"other/9","protocol_version":1,"session_id":"s","version":"0","project":"/p"}"#).is_err());
        assert!(validate_line(r#"{"type":"hello","proto":"openmax-stdio/1","protocol_version":99,"session_id":"s","version":"0","project":"/p"}"#).is_err());
        assert_eq!(
            validate_line(r#"{"session_id":"s1","type":"approval_request","approval_id":"a","name":"bash","summary":"ls","detail":"ls","reason":"gate","source_path":"","source_sha":""}"#).unwrap(),
            "event approval_request"
        );
        assert!(validate_line(r#"{"session_id":"s1","type":"approval_request","approval_id":"a","name":"bash","summary":"ls","detail":"ls","reason":"gate"}"#).is_err());
        assert!(validate_line(r#"{"cmd":"reboot"}"#).is_err());
        assert!(validate_line(r#"{"session_id":"s1","type":"token"}"#).is_err());
        assert!(validate_line(r#"{"type":"token","text":"hi"}"#).is_err());
        assert!(validate_line(r#"{"type":"not_a_real_event","session_id":"s1"}"#).is_err());
        assert!(validate_line(r#"{"neither":1}"#).is_err());
        assert!(validate_line("not json").is_err());
    }

    fn read_all(input: &[u8]) -> Vec<Result<String, String>> {
        let mut reader = std::io::BufReader::new(input);
        let (mut buf, mut out) = (Vec::new(), Vec::new());
        loop {
            match read_line_capped(&mut reader, &mut buf) {
                Ok(LineRead::Eof) => return out,
                Ok(LineRead::TooLong) => out.push(Err("line too long".to_string())),
                Ok(LineRead::Line) => out.push(
                    std::str::from_utf8(&buf)
                        .map(|l| l.trim().to_string())
                        .map_err(|e| e.to_string()),
                ),
                Err(e) => {
                    out.push(Err(e.to_string()));
                    return out;
                }
            }
        }
    }

    #[test]
    fn an_oversized_line_is_refused_without_losing_the_next_command() {
        let mut input = Vec::new();
        input.extend_from_slice(br#"{"cmd":"cancel"}"#);
        input.push(b'\n');
        input.extend_from_slice(&vec![b'x'; MAX_LINE_BYTES + 64]);
        input.push(b'\n');
        input.extend_from_slice(br#"{"cmd":"quit"}"#);
        input.push(b'\n');

        let mut reader = std::io::BufReader::new(input.as_slice());
        let (mut buf, mut seen) = (Vec::new(), Vec::new());
        loop {
            match read_line_capped(&mut reader, &mut buf).unwrap() {
                LineRead::Eof => break,
                LineRead::TooLong => seen.push("too-long".to_string()),
                LineRead::Line => seen.push(String::from_utf8_lossy(&buf).trim().to_string()),
            }
            assert!(buf.len() <= MAX_LINE_BYTES + 1, "buffer must stay capped");
        }
        assert_eq!(
            seen,
            vec![r#"{"cmd":"cancel"}"#, "too-long", r#"{"cmd":"quit"}"#]
        );
    }

    #[test]
    fn a_line_exactly_at_the_cap_is_accepted() {
        for (content_len, expect_line) in [
            (MAX_LINE_BYTES - 1, true),
            (MAX_LINE_BYTES, true),
            (MAX_LINE_BYTES + 1, false),
        ] {
            let mut input = vec![b'x'; content_len];
            input.push(b'\n');
            let mut reader = std::io::BufReader::new(input.as_slice());
            let mut buf = Vec::new();
            let got = read_line_capped(&mut reader, &mut buf).unwrap();
            assert_eq!(
                matches!(got, LineRead::Line),
                expect_line,
                "a {content_len} byte line was classified wrong"
            );
            if expect_line {
                assert_eq!(buf.len(), content_len + 1);
            }
        }
    }

    #[test]
    fn a_line_without_a_trailing_newline_still_arrives() {
        let mut reader = std::io::BufReader::new(&br#"{"cmd":"quit"}"#[..]);
        let mut buf = Vec::new();
        assert!(matches!(
            read_line_capped(&mut reader, &mut buf).unwrap(),
            LineRead::Line
        ));
        assert_eq!(buf, br#"{"cmd":"quit"}"#);
        assert!(matches!(
            read_line_capped(&mut reader, &mut buf).unwrap(),
            LineRead::Eof
        ));
    }

    #[test]
    fn invalid_utf8_is_one_bad_line_not_a_dead_session() {
        let input: Vec<u8> = b"{\"cmd\":\"cancel\"}\n\xff\xfe\n{\"cmd\":\"quit\"}\n".to_vec();
        let results = read_all(&input);
        assert_eq!(results.len(), 3);
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
        assert!(results[2].is_ok());
    }

    #[test]
    fn transcript_line_is_bounded_and_validates() {
        use open_max_core::types::ChatMessage;
        let mk = |role: &str, content: &str| ChatMessage {
            role: role.into(),
            content: Some(content.into()),
            tool_calls: None,
            tool_call_id: None,
            reasoning_content: None,
            reasoning: None,
            reasoning_details: None,
            reasoning_origin: None,
            effort: None,
            harness_note: false,
            archived_tool_output: None,
            images: None,
        };
        let messages = vec![
            mk("system", "hidden"),
            mk("user", "hello"),
            mk("assistant", &"x".repeat(TRANSCRIPT_MSG_CHARS + 10)),
            mk("tool", "internals"),
        ];
        let line = serde_json::to_string(&transcript("s1", &messages)).unwrap();
        let t: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(t["type"], "transcript");
        let out = t["messages"].as_array().unwrap();
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["role"], "user");
        assert!(out[1]["content"].as_str().unwrap().chars().count() <= TRANSCRIPT_MSG_CHARS + 1);
        assert_eq!(t["truncated"], true);
        assert_eq!(validate_line(&line).unwrap(), "transcript");
        for messages in [r#"[1]"#, r#"["hello"]"#, r#"[{"role":"user"}]"#] {
            let line =
                format!(r#"{{"type":"transcript","session_id":"s1","messages":{messages}}}"#);
            assert_eq!(
                validate_line(&line).unwrap_err(),
                "transcript message missing string 'role'/'content'",
                "{messages}"
            );
        }
        assert_eq!(
            serde_json::to_string(&transcript("s1", &messages[..2])).unwrap(),
            r#"{"type":"transcript","session_id":"s1","messages":[{"role":"user","content":"hello"}],"truncated":false}"#
        );
    }

    async fn drive_commands(commands: Vec<Command>) -> (Vec<serde_json::Value>, i32, Arc<Core>) {
        let (lines, code, core, dir) = drive_in_project(|_| {}, false, commands).await;
        let _ = std::fs::remove_dir_all(dir);
        (lines, code, core)
    }

    async fn drive_in_project(
        prepare: impl FnOnce(&std::path::Path),
        seeded: bool,
        commands: Vec<Command>,
    ) -> (Vec<serde_json::Value>, i32, Arc<Core>, PathBuf) {
        let dir = crate::test_temp_dir("openmax-stdio");
        let (core, core_rx) = Core::new(dir.clone()).unwrap();
        prepare(&dir);
        let meta = sessions::create(&core, dir.display().to_string()).unwrap();
        if seeded {
            let mut persisted = 0usize;
            let seed = [open_max_core::types::ChatMessage::system("sys")];
            assert!(sessions::save_messages(
                &core,
                &meta.id,
                &seed,
                &mut persisted,
                false
            ));
        }
        let (tx, rx) = mpsc::channel(64);
        for cmd in commands {
            tx.send(Ok(cmd)).await.unwrap();
        }
        drop(tx);
        let mut out = Vec::new();
        let quit = Notify::new();
        let code = drive(
            core.clone(),
            core_rx,
            meta.id,
            dir.clone(),
            rx,
            &quit,
            &mut out,
            true,
        )
        .await;
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (lines, code, core, dir)
    }

    #[tokio::test]
    async fn a_template_invocation_expands_before_the_turn_starts() {
        let (lines, _code, core, dir) = drive_in_project(
            |root| {
                open_max_core::trust::trust_project(root, root).unwrap();
                let prompts = root.join(".agents").join("prompts");
                std::fs::create_dir_all(&prompts).unwrap();
                std::fs::write(
                    prompts.join("omx-stdio-greet.md"),
                    "MARKER: greet $ARGUMENTS\n",
                )
                .unwrap();
            },
            true,
            vec![Command::User {
                text: "/omx-stdio-greet world".into(),
            }],
        )
        .await;

        let title = sessions::latest(&core, &dir.display().to_string())
            .unwrap()
            .unwrap()
            .title;
        assert_eq!(title, "MARKER: greet world");
        let errors: Vec<&str> = lines
            .iter()
            .filter(|l| l["type"] == "error")
            .filter_map(|l| l["message"].as_str())
            .collect();
        assert!(
            !errors.is_empty()
                && errors
                    .iter()
                    .all(|m| m.contains("no endpoint, model or context window configured")),
            "{errors:?}"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_fork_releases_the_original_or_switches_nothing() {
        use open_max_core::types::ChatMessage;
        let dir = crate::test_temp_dir("openmax-stdio-fork");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let parent = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        sessions::attach(&core, &parent).unwrap();
        assert!(sessions::save_messages(
            &core,
            &parent,
            &[ChatMessage::system("sys"), ChatMessage::user("hi")],
            &mut 0,
            true
        ));
        let (other, _other_rx) = Core::new(dir.clone()).unwrap();

        let busy = core.sessions.try_lock().unwrap();
        let err = fork_session(&core, &parent, sessions::ForkAt::End).unwrap_err();
        drop(busy);
        let listed = sessions::list(&core, &dir.display().to_string()).unwrap();
        let stray = listed
            .into_iter()
            .find(|m| m.forked_from.is_some())
            .unwrap()
            .id;
        assert!(
            err.contains(&format!(
                "the branch {stray} was made and is listed in /resume"
            )),
            "{err}"
        );
        assert!(sessions::attach(&other, &parent).is_err());
        sessions::attach(&other, &stray).expect("the branch is left free");
        sessions::detach(&other, &stray).unwrap();

        let child = fork_session(&core, &parent, sessions::ForkAt::End).unwrap();
        assert_eq!(child.forked_from.unwrap().message_index, 2);
        sessions::attach(&other, &parent).expect("the original is released");
        assert!(sessions::attach(&other, &child.id).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_client_that_quits_before_any_turn_leaves_no_session_behind() {
        let (_lines, code, core, dir) = drive_in_project(|_| {}, false, vec![Command::Quit]).await;
        assert_eq!(code, 0);
        assert!(sessions::list(&core, &dir.display().to_string())
            .unwrap()
            .is_empty());
        let _ = std::fs::remove_dir_all(dir);

        let (_lines, _code, core, dir) = drive_in_project(|_| {}, true, vec![Command::Quit]).await;
        assert_eq!(
            sessions::list(&core, &dir.display().to_string())
                .unwrap()
                .len(),
            1
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn empty_user_text_is_refused_with_a_terminator() {
        let (lines, code, _core) = drive_commands(vec![Command::User { text: "  ".into() }]).await;
        assert_eq!(lines[0]["type"], "protocol_error");
        assert_eq!(lines[1]["type"], "done");
        assert_eq!(lines[1]["stop_reason"], "refused");
        assert_eq!(code, 0);
    }

    #[tokio::test]
    async fn a_user_turn_in_an_untrusted_project_is_refused_not_hung() {
        let (lines, _code, _core) = drive_commands(vec![Command::User { text: "hi".into() }]).await;
        assert_eq!(lines[0]["type"], "protocol_error");
        assert_eq!(lines[1]["type"], "done");
        assert_eq!(lines[1]["stop_reason"], "refused");
    }

    #[tokio::test]
    async fn an_unissued_approval_id_is_a_protocol_error() {
        let (lines, _code, _core) = drive_commands(vec![Command::Approve {
            approval_id: "ghost".into(),
            approved: true,
        }])
        .await;
        assert_eq!(lines[0]["type"], "protocol_error");
        assert!(lines[0]["message"].as_str().unwrap().contains("ghost"));
    }

    #[tokio::test]
    async fn approval_mode_command_persists_and_acknowledges() {
        let (lines, _code, core, dir) = drive_in_project(
            |root| {
                open_max_core::trust::trust_project(root, root).unwrap();
            },
            false,
            vec![
                Command::ApprovalMode {
                    mode: "auto".into(),
                },
                Command::ApprovalMode {
                    mode: "sometimes".into(),
                },
            ],
        )
        .await;
        assert_eq!(lines[0]["type"], "approval_mode");
        assert_eq!(lines[0]["mode"], "auto");
        assert_eq!(lines[1]["type"], "protocol_error");
        assert_eq!(
            core.approval_mode(&dir),
            open_max_core::config::ApprovalMode::Auto
        );
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&dir),
            open_max_core::config::ApprovalMode::Auto
        );
        assert_eq!(
            core.settings.lock().unwrap().approval_mode,
            open_max_core::config::ApprovalMode::Ask
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    fn accepted_commands() -> Vec<String> {
        [
            r#"{"cmd":"user","text":"hi"}"#,
            r#"{"cmd":"approve","approval_id":"a","approved":true}"#,
            r#"{"cmd":"approval_mode","mode":"auto"}"#,
            r#"{"cmd":"reload"}"#,
            r#"{"cmd":"fork"}"#,
            r#"{"cmd":"rewind","turn":1}"#,
            r#"{"cmd":"cancel"}"#,
            r#"{"cmd":"quit"}"#,
        ]
        .iter()
        .map(|line| {
            validate_line(line)
                .expect(line)
                .strip_prefix("cmd ")
                .unwrap()
                .to_string()
        })
        .collect()
    }

    #[test]
    fn the_spec_names_every_command_and_bespoke_line() {
        let text = open_max_core::spec::render("stdio").unwrap();
        for name in accepted_commands() {
            assert!(
                text.contains(&format!("\"cmd\":\"{name}\"")),
                "--spec stdio never names command '{name}'"
            );
        }
        for ty in [
            "hello",
            "protocol_error",
            "approval_mode",
            "transcript",
            "forked",
        ] {
            assert!(
                text.contains(&format!("\"type\":\"{ty}\"")),
                "--spec stdio never names bespoke line '{ty}'"
            );
        }
    }

    #[test]
    fn help_names_every_command() {
        let help = crate::HELP;
        let start = help.find("--stdio ").expect("--stdio is documented");
        let open = help[start..]
            .find(r#"{"cmd":"#)
            .expect("--stdio lists its commands")
            + start
            + r#"{"cmd":"#.len();
        let close = help[open..].find('}').expect("the list closes") + open;
        let mut listed: Vec<&str> = help[open..close]
            .split('|')
            .map(|name| name.trim().trim_matches('"'))
            .collect();
        listed.sort_unstable();
        let mut accepted = accepted_commands();
        accepted.sort_unstable();
        assert_eq!(listed, accepted);
    }

    #[test]
    fn a_refused_user_command_is_terminated_by_done() {
        let env = AgentEventEnvelope {
            session_id: "s1".into(),
            event: AgentEvent::Done {
                stop_reason: "refused".into(),
            },
        };
        let line = serde_json::to_string(&env).unwrap();
        assert_eq!(validate_line(&line).unwrap(), "event done");
        assert!(line.contains(r#""session_id":"s1""#), "{line}");
    }
}
