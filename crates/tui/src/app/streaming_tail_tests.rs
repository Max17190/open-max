use std::fmt::Write as _;
use std::time::Duration;

use open_max_core::types::AgentEvent;
use ratatui::text::{Line, Span};

use super::tests::app_fixture;
use super::{elapsed_label, tool_card, App, ACCENT, DIM, REPLY_QUIET_AFTER, SPINNER};
use crate::theme;
use crate::ui::markdown::stream_reference::OldStreamingMarkdown;
use crate::ui::transcript::wrap_lines;

// The live tail as it was built before it read its rows in place: every row cloned into `buf`.
#[derive(Default)]
struct OldTail {
    stream_wrapped: Vec<Line<'static>>,
    stream_stable_len: usize,
    stream_md: OldStreamingMarkdown,
    thinking_wrapped: Vec<Line<'static>>,
    thinking_source: String,
    width: u16,
    content_len: usize,
    stable_len: usize,
    buf: Vec<Line<'static>>,
}

fn old_rebuild_tail(app: &App, t: &mut OldTail, width: u16) -> usize {
    let width_changed = width != t.width;
    let prose_width = width.saturating_sub(2).max(8);
    let prev_stream_stable = t.stream_stable_len;
    let prev_thinking_len = t.thinking_wrapped.len();
    if width_changed {
        t.width = width;
        t.thinking_source.clear();
    }
    let (mut stream_changed, mut stream_reset) = (false, false);
    if app.stream_text.is_empty() {
        if t.stream_md.text_len() != 0 || !t.stream_wrapped.is_empty() {
            t.stream_md.clear();
            t.stream_wrapped.clear();
            t.stream_stable_len = 0;
            (stream_changed, stream_reset) = (true, true);
        }
    } else if width_changed || t.stream_md.text_len() != app.stream_text.len() {
        stream_reset = width_changed || app.stream_text.len() < t.stream_md.text_len();
        t.stream_md.update(&app.stream_text, prose_width);
        let stable = if stream_reset { 0 } else { t.stream_stable_len };
        t.stream_stable_len = t.stream_md.sync_into(&mut t.stream_wrapped, stable);
        stream_changed = true;
    }

    let mut thinking_changed = false;
    if app.show_thinking && !app.thinking_tail.is_empty() {
        if app.thinking_tail != t.thinking_source {
            thinking_changed = true;
            t.thinking_source = app.thinking_tail.clone();
            let raw: Vec<Line<'static>> = app
                .thinking_tail
                .lines()
                .map(|l| Line::from(Span::styled(l.to_string(), theme::DIM_ITALIC)))
                .collect();
            t.thinking_wrapped = wrap_lines(&raw, prose_width);
        }
    } else if !t.thinking_wrapped.is_empty() || !t.thinking_source.is_empty() {
        thinking_changed = true;
        t.thinking_wrapped.clear();
        t.thinking_source.clear();
    }

    if stream_changed || thinking_changed {
        let can_sync_suffix = stream_changed
            && !thinking_changed
            && !stream_reset
            && t.stable_len == prev_thinking_len + prev_stream_stable
            && t.buf.len() >= t.stable_len;
        if can_sync_suffix {
            t.buf.truncate(t.stable_len);
            t.buf.extend(t.stream_wrapped[prev_stream_stable..].iter().cloned());
        } else {
            t.buf.clear();
            t.buf.extend(t.thinking_wrapped.iter().cloned().map(|mut line| {
                line.spans.insert(0, Span::styled("◌ ", DIM));
                line
            }));
            t.buf.extend(t.stream_wrapped.iter().cloned());
        }
        t.stable_len = t.thinking_wrapped.len() + t.stream_stable_len;
        t.content_len = t.buf.len();
    } else {
        t.buf.truncate(t.content_len);
    }

    if let Some((name, summary)) = &app.aux.running_tool {
        t.buf.push(tool_card::running_line(name, summary));
        if let Some((_, line, lines)) = &app.aux.tool_progress {
            t.buf.push(tool_card::progress_line(line, *lines, width as usize));
        }
    }
    if app.running {
        let elapsed = app.turn_started.map_or(Duration::ZERO, |t| t.elapsed());
        let toks = app.tok_per_sec();
        let mut meta = format!(" {}", elapsed_label(elapsed));
        let silent = app.aux.reply_wait.map(|t| t.elapsed()).filter(|q| *q >= REPLY_QUIET_AFTER);
        if let Some(quiet) = silent {
            let _ = write!(meta, " · no reply text for {}s", quiet.as_secs());
        } else if toks > 0.0 && app.last_token.is_some() {
            let _ = write!(meta, " · {toks:.0} tok/s");
        }
        if silent.is_none() && app.thinking_chars > 0 && app.stream_text.is_empty() {
            meta.push_str(if app.show_thinking { " · thinking (ctrl+t to hide)" } else { " · thinking (ctrl+t to peek)" });
        }
        meta.push_str(" · esc to cancel");
        t.buf.push(Line::from(vec![Span::styled(SPINNER[app.spinner_i].to_string(), ACCENT), Span::styled(meta, DIM)]));
    }
    t.buf.len()
}

pub(super) struct Rng(pub u64);
impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    pub fn below(&mut self, n: usize) -> usize { (self.next() % n.max(1) as u64) as usize }
    pub fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str { items[self.below(items.len())] }
}

const WORDS: &[&str] = &[
    "ledger", "refund", "settle", "漢字", "精算バッチ", "🦀", "🧾🧾", "👩\u{200d}💻", "🇺🇸🇫🇷", "e\u{301}", "❤\u{fe0f}", "`code`",
    "**bold**", "*it*", "2 * 3", "a\tb", "QUJDREVGR0g=", "{\"k\":[1,2,3]}", "x", "-", "#", "1.", "|", "`", "**",
];

pub(super) fn random_markdown(rng: &mut Rng) -> String {
    let mut text = String::new();
    for _ in 0..rng.below(14) + 1 {
        let words = |rng: &mut Rng, n: usize| (0..n).map(|_| rng.pick(WORDS)).collect::<Vec<_>>().join(" ");
        let line = match rng.below(13) {
            0 => format!("{} {}", "#".repeat(rng.below(8)), words(rng, 3)),
            1 => format!("{}{} {}", " ".repeat(rng.below(3) * 2), rng.pick(&["-", "*", "1.", "12)", "•"]), words(rng, 5)),
            2 => rng.pick(&["```rust", "```", "  ```", "``` ignore"]).to_string(),
            3 => (0..rng.below(1_500) + 100).map(|i| (b'A' + ((i * 7 + rng.below(3)) % 26) as u8) as char).collect(),
            4 => {
                let n = rng.below(120) + 20;
                words(rng, n)
            }
            5 => String::new(),
            6 => format!("> {}", words(rng, 12)),
            7 => rng.pick(&["---", "***", "--", "-", ">", "#", "######"]).to_string(),
            8 => format!("{}{}", rng.pick(&["    ", "\t", " ", ""]), words(rng, 30)),
            9 => format!("{}{}", " ".repeat(rng.below(30)), "x".repeat(rng.below(400))),
            10 => format!("{{\"rows\":[{}]}}", (0..rng.below(200)).map(|i| format!("{{\"id\":{i},\"v\":\"a b\"}}")).collect::<Vec<_>>().join(",")),
            11 => format!("{}. {}", rng.below(200), words(rng, 40)),
            _ => format!("| {} |", words(rng, 25).replace(' ', " | ")),
        };
        text.push_str(&line);
        text.push_str(if rng.below(5) == 0 { "\r\n" } else { "\n" });
    }
    if rng.below(2) == 0 {
        text.pop();
        if text.ends_with('\r') && rng.below(2) == 0 {
            text.pop();
        }
    }
    text
}

pub(super) fn next_cut(rng: &mut Rng, text: &str, from: usize) -> usize {
    let step = if rng.below(6) == 0 { rng.below(3_000) + 1 } else { rng.below(40) + 1 };
    let mut to = (from + step).min(text.len());
    while !text.is_char_boundary(to) {
        to += 1;
    }
    to
}

fn painted(app: &mut App, from: usize, to: usize) -> Vec<Line<'static>> {
    app.tail.rows(from, to).cloned().collect()
}

// As a frame does: rebuild, then read from where the frame paints, mostly near the end as when following the reply.
fn check(app: &mut App, old: &mut OldTail, width: u16, rng: &mut Rng, step: usize) -> usize {
    let len = app.rebuild_tail(width);
    let unheld = app.tail.stream_md.rows().0.saturating_sub(app.tail.stream_md.held_rows());
    let old_len = old_rebuild_tail(app, old, width);
    assert_eq!(len, old_len, "step {step}: tail length at width {width}");
    let from = match rng.below(8) {
        0 => 0,
        1 | 2 => rng.below(len + 1),
        _ => len.saturating_sub(rng.below(12)),
    };
    let to = from + rng.below(len + 2 - from);
    assert_eq!(painted(app, from, to), old.buf[from..to.min(len)], "step {step}: rows {from}..{to} at width {width}");
    assert_eq!(painted(app, from, usize::MAX), old.buf[from..], "step {step}: rows from {from} at width {width}");
    unheld
}

#[test]
fn the_tail_paints_the_rows_the_cloned_tail_painted() {
    let (mut app, dir) = app_fixture();
    let mut old = OldTail::default();
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let mut width = 80u16;
    let (mut steps, mut restarts, mut shrinks, mut finishes, mut unheld) = (0, 0, 0, 0, 0);
    let grown = crate::ui::markdown::GROWN.with(|n| n.get());
    crate::ui::markdown::KEEP_OVERRIDE.with(|keep| keep.set(Some(3)));
    let pin = |app: &mut App| (app.first_token, app.aux.reply_wait, app.turn_started, app.stream_time) = (None, None, None, Duration::ZERO);
    for _ in 0..1_000 {
        let text = random_markdown(&mut rng);
        app.running = rng.below(4) != 0;
        let mut from = 0;
        while from < text.len() {
            steps += 1;
            match rng.below(40) {
                0 => app.show_thinking = !app.show_thinking,
                1..=3 => app.on_agent_event(AgentEvent::Thinking { text: random_markdown(&mut rng) }),
                4 => app.aux.running_tool = Some(("bash".into(), "cargo test".into())),
                5 => app.aux.tool_progress = Some(("t".into(), format!("line {steps} of output"), steps as u64)),
                6 => (app.aux.running_tool, app.aux.tool_progress) = (None, None),
                7..=10 => width = rng.below(170) as u16 + 1,
                _ => {}
            }
            let to = next_cut(&mut rng, &text, from);
            app.on_agent_event(AgentEvent::Token { text: text[from..to].to_string() });
            pin(&mut app);
            from = to;
            unheld += check(&mut app, &mut old, width, &mut rng, steps);
            if rng.below(3) == 0 {
                unheld += check(&mut app, &mut old, width, &mut rng, steps);
            }
            if rng.below(60) == 0 {
                app.on_agent_event(AgentEvent::Retry { attempt: 1, max_attempts: 3, reason: "cut".into() });
                pin(&mut app);
                old = OldTail { width: old.width, ..Default::default() };
                restarts += 1;
                unheld += check(&mut app, &mut old, width, &mut rng, steps);
                break;
            }
            if rng.below(80) == 0 && app.stream_text.len() > 1 {
                let mut keep = rng.below(app.stream_text.len());
                while !app.stream_text.is_char_boundary(keep) {
                    keep -= 1;
                }
                app.stream_text.truncate(keep);
                shrinks += 1;
                unheld += check(&mut app, &mut old, width, &mut rng, steps);
                break;
            }
        }
        let streamed = app.stream_text.clone();
        if rng.below(2) == 0 && !streamed.is_empty() {
            assert_eq!(app.tail.stream_md.finish(&streamed), old.stream_md.finish(&streamed), "finish after step {steps}");
            finishes += 1;
        }
        app.clear_live_tail();
        old = OldTail { width: old.width, ..Default::default() };
        unheld += check(&mut app, &mut old, width, &mut rng, steps);
    }
    let grown = crate::ui::markdown::GROWN.with(|n| n.get()) - grown;
    println!("MEASURE the_tail_paints_the_rows_the_cloned_tail_painted steps={steps} grown={grown} rows-unheld={unheld} restarts={restarts} shrinks={shrinks} finishes={finishes}");
    assert!(restarts > 0 && shrinks > 0 && finishes > 0 && grown > steps / 20 && unheld > steps);
    crate::ui::markdown::KEEP_OVERRIDE.with(|keep| keep.set(None));
    let _ = std::fs::remove_dir_all(dir);
}

type Frame = Vec<(String, ratatui::style::Style)>;

fn scrolled_frames(keep: usize) -> Vec<Frame> {
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;
    crate::ui::markdown::KEEP_OVERRIDE.with(|k| k.set(Some(keep)));
    let (mut app, dir) = app_fixture();
    let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
    let reply = super::held_memory_tests::long_reply(3_000);
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let mut frames = Vec::new();
    app.running = true;
    let mut from = 0;
    while from < reply.len() {
        let to = next_cut(&mut rng, &reply, from);
        app.on_agent_event(AgentEvent::Token { text: reply[from..to].to_string() });
        (app.first_token, app.aux.reply_wait, app.turn_started, app.stream_time) = (None, None, None, Duration::ZERO);
        from = to;
        match rng.below(12) {
            0 => app.transcript.scroll_up(rng.below(400) + 1),
            1 => app.transcript.scroll_down(rng.below(400) + 1),
            2 => app.transcript.follow(),
            3 => terminal.backend_mut().resize(rng.below(120) as u16 + 20, 30),
            _ => {}
        }
        app.dirty.mark_chat();
        terminal.draw(|f| app.draw(f)).unwrap();
        let (area, buf) = (app.chat_draw_area, terminal.backend().buffer());
        let cells = (area.top()..area.bottom()).flat_map(|y| (area.left()..area.right()).map(move |x| (x, y)));
        frames.push(cells.map(|(x, y)| (buf[(x, y)].symbol().to_string(), buf[(x, y)].style())).collect());
    }
    crate::ui::markdown::KEEP_OVERRIDE.with(|k| k.set(None));
    let _ = std::fs::remove_dir_all(dir);
    frames
}

#[test]
fn scrolling_into_a_streaming_reply_paints_what_holding_every_row_paints() {
    let (held, all) = (scrolled_frames(3), scrolled_frames(usize::MAX / 4));
    assert_eq!(held.len(), all.len());
    for (i, (a, b)) in held.iter().zip(&all).enumerate() {
        assert!(a == b, "frame {i} of {} differs when only the rows near the view are held", held.len());
    }
    assert!(held.iter().filter(|f| !f.is_empty()).count() > held.len() / 2);
}
