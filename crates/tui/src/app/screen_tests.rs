//! The app's own frames through the terminal backend, held to a terminal
//! model: the screen the backend's bytes leave is the one the plain
//! crossterm backend leaves, cell for cell, after every frame. They sit under
//! `app` because the frames are `App::draw`'s.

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

/// A reply as a model streams it, in 12-byte tokens: wrapping prose, a list
/// with inline code and emphasis, a code fence, wide characters.
fn reply(n: usize) -> Vec<String> {
    tokens(&(0..6).map(|step| step_text(n, step)).collect::<String>())
}

/// A text in 12-character tokens.
fn tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    chars.chunks(12).map(|chunk| chunk.iter().collect()).collect()
}

/// Step `step` of reply `n`.
fn step_text(n: usize, step: usize) -> String {
    format!(
        "Step {n}.{step}: the refund path in `reconcile_day` subtracts each refund from the gross total and then \
         subtracts it again when the ledger closes the period.\n\n\
         - `reconcile_day` returns the gross amount it summed, with **bold** and *italic*\n\
         - 漢字かな交じり文 and 🦀🦀 in a list item\n\n\
         ```rust\nlet gross = reconcile_day(&entries)?;\nlet net = ledger.close_period(gross, &adjustments)?;\n```\n\n"
    )
}

/// Every kind of frame a session draws, from `App::draw` at 120, 80 and 60
/// columns: a reply streaming in, wheel steps both ways, page jumps, a reply
/// streaming under a reader scrolled up, the completion popup over the
/// conversation, a text selection and a selected block, resizes, and a
/// running command's progress row redrawn under its block and under wheel
/// steps until the call ends. After
/// each frame the screen the shadow backend's bytes leave is the plain
/// backend's, cell for cell, and the frame; the shifts are taken, and the
/// whole sequence writes under a third of the plain backend's bytes.
#[tokio::test]
async fn the_screen_equals_the_frame_for_the_apps_own_frames() {
    for (size, other) in [
        (Size::new(120, 40), Size::new(80, 24)),
        (Size::new(80, 24), Size::new(60, 24)),
        (Size::new(60, 24), Size::new(120, 40)),
    ] {
        let (mut app, dir) = app_fixture();
        let mut rig = Rig::new(size, true);
        let frame = |app: &mut App, rig: &mut Rig, what: &str| {
            rig.frame(&format!("{what} at {}x{}", rig.size.width, rig.size.height), |f| app.draw(f));
            app.dirty.clear();
        };
        push_long_history(&mut app, 80);
        app.note("Wide: 漢字かな交じり文 and 🦀🦀 then a long path crates/ledger/src/reconcile/period/close.rs:214");
        frame(&mut app, &mut rig, "the first frame");
        app.running = true;
        app.turn_started = Some(Instant::now());
        for token in reply(0) {
            app.on_agent_event(AgentEvent::Token { text: token });
            frame(&mut app, &mut rig, "a streamed token");
        }
        let streamed = rig.scrolled_frames;
        assert!(streamed > 20, "{streamed} streaming frames scrolled");
        let text = app.stream_text.clone();
        app.on_agent_event(AgentEvent::MessageDone { text });
        frame(&mut app, &mut rig, "the reply done");
        let area = app.chat_draw_area;
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
            for _ in 0..8 {
                let before = rig.scrolled_frames;
                app.on_term_event(mouse(kind, area.x + 1, area.y + 2)).await.unwrap();
                frame(&mut app, &mut rig, &format!("a wheel step ({kind:?})"));
                assert_eq!(rig.scrolled_frames, before + 1, "a wheel step ({kind:?}) scrolls");
            }
        }
        for code in [KeyCode::PageUp, KeyCode::PageUp, KeyCode::PageDown, KeyCode::PageUp] {
            app.on_term_event(key(code)).await.unwrap();
            frame(&mut app, &mut rig, &format!("a page jump ({code:?})"));
        }
        // A reply streams under a reader scrolled up, who stays put.
        for token in reply(1).into_iter().take(80) {
            app.on_agent_event(AgentEvent::Token { text: token });
            frame(&mut app, &mut rig, "a token under a reader scrolled up");
        }
        app.composer.load("/");
        app.sync_completion();
        assert!(app.completion.is_some(), "the completion popup opens");
        app.dirty.mark_chrome();
        frame(&mut app, &mut rig, "the popup opening");
        app.on_term_event(mouse(MouseEventKind::ScrollUp, area.x + 1, area.y + 2)).await.unwrap();
        frame(&mut app, &mut rig, "a wheel step under the popup");
        app.on_term_event(key(KeyCode::Esc)).await.unwrap();
        app.composer.load("");
        app.sync_completion();
        app.dirty.mark_chrome();
        frame(&mut app, &mut rig, "the popup closing");
        let row = area.y + area.height / 2;
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), area.x + 2),
            (MouseEventKind::Drag(MouseButton::Left), area.x + 30),
            (MouseEventKind::Up(MouseButton::Left), area.x + 30),
        ] {
            app.on_term_event(mouse(kind, column, row)).await.unwrap();
            frame(&mut app, &mut rig, "a text selection");
        }
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown, MouseEventKind::ScrollDown] {
            app.on_term_event(mouse(kind, area.x + 1, area.y + 2)).await.unwrap();
            frame(&mut app, &mut rig, "a wheel step under a text selection");
        }
        app.focus = Focus::Scrollback;
        for code in [KeyCode::Up, KeyCode::Up, KeyCode::Up, KeyCode::Down] {
            app.on_term_event(key(code)).await.unwrap();
            frame(&mut app, &mut rig, &format!("a block selected ({code:?})"));
        }
        app.focus = Focus::Composer;
        for size in [other, size] {
            rig.resize(size);
            app.on_term_event(TermEvent::Resize(size.width, size.height)).await.unwrap();
            frame(&mut app, &mut rig, "a resize");
            app.on_term_event(mouse(MouseEventKind::ScrollDown, area.x + 1, area.y + 2)).await.unwrap();
            frame(&mut app, &mut rig, "a wheel step after a resize");
        }
        for token in reply(2).into_iter().take(60) {
            app.on_agent_event(AgentEvent::Token { text: token });
            frame(&mut app, &mut rig, "a token after a resize");
        }
        // A running command's progress row under its block: drawn, redrawn,
        // under wheel steps both ways, and gone with the call.
        let text = app.stream_text.clone();
        app.on_agent_event(AgentEvent::MessageDone { text });
        app.on_term_event(key(KeyCode::Esc)).await.unwrap();
        app.on_term_event(key(KeyCode::Esc)).await.unwrap();
        frame(&mut app, &mut rig, "back at the live tail");
        let call_id = "call-build".to_string();
        let args = serde_json::json!({ "command": "cargo build --workspace" });
        app.on_agent_event(AgentEvent::ToolStart { call_id: call_id.clone(), name: "bash".into(), args });
        frame(&mut app, &mut rig, "a command starting");
        for (n, line) in ["Compiling open-max-core v2026.11.6", "Compiling openmax 漢字 🦀", "\u{1b}[32mLinking\u{1b}[0m\tdone"].iter().enumerate() {
            let (line, lines) = (line.to_string(), 40 * (n as u64 + 1));
            app.on_agent_event(AgentEvent::ToolProgress { call_id: call_id.clone(), line, lines });
            frame(&mut app, &mut rig, "a progress row");
            assert!(screen_text(&rig).contains(&format!("{lines} lines")), "the progress row is on screen");
        }
        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollUp, MouseEventKind::ScrollDown, MouseEventKind::ScrollDown] {
            app.on_term_event(mouse(kind, area.x + 1, area.y + 2)).await.unwrap();
            frame(&mut app, &mut rig, &format!("a wheel step over a progress row ({kind:?})"));
        }
        app.on_agent_event(AgentEvent::ToolProgress { call_id: call_id.clone(), line: "Finished".into(), lines: 200 });
        frame(&mut app, &mut rig, "a progress row after wheel steps");
        assert!(screen_text(&rig).contains("200 lines"), "the progress row is on screen after wheel steps");
        app.on_agent_event(AgentEvent::ToolEnd { call_id, ok: true, output: "Finished".into(), duration_ms: None });
        frame(&mut app, &mut rig, "the command done");
        assert!(!screen_text(&rig).contains("200 lines"), "the progress row ends with the call");
        assert!(
            rig.shadow_bytes * 3 < rig.plain_bytes,
            "at {}x{}, {} bytes with scrolls and {} without",
            size.width,
            size.height,
            rig.shadow_bytes,
            rig.plain_bytes
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

/// The text on the screen the shadow backend's bytes left.
fn screen_text(rig: &Rig) -> String {
    rig.shadow_vt.cells.iter().map(|cell| cell.symbol.as_str()).collect()
}

/// The app's frames with emoji whose cells a terminal may count otherwise
/// than ratatui (an emoji with a variation selector, joined emoji): ratatui's
/// own diff leaves cells off the frame there on a terminal that counts them
/// as it does, so the screen is held to the plain backend's, cell for cell.
#[tokio::test]
async fn the_screen_is_the_plain_backends_with_emoji_sequences() {
    let (mut app, dir) = app_fixture();
    let mut rig = Rig::new(Size::new(120, 40), true);
    rig.inexact_allowed = true;
    let frame = |app: &mut App, rig: &mut Rig, what: &str| {
        rig.frame(what, |f| app.draw(f));
        app.dirty.clear();
    };
    push_long_history(&mut app, 80);
    app.note("Emoji: ❤️ and 👩‍💻 and 👍🏽 beside 漢字 and 🦀");
    frame(&mut app, &mut rig, "the first frame");
    app.running = true;
    app.turn_started = Some(Instant::now());
    let text = (0..4).map(|step| format!("{}- ⚠️ a warning, ✔️ a check and 👩‍💻 at work {step}\n\n", step_text(3, step))).collect::<String>();
    for token in tokens(&text) {
        app.on_agent_event(AgentEvent::Token { text: token });
        frame(&mut app, &mut rig, "a streamed token");
    }
    let area = app.chat_draw_area;
    for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
        for _ in 0..6 {
            app.on_term_event(mouse(kind, area.x + 1, area.y + 2)).await.unwrap();
            frame(&mut app, &mut rig, &format!("a wheel step ({kind:?})"));
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}
