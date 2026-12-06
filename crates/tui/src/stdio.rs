use std::collections::HashSet;
use std::io::{BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use open_max_core::{agent, config::ApprovalMode, sessions, state::Core, templates};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, Notify};

pub const PROTO: &str = "openmax-stdio/14";
pub const PROTO_VERSION: u32 = 14;
const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
const TRANSCRIPT_MSG_CHARS: usize = 4_096;
const TRANSCRIPT_TOTAL_CHARS: usize = 262_144;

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
    let key = project.display().to_string();
    let (c, k, cont, named) = (
        core.clone(),
        key.clone(),
        args.continue_session,
        args.session.clone(),
    );
    let mut stop_by = None;
    let job = move || open_session(&c, &k, cont, named);
    let (sid, history) = match crate::until_stopped(args.quit.notified(), &mut stop_by, job).await {
        Some(Ok(o)) => o,
        Some(Err(code)) => return code,
        None => return crate::quit_status(),
    };
    if stop_by.is_some() {
        if !cont {
            crate::discard_empty_session(&core, &sid, &args.quit, stop_by).await;
        }
        let _ = sessions::detach(&core, &sid);
        return crate::quit_status();
    }
    let mut out = std::io::stdout();
    emit_own(&mut out, &hello(&sid, &key, cont));
    if cont {
        emit_own(&mut out, &transcript(&sid, &history));
    }
    drive(
        core,
        core_rx,
        sid,
        project,
        spawn_stdin_reader(),
        &args.quit,
        &mut out,
        !cont,
    )
    .await
}
fn open_session(
    core: &Core,
    key: &str,
    cont: bool,
    named: Option<String>,
) -> Result<(String, Vec<ChatMessage>), i32> {
    let id = crate::headless::open_session(core, key.into(), cont, named)?;
    let fail = |e: String| {
        eprintln!("openmax: {e}");
        1
    };
    sessions::attach(core, &id).map_err(fail)?;
    let history = if cont {
        sessions::load_messages(core, &id)
            .map_err(|e| {
                let _ = sessions::detach(core, &id);
                fail(e)
            })?
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    Ok((id, history))
}
fn spawn_stdin_reader() -> mpsc::Receiver<Result<Command, String>> {
    let (tx, rx) = mpsc::channel(64);
    std::thread::spawn(move || {
        let (stdin, mut buf) = (std::io::stdin(), Vec::new());
        let mut rd = stdin.lock();
        loop {
            let parsed = match read_line_capped(&mut rd, &mut buf) {
                Ok(LineRead::Eof) => break,
                Ok(LineRead::TooLong) => Err(format!(
                    "command line exceeds {MAX_LINE_BYTES} bytes and was discarded"
                )),
                Ok(LineRead::Line) => match std::str::from_utf8(&buf) {
                    Err(e) => Err(format!("command line is not valid UTF-8: {e}")),
                    Ok(l) if l.trim().is_empty() => continue,
                    Ok(l) => serde_json::from_str(l).map_err(|e| format!("bad command line: {e}")),
                },
                Err(e) => {
                    let _ = tx.blocking_send(Err(format!("stdin read failed: {e}")));
                    break;
                }
            };
            if tx.blocking_send(parsed).is_err() {
                break;
            }
        }
    });
    rx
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
    mut sid: String,
    project: PathBuf,
    mut stdin_rx: mpsc::Receiver<Result<Command, String>>,
    quit: &Notify,
    out: &mut W,
    fresh: bool,
) -> i32 {
    let initial_id = sid.clone();
    let (mut running, mut closing, mut exit_code) = (false, false, 0i32);
    let (mut open, mut stop_by, mut stopping, mut settle) = (HashSet::new(), None, None, None);
    let notified = quit.notified();
    tokio::pin!(notified);
    let code = loop {
        if let (None, Some(by)) = (stopping, stop_by) {
            closing = true;
            decline_all(&core, &mut open);
            core.cancel(&sid);
            (stopping, settle) = (Some(crate::quit_status()), Some(crate::deadline(by)));
        }
        if closing && !running {
            break stopping.unwrap_or(exit_code);
        }
        tokio::select! {
            _ = &mut notified, if stop_by.is_none() => stop_by = Some(Instant::now() + crate::stop_settle()),
            _ = crate::wait_opt(&mut settle), if settle.is_some() => break stopping.unwrap_or(exit_code),
            cmd = stdin_rx.recv(), if !closing => match cmd {
                None | Some(Ok(Command::Quit)) => { closing = true; decline_all(&core, &mut open); }
                Some(Err(m)) => protocol_error(out, &m),
                Some(Ok(Command::Cancel)) => core.cancel(&sid),
                Some(Ok(Command::Approve { approval_id, approved })) => {
                    if open.remove(&approval_id) {
                        core.respond_approval(&approval_id, approved);
                    } else {
                        protocol_error(out, &format!("unknown or already settled approval_id '{approval_id}'"));
                    }
                }
                Some(Ok(Command::ApprovalMode { mode })) => {
                    let Some(m) = ApprovalMode::parse(&mode) else {
                        protocol_error(out, &format!("unknown approval mode '{mode}': auto|ask|readonly"));
                        continue;
                    };
                    let (c, p) = (core.clone(), project.clone());
                    let job = move || c.set_project_approval_mode(&p, m);
                    match crate::until_stopped(&mut notified, &mut stop_by, job).await {
                        Some(Ok(())) => emit_own(out, &StdioLine::ApprovalMode { mode: m.as_str() }),
                        Some(Err(e)) => protocol_error(out, &format!("approval mode unchanged; persisting it failed: {e}")),
                        None => { decline_all(&core, &mut open); core.cancel(&sid); break crate::quit_status(); }
                    }
                }
                Some(Ok(Command::Reload | Command::Fork | Command::Rewind { .. })) if running => {
                    protocol_error(out, "a turn is in flight; wait for done");
                }
                Some(Ok(Command::Reload)) => {
                    let (c, id, p) = (core.clone(), sid.clone(), project.clone());
                    let mut job = tokio::spawn(async move { agent::reload_session(&c, &id, &p).await });
                    let res = tokio::select! {
                        biased;
                        r = &mut job => r.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())),
                        _ = &mut notified, if stop_by.is_none() => {
                            job.abort();
                            stop_by = Some(Instant::now() + crate::stop_settle());
                            break crate::quit_status();
                        }
                    };
                    match res {
                        Ok((tools, skills, changes, _)) => {
                            let event = AgentEvent::Refrozen { tools, skills, changes, runs: Vec::new() };
                            emit_event(out, &AgentEventEnvelope { session_id: sid.clone(), event });
                        }
                        Err(e) => protocol_error(out, &e),
                    }
                }
                Some(Ok(cmd @ (Command::Fork | Command::Rewind { .. }))) => {
                    let at = match cmd { Command::Rewind { turn } => sessions::ForkAt::Turn(turn), _ => sessions::ForkAt::End };
                    let (c, par) = (core.clone(), sid.clone());
                    let job = move || fork_session(&c, &par, at);
                    match crate::until_stopped(&mut notified, &mut stop_by, job).await {
                        Some(Ok(ch)) => {
                            let idx = ch.forked_from.as_ref().map_or(0, |f| f.message_index);
                            emit_own(out, &StdioLine::Forked { session_id: &ch.id, parent_id: &sid, message_index: idx });
                            sid = ch.id;
                        }
                        Some(Err(e)) => protocol_error(out, &e),
                        None => break crate::quit_status(),
                    }
                }
                Some(Ok(Command::User { text })) => {
                    let reject = |out: &mut W, m: &str| if running { protocol_error(out, m) } else { refuse(out, &sid, m) };
                    if text.trim().is_empty() { reject(out, "user text is empty"); continue; }
                    let (c, id, p) = (core.clone(), sid.clone(), project.clone());
                    let job = move || {
                        let t = templates::expand_user_input(&c.data_dir, &p, &text);
                        if running { c.steer(&id, t) } else { agent::start_turn(c, id, p, t) }
                    };
                    match crate::until_stopped(&mut notified, &mut stop_by, job).await {
                        Some(Ok(())) => running = true,
                        Some(Err(e)) => reject(out, &e),
                        None => break crate::quit_status(),
                    }
                }
            },
            ev = core_rx.recv() => {
                let Some(env) = ev else { eprintln!("openmax: event channel closed"); break 1; };
                if env.session_id != sid { continue; }
                emit_event(out, &env);
                match &env.event {
                    AgentEvent::ApprovalRequest { approval_id, .. } if closing => core.respond_approval(approval_id, false),
                    AgentEvent::ApprovalRequest { approval_id, .. } => { open.insert(approval_id.clone()); }
                    AgentEvent::ApprovalSettled { approval_id, .. } => { open.remove(approval_id); }
                    AgentEvent::Done { stop_reason } => {
                        running = false;
                        if stop_reason == "error" { exit_code = 1; }
                    }
                    _ => {}
                }
            }
        }
    };
    if fresh {
        crate::discard_empty_session(&core, &initial_id, quit, stop_by).await;
    }
    let _ = sessions::detach(&core, &sid);
    if sid != initial_id {
        let _ = sessions::detach(&core, &initial_id);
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
    let ch =
        sessions::fork(core, parent, at).map_err(|e| sessions::refusal_with_repair(core, e))?;
    let made = |e: String| {
        format!(
            "{e}; the branch {} was made and is listed in /resume",
            ch.id
        )
    };
    sessions::detach(core, parent).map_err(made)?;
    if let Err(e) = sessions::attach(core, &ch.id) {
        let msg = match sessions::attach(core, parent) {
            Ok(()) => e,
            Err(b) => format!("{e}; reclaiming this session failed too: {b}"),
        };
        return Err(made(msg));
    }
    Ok(ch)
}
#[derive(Serialize)]
struct TranscriptMessage<'a> {
    role: &'a str,
    content: String,
}
fn emit<W: Write>(out: &mut W, line: &str) {
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}
fn emit_event<W: Write>(out: &mut W, env: &AgentEventEnvelope) {
    if let Ok(l) = env.to_json_line() {
        emit(out, &l);
    }
}
fn emit_own<W: Write>(out: &mut W, line: &StdioLine) {
    if let Ok(t) = serde_json::to_string(line) {
        emit(out, &t);
    }
}
fn protocol_error<W: Write>(out: &mut W, message: &str) {
    emit_own(out, &StdioLine::ProtocolError { message });
}
fn refuse<W: Write>(out: &mut W, sid: &str, message: &str) {
    protocol_error(out, message);
    let event = AgentEvent::Done {
        stop_reason: "refused".into(),
    };
    emit_event(
        out,
        &AgentEventEnvelope {
            session_id: sid.into(),
            event,
        },
    );
}
enum LineRead {
    Line,
    TooLong,
    Eof,
}
fn read_line_capped<R: BufRead>(rd: &mut R, buf: &mut Vec<u8>) -> std::io::Result<LineRead> {
    const LIMIT: u64 = MAX_LINE_BYTES as u64 + 1;
    buf.clear();
    let n = (&mut *rd).take(LIMIT).read_until(b'\n', buf)?;
    if n == 0 {
        return Ok(LineRead::Eof);
    }
    if buf.last() == Some(&b'\n') || n <= MAX_LINE_BYTES {
        return Ok(LineRead::Line);
    }
    let mut sink = Vec::new();
    loop {
        sink.clear();
        if (&mut *rd).take(LIMIT).read_until(b'\n', &mut sink)? == 0 || sink.last() == Some(&b'\n')
        {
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
fn transcript<'a>(session_id: &'a str, messages: &'a [ChatMessage]) -> StdioLine<'a> {
    let (mut out, mut total, mut truncated) = (Vec::new(), 0usize, false);
    for m in messages {
        if m.role != "user" && m.role != "assistant" {
            continue;
        }
        let Some(c) = m.content.as_deref().filter(|c| !c.trim().is_empty()) else {
            continue;
        };
        if total >= TRANSCRIPT_TOTAL_CHARS {
            truncated = true;
            break;
        }
        let mut content: String = c.chars().take(TRANSCRIPT_MSG_CHARS).collect();
        if content.len() < c.len() {
            content.push('…');
            truncated = true;
        }
        total += content.chars().count();
        out.push(TranscriptMessage {
            role: &m.role,
            content,
        });
    }
    StdioLine::Transcript {
        session_id,
        messages: out,
        truncated,
    }
}
pub fn validate_line(line: &str) -> Result<String, String> {
    const OWN: &[(&str, &[&str])] = &[
        ("hello", &["proto", "session_id", "version", "project"]),
        ("protocol_error", &["message"]),
        ("approval_mode", &["mode"]),
        ("forked", &["session_id", "parent_id"]),
        ("transcript", &["session_id"]),
    ];
    let val: Value = serde_json::from_str(line).map_err(|e| format!("not JSON: {e}"))?;
    let obj = val.as_object().ok_or("not a JSON object")?;
    if let Some(cmd) = obj.get("cmd") {
        let name = cmd.as_str().unwrap_or_default().to_string();
        serde_json::from_value::<Command>(val).map_err(|e| format!("bad command: {e}"))?;
        return Ok(format!("cmd {name}"));
    }
    let ty = obj
        .get("type")
        .and_then(Value::as_str)
        .ok_or("object has neither 'cmd' nor 'type'")?;
    let Some(&(_, req)) = OWN.iter().find(|&&(k, _)| k == ty) else {
        require_strings(obj, &format!("event '{ty}'"), &["session_id"])?;
        serde_json::from_value::<AgentEvent>(val.clone())
            .map_err(|e| format!("bad event '{ty}': {e}"))?;
        return Ok(format!("event {ty}"));
    };
    require_strings(obj, ty, req)?;
    match ty {
        "hello" if obj.get("proto").and_then(Value::as_str) != Some(PROTO) => {
            return Err(format!("unsupported proto; expected '{PROTO}'"));
        }
        "hello"
            if obj.get("protocol_version").and_then(Value::as_u64)
                != Some(u64::from(PROTO_VERSION)) =>
        {
            return Err(format!(
                "unsupported protocol_version; expected {PROTO_VERSION}"
            ));
        }
        "forked" if !obj.get("message_index").is_some_and(Value::is_u64) => {
            return Err("forked missing integer 'message_index'".into());
        }
        "transcript" => {
            let ms = obj
                .get("messages")
                .and_then(Value::as_array)
                .ok_or("transcript missing array 'messages'")?;
            let bad = |m: &Value| {
                m.as_object()
                    .is_none_or(|o| require_strings(o, ty, &["role", "content"]).is_err())
            };
            if ms.iter().any(bad) {
                return Err("transcript message missing string 'role'/'content'".into());
            }
        }
        _ => {}
    }
    Ok(ty.into())
}
fn require_strings(
    obj: &serde_json::Map<String, Value>,
    line: &str,
    fields: &[&str],
) -> Result<(), String> {
    match fields
        .iter()
        .find(|&&f| !obj.get(f).is_some_and(Value::is_string))
    {
        Some(f) => Err(format!("{line} missing string '{f}'")),
        None => Ok(()),
    }
}
pub fn run_conformance() -> i32 {
    let (mut seen, mut errs) = (0usize, 0usize);
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else {
            println!("err  failed to read stdin: {}", line.unwrap_err());
            return 1;
        };
        if line.trim().is_empty() {
            continue;
        }
        seen += 1;
        match validate_line(&line) {
            Ok(lbl) => println!("ok   {lbl}"),
            Err(why) => {
                errs += 1;
                println!("err  {why}");
            }
        }
    }
    if seen == 0 {
        println!("no protocol lines on stdin");
    }
    i32::from(errs > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_validation_capped_reader_and_bounded_transcript() {
        assert_eq!(PROTO, format!("openmax-stdio/{PROTO_VERSION}"));
        let h = serde_json::to_string(&hello("s1", "/tmp/p", false)).unwrap();
        assert_eq!(validate_line(&h).unwrap(), "hello");
        assert!(serde_json::from_str::<Command>(r#"{"cmd":"cancel","x":1}"#).is_ok());

        for (line, want) in [
            (r#"{"cmd":"user","text":"hi"}"#, "cmd user"),
            (
                r#"{"cmd":"approve","approval_id":"a","approved":true}"#,
                "cmd approve",
            ),
            (
                r#"{"cmd":"approval_mode","mode":"auto"}"#,
                "cmd approval_mode",
            ),
            (r#"{"cmd":"fork"}"#, "cmd fork"),
            (r#"{"cmd":"rewind","turn":1}"#, "cmd rewind"),
            (
                r#"{"session_id":"s1","type":"done","stop_reason":"refused"}"#,
                "event done",
            ),
            (
                r#"{"session_id":"s1","type":"steer_blocked","text":"v","reason":"no"}"#,
                "event steer_blocked",
            ),
            (
                r#"{"session_id":"s1","type":"approval_request","approval_id":"a","name":"b","summary":"s","detail":"d","reason":"g","source_path":"","source_sha":""}"#,
                "event approval_request",
            ),
            (
                r#"{"type":"protocol_error","message":"no"}"#,
                "protocol_error",
            ),
            (
                r#"{"type":"forked","session_id":"s2","parent_id":"s1","message_index":3}"#,
                "forked",
            ),
        ] {
            assert_eq!(validate_line(line).unwrap(), want);
        }
        for bad in [
            r#"{"cmd":"reboot"}"#,
            r#"{"session_id":"s1","type":"steer_blocked","reason":"no"}"#,
            r#"{"type":"forked","session_id":"s2","parent_id":"s1","message_index":"3"}"#,
            r#"{"type":"hello","proto":"other/9","protocol_version":1,"session_id":"s","version":"0","project":"/p"}"#,
            r#"{"session_id":"s1","type":"approval_request","approval_id":"a","name":"b","summary":"s","detail":"d","reason":"g"}"#,
            r#"{"type":"token","text":"hi"}"#,
            r#"{"type":"nope","session_id":"s1"}"#,
            "not json",
        ] {
            assert!(validate_line(bad).is_err(), "{bad}");
        }

        let mut raw = br#"{"cmd":"cancel"}"#.to_vec();
        raw.push(b'\n');
        raw.extend_from_slice(&vec![b'x'; MAX_LINE_BYTES + 64]);
        raw.extend_from_slice(b"\n\xff\xfe\n");
        raw.extend_from_slice(br#"{"cmd":"quit"}"#);
        let mut r = std::io::BufReader::new(raw.as_slice());
        let (mut buf, mut seen) = (Vec::new(), Vec::<String>::new());
        loop {
            match read_line_capped(&mut r, &mut buf).unwrap() {
                LineRead::Eof => break,
                LineRead::TooLong => seen.push("too-long".into()),
                LineRead::Line => seen
                    .push(std::str::from_utf8(&buf).map_or("bad-utf8".into(), |s| s.trim().into())),
            }
            assert!(buf.len() <= MAX_LINE_BYTES + 1);
        }
        assert_eq!(
            seen,
            [
                r#"{"cmd":"cancel"}"#,
                "too-long",
                "bad-utf8",
                r#"{"cmd":"quit"}"#
            ]
        );
        for (len, ok) in [(MAX_LINE_BYTES, true), (MAX_LINE_BYTES + 1, false)] {
            let mut l = vec![b'x'; len];
            l.push(b'\n');
            assert_eq!(
                matches!(
                    read_line_capped(&mut std::io::BufReader::new(l.as_slice()), &mut Vec::new())
                        .unwrap(),
                    LineRead::Line
                ),
                ok
            );
        }

        use open_max_core::types::ChatMessage;
        let msgs = [
            ChatMessage::system("h"),
            ChatMessage::user("hi"),
            ChatMessage::assistant(Some("x".repeat(TRANSCRIPT_MSG_CHARS + 10)), None),
            ChatMessage::tool("c1", "int"),
        ];
        let line = serde_json::to_string(&transcript("s1", &msgs)).unwrap();
        let t: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            (
                t["messages"].as_array().unwrap().len(),
                t["truncated"].as_bool()
            ),
            (2, Some(true))
        );
        assert_eq!(validate_line(&line).unwrap(), "transcript");
        assert!(validate_line(
            r#"{"type":"transcript","session_id":"s1","messages":[{"role":"user"}]}"#
        )
        .is_err());
    }

    #[tokio::test]
    async fn drive_refusals_templates_approval_mode_and_fork_lock_release() {
        async fn run_drive(
            prep: impl FnOnce(&std::path::Path),
            seed: bool,
            cmds: Vec<Command>,
        ) -> (Vec<serde_json::Value>, i32, Arc<Core>, PathBuf) {
            let dir = crate::test_temp_dir("openmax-stdio");
            let (core, rx) = Core::new(dir.clone()).unwrap();
            prep(&dir);
            let meta = sessions::create(&core, dir.display().to_string()).unwrap();
            if seed {
                let s = [open_max_core::types::ChatMessage::system("sys")];
                assert!(sessions::save_messages(&core, &meta.id, &s, &mut 0, false));
            }
            let (tx, crx) = mpsc::channel(32);
            for c in cmds {
                tx.send(Ok(c)).await.unwrap();
            }
            drop(tx);
            let mut out = Vec::new();
            let code = drive(
                core.clone(),
                rx,
                meta.id,
                dir.clone(),
                crx,
                &Notify::new(),
                &mut out,
                true,
            )
            .await;
            let ls = String::from_utf8(out)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            (ls, code, core, dir)
        }

        let (_, code, core, dir) = run_drive(|_| {}, false, vec![Command::Quit]).await;
        assert!(
            code == 0
                && sessions::list(&core, &dir.display().to_string())
                    .unwrap()
                    .is_empty()
        );
        let _ = std::fs::remove_dir_all(dir);

        let (ls, code, _, dir) = run_drive(
            |_| {},
            false,
            vec![
                Command::User { text: "  ".into() },
                Command::User { text: "hi".into() },
                Command::Approve {
                    approval_id: "ghost".into(),
                    approved: true,
                },
            ],
        )
        .await;
        assert_eq!(
            (code, ls[0]["type"].as_str(), ls[1]["stop_reason"].as_str()),
            (0, Some("protocol_error"), Some("refused"))
        );
        assert!(ls[4]["message"].as_str().unwrap().contains("ghost"));
        let _ = std::fs::remove_dir_all(dir);

        let (ls, _, core, dir) = run_drive(
            |root| {
                open_max_core::trust::trust_project(root, root).unwrap();
                let p = root.join(".agents/prompts");
                std::fs::create_dir_all(&p).unwrap();
                std::fs::write(p.join("omx-greet.md"), "MARKER: greet $ARGUMENTS\n").unwrap();
            },
            true,
            vec![
                Command::ApprovalMode {
                    mode: "auto".into(),
                },
                Command::ApprovalMode { mode: "bad".into() },
                Command::User {
                    text: "/omx-greet world".into(),
                },
            ],
        )
        .await;
        assert_eq!(
            (ls[0]["mode"].as_str(), ls[1]["type"].as_str()),
            (Some("auto"), Some("protocol_error"))
        );
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&dir),
            open_max_core::config::ApprovalMode::Auto
        );
        assert_eq!(
            core.settings.lock().unwrap().approval_mode,
            open_max_core::config::ApprovalMode::Ask
        );
        assert_eq!(
            sessions::latest(&core, &dir.display().to_string())
                .unwrap()
                .unwrap()
                .title,
            "MARKER: greet world"
        );
        let _ = std::fs::remove_dir_all(dir);

        use open_max_core::types::ChatMessage;
        let dir = crate::test_temp_dir("openmax-stdio-fork");
        let (core, _) = Core::new(dir.clone()).unwrap();
        let parent = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        sessions::attach(&core, &parent).unwrap();
        assert!(sessions::save_messages(
            &core,
            &parent,
            &[ChatMessage::system("s"), ChatMessage::user("hi")],
            &mut 0,
            true
        ));
        let (other, _) = Core::new(dir.clone()).unwrap();
        let busy = core.sessions.try_lock().unwrap();
        let err = fork_session(&core, &parent, sessions::ForkAt::End).unwrap_err();
        drop(busy);
        let stray = sessions::list(&core, &dir.display().to_string())
            .unwrap()
            .into_iter()
            .find(|m| m.forked_from.is_some())
            .unwrap()
            .id;
        assert!(err.contains(&stray) && sessions::attach(&other, &parent).is_err());
        sessions::attach(&other, &stray).unwrap();
        sessions::detach(&other, &stray).unwrap();
        let child = fork_session(&core, &parent, sessions::ForkAt::End).unwrap();
        assert_eq!(child.forked_from.unwrap().message_index, 2);
        sessions::attach(&other, &parent).unwrap();
        assert!(sessions::attach(&other, &child.id).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn clean_exit_detaches_session_and_quit_awaits_pending_approval_mode_write() {
        // 1. Clean exit on a non-empty attached session must detach it so another Core can attach.
        let dir = crate::test_temp_dir("openmax-stdio-detach");
        let (core, rx) = Core::new(dir.clone()).unwrap();
        let meta = sessions::create(&core, dir.display().to_string()).unwrap();
        sessions::attach(&core, &meta.id).unwrap();
        let seed = [ChatMessage::system("sys"), ChatMessage::user("hi")];
        assert!(sessions::save_messages(
            &core, &meta.id, &seed, &mut 0, false
        ));
        let (other, _) = Core::new(dir.clone()).unwrap();
        assert!(sessions::attach(&other, &meta.id).is_err());
        let (tx, crx) = mpsc::channel(4);
        tx.send(Ok(Command::Quit)).await.unwrap();
        drop(tx);
        let mut out = Vec::new();
        let code = drive(
            core.clone(),
            rx,
            meta.id.clone(),
            dir.clone(),
            crx,
            &Notify::new(),
            &mut out,
            false,
        )
        .await;
        assert_eq!(code, 0);
        // `core` is still alive, yet `other` can now attach because `drive` detached on exit.
        sessions::attach(&other, &meta.id).unwrap();
        sessions::detach(&other, &meta.id).unwrap();
        drop(core);
        let _ = std::fs::remove_dir_all(dir);

        // 2. Quit notification during an in-flight approval_mode write must await completion.
        let dir = crate::test_temp_dir("openmax-stdio-save-quit");
        let (core, rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let meta = sessions::create(&core, dir.display().to_string()).unwrap();
        sessions::attach(&core, &meta.id).unwrap();
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(dir.join("trust.lock"))
            .unwrap();
        lock_file.try_lock().unwrap();
        let quit = Arc::new(Notify::new());
        let quit_clone = quit.clone();
        let releaser = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(60));
            quit_clone.notify_one();
            std::thread::sleep(std::time::Duration::from_millis(80));
            drop(lock_file);
        });
        let (tx, crx) = mpsc::channel(4);
        tx.send(Ok(Command::ApprovalMode {
            mode: "auto".into(),
        }))
        .await
        .unwrap();
        drop(tx);
        let mut out = Vec::new();
        let _code = drive(
            core.clone(),
            rx,
            meta.id,
            dir.clone(),
            crx,
            &quit,
            &mut out,
            true,
        )
        .await;
        releaser.join().unwrap();
        let lines: Vec<serde_json::Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert!(
            lines
                .iter()
                .any(|l| l["type"] == "approval_mode" && l["mode"] == "auto"),
            "pending approval_mode write must complete before exiting: {lines:?}"
        );
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&dir),
            ApprovalMode::Auto
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
