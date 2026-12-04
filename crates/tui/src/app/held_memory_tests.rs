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

fn stream_reply(reply: &str, chunk: usize) -> (super::App, std::path::PathBuf, Terminal<TestBackend>, f64, f64) {
    use open_max_core::types::AgentEvent;
    let (mut app, dir) = app_fixture();
    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    app.insert_user_block("find why settlement books a late retry twice, and fix it");
    app.running = true;
    terminal.draw(|f| app.draw(f)).unwrap();
    let (before, _) = crate::heap_bytes();
    crate::reset_heap_peak();
    let mut from = 0;
    while from < reply.len() {
        let mut to = (from + chunk).min(reply.len());
        while !reply.is_char_boundary(to) {
            to += 1;
        }
        app.on_agent_event(AgentEvent::Token { text: reply[from..to].to_string() });
        terminal.draw(|f| app.draw(f)).unwrap();
        from = to;
    }
    let (held, peak) = crate::heap_bytes();
    (app, dir, terminal, (held - before) as f64, (peak - before) as f64)
}

// The reply's text, its rendered lines and their heights grow with it (4.7x); the rows held near its end, at most
// 2 * KEEP_ROWS, are a fixed cost that dominates a short reply. The tail's two clones of every row held 13.7x at 20,000
// lines and 14.2x at 5,000. Measured: 7.61 MB on 1.52 MB at 20,000 lines, 2.35 MB on 0.38 MB at 5,000.
#[test]
fn a_streaming_reply_peaks_under_five_times_its_text_plus_its_kept_rows() {
    for lines in [1_000, 5_000, 20_000] {
        streaming_reply_memory(lines);
    }
}

fn streaming_reply_memory(lines: usize) {
    use open_max_core::types::AgentEvent;
    const BOUND: f64 = 5.0;
    const BYTES_A_KEPT_ROW: f64 = 320.0;
    let reply = long_reply(lines);
    let text = reply.len() as f64;
    let bound = BOUND * text + (2 * crate::ui::markdown::KEEP_ROWS) as f64 * BYTES_A_KEPT_ROW;
    let (_, burst_dir, _, burst_held, burst_peak) = stream_reply(&reply, reply.len());
    let _ = std::fs::remove_dir_all(burst_dir);
    let (mut app, dir, mut terminal, streamed, peak) = stream_reply(&reply, 4_000);
    let before = crate::heap_bytes().0 - streamed as isize;
    let (mut most_allocations, mut most_held) = (0, 0);
    for up in [10, 2_000, 60_000, 30, 100_000, 5] {
        app.transcript.scroll_up(up);
        let allocations = crate::allocations();
        terminal.draw(|f| app.draw(f)).unwrap();
        most_allocations = most_allocations.max(crate::allocations() - allocations);
        most_held = most_held.max(app.tail.stream_md.held_rows());
    }
    app.transcript.follow();
    app.on_agent_event(AgentEvent::MessageDone { text: reply.clone() });
    terminal.draw(|f| app.draw(f)).unwrap();
    let done = (crate::heap_bytes().0 - before) as f64;
    println!(
        "MEASURE a_streaming_reply_peaks_under_five_times_its_text_plus_its_kept_rows {lines} lines, {:.2} MB of text: peak while streaming {:.2} MB ({:.1}x the text), held at the stream's end {:.2} MB ({:.1}x), held once done {:.2} MB ({:.1}x); in one event peak {:.2} MB ({:.1}x) held {:.2} MB ({:.1}x); scrolled into the tail: most rows held {most_held}, most allocations a frame {most_allocations}",
        text / 1e6, peak / 1e6, peak / text, streamed / 1e6, streamed / text, done / 1e6, done / text, burst_peak / 1e6, burst_peak / text, burst_held / 1e6, burst_held / text
    );
    for (what, bytes) in [("peaked", peak), ("held", streamed), ("peaked in one event", burst_peak), ("held from one event", burst_held)] {
        assert!(bytes <= bound, "streaming {lines} lines {what} {:.2} MB ({:.1}x its text) > {:.2} MB", bytes / 1e6, bytes / text, bound / 1e6);
    }
    let keep = crate::ui::markdown::KEEP_ROWS;
    assert!(most_held <= 2 * keep + 3 * 40, "a frame scrolled into the streaming reply held {most_held} of its rows");
    assert!(most_allocations < 5_000, "a frame scrolled into the streaming reply allocated {most_allocations} times");
    let _ = std::fs::remove_dir_all(dir);
}
