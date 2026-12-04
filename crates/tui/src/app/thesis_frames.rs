use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use open_max_core::types::AgentEvent;
use ratatui::backend::TestBackend;
use ratatui::layout::{Rect, Size};
use ratatui::{Terminal, TerminalOptions, Viewport};

use super::tests::{app_fixture, push_long_history};
use super::App;
use crate::ui::screen::ShadowBackend;
use crate::ui::transcript::Transcript;

const LINES: usize = 100_000;
const FILL_STEP: usize = 1_000;
const FRAMES: usize = if cfg!(debug_assertions) { 101 } else { 1_000 };
const WIDTH: u16 = 140;
const HEIGHT: u16 = 45;

struct Sink(Rc<Cell<usize>>);
impl std::io::Write for Sink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.set(self.0.get() + buf.len());
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn quantile(sorted: &[f64], q: f64) -> f64 {
    sorted[((sorted.len() - 1) as f64 * q).round() as usize]
}

fn median(mut values: Vec<usize>) -> usize {
    values.sort_unstable();
    values[values.len() / 2]
}

#[test]
fn transcript_frame_p99_at_100k_lines() {
    const TARGET_MS: f64 = 0.5;
    let (mut app, dir) = app_fixture();
    let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    let mut blocks = 0;
    loop {
        terminal.draw(|f| app.draw(f)).unwrap();
        if app.transcript.len() >= LINES {
            break;
        }
        assert!(
            blocks == 0 || app.transcript.len() > 0,
            "a frame drew {blocks} blocks and the transcript counts no rows"
        );
        assert!(
            blocks < LINES,
            "{blocks} blocks pushed, and the transcript counts {} rows",
            app.transcript.len()
        );
        push_long_history(&mut app, FILL_STEP);
        blocks += FILL_STEP;
    }
    let rows = app.transcript.len();
    let mut frame = |app: &mut App, scroll: bool| {
        let started = Instant::now();
        if scroll {
            app.transcript.scroll_up(1);
        }
        app.dirty.mark_chat();
        terminal.draw(|f| app.draw(f)).unwrap();
        started.elapsed().as_secs_f64() * 1e3
    };
    for _ in 0..50 {
        frame(&mut app, false);
    }
    let mut idle: Vec<f64> = (0..FRAMES).map(|_| frame(&mut app, false)).collect();
    let mut scrolling: Vec<f64> = (0..FRAMES).map(|_| frame(&mut app, true)).collect();
    assert_eq!(
        app.transcript.offset(),
        FRAMES,
        "every scrolling frame moved the view one row"
    );
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let mut stats = Vec::new();
    for (phase, samples) in [("idle", &mut idle), ("scrolling", &mut scrolling)] {
        samples.sort_by(f64::total_cmp);
        let (median, p99) = (quantile(samples, 0.5), quantile(samples, 0.99));
        println!(
            "MEASURE transcript_frame_p99_at_100k_lines {phase} n={} median={median:.3}ms p99={p99:.3}ms ({blocks} blocks, {rows} rows; target {TARGET_MS}ms, {build})",
            samples.len()
        );
        stats.push((phase, median, p99));
    }
    for (phase, median, p99) in stats {
        if cfg!(debug_assertions) {
            assert!(
                median < TARGET_MS * 20.0,
                "debug {phase} frame median {median:.3}ms is past the 20x sanity bound"
            );
        } else {
            assert!(
                p99 <= TARGET_MS,
                "{phase} frame p99 {p99:.3}ms at {rows} lines is past the {TARGET_MS}ms target"
            );
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

fn push_marathon(app: &mut App, from: usize, blocks: usize) {
    let read: String = (1..=40)
        .map(|n| {
            format!("{n:>4}    let entry = entries.get(index).ok_or(Error::Missing(index))?;\n")
        })
        .collect();
    let grep =
        "crates/ledger/src/reconcile.rs:214:        total -= refund.amount_cents;\n".repeat(12);
    let passing: String = (1..=20)
        .map(|n| format!("test reconcile::tests::refund_{n}_settles_once ... ok\n"))
        .collect();
    let failing = "   Compiling ledger v0.4.2 (/work/crates/ledger)\n\
        error[E0308]: mismatched types\n   --> crates/ledger/src/reconcile.rs:214:31\n    |\n\
        214 |     let total: u64 = entries.iter().filter(|entry| entry.settled_at.date() == day).map(|entry| entry.amount_cents_after_fees).sum::<i64>();\n\
        \x20   |                ---   ^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^^ expected `u64`, found `i64`\n\
        \x20   |                |\n    |                expected due to this\n    |\n\
        help: you can convert an `i64` to a `u64` and panic if the converted value doesn't fit\n    |\n\
        214 |     let total: u64 = entries.iter().filter(|entry| entry.settled_at.date() == day).map(|entry| entry.amount_cents_after_fees).sum::<i64>().try_into().unwrap();\n\
        \x20   |                                                                                                                                         ++++++++++++++++++++\n\
        error: could not compile `ledger` (lib) due to 1 previous error\n";
    let tool = |app: &mut App, name: &str, summary: &str, output: &str, ok: bool| {
        let compact = crate::ui::tool_card::tool_block(name, summary, ok, output, None);
        app.transcript.push_tool(compact, output.to_string(), ok);
    };
    for index in from..from + blocks {
        if index % 1_200 == 0 {
            app.insert_user_block(&format!(
                "turn {index}: the reconciliation job still double-counts refunds; find why, fix it, and run the full suite"
            ));
            continue;
        }
        match index % 12 {
            0 => app.transcript.push_assistant(crate::ui::markdown::render(&format!(
                "Step {index}: the refund path in `reconcile_day` subtracts each refund from the gross total and then \
                 subtracts it again when the ledger closes the period, so a refunded order is counted twice against \
                 the merchant; the fix keeps one subtraction, in the ledger, where the period's other adjustments are \
                 applied, and leaves the day's total gross.\n\n\
                 - `reconcile_day` stops adjusting for refunds and returns the gross amount it summed\n\
                 - `Ledger::close_period` applies refunds, chargebacks and fee reversals in one pass, in the order the \
                 processor settled them, so a refund that crosses midnight lands in the period that settled it\n\
                 - the regression test replays the refund that exposed this\n\n\
                 ```rust\nlet gross = reconcile_day(&entries)?;\nlet net = ledger.close_period(gross, &adjustments)?;\n\
                 assert_eq!(net, expected_net);\n```"
            ))),
            1 => tool(app, "read_file", "crates/ledger/src/reconcile.rs", &read, true),
            2 => tool(app, "grep", "refund.amount_cents", &grep, true),
            3 => app.transcript.push_assistant(crate::ui::markdown::render("Running the suite again with the fix in place.")),
            4 | 7 => tool(app, "edit_file", "crates/ledger/src/reconcile.rs", "Edited crates/ledger/src/reconcile.rs: 1 replacement\n", true),
            5 => tool(app, "bash", "cargo test -p ledger", failing, false),
            6 | 10 => app.transcript.push_assistant(crate::ui::markdown::render(
                "The **ledger** tests pass; `cargo clippy` flags one needless clone in `settlement.rs`, which the next \
                 edit removes before the full workspace run, and the period close keeps its order of adjustments.",
            )),
            8 => tool(app, "bash", "cargo test -p ledger", &passing, true),
            9 => app.transcript.push(vec![ratatui::text::Line::from(format!(
                "context compacted at step {index}: 182,044 tokens summarized into 6,210"
            ))]),
            _ => tool(app, "bash", "git diff --stat", " crates/ledger/src/reconcile.rs | 6 +++---\n 1 file changed, 3 insertions(+), 3 deletions(-)\n", true),
        }
    }
}

#[test]
fn transcript_frame_p99_at_1m_lines() {
    const TARGET_MS: f64 = 0.25;
    const LINUX_RATCHET_MS: f64 = 0.41;
    const BOUND_MS: f64 = if cfg!(target_os = "linux") {
        LINUX_RATCHET_MS
    } else {
        TARGET_MS
    };
    const FILL_TO: usize = if cfg!(debug_assertions) {
        25_000
    } else {
        1_000_000
    };
    const STEP: usize = if cfg!(debug_assertions) {
        1_200
    } else {
        12_000
    };
    const ATTEMPTS: usize = if cfg!(debug_assertions) { 1 } else { 3 };
    let (mut app, dir) = app_fixture();
    let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
    let (before, _) = crate::heap_bytes();
    let mut blocks = 0;
    loop {
        terminal.draw(|f| app.draw(f)).unwrap();
        if app.transcript.len() >= FILL_TO {
            break;
        }
        assert!(
            blocks == 0 || app.transcript.len() > 0,
            "a frame drew {blocks} blocks and the transcript counts no rows"
        );
        assert!(
            blocks < FILL_TO,
            "{blocks} blocks pushed, and the transcript counts {} rows",
            app.transcript.len()
        );
        push_marathon(&mut app, blocks, STEP);
        blocks += STEP;
    }
    let rows = app.transcript.len();
    let held = crate::heap_bytes().0 - before;
    let chat = super::conversation_layout(Rect::new(0, 0, WIDTH, HEIGHT), true, 3, 0, 0).chat;
    let mut chat_allocations = 0;
    for _ in 0..3 {
        let allocations = crate::allocations();
        terminal.draw(|f| app.draw_chat(f, chat)).unwrap();
        chat_allocations = crate::allocations() - allocations;
    }
    type Scroll = fn(&mut Transcript);
    let mut frame = |app: &mut App, scroll: Scroll| {
        let allocations = crate::allocations();
        let started = Instant::now();
        scroll(&mut app.transcript);
        app.dirty.mark_chat();
        terminal.draw(|f| app.draw(f)).unwrap();
        (
            started.elapsed().as_secs_f64() * 1e3,
            crate::allocations() - allocations,
        )
    };
    let still: Scroll = |_| {};
    for _ in 0..50 {
        frame(&mut app, still);
    }
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let phases: [(&str, Scroll); 3] = [
        ("idle", still),
        ("scrolling", |t| t.scroll_up(1)),
        ("scrolling-at-top", |t| t.scroll_down(1)),
    ];
    let mut stats = Vec::new();
    for (phase, scroll) in phases {
        if phase == "scrolling-at-top" {
            let top = app.transcript.len();
            app.transcript.set_offset(top);
            for _ in 0..50 {
                frame(&mut app, still);
            }
        }
        for _ in 0..ATTEMPTS {
            let samples: Vec<_> = (0..FRAMES).map(|_| frame(&mut app, scroll)).collect();
            let allocations =
                samples.iter().map(|s| s.1).sum::<u64>() as f64 / samples.len() as f64;
            let mut samples: Vec<f64> = samples.into_iter().map(|s| s.0).collect();
            samples.sort_by(f64::total_cmp);
            let (median, p99) = (quantile(&samples, 0.5), quantile(&samples, 0.99));
            println!(
                "MEASURE transcript_frame_p99_at_1m_lines {phase} n={} median={median:.3}ms p99={p99:.3}ms allocations/frame={allocations:.1} ({blocks} blocks, {rows} rows; target {TARGET_MS}ms, {build})",
                samples.len()
            );
            stats.push((phase, median, p99));
            if p99 <= BOUND_MS {
                break;
            }
        }
    }
    let page = usize::from(HEIGHT);
    let transcript = &mut app.transcript;
    let top = transcript.len();
    transcript.set_offset(top);
    loop {
        transcript.settle_view(page, 0);
        let top = transcript.len().saturating_sub(page);
        transcript.clamp_offset(top);
        if transcript.offset() == 0 {
            break;
        }
        transcript.scroll_down(page);
    }
    let (read, peak) = crate::heap_bytes();
    let (read, peak) = (read - before, peak - before);
    let per_row = held as f64 / rows as f64;
    let mb = |bytes: isize| bytes as f64 / 1e6;
    println!(
        "MEASURE transcript_frame_p99_at_1m_lines memory held={:.1}MB ({per_row:.0} bytes/row) after-reading-every-row={:.1}MB ({} rows, every one wrapped) peak={:.1}MB idle-conversation-allocations={chat_allocations} ({rows} rows, {build})",
        mb(held),
        mb(read),
        app.transcript.len(),
        mb(peak)
    );
    let stated = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/development.md"
    ))
    .unwrap();
    let claim = format!(
        "a release build holds it to a ratchet of {LINUX_RATCHET_MS} ms until it meets its target"
    );
    assert!(
        stated.contains(&claim),
        "docs/development.md does not say \"{claim}\", which this test holds"
    );
    assert_eq!(
        chat_allocations, 0,
        "an idle frame of the conversation allocated"
    );
    assert!(
        per_row <= 420.0,
        "the transcript holds {per_row:.0} bytes a row"
    );
    assert!(
        read - held <= 5_000_000,
        "reading every row once grew the heap by {:.1} MB",
        mb(read - held)
    );
    for (phase, _) in phases {
        let measured: Vec<_> = stats.iter().filter(|stat| stat.0 == phase).collect();
        if cfg!(debug_assertions) {
            let median = measured[0].1;
            assert!(
                median < TARGET_MS * 20.0,
                "debug {phase} frame median {median:.3}ms is past the 20x sanity bound"
            );
        } else {
            let p99s: Vec<f64> = measured.iter().map(|stat| stat.2).collect();
            assert!(
                p99s.iter().any(|&p99| p99 <= BOUND_MS),
                "{phase} frame p99 {p99s:.3?}ms at {rows} lines is past its {BOUND_MS}ms bound (target {TARGET_MS}ms) in each measurement"
            );
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

fn streamed_reply(n: usize, bytes: usize) -> String {
    let mut reply = String::new();
    let mut step = 0;
    while reply.len() < bytes {
        reply.push_str(&format!(
            "Step {n}.{step}: the refund path in `reconcile_day` subtracts each refund from the gross total and then \
             subtracts it again when the ledger closes the period, so a refunded order is counted twice.\n\n\
             - `reconcile_day` stops adjusting for refunds and returns the gross amount it summed\n\
             - the regression test replays the refund that exposed this, with **bold** and *italic*\n\n\
             ```rust\nlet gross = reconcile_day(&entries)?;\nlet net = ledger.close_period(gross, &adjustments)?;\n```\n\n"
        ));
        step += 1;
    }
    reply
}

#[test]
fn streaming_tail_frame_p99_at_10k_lines() {
    const TARGET_MS: f64 = 0.5;
    const ROWS: usize = 10_000;
    const TOKEN: usize = 12;
    const TOKENS_A_REPLY: usize = 100;
    const OUTSIDE_TAIL: u64 = if cfg!(debug_assertions) { 15 } else { 11 };
    const TERMINAL: u64 = 17;
    const ATTEMPTS: usize = if cfg!(debug_assertions) { 1 } else { 3 };

    let (mut app, dir) = app_fixture();
    let written = Rc::new(Cell::new(0));
    let size = Size::new(WIDTH, HEIGHT);
    let backend = ShadowBackend::fixed(
        crate::FrameWriter::new(Sink(written.clone()), 256 * 1024),
        size,
        true,
    );
    let viewport = Viewport::Fixed(Rect::new(0, 0, WIDTH, HEIGHT));
    let mut terminal = Terminal::with_options(backend, TerminalOptions { viewport }).unwrap();
    let mut blocks = 0;
    loop {
        super::draw_frame(&mut terminal, &mut app, super::MIN_DRAW_INTERVAL).unwrap();
        if app.transcript.len() >= ROWS {
            break;
        }
        assert!(
            blocks == 0 || app.transcript.len() > 0,
            "a frame drew {blocks} blocks and the transcript counts no rows"
        );
        assert!(
            blocks < ROWS,
            "{blocks} blocks pushed, and the transcript counts {} rows",
            app.transcript.len()
        );
        push_long_history(&mut app, 100);
        blocks += 100;
    }
    let rows = app.transcript.len();
    app.dirty.clear();
    app.running = true;
    app.turn_started = Some(Instant::now());
    let replies: Vec<String> = (0..8)
        .map(|n| streamed_reply(n, TOKEN * TOKENS_A_REPLY))
        .collect();
    let mut sent = 0;
    let mut next_token = |app: &mut App, terminal: &mut _| {
        if app.stream_text.len() >= TOKEN * TOKENS_A_REPLY {
            let text = app.stream_text.clone();
            app.on_agent_event(AgentEvent::MessageDone { text });
            super::draw_frame(terminal, app, super::MIN_DRAW_INTERVAL).unwrap();
            app.dirty.clear();
            sent += 1;
        }
        let reply = &replies[sent % replies.len()];
        let at = app.stream_text.len();
        AgentEvent::Token {
            text: reply[at..at + TOKEN].to_string(),
        }
    };
    let mut frame = |app: &mut App, terminal: &mut Terminal<_>| {
        let token = next_token(app, terminal);
        let bytes = written.get();
        let started = Instant::now();
        app.on_agent_event(token);
        super::draw_frame(terminal, app, super::MIN_DRAW_INTERVAL).unwrap();
        let ms = started.elapsed().as_secs_f64() * 1e3;
        app.dirty.clear();
        (ms, written.get() - bytes)
    };
    for _ in 0..50 {
        frame(&mut app, &mut terminal);
    }
    let build = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let (mut p99s, mut medians) = (Vec::new(), Vec::new());
    for _ in 0..ATTEMPTS {
        let samples: Vec<(f64, usize)> = (0..FRAMES)
            .map(|_| frame(&mut app, &mut terminal))
            .collect();
        let mut bytes: Vec<usize> = samples.iter().map(|s| s.1).collect();
        bytes.sort_unstable();
        let mut times: Vec<f64> = samples.into_iter().map(|s| s.0).collect();
        times.sort_by(f64::total_cmp);
        let (median, p99) = (quantile(&times, 0.5), quantile(&times, 0.99));
        println!(
            "MEASURE streaming_tail_frame_p99_at_10k_lines n={} median={median:.3}ms p99={p99:.3}ms bytes/frame median={} max={} ({blocks} blocks, {rows} rows; target {TARGET_MS}ms, {build})",
            times.len(),
            bytes[bytes.len() / 2],
            bytes[bytes.len() - 1]
        );
        p99s.push(p99);
        medians.push(median);
        if p99 <= TARGET_MS {
            break;
        }
    }
    let (mut tail, mut outside, mut diff) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..FRAMES {
        let token = next_token(&mut app, &mut terminal);
        let before = crate::allocations();
        app.on_agent_event(token);
        let width = app.last_content_w;
        app.rebuild_tail(width);
        let rebuilt = crate::allocations();
        let mut drawn = 0;
        crossterm::queue!(
            terminal.backend_mut(),
            crossterm::terminal::BeginSynchronizedUpdate
        )
        .unwrap();
        terminal
            .draw(|f| {
                let started = crate::allocations();
                app.draw(f);
                drawn = crate::allocations() - started;
            })
            .unwrap();
        crossterm::queue!(
            terminal.backend_mut(),
            crossterm::terminal::EndSynchronizedUpdate
        )
        .unwrap();
        std::io::Write::flush(terminal.backend_mut()).unwrap();
        let framed = crate::allocations() - rebuilt;
        let respun = crate::allocations();
        app.rebuild_tail(width);
        let spinner = crate::allocations() - respun;
        tail.push(rebuilt - before + spinner);
        outside.push(drawn - spinner);
        diff.push(framed - drawn);
        app.dirty.clear();
    }
    diff.sort_unstable();
    tail.sort_unstable();
    outside.sort_unstable();
    let (most_outside, most_terminal) = (outside[outside.len() - 1], diff[diff.len() - 1]);
    println!(
        "MEASURE streaming_tail_frame_p99_at_10k_lines allocations/frame outside-tail max={most_outside} (bound {OUTSIDE_TAIL}) terminal median={} max={most_terminal} (bound {TERMINAL}) tail median={} max={} (n={}, {build})",
        diff[diff.len() / 2],
        tail[tail.len() / 2],
        tail[tail.len() - 1],
        tail.len()
    );
    assert!(most_outside <= OUTSIDE_TAIL, "a streaming frame's draw allocated {most_outside} times outside the tail's rebuild, over {OUTSIDE_TAIL}: {outside:?}");
    assert!(most_terminal <= TERMINAL, "a streaming frame's terminal write allocated {most_terminal} times, over {TERMINAL}: {diff:?}");
    if cfg!(debug_assertions) {
        assert!(
            medians[0] < TARGET_MS * 20.0,
            "debug streaming frame median {:.3}ms is past the 20x sanity bound",
            medians[0]
        );
    } else {
        assert!(p99s.iter().any(|&p99| p99 <= TARGET_MS), "streaming frame p99 {p99s:.3?}ms over {rows} rows is past the {TARGET_MS}ms target in each measurement");
    }
    let _ = std::fs::remove_dir_all(dir);
}

fn reference_machine() -> bool {
    #[cfg(target_os = "macos")]
    {
        let mut brand = [0u8; 64];
        let mut len = brand.len();
        // SAFETY: brand and len outlive sysctlbyname, which writes at most len bytes.
        let rc = unsafe {
            libc::sysctlbyname(
                c"machdep.cpu.brand_string".as_ptr(),
                brand.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        let brand = std::ffi::CStr::from_bytes_until_nul(&brand[..len.min(brand.len())]);
        rc == 0
            && brand.is_ok_and(|b| {
                matches!(
                    b.to_bytes(),
                    b"Apple M5" | b"Apple M5 Pro" | b"Apple M5 Max"
                )
            })
    }
    #[cfg(not(target_os = "macos"))]
    false
}

fn load_average() -> Option<f64> {
    let mut load = [0f64; 1];
    // SAFETY: one sample into a 1-element buffer.
    (unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1).then_some(load[0])
}

struct LongMessageFrames {
    shows: Vec<f64>,
    show_rows: usize,
    resizes: Vec<f64>,
    resize_rows: usize,
    rows: usize,
}

fn long_message_frames(lines: usize, shows: usize, rounds: usize) -> LongMessageFrames {
    use crate::ui::transcript::rows_wrapped;

    let reply = super::held_memory_tests::long_reply(lines);
    let mut measured = LongMessageFrames {
        shows: Vec::new(),
        show_rows: 0,
        resizes: Vec::new(),
        resize_rows: 0,
        rows: 0,
    };
    let mut last = None;
    for _ in 0..shows {
        let (mut app, dir) = app_fixture();
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
        terminal.draw(|f| app.draw(f)).unwrap();
        app.insert_user_block("find why settlement books a late retry twice, and fix it");
        let mut from = 0;
        while from < reply.len() {
            let mut to = (from + 16_000).min(reply.len());
            while !reply.is_char_boundary(to) {
                to += 1;
            }
            app.on_agent_event(AgentEvent::Token {
                text: reply[from..to].to_string(),
            });
            from = to;
        }
        terminal.draw(|f| app.draw(f)).unwrap();
        let done = AgentEvent::MessageDone {
            text: reply.clone(),
        };
        let wrapped = rows_wrapped();
        let started = Instant::now();
        app.on_agent_event(done);
        terminal.draw(|f| app.draw(f)).unwrap();
        measured.shows.push(started.elapsed().as_secs_f64() * 1e3);
        measured.show_rows = measured.show_rows.max(rows_wrapped() - wrapped);
        if let Some((_, _, dir)) = last.replace((app, terminal, dir)) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
    let (mut app, mut terminal, dir) = last.expect("at least one show");
    measured.rows = app.transcript.len();
    for scrolled in [false, true] {
        if scrolled {
            app.transcript.scroll_up(measured.rows / 2);
            terminal.draw(|f| app.draw(f)).unwrap();
        }
        for _ in 0..rounds {
            for width in [80, 60, 140, 100, 120] {
                terminal.backend_mut().resize(width, 40);
                let wrapped = rows_wrapped();
                let started = Instant::now();
                terminal.draw(|f| app.draw(f)).unwrap();
                measured.resizes.push(started.elapsed().as_secs_f64() * 1e3);
                measured.resize_rows = measured.resize_rows.max(rows_wrapped() - wrapped);
            }
        }
    }
    let _ = std::fs::remove_dir_all(dir);
    measured
}

#[test]
fn a_20k_line_message_shows_and_resizes_in_under_4_ms() {
    const TARGET_MS: f64 = 4.0;
    const LINES: usize = 20_000;
    const ROWS: usize = 490;
    const SHOW_RATCHET_MS: f64 = 3.0;
    const RESIZE_RATCHET_MS: f64 = 0.19;
    const MEASUREMENTS: usize = 3;
    let debug = cfg!(debug_assertions);
    let build = if debug { "debug" } else { "release" };
    let (shows, rounds) = if debug { (3, 2) } else { (21, 20) };
    let reference = reference_machine() && !debug;
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get()) as f64;
    let mut held = Vec::new();
    loop {
        let mut frames = long_message_frames(LINES, shows, rounds);
        frames.shows.sort_by(f64::total_cmp);
        frames.resizes.sort_by(f64::total_cmp);
        let show = quantile(&frames.shows, 0.5);
        let resize = quantile(&frames.resizes, 0.5);
        let slowest_resize = frames.resizes[frames.resizes.len() - 1];
        let load = load_average();
        let reached = reference && load.is_some_and(|load| load < cores);
        println!(
            "MEASURE a_20k_line_message_shows_and_resizes_in_under_4_ms first show median={show:.3}ms slowest={:.3}ms \
             rows={} resize median={resize:.3}ms slowest={slowest_resize:.3}ms rows={} (bound {ROWS} rows a frame; \
             target {TARGET_MS}ms; ratchets {SHOW_RATCHET_MS}ms and {RESIZE_RATCHET_MS}ms {}; {} shows, {} resizes, \
             {} rows, load average {:.2} on {cores} cores, {build})",
            frames.shows[frames.shows.len() - 1],
            frames.show_rows,
            frames.resize_rows,
            if reached { "asserted" } else { "not asserted" },
            frames.shows.len(),
            frames.resizes.len(),
            frames.rows,
            load.unwrap_or(f64::NAN),
        );
        assert!(
            frames.show_rows <= ROWS,
            "the frame that first showed the reply wrapped {} rows",
            frames.show_rows
        );
        assert!(
            frames.resize_rows <= ROWS,
            "a resize over the reply wrapped {} rows",
            frames.resize_rows
        );
        if debug {
            assert!(
                resize < TARGET_MS * 20.0,
                "debug resize median {resize:.3}ms is past the 20x sanity bound"
            );
            break;
        }
        assert!(
            slowest_resize <= TARGET_MS,
            "a resize over a {LINES}-line reply took {slowest_resize:.3}ms"
        );
        if !reference {
            assert!(
                show < TARGET_MS * 20.0,
                "the first show's median {show:.3}ms is past the 20x sanity bound"
            );
            break;
        }
        assert!(
            show <= TARGET_MS,
            "the frame that first shows a {LINES}-line reply took {show:.3}ms by median"
        );
        held.push((show, resize, reached));
        let holds = |&(show, resize, reached): &(f64, f64, bool)| {
            reached && show <= SHOW_RATCHET_MS && resize <= RESIZE_RATCHET_MS
        };
        if held.iter().any(holds) || held.len() == MEASUREMENTS {
            break;
        }
    }
    let reached: Vec<_> = held.iter().filter(|(_, _, reached)| *reached).collect();
    assert!(
        reached.is_empty() || reached.iter().any(|&&(show, resize, _)| show <= SHOW_RATCHET_MS && resize <= RESIZE_RATCHET_MS),
        "the first show and resize medians over a {LINES}-line reply are over their ratchets of {SHOW_RATCHET_MS}ms and \
         {RESIZE_RATCHET_MS}ms in each measurement the ratchets reach: {held:?}"
    );
}

fn scrolling_bytes(scrolls: bool) -> (Vec<usize>, Vec<usize>, u64) {
    let (mut app, dir) = app_fixture();
    let written = Rc::new(Cell::new(0));
    let size = Size::new(120, 40);
    let backend = ShadowBackend::fixed(
        crate::FrameWriter::new(Sink(written.clone()), 256 * 1024),
        size,
        scrolls,
    );
    let viewport = Viewport::Fixed(Rect::new(0, 0, size.width, size.height));
    let mut terminal = Terminal::with_options(backend, TerminalOptions { viewport }).unwrap();
    while app.transcript.len() < 600 {
        push_long_history(&mut app, 50);
        super::draw_frame(&mut terminal, &mut app, super::MIN_DRAW_INTERVAL).unwrap();
    }
    app.dirty.clear();
    app.running = true;
    app.turn_started = Some(Instant::now());
    app.on_agent_event(AgentEvent::Token {
        text: "The ledger closes each period in turn:\n\n".into(),
    });
    super::draw_frame(&mut terminal, &mut app, super::MIN_DRAW_INTERVAL).unwrap();
    let frame = |app: &mut App, terminal: &mut Terminal<_>| {
        let bytes = written.get();
        super::draw_frame(terminal, app, super::MIN_DRAW_INTERVAL).unwrap();
        app.dirty.clear();
        written.get() - bytes
    };
    let rows = |app: &App| app.transcript.len() + app.last_tail_len;
    let mut appended = Vec::new();
    for n in 0..60 {
        let before = rows(&app);
        let item = format!(
            "- period {n} books refund {} against order {} and carries {} cents forward\n",
            n * 7,
            n * 13,
            n * 31
        );
        app.on_agent_event(AgentEvent::Token { text: item });
        appended.push(frame(&mut app, &mut terminal));
        assert_eq!(
            rows(&app),
            before + 1,
            "token {n} of the reply appended one row"
        );
    }
    let text = app.stream_text.clone();
    app.on_agent_event(AgentEvent::MessageDone { text });
    frame(&mut app, &mut terminal);
    let mut wheel = Vec::new();
    for up in [true, false] {
        for _ in 0..40 {
            if up {
                app.transcript.scroll_up(super::WHEEL_LINES);
            } else {
                app.transcript.scroll_down(super::WHEEL_LINES);
            }
            app.dirty.mark_chat();
            wheel.push(frame(&mut app, &mut terminal));
        }
    }
    let scrolled = terminal.backend().scrolled();
    let _ = std::fs::remove_dir_all(dir);
    (appended, wheel, scrolled)
}

#[test]
fn an_appended_row_writes_under_270_bytes_at_120_by_40() {
    const RATCHET: usize = 270;
    let (appended, wheel, scrolled) = scrolling_bytes(true);
    let (plain, _, _) = scrolling_bytes(false);
    let (bytes, most) = (
        median(appended.clone()),
        appended.iter().max().copied().unwrap_or(0),
    );
    println!(
        "MEASURE an_appended_row_writes_under_270_bytes_at_120_by_40 bytes={bytes} max={most} plain-diff median={} max={} (n={}, ratchet {RATCHET})",
        median(plain.clone()),
        plain.iter().max().copied().unwrap_or(0),
        appended.len()
    );
    assert!(
        bytes < RATCHET,
        "an appended row wrote a median of {bytes} bytes, not under {RATCHET}: {appended:?}"
    );
    assert!(
        scrolled as usize >= appended.len() + wheel.len(),
        "{scrolled} scrolls for {} frames that shift the rows",
        appended.len() + wheel.len()
    );
}

#[test]
fn a_wheel_step_writes_under_380_bytes_at_120_by_40() {
    const RATCHET: usize = 380;
    let (_, wheel, _) = scrolling_bytes(true);
    let (_, plain, _) = scrolling_bytes(false);
    let (bytes, most) = (
        median(wheel.clone()),
        wheel.iter().max().copied().unwrap_or(0),
    );
    println!(
        "MEASURE a_wheel_step_writes_under_380_bytes_at_120_by_40 bytes={bytes} max={most} plain-diff median={} max={} (n={}, ratchet {RATCHET})",
        median(plain.clone()),
        plain.iter().max().copied().unwrap_or(0),
        wheel.len()
    );
    assert!(
        bytes < RATCHET,
        "a wheel step wrote a median of {bytes} bytes, not under {RATCHET}: {wheel:?}"
    );
}
