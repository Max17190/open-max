use ratatui::backend::TestBackend;
use ratatui::Terminal;

use super::tests::app_fixture;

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
    drop(reply);
    let per_line = held as f64 / LINES as f64;
    let storm_from = crate::heap_bytes().0;
    crate::reset_heap_peak();
    for width in [80, 60, 140, 100, 120] {
        terminal.backend_mut().resize(width, 40);
        terminal.draw(|f| app.draw(f)).unwrap();
    }
    let storm_peak = crate::heap_bytes().1 - storm_from;
    assert!(per_line <= BOUND as f64, "{per_line:.0} B/line > {BOUND}");
    assert!(storm_peak <= STORM_BOUND, "storm {storm_peak} > {STORM_BOUND}");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_streaming_reply_holds_one_wrapped_copy_of_itself() {
    use open_max_core::types::AgentEvent;
    const LINES: usize = 20_000;
    const BOUND: f64 = 10.0;
    let (mut app, dir) = app_fixture();
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.insert_user_block("find why settlement books a late retry twice, and fix it");
    terminal.draw(|f| app.draw(f)).unwrap();
    let reply = long_reply(LINES);
    let text = reply.len() as f64;
    let (before, _) = crate::heap_bytes();
    crate::reset_heap_peak();
    let mut from = 0;
    while from < reply.len() {
        let mut to = (from + 4_000).min(reply.len());
        while !reply.is_char_boundary(to) {
            to += 1;
        }
        app.on_agent_event(AgentEvent::Token { text: reply[from..to].to_string() });
        terminal.draw(|f| app.draw(f)).unwrap();
        from = to;
    }
    let (streamed, peak) = crate::heap_bytes();
    let (streamed, peak) = ((streamed - before) as f64, (peak - before) as f64);
    app.on_agent_event(AgentEvent::MessageDone { text: reply.clone() });
    terminal.draw(|f| app.draw(f)).unwrap();
    let done = (crate::heap_bytes().0 - before) as f64;
    println!(
        "MEASURE a_streaming_reply_holds_one_wrapped_copy_of_itself {LINES} lines, {:.2} MB of text: peak while streaming {:.2} MB ({:.1}x the text), held at the stream's end {:.2} MB ({:.1}x), held once done {:.2} MB ({:.1}x)",
        text / 1e6, peak / 1e6, peak / text, streamed / 1e6, streamed / text, done / 1e6, done / text
    );
    // The reply's text, its rendered lines and their wrapped rows; the tail's two clones of the rows held 13.7x.
    assert!(peak <= BOUND * text, "streaming the reply peaked at {:.1}x its text", peak / text);
    assert!(streamed <= BOUND * text, "the streamed reply held {:.1}x its text", streamed / text);
    let _ = std::fs::remove_dir_all(dir);
}
