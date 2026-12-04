use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use open_max_core::types::AgentEvent;
use ratatui::layout::Size;

use super::tests::{app_fixture, push_long_history};
use super::{App, Focus, TermEvent};
use crate::ui::screen_model::Rig;

fn mouse(kind: MouseEventKind, column: u16, row: u16) -> TermEvent {
    TermEvent::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE })
}
fn key(code: KeyCode) -> TermEvent {
    TermEvent::Key(KeyEvent::new(code, KeyModifiers::NONE))
}
fn tokens(text: &str) -> Vec<String> {
    let cs: Vec<char> = text.chars().collect();
    cs.chunks(12).map(|c| c.iter().collect()).collect()
}
fn step_text(n: usize, step: usize) -> String {
    format!(
        "Step {n}.{step}: refund in `reconcile_day` subtracts twice.\n\n\
         - `reconcile_day` with **bold**, *italic*, 漢字かな交じり文 and 🦀🦀\n\n\
         ```rust\nlet gross = reconcile_day(&entries)?;\nlet net = ledger.close_period(gross, &adjustments)?;\n```\n\n"
    )
}
fn screen_text(rig: &Rig) -> String {
    rig.shadow_vt.cells.iter().map(|c| c.symbol.as_str()).collect()
}
fn draw(app: &mut App, rig: &mut Rig, what: &str) {
    rig.frame(what, |f| app.draw(f));
    app.dirty.clear();
}

#[tokio::test]
async fn the_screen_equals_the_frame_for_the_apps_own_frames() {
    for (size, other) in [(Size::new(120, 40), Size::new(80, 24)), (Size::new(60, 24), Size::new(120, 40))] {
        let (mut app, dir) = app_fixture();
        let mut rig = Rig::new(size, true);
        push_long_history(&mut app, 80);
        app.note("Wide: 漢字かな交じり文 and 🦀🦀 crates/ledger/close.rs:214");
        draw(&mut app, &mut rig, "first");
        (app.running, app.turn_started) = (true, Some(Instant::now()));
        let r0: String = (0..6).map(|s| step_text(0, s)).collect();
        for tok in tokens(&r0) {
            app.on_agent_event(AgentEvent::Token { text: tok });
            draw(&mut app, &mut rig, "stream");
        }
        assert!(rig.scrolled_frames > 20);
        let text = app.stream_text.clone();
        app.on_agent_event(AgentEvent::MessageDone { text });
        draw(&mut app, &mut rig, "done");
        let area = app.chat_draw_area;
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
            for _ in 0..6 {
                let b = rig.scrolled_frames;
                app.on_term_event(mouse(kind, area.x + 1, area.y + 2)).await.unwrap();
                draw(&mut app, &mut rig, "wheel");
                assert_eq!(rig.scrolled_frames, b + 1);
            }
        }
        for c in [KeyCode::PageUp, KeyCode::PageUp, KeyCode::PageDown, KeyCode::PageUp] {
            app.on_term_event(key(c)).await.unwrap();
            draw(&mut app, &mut rig, "page");
        }
        let r1: String = (0..6).map(|s| step_text(1, s)).collect();
        for tok in tokens(&r1).into_iter().take(60) {
            app.on_agent_event(AgentEvent::Token { text: tok });
            draw(&mut app, &mut rig, "stream-scrolled");
        }
        app.composer.load("/");
        app.sync_completion();
        app.dirty.mark_chrome();
        draw(&mut app, &mut rig, "popup");
        app.on_term_event(mouse(MouseEventKind::ScrollUp, area.x + 1, area.y + 2)).await.unwrap();
        draw(&mut app, &mut rig, "wheel-popup");
        app.on_term_event(key(KeyCode::Esc)).await.unwrap();
        app.composer.clear();
        app.sync_completion();
        let row = area.y + area.height / 2;
        for (k, c) in [
            (MouseEventKind::Down(MouseButton::Left), area.x + 2),
            (MouseEventKind::Drag(MouseButton::Left), area.x + 30),
            (MouseEventKind::Up(MouseButton::Left), area.x + 30),
        ] {
            app.on_term_event(mouse(k, c, row)).await.unwrap();
            draw(&mut app, &mut rig, "select");
        }
        app.focus = Focus::Scrollback;
        for c in [KeyCode::Up, KeyCode::Up, KeyCode::Down] {
            app.on_term_event(key(c)).await.unwrap();
            draw(&mut app, &mut rig, "block-sel");
        }
        app.focus = Focus::Composer;
        for sz in [other, size] {
            rig.resize(sz);
            app.on_term_event(TermEvent::Resize(sz.width, sz.height)).await.unwrap();
            draw(&mut app, &mut rig, "resize");
            app.on_term_event(mouse(MouseEventKind::ScrollDown, area.x + 1, area.y + 2)).await.unwrap();
            draw(&mut app, &mut rig, "post-resize");
        }
        let text = app.stream_text.clone();
        app.on_agent_event(AgentEvent::MessageDone { text });
        for _ in 0..2 { app.on_term_event(key(KeyCode::Esc)).await.unwrap(); }
        draw(&mut app, &mut rig, "live-tail");
        let cid = "call-build".to_string();
        let args = serde_json::json!({"command": "cargo build"});
        app.on_agent_event(AgentEvent::ToolStart { call_id: cid.clone(), name: "bash".into(), args });
        draw(&mut app, &mut rig, "tool-start");
        for (n, line) in ["Compiling core", "Compiling 漢字 🦀", "\u{1b}[32mLink\u{1b}[0m\tdone"].iter().enumerate() {
            let lines = 40 * (n as u64 + 1);
            app.on_agent_event(AgentEvent::ToolProgress { call_id: cid.clone(), line: (*line).into(), lines });
            draw(&mut app, &mut rig, "progress");
            assert!(screen_text(&rig).contains(&format!("{lines} lines")));
        }
        app.on_agent_event(AgentEvent::ToolEnd { call_id: cid, ok: true, output: "ok".into(), duration_ms: None });
        draw(&mut app, &mut rig, "tool-end");
        assert!(!screen_text(&rig).contains("120 lines"));
        assert!(rig.shadow_bytes * 3 < rig.plain_bytes);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[tokio::test]
async fn the_screen_is_the_plain_backends_with_emoji_sequences() {
    let (mut app, dir) = app_fixture();
    let mut rig = Rig::new(Size::new(120, 40), true);
    rig.inexact_allowed = true;
    push_long_history(&mut app, 80);
    app.note("Emoji: ❤️ and 👩‍💻 and 👍🏽 beside 漢字 and 🦀");
    draw(&mut app, &mut rig, "first");
    (app.running, app.turn_started) = (true, Some(Instant::now()));
    let text: String = (0..3).map(|s| format!("{}- ⚠️ ✔️ 👩‍💻 {s}\n\n", step_text(3, s))).collect();
    for tok in tokens(&text) {
        app.on_agent_event(AgentEvent::Token { text: tok });
        draw(&mut app, &mut rig, "stream");
    }
    let area = app.chat_draw_area;
    for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
        for _ in 0..4 {
            app.on_term_event(mouse(kind, area.x + 1, area.y + 2)).await.unwrap();
            draw(&mut app, &mut rig, "wheel");
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}
