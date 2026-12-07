use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use open_max_core::config::ApprovalMode;
use open_max_core::sessions;
use open_max_core::state::CancelToken;
use open_max_core::types::{AgentEvent, AgentEventEnvelope, ChatMessage};
use ratatui::backend::TestBackend;
use ratatui::text::Line;
use ratatui::Terminal;

use super::tests::app_fixture;
use super::{App, Dirty, Focus, Mode, TermEvent};

fn key(c: KeyCode) -> KeyEvent { KeyEvent::new(c, KeyModifiers::NONE) }
fn ctrl(c: char) -> KeyEvent { KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL) }
async fn press(a: &mut App, k: KeyEvent) { a.on_key(k).await.unwrap(); }
/// Submits as Enter does, then settles the turn start it set off, as the event loop would next.
async fn sub(a: &mut App, s: &str) {
    a.handle_submit(s.into()).await.unwrap();
    a.settle_starts().await;
}
async fn click(a: &mut App, column: u16, row: u16) {
    let kind = MouseEventKind::Down(MouseButton::Left);
    let ev = MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE };
    a.on_term_event(TermEvent::Mouse(ev)).await.unwrap();
}
fn frame(a: &mut App, w: u16, h: u16) -> Vec<String> {
    let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
    t.draw(|f| a.draw(f)).unwrap();
    let b = t.backend().buffer();
    (0..h).map(|y| (0..w).map(|x| b[(x, y)].symbol()).collect()).collect()
}
fn col_of(row: &str, needle: &str) -> u16 {
    row[..row.find(needle).unwrap()].chars().count() as u16
}
fn approval(id: &str) -> AgentEvent {
    AgentEvent::ApprovalRequest {
        approval_id: id.into(), name: "bash".into(), summary: "run".into(),
        detail: "cargo test".into(), reason: "gate".into(),
        source_path: String::new(), source_sha: String::new(), env: vec![],
    }
}
fn wait_turn(a: &App, id: &str) -> tokio::sync::oneshot::Receiver<bool> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    a.core.approvals.lock().unwrap().insert(id.into(), tx);
    rx
}

#[derive(Clone, Default)]
struct Written(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Written {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}
impl Written {
    fn take(&self) -> String {
        String::from_utf8(std::mem::take(&mut *self.0.lock().unwrap())).unwrap()
    }
}

#[tokio::test]
async fn approval_esc_ctrl_o_find_sessions_and_event_safety() {
    let (mut app, dir) = app_fixture();
    let mut turn = wait_turn(&app, "ap");
    app.on_agent_event(approval("ap"));
    // An answer counts once the card has been drawn with the whole call in it.
    frame(&mut app, 60, 20);
    app.approval_keys.settle();
    press(&mut app, key(KeyCode::Enter)).await;
    let rep = KeyEvent { kind: KeyEventKind::Repeat, ..key(KeyCode::Char('y')) };
    press(&mut app, rep).await;
    app.composer.clear();
    app.on_term_event(TermEvent::Paste(" y".into())).await.unwrap();
    assert!(turn.try_recv().is_err());
    app.approval_keys.settle();
    press(&mut app, key(KeyCode::Char('y'))).await;
    assert_eq!(turn.try_recv(), Ok(true));
    assert_eq!(app.composer.text(), " y");

    app.core.set_project_approval_mode(&app.project, ApprovalMode::Ask).unwrap();
    let mut turn = wait_turn(&app, "ap2");
    app.on_agent_event(approval("ap2"));
    app.approval_keys.settle();
    let rows = frame(&mut app, 60, 20);
    let y = rows.iter().position(|r| r.contains("Auto for project")).unwrap();
    let x = col_of(&rows[y], "Auto for project");
    click(&mut app, x, y as u16).await;
    let _ = frame(&mut app, 60, 20);
    app.approval_keys.settle();
    click(&mut app, x, y as u16).await;
    assert!(turn.try_recv().is_err() && app.core.approval_mode(&app.project) == ApprovalMode::Ask);
    app.last_click = None;
    click(&mut app, x, y as u16).await;
    assert_eq!(turn.try_recv(), Ok(true));
    assert_eq!(app.core.approval_mode(&app.project), ApprovalMode::Auto);
    app.pending_approval = None;

    for i in 0..40 { app.note(&format!("line {i}")); }
    app.composer.load("alpha beta");
    let rows = frame(&mut app, 40, 12);
    let area = app.composer_draw_area;
    let bx = col_of(&rows[area.y as usize], "beta");
    click(&mut app, bx, area.y).await;
    click(&mut app, bx, area.y).await;
    app.transcript.scroll_up(3);
    press(&mut app, key(KeyCode::Esc)).await;
    assert!(!app.composer.has_selection() && app.transcript.offset() == 3);
    let ly = rows.iter().position(|r| r.contains("line ")).unwrap() as u16;
    for _ in 0..3 { click(&mut app, 5, ly).await; }
    for _ in 0..3 { press(&mut app, key(KeyCode::Esc)).await; }
    assert!(!app.transcript.has_text_selection() && app.focus == Focus::Composer);
    assert_eq!(app.transcript.offset(), 0);
    let tok = Arc::new(CancelToken::default());
    app.core.cancel_flags.lock().unwrap().insert("s".into(), tok.clone());
    (app.session_id, app.running) = (Some("s".into()), true);
    press(&mut app, key(KeyCode::Esc)).await;
    assert!(tok.is_cancelled());

    app.running = false;
    app.composer.clear();
    let rel = KeyEvent {
        code: KeyCode::Char('x'), modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Release, state: KeyEventState::NONE,
    };
    app.on_term_event(TermEvent::Key(rel)).await.unwrap();
    app.dirty = Dirty::default();
    app.on_term_event(TermEvent::Resize(80, 24)).await.unwrap();
    assert!(app.composer.text().is_empty() && app.dirty == Dirty::all());
    app.mode = Mode::ModelPicker;
    press(&mut app, ctrl('r')).await;
    press(&mut app, ctrl('f')).await;
    assert!(app.history_search.is_none() && app.scroll_search.is_none());
    app.mode = Mode::Chat;
    app.composer.load("/sta");
    app.sync_completion();
    press(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)).await;
    assert_eq!(app.composer.text(), "/sta\n");

    let pasted: String = (0..12).map(|i| format!("p {i}\n")).collect();
    app.composer.clear();
    app.composer.insert_paste(&pasted);
    press(&mut app, ctrl('o')).await;
    assert!(app.composer.cursor_context().0 > 0);
    app.composer.clear();
    app.composer.insert_paste(&pasted);
    app.transcript.push_tool(vec![Line::from("t")], "out".into(), true);
    app.on_agent_event(approval("ap3"));
    press(&mut app, ctrl('o')).await;
    assert!(app.composer.cursor_context().0 == 0 && app.focus == Focus::Scrollback);
    let _ = std::fs::remove_dir_all(dir);

    let (mut app, dir) = app_fixture();
    for t in ["intro", "apple 1", "banana", "apple 2", "cherry", "apple 3", "outro"] {
        app.transcript.push_assistant(vec![Line::from(t)]);
    }
    press(&mut app, ctrl('f')).await;
    for c in "apple".chars() { press(&mut app, key(KeyCode::Char(c))).await; }
    press(&mut app, key(KeyCode::Up)).await;
    app.on_agent_event(AgentEvent::MessageDone { text: "apple 4".into() });
    assert_eq!(app.scroll_search.as_ref().unwrap().2, [1, 3, 5, 7]);
    assert_eq!(app.transcript.selected(), Some(3));
    press(&mut app, key(KeyCode::Esc)).await;
    app.focus = Focus::Scrollback;
    for (from, step, want) in [(4, 'n', 5), (4, 'N', 3), (0, 'N', 7), (7, 'n', 1)] {
        app.transcript.select_block(from);
        press(&mut app, key(KeyCode::Char(step))).await;
        assert_eq!(app.transcript.selected(), Some(want));
    }
    app.insert_user_block("apple pie");
    press(&mut app, ctrl('f')).await;
    for c in "apple".chars() { press(&mut app, key(KeyCode::Char(c))).await; }
    app.on_agent_event(AgentEvent::Done { stop_reason: "blocked".into() });
    assert_eq!(app.transcript.selected(), Some(7));

    let proj = dir.display().to_string();
    let ids: Vec<_> = (0..3).map(|_| sessions::create(&app.core, proj.clone()).unwrap().id).collect();
    sub(&mut app, "/resume").await;
    for c in ['x', 'y'] { press(&mut app, key(KeyCode::Char(c))).await; }
    assert!(app.sessions_panel.as_ref().unwrap().confirm_delete.is_none());
    for _ in 0..2 { press(&mut app, key(KeyCode::Backspace)).await; }
    let doomed = app.sessions_panel.as_ref().unwrap().items[0].id.clone();
    let kept = app.sessions_panel.as_ref().unwrap().items[1].id.clone();
    app.session_id = Some(doomed.clone());
    for abort in [key(KeyCode::Char('y')), ctrl('c'), ctrl('t'), ctrl('o')] {
        press(&mut app, ctrl('d')).await;
        press(&mut app, abort).await;
        assert!(app.sessions_panel.as_ref().unwrap().confirm_delete.is_none());
        if matches!(abort.code, KeyCode::Char('y')) { press(&mut app, key(KeyCode::Backspace)).await; }
    }
    press(&mut app, key(KeyCode::Delete)).await;
    press(&mut app, key(KeyCode::Enter)).await;
    let sp = app.sessions_panel.as_ref().unwrap();
    let left: Vec<_> = sp.items.iter().map(|s| s.id.clone()).collect();
    assert!(left.len() == 2 && !left.contains(&doomed) && left.iter().all(|i| ids.contains(i)));
    assert_eq!(app.session_id, None);
    app.session_id = Some(kept.clone());
    let other = left.iter().find(|i| **i != kept).unwrap().clone();
    let row = sp.filtered.iter().position(|i| left[*i] == other).unwrap();
    app.sessions_panel.as_mut().unwrap().selected = row;
    press(&mut app, ctrl('d')).await;
    press(&mut app, key(KeyCode::Enter)).await;
    assert_eq!(app.session_id.as_deref(), Some(kept.as_str()));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn turn_events_live_tail_and_diff_precedence() {
    let (mut app, dir) = app_fixture();
    let text = format!("{}x", "é".repeat(350));
    app.on_agent_event(AgentEvent::Thinking { text: text.clone() });
    assert_eq!((app.thinking_tail.as_str(), app.thinking_chars), (&text[102..], 351));
    app.on_agent_event(AgentEvent::Thinking { text: "y".into() });
    assert_eq!(app.thinking_tail.len(), 600);
    app.on_agent_event(AgentEvent::Usage { prompt_tokens: 200, completion_tokens: 7, cached_tokens: Some(50) });
    assert_eq!(app.cache_pct, Some(25));
    app.on_agent_event(AgentEvent::Usage { prompt_tokens: 0, completion_tokens: 3, cached_tokens: Some(0) });
    assert_eq!(app.cache_pct, None);

    (app.compacting, app.running, app.queued) = (true, true, vec!["next".into()]);
    app.on_agent_event(AgentEvent::Compacted { tokens_before: 900, tokens_after: 300, compacted_messages: 2 });
    assert!(!app.running && !app.compacting && app.flush_queue);
    let done_env = || AgentEventEnvelope {
        session_id: "else".into(), event: AgentEvent::Done { stop_reason: "stop".into() },
    };
    app.on_agent_event(approval("ap"));
    app.on_core_event(done_env()).await;
    assert_eq!(app.queued, ["next"]);
    app.on_agent_event(AgentEvent::ApprovalSettled { approval_id: "ap".into(), outcome: "ok".into() });
    app.on_agent_event(AgentEvent::Done { stop_reason: "stop".into() });
    app.session_id = Some("busy".into());
    app.core.running.lock().unwrap().insert("busy".into());
    app.flush_queue = true;
    app.on_core_event(done_env()).await;
    app.settle_starts().await;
    assert!(app.queued.is_empty() && app.composer.text() == "next");

    let w = Written::default();
    app.term_out = Box::new(w.clone());
    let p = super::project_label(&app.project);
    app.on_focus_change(false);
    app.on_agent_event(approval("ap2"));
    // Each change of what the session is doing is said twice: in the title for a person, and
    // as a status report for a terminal that tracks its programs.
    assert_eq!(w.take(), format!("\x1b]0;{p} · openmax · needs approval\x07\x1b]7501;state=blocked:kind=permission:app=openmax\x07\x07"));
    app.on_agent_event(AgentEvent::ApprovalSettled { approval_id: "ap2".into(), outcome: "ok".into() });
    assert_eq!(w.take(), format!("\x1b]0;{p} · openmax · working\x07\x1b]7501;state=working:app=openmax\x07"));
    // A turn that ends while the terminal is out of focus is reported as done, and as idle once
    // the reader is back: once, and not when they come back to a turn they watched end.
    app.on_agent_event(AgentEvent::Done { stop_reason: "stop".into() });
    let ended = w.take();
    assert!(ended.contains("\x1b]9;") && ended.ends_with("\x1b]7501;state=done:app=openmax\x07"), "{ended:?}");
    assert!(ended.find("state=idle").is_some_and(|idle| idle < ended.find("state=done").unwrap()), "{ended:?}");
    app.on_focus_change(true);
    assert_eq!(w.take(), "\x1b]7501;state=idle:app=openmax\x07");
    app.on_focus_change(false);
    app.on_focus_change(true);
    assert_eq!(w.take(), "");

    let fin = |a: &mut App, id: &str, name: &str, d: Option<(&str, &str, usize, usize)>, out: &str| {
        let args = serde_json::json!({});
        a.on_agent_event(AgentEvent::ToolStart { call_id: id.into(), name: name.into(), args });
        if let Some((path, diff, added, removed)) = d {
            let ev = AgentEvent::Diff { call_id: id.into(), path: path.into(), diff: diff.into(), added, removed };
            a.on_agent_event(ev);
        }
        a.on_agent_event(AgentEvent::ToolEnd { call_id: id.into(), ok: true, output: out.into(), duration_ms: None });
    };
    fin(&mut app, "c1", "write_file", Some(("src/lib.rs", "+one\n", 2, 0)), "ok");
    fin(&mut app, "c2", "bash", None, "ok");
    fin(&mut app, "c3", "edit_file", Some(("src/lib.rs", "-one\n+uno\n", 1, 1)), "ok");
    fin(&mut app, "c4", "write_file", Some(("big.txt", "may overcount\n", 9, 8)), "wrote big.txt · counts are an upper bound");
    fin(&mut app, "c5", "write_file", Some(("same.txt", "", 0, 0)), "ok");
    sub(&mut app, "/diff").await;
    let out = app.transcript.export_text();
    assert!(out.contains("+3 −1  src/lib.rs (2 changes)"));
    assert!(out.contains("+9 −8  big.txt · counts are an upper bound"));
    assert!(out.contains("written with no line changed: same.txt"));

    let core = app.core.clone();
    let parent = sessions::create(&core, dir.display().to_string()).unwrap().id;
    sessions::attach(&core, &parent).unwrap();
    let h = [ChatMessage::system("r"), ChatMessage::user("q")];
    assert!(sessions::save_messages(&core, &parent, &h, &mut 0, true));
    sessions::end_turn(&core, &parent, &h);
    std::fs::write(sessions::compaction_display(&core, &parent), "").unwrap();
    sessions::detach(&core, &parent).unwrap();
    let child = sessions::fork(&core, &parent, sessions::ForkAt::End).unwrap().id;
    assert!(app.switch_to_session(child));
    sub(&mut app, "/diff").await;
    let msg = "edits from before this session's compaction are not listed";
    assert!(app.transcript.export_text().contains(msg));

    let prompts = dir.join(".agents/prompts");
    std::fs::create_dir_all(&prompts).unwrap();
    for i in 0..open_max_core::templates::MAX_TEMPLATES {
        std::fs::write(prompts.join(format!("a{i:02}.md")), "f").unwrap();
    }
    std::fs::write(prompts.join("diff.md"), "Review staged").unwrap();
    std::fs::write(prompts.join("status.md"), "Shadow status").unwrap();
    app.rescan_templates();
    assert!(crate::completion::slash_items("dif", &app.templates)[0].detail.contains("template"));
    sub(&mut app, "/status").await;
    assert!(!app.transcript.export_text().contains("Shadow status"));
    sub(&mut app, "/diff").await;
    assert!(app.transcript.export_text().contains("Review staged"));
    let _ = std::fs::remove_dir_all(dir);

    #[derive(Clone)]
    enum Step { Ev(AgentEvent), Toggle, W(u16) }
    let steps = [
        Step::Ev(AgentEvent::Thinking { text: "opt 1\n".into() }), Step::Toggle,
        Step::Ev(AgentEvent::Token { text: "Here is the answer wrapping.\n\n- a\n- b".into() }),
        Step::W(30), Step::Ev(AgentEvent::Token { text: "\n- c\n".into() }), Step::Toggle,
        Step::Ev(AgentEvent::MessageDone { text: "Here is the answer.".into() }),
        Step::W(44), Step::Ev(AgentEvent::Thinking { text: "more".into() }), Step::Toggle,
        Step::Ev(AgentEvent::Token { text: " done.".into() }),
    ];
    let ahead = Instant::now() + Duration::from_secs(3_600);
    let init = |a: &mut App| { (a.running, a.turn_started, a.first_token) = (true, None, Some(ahead)); };
    let (mut live, dir) = app_fixture();
    init(&mut live);
    let mut w = 44;
    for (i, step) in steps.iter().enumerate() {
        match step {
            Step::Ev(e) => { live.on_agent_event(e.clone()); live.stream_time = Duration::ZERO; }
            Step::Toggle => press(&mut live, ctrl('t')).await,
            Step::W(nw) => w = *nw,
        }
        let painted = frame(&mut live, w, 16);
        let (mut fresh, fdir) = app_fixture();
        init(&mut fresh);
        for s in &steps[..=i] {
            match s {
                Step::Ev(e) => { fresh.on_agent_event(e.clone()); fresh.stream_time = Duration::ZERO; }
                Step::Toggle => press(&mut fresh, ctrl('t')).await,
                Step::W(_) => {}
            }
        }
        assert_eq!(painted[1..], frame(&mut fresh, w, 16)[1..], "step {i}");
        let _ = std::fs::remove_dir_all(fdir);
    }
    frame(&mut live, 24, 12);
    assert_eq!(live.transcript.offset(), 0);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_session_resumed_before_its_usage_event_arrives_counts_the_request_once() {
    use std::io::{BufRead, BufReader, Read, Write};
    let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = ln.local_addr().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sc = stop.clone();
    let th = std::thread::spawn(move || {
        for s in ln.incoming() {
            if sc.load(std::sync::atomic::Ordering::SeqCst) { return; }
            let Ok(mut s) = s else { return };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" { break; }
                let low = l.to_ascii_lowercase();
                if let Some(v) = low.strip_prefix("content-length:") { len = v.trim().parse().unwrap_or(0); }
            }
            let _ = r.read_exact(&mut vec![0; len]);
            let b = r#"{"id":"r","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":5}}"#;
            let hdr = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
            let _ = s.write_all(hdr.as_bytes());
        }
    });
    let dir = crate::test_temp_dir("openmax-usage-resume");
    let (core, mut rx) = open_max_core::state::Core::new(dir.clone()).unwrap();
    open_max_core::trust::trust_project(&dir, &dir).unwrap();
    let mut app = App::new(core.clone(), dir.clone(), tokio::sync::mpsc::unbounded_channel().0);
    {
        let mut s = core.settings.lock().unwrap();
        s.base_url = format!("http://{addr}/v1");
        s.model = "m".into();
        s.context_tokens = Some(32_768);
    }
    async fn settled(c: &open_max_core::state::Core, id: &str, n: usize) {
        let dl = Instant::now() + Duration::from_secs(20);
        while c.is_running(id) || sessions::load_usage(c, id).len() < n {
            assert!(Instant::now() < dl);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    sub(&mut app, "hello").await;
    let id = app.session_id.clone().unwrap();
    settled(&core, &id, 1).await;
    app.left_running = vec![id.clone(), "other".into()];
    sub(&mut app, "/new").await;
    sub(&mut app, "/resume").await;
    press(&mut app, key(KeyCode::Enter)).await;
    assert_eq!(app.session_id.as_deref(), Some(id.as_str()));
    assert_eq!(app.left_running, ["other"]);
    let mut seen = 0;
    while let Ok(env) = rx.try_recv() {
        seen += usize::from(env.session_id == id && matches!(env.event, AgentEvent::Usage { .. }));
        app.on_core_event(env).await;
    }
    sub(&mut app, "/usage").await;
    assert!(seen == 1 && app.transcript.export_text().contains("tokens in  20 over 1 request\n"));

    sub(&mut app, "again").await;
    settled(&core, &id, 2).await;
    while let Ok(env) = rx.try_recv() { app.on_core_event(env).await; }
    sub(&mut app, "/cost").await;
    assert!(app.transcript.export_text().contains("tokens in  40 over 2 requests"));

    let rec = core.data_dir.join(format!("sessions/{id}.usage.jsonl"));
    let mut p = std::fs::metadata(&rec).unwrap().permissions();
    p.set_readonly(true);
    std::fs::set_permissions(&rec, p).unwrap();
    if std::fs::OpenOptions::new().append(true).open(&rec).is_err() {
        sub(&mut app, "more").await;
        let dl = Instant::now() + Duration::from_secs(20);
        loop {
            let env = tokio::time::timeout_at(dl.into(), rx.recv()).await.unwrap().unwrap();
            let done = env.session_id == id && matches!(env.event, AgentEvent::Done { .. });
            app.on_core_event(env).await;
            if done { break; }
        }
        sub(&mut app, "/status").await;
        assert!(app.transcript.export_text().contains("usage record lacks at least 1 request"));
    }
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = std::net::TcpStream::connect(addr);
    let _ = th.join();
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn find_scans_only_surviving_matches_per_keystroke() {
    use crate::ui::transcript::find_scans;
    let (mut app, dir) = app_fixture();
    let words = ["zeta omega", "ledger entry", "silver", "leak check", "ledges"];
    for i in 0..3000 { app.transcript.push_assistant(vec![Line::from(format!("{} {i}", words[i % 5]))]); }
    let n = app.transcript.block_count();
    let at = find_scans();
    assert_eq!(app.transcript.filter_matches("ledge").len(), 1200);
    assert_eq!(find_scans() - at, n, "a plain full scan examines every block");
    press(&mut app, ctrl('f')).await;
    let mut per_key = Vec::new();
    for c in "ledge".chars() {
        let (at, prev) = (find_scans(), app.scroll_search.as_ref().unwrap().2.len());
        press(&mut app, key(KeyCode::Char(c))).await;
        per_key.push((find_scans() - at, prev));
    }
    let scanned: Vec<_> = per_key.iter().map(|k| k.0).collect();
    eprintln!("MEASURE find_scans_only_surviving_matches_per_keystroke blocks scanned per key typing \"ledge\" over {n} blocks: before={:?} after={scanned:?}", [n; 5]);
    assert_eq!(scanned, [n, 2400, 1800, 1200, 1200]);
    assert!(per_key.iter().skip(1).all(|&(s, prev)| s == prev), "{per_key:?}");
    let at = find_scans();
    for _ in 0..4 { press(&mut app, key(KeyCode::Backspace)).await; }
    assert_eq!((find_scans() - at, app.scroll_search.as_ref().unwrap().2.len()), (0, 2400));
    for c in "edge".chars() { press(&mut app, key(KeyCode::Char(c))).await; }
    let at = find_scans();
    app.transcript.push_assistant(vec![Line::from("LEDGE new")]);
    app.refilter_scroll_search(true);
    assert_eq!((find_scans() - at, app.scroll_search.as_ref().unwrap().2.len()), (1, 1201));
    press(&mut app, key(KeyCode::Esc)).await;
    app.focus = Focus::Scrollback;
    let at = find_scans();
    press(&mut app, key(KeyCode::Char('n'))).await;
    assert_eq!(find_scans() - at, 0, "n reuses the closed find's set");

    let mut t = crate::ui::transcript::Transcript::new();
    for s in ["ας", "ασα", "aς", "x"] { t.push_assistant(vec![Line::from(s)]); }
    assert_eq!((t.find_matches("ΑΣ"), t.find_matches("ΑΣΑ")), (vec![0], vec![1]), "final sigma lowers by context");
    assert_eq!((t.find_matches("ΑΣ"), t.find_matches("Σ"), t.find_matches("ς")), (vec![0], vec![1], vec![0, 2]));
    let long = "ab".repeat(20);
    for i in 0..long.len() { t.push_assistant(vec![Line::from(long[..=i].to_string())]); }
    for n in (1..=long.len()).chain((1..long.len()).rev()).chain(1..=long.len()) {
        assert_eq!(t.find_matches(&long[..n]), t.filter_matches(&long[..n]), "deep stack at {n}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

struct Rng(u64);
impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
    fn text(&mut self, max: usize, breaks: bool) -> String {
        const BITS: [&str; 24] = [
            "a", "A", "b", "B", "k", "K", "i", "I", "\u{212A}", "\u{130}", "σ", "Σ", "ς", "ß", "ǅ", "é",
            " ", "\t", "\x1b[31m", "\x1b[0m", "\x1b", "ab", "led", "\n",
        ];
        (0..self.below(max + 1)).map(|_| BITS[self.below(if breaks { 24 } else { 23 })]).collect()
    }
    fn line(&mut self, breaks: bool) -> Line<'static> {
        Line::from((0..self.below(3)).map(|_| ratatui::text::Span::raw(self.text(5, breaks))).collect::<Vec<_>>())
    }
}

// (user block, search text, unstripped text whose lines the previews show)
type Rec = (bool, String, String);

fn plain(lines: &[Line<'_>]) -> String {
    lines.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect::<Vec<_>>().join("\n")
}

fn push_random(app: &mut App, rng: &mut Rng, recs: &mut Vec<Rec>) {
    use crate::ui::text::strip_escapes;
    if rng.below(3) == 0 {
        let compact: Vec<Line<'static>> = (0..rng.below(3)).map(|_| rng.line(false)).collect();
        let (out, head) = (rng.text(14, true), plain(&compact));
        let join = |o: &str| if head.is_empty() { o.to_string() } else { format!("{head}\n{o}") };
        recs.push((false, join(&strip_escapes(&out)), join(&out)));
        app.transcript.push_tool(compact, out, rng.below(2) == 0);
    } else {
        let mut lines: Vec<Line<'static>> = (0..rng.below(3)).map(|_| { let breaks = rng.below(9) == 0; rng.line(breaks) }).collect();
        lines.push(Line::from(format!("{}z", rng.text(4, false))));
        let (user, text) = (rng.below(3) == 0, plain(&lines));
        recs.push((user, text.clone(), text));
        if user { app.transcript.push_user(lines) } else { app.transcript.push_assistant(lines) }
    }
}

fn want_matches(recs: &[Rec], q: &str) -> Vec<usize> {
    let q = q.to_lowercase();
    (0..recs.len()).filter(|&i| recs[i].1.to_lowercase().contains(&q)).collect()
}

fn want_preview(r: &Rec, q: &str) -> String {
    let (q, low) = (q.trim().to_lowercase(), r.1.to_lowercase());
    let hit = low.find(&q).filter(|_| !q.is_empty()).map(|at| low[..at].matches('\n').count());
    let k = hit.or_else(|| r.1.split('\n').position(|l| !l.trim().is_empty()));
    let line = k.and_then(|k| r.2.split('\n').nth(k));
    line.map(|l| crate::ui::text::strip_escapes(l).replace('\t', " ").trim().to_string()).unwrap_or_default()
}

#[tokio::test]
async fn find_narrowing_matches_full_scan_under_random_edits() {
    let queries = ["a", "k", "K", "\u{212A}", "i", "\u{130}", "i\u{307}", "σ", "Σ", "ς", "ß", "ǅ", "ǆ", "é", " ", "\t", "[", "led", "aΣ", "\n"];
    let mut checked = (0, 0);
    for seed in 1..=48u64 {
        crate::ui::transcript::set_piece_bytes([Some(0), Some(1), Some(3), Some(8), Some(64), None][seed as usize % 6]);
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (mut app, dir) = app_fixture();
        let mut recs: Vec<Rec> = Vec::new();
        for _ in 0..1 + rng.below(30) { push_random(&mut app, &mut rng, &mut recs); }
        press(&mut app, ctrl('f')).await;
        let (mut q, mut sel, mut hits) = (String::new(), recs.len() - 1, (0..recs.len()).collect::<Vec<_>>());
        for step in 0..150 {
            let live = match rng.below(15) {
                0..=4 => {
                    let c = queries[rng.below(queries.len() - 1)].chars().next().unwrap();
                    q.push(c);
                    press(&mut app, key(KeyCode::Char(c))).await;
                    Some(false)
                }
                5..=6 => {
                    q.pop();
                    press(&mut app, key(KeyCode::Backspace)).await;
                    Some(false)
                }
                7 => {
                    let pick = queries[rng.below(queries.len())];
                    q = match rng.below(3) { 0 => String::new(), 1 => format!("{q}{pick}"), _ => pick.repeat(1 + rng.below(2)) };
                    app.scroll_search.as_mut().unwrap().0 = q.clone();
                    app.refilter_scroll_search(false);
                    Some(false)
                }
                8..=9 => {
                    push_random(&mut app, &mut rng, &mut recs);
                    app.refilter_scroll_search(true);
                    Some(true)
                }
                10 if recs.len() > 1 => {
                    if let Some(u) = recs.iter().rposition(|r| r.0) { recs.remove(u); }
                    app.transcript.pop_last_user();
                    app.refilter_scroll_search(true);
                    Some(true)
                }
                11..=12 => {
                    let up = rng.below(2) == 0;
                    press(&mut app, key(if up { KeyCode::Up } else { KeyCode::Down })).await;
                    if !hits.is_empty() { sel = (sel + if up { hits.len() - 1 } else { 1 }) % hits.len(); }
                    None
                }
                _ => {
                    press(&mut app, key(KeyCode::Esc)).await;
                    app.focus = Focus::Scrollback;
                    let (fwd, all, cur) = (rng.below(2) == 0, want_matches(&recs, &q), app.transcript.selected());
                    press(&mut app, key(KeyCode::Char(if fwd { 'n' } else { 'N' }))).await;
                    if app.transcript.block_count() > recs.len() {
                        let note = plain(&super::note_lines(["no matches"]));
                        recs.push((false, note.clone(), note));
                    }
                    if !q.is_empty() && !all.is_empty() {
                        let next = match cur.and_then(|c| all.iter().position(|&b| b == c)) {
                            Some(p) => (p + if fwd { 1 } else { all.len() - 1 }) % all.len(),
                            None if fwd => all.iter().position(|&b| cur.is_none_or(|c| b >= c)).unwrap_or(0),
                            None => all.iter().rposition(|&b| cur.is_none_or(|c| b <= c)).unwrap_or(all.len() - 1),
                        };
                        assert_eq!(app.transcript.selected(), Some(all[next]), "seed {seed} step {step} n/N {q:?}");
                    }
                    press(&mut app, ctrl('f')).await;
                    for c in q.chars() { press(&mut app, key(KeyCode::Char(c))).await; }
                    Some(false)
                }
            };
            let ctx = format!("seed {seed} step {step} q {q:?}");
            if let Some(live) = live {
                let kept = hits.get(sel).copied().filter(|_| live);
                hits = want_matches(&recs, &q);
                sel = kept.and_then(|b| hits.iter().position(|&m| m == b)).unwrap_or(hits.len().saturating_sub(1));
            }
            let (got_q, got_sel, got) = app.scroll_search.clone().unwrap();
            assert_eq!((got_q.as_str(), got_sel, &got), (q.as_str(), sel, &hits), "{ctx}");
            assert_eq!(app.transcript.selected(), hits.get(sel).copied(), "{ctx}");
            for (bi, rec) in recs.iter().enumerate() {
                assert_eq!(app.transcript.block_preview(bi, &q).unwrap(), want_preview(rec, &q), "{ctx} block {bi}");
            }
            if step % 5 == 0 {
                frame(&mut app, 60, 20);
                for (bi, p) in &app.chrome.find_previews { assert_eq!(p, &want_preview(&recs[*bi], &q).replace('\n', " "), "{ctx}"); }
            }
            checked = (checked.0 + 1, checked.1 + hits.len());
        }
        let _ = std::fs::remove_dir_all(dir);
    }
    crate::ui::transcript::set_piece_bytes(None);
    assert!(checked.1 > checked.0, "the random queries match something: {checked:?}");
}

fn live_app(tag: &str) -> (App, std::path::PathBuf, tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>) {
    let dir = crate::test_temp_dir(tag);
    let (core, rx) = open_max_core::state::Core::new(dir.clone()).unwrap();
    open_max_core::trust::trust_project(&dir, &dir).unwrap();
    (App::new(core, dir.clone(), tokio::sync::mpsc::unbounded_channel().0), dir, rx)
}
fn point_at(app: &App, addr: std::net::SocketAddr) {
    let mut s = app.core.settings.lock().unwrap();
    (s.base_url, s.model, s.context_tokens) = (format!("http://{addr}/v1"), "m".into(), Some(32_768));
}
/// Answers every request with a short reply and records each request's body.
fn answering_endpoint(app: &App) -> Arc<Mutex<Vec<String>>> {
    use std::io::{BufRead, BufReader, Read, Write};
    let ln = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    point_at(app, ln.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in ln.incoming() {
            let Ok(mut s) = s else { return };
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0;
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" { break; }
                if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") { len = v.trim().parse().unwrap_or(0); }
            }
            let mut body = vec![0; len];
            let _ = r.read_exact(&mut body);
            log.lock().unwrap().push(String::from_utf8_lossy(&body).into_owned());
            let b = r#"{"id":"r","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"done"},"finish_reason":"stop"}],"usage":{"prompt_tokens":20,"completion_tokens":5}}"#;
            let _ = write!(s, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{b}", b.len());
        }
    });
    seen
}
/// Holds the session store's lock as another openmax process does while it writes the index.
fn hold_store(dir: &std::path::Path) -> std::fs::File {
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    let lock = std::fs::OpenOptions::new().create(true).write(true).truncate(false).open(dir.join("sessions/index.lock")).unwrap();
    lock.lock().unwrap();
    lock
}
async fn until_done(app: &mut App, rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>, id: &str) {
    let wait = async {
        while let Some(env) = rx.recv().await {
            let done = env.session_id == id && matches!(env.event, AgentEvent::Done { .. });
            app.on_core_event(env).await;
            if done { return; }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait).await.expect("the turn ends");
}

/// Enter paints the prompt, and the app runs as in a turn, before control
/// returns to the event loop, with no sync, no read of the session index and
/// no wait on the session store's lock on the thread that handles it: on a
/// session's first turn, which creates the session, on a later turn, and for
/// an Enter while that start is in flight, which steers the turn as soon as
/// it has started, as an Enter during a turn does. The starts run off the
/// thread and report back.
#[tokio::test]
async fn enter_syncs_reads_and_locks_nothing_on_the_ui_thread() {
    let (mut app, dir, mut rx) = live_app("openmax-enter-io");
    let bodies = answering_endpoint(&app);
    let io = sessions::thread_store_io;
    sessions::create(&app.core, "/elsewhere".into()).unwrap();
    let before = io();
    sessions::create(&app.core, "/elsewhere".into()).unwrap();
    let probe = io();
    assert!(probe.0 >= before.0 + 2 && probe.1 > before.1 && probe.2 > before.2, "the counters see this thread's store work");

    for (n, prompt) in ["name this session", "and now the second"].into_iter().enumerate() {
        let before = io();
        app.handle_submit(prompt.into()).await.unwrap();
        if n == 1 { app.handle_submit("queued while it starts".into()).await.unwrap(); }
        assert_eq!(io(), before, "Enter synced, read the index or took the store's lock on the UI thread");
        assert!(app.running && app.aux.starting.is_some() && app.transcript.export_text().ends_with(&format!("## user\n\n{prompt}\n")));
        assert_eq!(app.session_id.is_some(), n == 1);
        app.settle_starts().await;
        if n == 1 { assert_eq!((app.queued.len(), app.aux.steered), (1, 1), "an Enter while a start is in flight steers the turn once it has started"); }
        let id = app.session_id.clone().unwrap();
        until_done(&mut app, &mut rx, &id).await;
    }
    assert!(!app.running && app.queued.is_empty(), "the steer joined the turn it was entered in");
    let id = app.session_id.clone().unwrap();
    let sent = bodies.lock().unwrap().clone();
    assert!((2..=3).contains(&sent.len()) && sent.last().unwrap().contains("queued while it starts") && !sent[0].contains("queued while it starts"), "{sent:?}");
    let meta = sessions::meta(&app.core, &id).unwrap();
    assert_eq!((meta.title.as_str(), meta.turn_ends.unwrap().len()), ("name this session", 2));
    let _ = std::fs::remove_dir_all(dir);
}

/// Esc while a first turn's start waits on the store's lock ends as a cancel
/// right after the start does: the turn is cancelled, the transcript says so,
/// and a prompt queued meanwhile returns to the composer.
#[tokio::test]
async fn esc_while_a_turn_starts_cancels_the_turn_it_starts() {
    let (mut app, dir, mut rx) = live_app("openmax-start-esc");
    let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    point_at(&app, silent.local_addr().unwrap());
    let store = hold_store(&dir);
    app.handle_submit("look into the flaky test".into()).await.unwrap();
    app.handle_submit("then fix it".into()).await.unwrap();
    assert!(app.running && app.session_id.is_none() && app.queued == ["then fix it"]);
    assert_eq!(app.aux.starting.as_ref().map(|s| s.steers), Some(1), "the second prompt waits to steer the turn");
    press(&mut app, key(KeyCode::Esc)).await;
    drop(store);
    app.settle_starts().await;
    let id = app.session_id.clone().expect("the start created the session");
    until_done(&mut app, &mut rx, &id).await;
    let text = app.transcript.export_text();
    assert!(!app.running && text.contains("## user\n\nlook into the flaky test\n") && text.contains("cancelled"), "{text}");
    assert!(app.queued.is_empty() && app.aux.steered == 0 && app.composer.text() == "then fix it");
    drop(silent);
    let _ = std::fs::remove_dir_all(dir);
}

/// /new or quit while a first turn's start waits on the store's lock leaves
/// the start unattached when it lands: the session it created does not come
/// back, its turn is cancelled, and, empty, it leaves the index.
#[cfg(unix)]
#[tokio::test]
async fn new_or_quit_while_a_turn_starts_discards_the_session_it_creates() {
    use std::os::unix::fs::PermissionsExt;
    for quit in [false, true] {
        let (mut app, dir, mut rx) = live_app("openmax-start-new");
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        point_at(&app, silent.local_addr().unwrap());
        let hooks = dir.join(".openmax/hooks");
        std::fs::create_dir_all(&hooks).unwrap();
        let script = dir.join("refuse.sh");
        std::fs::write(&script, "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(hooks.join("refuse.toml"), format!("event = \"user_prompt_submit\"\ncommand = \"{}\"\n", script.display())).unwrap();

        let store = hold_store(&dir);
        app.handle_submit("abandoned prompt".into()).await.unwrap();
        if quit {
            drop(store);
            app.abandon_starts_on_exit().await;
        } else {
            app.handle_submit("/new".into()).await.unwrap();
            assert!(!app.running && app.session_id.is_none() && app.aux.starting.is_none());
            drop(store);
            app.settle_starts().await;
            assert!(!app.running && !app.transcript.export_text().contains("abandoned prompt"));
        }
        assert!(app.session_id.is_none() && app.aux.early_events.is_empty());
        let deadline = Instant::now() + Duration::from_secs(30);
        while !app.left_running.is_empty() && !quit {
            let env = tokio::time::timeout_at(deadline.into(), rx.recv()).await.unwrap().unwrap();
            app.on_core_event(env).await;
        }
        while app.left_running.iter().any(|id| app.core.is_running(id)) {
            assert!(Instant::now() < deadline, "the abandoned turn ends");
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert!(app.discard_created_sessions_on_exit().is_empty());
        assert!(sessions::list(&app.core, &dir.display().to_string()).unwrap().is_empty());
        let left: Vec<_> = std::fs::read_dir(dir.join("sessions")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert!(left.iter().all(|f| f == "index.json" || f == "index.lock"), "{left:?}");
        drop(silent);
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// Events the turn sends before its start reports back wait for it: the
/// started session's replay in order, and another session's are dropped as
/// they would be with no start in flight.
#[tokio::test]
async fn events_before_a_turn_start_lands_replay_once_it_does() {
    let (mut app, dir, mut rx) = live_app("openmax-start-early");
    answering_endpoint(&app);
    app.handle_submit("say done".into()).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await.unwrap().unwrap();
    let id = first.session_id.clone();
    app.on_core_event(AgentEventEnvelope { session_id: "another".into(), event: AgentEvent::MessageDone { text: "stray".into() } }).await;
    app.on_core_event(first).await;
    assert!(app.session_id.is_none() && app.aux.early_events.len() == 2);
    app.settle_starts().await;
    assert_eq!((app.session_id.as_deref(), app.aux.early_events.len()), (Some(id.as_str()), 0));
    until_done(&mut app, &mut rx, &id).await;
    let text = app.transcript.export_text();
    assert!(!app.running && text.contains("## user\n\nsay done\n") && text.contains("## assistant\n\ndone") && !text.contains("stray"), "{text}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A first turn whose session cannot be created, its index damaged, says why
/// as before, takes back the prompt it painted, and returns it to the composer.
#[tokio::test]
async fn a_turn_start_that_cannot_create_its_session_returns_the_prompt() {
    let (mut app, dir, _rx) = live_app("openmax-start-damaged");
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(dir.join("sessions/index.json"), "[{").unwrap();
    app.handle_submit("keep this prompt".into()).await.unwrap();
    assert!(app.running && app.transcript.export_text().contains("## user\n\nkeep this prompt\n"));
    app.settle_starts().await;
    let text = app.transcript.export_text();
    assert!(!app.running && app.session_id.is_none() && !text.contains("## user"), "{text}");
    assert!(text.contains("does not parse") && text.contains("run openmax --check for the repair"), "{text}");
    assert_eq!(app.composer.text(), "keep this prompt");
    assert_eq!(std::fs::read_to_string(dir.join("sessions/index.json")).unwrap(), "[{");
    let _ = std::fs::remove_dir_all(dir);
}

async fn until_stopped(app: &App, id: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while app.core.is_running(id) {
        assert!(Instant::now() < deadline, "the turn ends");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// A later turn's start that waits in attach on the store's lock, held by
/// another process, keeps neither the running list nor the session owners
/// from the UI thread: the running list answers and /new returns while the
/// lock is still held. Released, the abandoned start's turn is cancelled
/// before its request and its session released, so another process opens it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn new_while_a_later_turn_start_waits_on_the_store_lock_returns_at_once() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let (mut app, dir, mut rx) = live_app("openmax-start-new-later");
    answering_endpoint(&app);
    sub(&mut app, "first").await;
    let id = app.session_id.clone().unwrap();
    until_done(&mut app, &mut rx, &id).await;

    // Another process holds the lock; a watchdog lets go of it after 10 s, so a wait on it ends and is seen.
    let (store, released) = (Arc::new(Mutex::new(Some(hold_store(&dir)))), Arc::new(AtomicBool::new(false)));
    let (s, r) = (store.clone(), released.clone());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        if s.lock().unwrap().take().is_some() { r.store(true, Ordering::SeqCst); }
    });
    app.handle_submit("second".into()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while !app.core.is_running(&id) {
        assert!(Instant::now() < deadline, "the start reserves its session");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(app.core.is_running(&id));
    app.handle_submit("/new".into()).await.unwrap();
    // The turn waits on the session map while its start lands, so the cancel is in before its request.
    let core = app.core.clone();
    let busy = core.sessions.lock().await;
    let held = store.lock().unwrap().take().is_some();
    assert!(held && !released.load(Ordering::SeqCst), "/new waited for the store's lock");
    assert!(!app.running && app.session_id.is_none() && app.transcript.export_text().contains("new session"));
    land_one(&mut app).await;
    drop(busy);
    app.settle_starts().await;
    assert_eq!(stop_reason(&mut rx, &id).await, "cancelled");
    until_stopped(&app, &id).await;
    let (other, _orx) = open_max_core::state::Core::new(dir.clone()).unwrap();
    sessions::attach(&other, &id).expect("the abandoned session is released");
    let _ = std::fs::remove_dir_all(dir);
}

/// Lands the next start report as the event loop would.
async fn land_one(app: &mut App) {
    let mut reports = app.start_rx.take().unwrap();
    let report = tokio::time::timeout(Duration::from_secs(30), reports.recv()).await.unwrap().unwrap();
    app.on_start_report(report);
    app.start_rx = Some(reports);
}

/// The stop reason of `id`'s next Done, read past the app.
async fn stop_reason(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEventEnvelope>, id: &str) -> String {
    let wait = async {
        loop {
            let env = rx.recv().await.unwrap();
            if let AgentEvent::Done { stop_reason } = env.event {
                if env.session_id == id { return stop_reason; }
            }
        }
    };
    tokio::time::timeout(Duration::from_secs(30), wait).await.expect("the turn ends")
}

/// /new with the session map busy, right after Enter in a session with a
/// finished turn, still starts the new session, and the abandoned start,
/// landing while the map stays busy, releases its session once it is free.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_abandoned_start_landing_on_a_busy_map_releases_its_session_later() {
    let (mut app, dir, mut rx) = live_app("openmax-start-abandon-busy");
    answering_endpoint(&app);
    sub(&mut app, "first").await;
    let id = app.session_id.clone().unwrap();
    until_done(&mut app, &mut rx, &id).await;

    let core = app.core.clone();
    let busy = core.sessions.lock().await;
    app.handle_submit("second".into()).await.unwrap();
    app.handle_submit("/new".into()).await.unwrap();
    assert!(app.session_id.is_none() && !app.running && app.aux.starting.is_none());
    land_one(&mut app).await;
    assert_eq!(app.starts_in_flight, 1, "the release waits for the map");
    drop(busy);
    app.settle_starts().await;
    let text = app.transcript.export_text();
    assert!(text.contains("new session") && !text.contains("busy"), "{text}");
    assert_eq!(stop_reason(&mut rx, &id).await, "cancelled");
    until_stopped(&app, &id).await;
    let (other, _orx) = open_max_core::state::Core::new(dir.clone()).unwrap();
    sessions::attach(&other, &id).expect("the abandoned session is released");
    let _ = std::fs::remove_dir_all(dir);
}

/// /compact or /reload while a turn's start is in flight is refused as it is
/// once the turn runs, on a first turn and on a later one, and the turn runs.
#[tokio::test]
async fn compact_or_reload_while_a_turn_starts_is_refused() {
    let (mut app, dir, mut rx) = live_app("openmax-start-compact");
    let bodies = answering_endpoint(&app);
    for (n, prompt) in ["first", "second"].into_iter().enumerate() {
        app.handle_submit(prompt.into()).await.unwrap();
        app.handle_submit("/compact".into()).await.unwrap();
        app.handle_submit("/reload".into()).await.unwrap();
        assert!(app.running && !app.compacting);
        app.settle_starts().await;
        let id = app.session_id.clone().unwrap();
        until_done(&mut app, &mut rx, &id).await;
        let text = app.transcript.export_text();
        assert_eq!(text.matches("the agent is already working in this session").count(), n + 1, "{text}");
        assert_eq!(text.matches("a turn is in flight; run /reload after it finishes").count(), n + 1, "{text}");
        assert!(!text.contains("compacting") && text.contains(&format!("## user\n\n{prompt}\n")), "{text}");
        assert!(app.composer.text().is_empty() && bodies.lock().unwrap().len() == n + 1);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A turn whose Done the event loop reads before its start's report does not
/// end until that report lands: the prompt queued meanwhile is sent after it,
/// as the next turn, and nothing cancels it.
/// A prompt entered while a turn's start is in flight steers that turn only
/// where an Enter during the turn would have. Behind a prompt still queued
/// it is held after it, in order, and the turn started from the queue takes
/// neither. When the start fails it returns to the composer after the
/// start's own prompt, steering nothing.
#[cfg(unix)]
#[tokio::test]
async fn a_prompt_entered_while_a_turn_starts_steers_only_as_one_entered_during_it_would() {
    let (mut app, dir, mut rx) = live_app("openmax-start-steer-queue");
    let bodies = answering_endpoint(&app);
    app.queued = vec!["from the queue".into(), "still queued".into()];
    app.send_next_queued();
    app.handle_submit("entered while it starts".into()).await.unwrap();
    assert_eq!(app.aux.starting.as_ref().map(|s| s.steers), Some(0));
    app.settle_starts().await;
    assert_eq!((app.queued.join("|").as_str(), app.aux.steered), ("still queued|entered while it starts", 0));
    let id = app.session_id.clone().unwrap();
    until_done(&mut app, &mut rx, &id).await;
    let first = bodies.lock().unwrap()[0].clone();
    assert!(first.contains("from the queue") && !first.contains("still queued") && !first.contains("entered while it starts"), "{first}");
    let _ = std::fs::remove_dir_all(dir);

    let (mut app, dir, _rx) = live_app("openmax-start-steer-failed");
    std::fs::create_dir_all(dir.join("sessions")).unwrap();
    std::fs::write(dir.join("sessions/index.json"), "[{").unwrap();
    app.handle_submit("keep this prompt".into()).await.unwrap();
    app.handle_submit("and this one".into()).await.unwrap();
    assert_eq!(app.aux.starting.as_ref().map(|s| s.steers), Some(1));
    app.settle_starts().await;
    assert!(!app.running && app.queued.is_empty() && app.aux.steered == 0);
    assert_eq!(app.composer.text(), "keep this prompt\nand this one");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_turn_ending_before_its_start_lands_flushes_the_queue_after_it() {
    let (mut app, dir, mut rx) = live_app("openmax-start-done-first");
    let bodies = answering_endpoint(&app);
    sub(&mut app, "first").await;
    let id = app.session_id.clone().unwrap();
    until_done(&mut app, &mut rx, &id).await;
    app.handle_submit("second".into()).await.unwrap();
    app.handle_submit("third".into()).await.unwrap();
    assert_eq!(app.queued, ["third"]);
    until_done(&mut app, &mut rx, &id).await;
    assert!(app.running && app.queued == ["third"] && !app.aux.early_events.is_empty(), "the turn ended before its start landed");
    land_one(&mut app).await;
    assert!(app.running && app.queued.is_empty() && app.aux.starting.is_some(), "the queued prompt starts after the turn");
    app.settle_starts().await;
    until_done(&mut app, &mut rx, &id).await;
    let text = app.transcript.export_text();
    assert!(!app.running && !text.contains("cancelled") && text.contains("## user\n\nthird\n\n## assistant\n\ndone"), "{text}");
    assert_eq!(bodies.lock().unwrap().len(), 3);
    let _ = std::fs::remove_dir_all(dir);
}

/// Deleting, from /resume, the session a first turn's start just created,
/// before the start lands, leaves the app out of that session, as deleting
/// the current session does, and nothing writes it back. Either way the
/// deleted session's turn ends on screen as cancelled, so the app is not left
/// working on a turn whose end can no longer reach it, and the next prompt
/// starts a session of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deleting_the_session_a_start_created_keeps_the_app_out_of_it() {
    let (mut app, dir, mut rx) = live_app("openmax-start-delete");
    let bodies = answering_endpoint(&app);
    app.handle_submit("hello".into()).await.unwrap();
    let project = dir.display().to_string();
    let deadline = Instant::now() + Duration::from_secs(30);
    while bodies.lock().unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the started turn sends its request");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    let created = sessions::list(&app.core, &project).unwrap()[0].id.clone();
    app.handle_submit("/resume".into()).await.unwrap();
    press(&mut app, ctrl('d')).await;
    press(&mut app, key(KeyCode::Enter)).await;
    assert!(sessions::list(&app.core, &project).unwrap().is_empty());
    app.settle_starts().await;
    assert!(app.session_id.is_none() && !app.aux.created_session && app.aux.starting.is_none());
    until_stopped(&app, &created).await;
    assert!(sessions::list(&app.core, &project).unwrap().is_empty());
    let left: Vec<_> = std::fs::read_dir(dir.join("sessions")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    assert!(left.iter().all(|f| f == "index.json" || f == "index.lock"), "{left:?}");
    let cancelled = |app: &App| app.transcript.export_text().matches("cancelled").count();
    assert!(!app.running && app.aux.pending_submit.is_none() && cancelled(&app) == 1, "the deleted session's turn ended on screen");

    // The next prompt runs in a session of its own.
    press(&mut app, key(KeyCode::Esc)).await;
    app.handle_submit("again".into()).await.unwrap();
    app.settle_starts().await;
    let second = app.session_id.clone().expect("the next prompt starts a session");
    assert!(second != created && app.running);
    until_done(&mut app, &mut rx, &second).await;
    assert!(!app.running && bodies.lock().unwrap().len() == 2);

    // Deleting the current session while its turn runs ends that turn on screen too.
    app.handle_submit("once more".into()).await.unwrap();
    app.settle_starts().await;
    assert!(app.running);
    app.handle_submit("/resume".into()).await.unwrap();
    press(&mut app, ctrl('d')).await;
    press(&mut app, key(KeyCode::Enter)).await;
    assert!(app.session_id.is_none() && !app.running && cancelled(&app) == 2);
    until_stopped(&app, &second).await;
    assert!(sessions::list(&app.core, &project).unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

/// Esc while a later turn's start is in flight ends as a cancel right after
/// the start: the turn is cancelled, the transcript says so, and the prompt
/// queued meanwhile returns to the composer.
#[tokio::test]
async fn esc_while_a_later_turn_starts_cancels_it() {
    let (mut app, dir, mut rx) = live_app("openmax-start-esc-later");
    answering_endpoint(&app);
    sub(&mut app, "first").await;
    let id = app.session_id.clone().unwrap();
    until_done(&mut app, &mut rx, &id).await;
    app.handle_submit("second".into()).await.unwrap();
    app.handle_submit("queued".into()).await.unwrap();
    press(&mut app, key(KeyCode::Esc)).await;
    app.settle_starts().await;
    until_done(&mut app, &mut rx, &id).await;
    let text = app.transcript.export_text();
    assert!(!app.running && text.contains("## user\n\nsecond\n") && text.ends_with("> • cancelled\n\n> • queued input returned to the composer\n"), "{text}");
    assert!(app.queued.is_empty() && app.composer.text() == "queued");
    let _ = std::fs::remove_dir_all(dir);
}

/// /new and a first prompt in the new session while a later turn's start in
/// the old one waits on the store's lock: both starts land, the new session's
/// turn runs, and the old session's turn is cancelled and its session released.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_abandoned_while_another_is_in_flight_releases_its_session() {
    let (mut app, dir, mut rx) = live_app("openmax-start-two");
    answering_endpoint(&app);
    sub(&mut app, "first").await;
    let old = app.session_id.clone().unwrap();
    until_done(&mut app, &mut rx, &old).await;
    let store = hold_store(&dir);
    app.handle_submit("second".into()).await.unwrap();
    app.handle_submit("/new".into()).await.unwrap();
    app.handle_submit("fresh".into()).await.unwrap();
    assert!(app.running && app.session_id.is_none() && app.starts_in_flight == 2);
    drop(store);
    app.settle_starts().await;
    let new = app.session_id.clone().expect("the new session's start lands");
    assert_ne!(new, old);
    until_done(&mut app, &mut rx, &new).await;
    let text = app.transcript.export_text();
    assert!(!app.running && text.contains("## user\n\nfresh\n") && text.ends_with("## assistant\n\ndone\n"), "{text}");
    until_stopped(&app, &old).await;
    assert!(app.parked_releases.is_empty() && app.starts_in_flight == 0);
    let (other, _orx) = open_max_core::state::Core::new(dir.clone()).unwrap();
    sessions::attach(&other, &old).expect("the abandoned session is released");
    let _ = std::fs::remove_dir_all(dir);
}

/// The rate shown is the model's writing speed. A tool's run and the wait
/// for the reply after it are not counted, and no rate shows through them.
#[test]
fn the_token_rate_counts_only_the_time_the_model_writes() {
    let (mut app, dir) = app_fixture();
    app.running = true;
    let token = || AgentEvent::Token { text: "x".repeat(400) };
    let shown = |app: &mut App| frame(app, 80, 12).join("\n");

    // Two seconds between two pieces of a reply: the second piece, 100 tokens, took them.
    app.on_agent_event(token());
    app.last_token = app.last_token.and_then(|at| at.checked_sub(Duration::from_secs(2)));
    app.on_agent_event(token());
    let rate = app.tok_per_sec();
    assert!((25.0..=50.0).contains(&rate), "{rate}");
    assert!(shown(&mut app).contains("tok/s"));

    // A tool starts: writing has stopped, and the line says how long, not how fast.
    let args = serde_json::json!({"command": "sleep 300"});
    app.on_agent_event(AgentEvent::ToolStart { call_id: "c".into(), name: "bash".into(), args });
    let during = shown(&mut app);
    assert!(app.last_token.is_none() && during.contains("esc to cancel") && !during.contains("tok/s"), "{during}");

    // The reply after the tool starts a new stretch of writing: neither
    // the time since the last one nor its first piece changes the rate.
    let written = (app.stream_time, app.stream_chars);
    app.on_agent_event(AgentEvent::ToolEnd { call_id: "c".into(), ok: true, output: String::new(), duration_ms: Some(300_000) });
    assert!(!shown(&mut app).contains("tok/s"));
    app.on_agent_event(token());
    assert_eq!((app.stream_time, app.stream_chars), written);
    assert_eq!(app.tok_per_sec(), rate);
    assert!(shown(&mut app).contains("tok/s"));
    let _ = std::fs::remove_dir_all(dir);
}
