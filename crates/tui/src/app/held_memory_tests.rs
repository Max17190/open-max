//! What the chat app holds for its history once a turn is over, counted
//! by the test allocator: byte counts, so every build asserts them, and the
//! test job runs them on every pull request on both of CI's runners. They
//! sit under `app` beside its other tests because the binary has no library
//! target.

use ratatui::backend::TestBackend;
use ratatui::Terminal;

use super::tests::app_fixture;

/// A reply of `lines` source lines as a model streams one: paragraphs
/// that wrap at 120 columns, list items with inline code and emphasis,
/// a fenced code block, and a line of wide characters and emoji.
pub(super) fn long_reply(lines: usize) -> String {
    let mut reply = String::new();
    let mut written = 0;
    for section in 0.. {
        let mut push = |line: String| {
            if written < lines {
                reply.push_str(&line);
                reply.push('\n');
                written += 1;
            }
        };
        push(format!(
            "Section {section}: the settlement job reads each batch twice when a retry lands after the cutoff, \
             so the second read books the same transfers again under the next day's ledger."
        ));
        push(String::new());
        push(format!("- `settle_batch` now keys its reads by batch id {section} and skips one it has booked"));
        push("- the retry path keeps the **original** cutoff, and the *new* test replays a late retry".to_string());
        push("```rust".to_string());
        for step in 0..6 {
            push(format!("    let booked_{step} = ledger.book(&batch, cutoff).map(|entry| entry.id).unwrap_or_default();"));
        }
        push("```".to_string());
        push("Wide: 精算バッチの再試行 and 🧾🧾 beside a path crates/settle/src/batch/retry.rs:88".to_string());
        if written >= lines {
            break;
        }
    }
    reply
}

/// What the terminal UI holds for a long finished reply, per source line,
/// and the most a run of resizes adds to it while it rewraps the reply.
///
/// Method: an `App` on a 120x40 `TestBackend` takes a prompt and then a
/// 5,000-line markdown reply (`long_reply`) as a stream of 16,000-byte
/// tokens, a frame drawn after each, then the reply's end and a frame. The
/// heap the test allocator counts on this thread, from before the prompt to
/// after that frame, divided by the reply's lines, is what a line of
/// history costs once its turn is over: the block's lines and its wrap,
/// the reply's text kept for /copy, and whatever else outlived the stream.
/// Then a frame at each of 80, 60, 140, 100 and 120 columns rewraps the
/// reply, which is in view; the most the heap held during them over what it
/// held before them is the resizes' peak, the terminal's own buffers
/// included.
///
/// Measured on this tree: 369 bytes a line in every build, and a peak of
/// 720,702 bytes (720,704 in a release build). The reply wraps a chunk of
/// its lines at a time, only the chunks a frame shows, so the frames hold
/// the rows of the chunks at the bottom of the view and no more. Wrapped
/// whole on the frame that first showed it and on each resize, it held
/// every row: 719 bytes a line and a peak of 2,583,519 bytes on the tree
/// before this one. Before that, each block also kept its text twice more (a
/// plain copy for selection and a lowercase one for find), the live tail's
/// buffers outlived the reply, and a rewrap built the new wrap beside the
/// old one and kept the room of the most rows any width had wrapped it to:
/// 1,135 bytes a line and a peak of 4,204,406 bytes. The bounds are this
/// tree's measurements plus a twentieth, rounded up to 10 bytes and to
/// 10 kB.
#[test]
fn a_long_reply_holds_at_most_390_bytes_a_line() {
    use open_max_core::types::AgentEvent;
    const LINES: usize = 5_000;
    const BOUND: usize = 390;
    const STORM_BOUND: isize = 760_000;
    let (mut app, dir) = app_fixture();
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal.draw(|f| app.draw(f)).unwrap();
    let reply = long_reply(LINES);
    assert_eq!(reply.lines().count(), LINES);
    let (before, _) = crate::heap_bytes();
    app.insert_user_block("find why settlement books a late retry twice, and fix it");
    let mut from = 0;
    while from < reply.len() {
        let mut to = (from + 16_000).min(reply.len());
        while !reply.is_char_boundary(to) {
            to += 1;
        }
        app.on_agent_event(AgentEvent::Token { text: reply[from..to].to_string() });
        terminal.draw(|f| app.draw(f)).unwrap();
        from = to;
    }
    app.on_agent_event(AgentEvent::MessageDone { text: reply.clone() });
    terminal.draw(|f| app.draw(f)).unwrap();
    let held = crate::heap_bytes().0 - before;
    let per_line = held as f64 / LINES as f64;
    let storm_from = crate::heap_bytes().0;
    crate::reset_heap_peak();
    for width in [80, 60, 140, 100, 120] {
        terminal.backend_mut().resize(width, 40);
        terminal.draw(|f| app.draw(f)).unwrap();
    }
    let storm_peak = crate::heap_bytes().1 - storm_from;
    let build = if cfg!(debug_assertions) { "debug" } else { "release" };
    println!(
        "MEASURE a_long_reply_holds_at_most_390_bytes_a_line held={per_line:.0} bytes/line (bound {BOUND}) storm-peak={storm_peak} bytes (bound {STORM_BOUND}) ({LINES} lines, {held} bytes held, {build})",
    );
    assert!(per_line <= BOUND as f64, "a finished {LINES}-line reply holds {per_line:.0} bytes a line");
    assert!(storm_peak <= STORM_BOUND, "rewrapping a {LINES}-line reply held {storm_peak} bytes more at its peak");
    let _ = std::fs::remove_dir_all(dir);
}
