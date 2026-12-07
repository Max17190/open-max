//! The question a first launch in a project asks, drawn in the app's own
//! screen before anything of the project loads: whether to trust it, and in
//! which approval mode.

use std::io::Write;
use std::path::Path;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use open_max_core::config::ApprovalMode;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Widget};
use ratatui::{Frame, Terminal};

use super::screen::ShadowBackend;
use super::setup_panel::wrap;
use super::text::{clip, pad_right};
use crate::theme;
use unicode_width::UnicodeWidthStr;

/// Each answer: its key, its name, what it means, and the mode it grants.
const ANSWERS: [(char, &str, &str, Option<ApprovalMode>); 4] = [
    ('y', "Yes, auto", "tools and extensions run without asking (deny rules and hooks still apply)", Some(ApprovalMode::Auto)),
    ('a', "Yes, ask", "mutating calls wait for your approval", Some(ApprovalMode::Ask)),
    ('r', "Yes, readonly", "mutating calls are refused", Some(ApprovalMode::Readonly)),
    ('n', "No", "leave the project untrusted and quit", None),
];
const NO: usize = ANSWERS.len() - 1;
/// How long the card waits for a key before that key counts as typed alone.
const ALONE: std::time::Duration = std::time::Duration::from_millis(300);

/// Asks until an answer is confirmed, and gives the mode it grants: none for
/// a refusal. The selection starts on "No" and only Enter confirms. An
/// arrow moves the selection, and so does an answer's letter typed by
/// itself; anything typed in a run with a letter moves it back to "No", so
/// stray input grants nothing. A key after a pause starts over, as
/// Backspace does: a second thought is typed alone too.
pub fn ask<W: Write>(
    terminal: &mut Terminal<ShadowBackend<crate::FrameWriter<W>>>,
    project: &Path,
    mut next: impl FnMut() -> std::io::Result<Event>,
) -> std::io::Result<Option<ApprovalMode>> {
    let mut selected = NO;
    // What was typed in a run since the selection last moved another way.
    let mut typed = 0usize;
    // Since when the card has waited for a key with the frame after the last one drawn.
    let mut waiting = None::<std::time::Instant>;
    // When the first frame became visible, so buffered typeahead cannot grant trust.
    let mut shown_at = None::<std::time::Instant>;
    loop {
        crossterm::queue!(terminal.backend_mut(), crossterm::terminal::BeginSynchronizedUpdate)?;
        terminal.draw(|frame| render(frame, project, selected))?;
        crossterm::queue!(terminal.backend_mut(), crossterm::terminal::EndSynchronizedUpdate)?;
        terminal.backend_mut().flush()?;
        let shown = *shown_at.get_or_insert_with(std::time::Instant::now);
        // The pause before a key is the time spent waiting for it here, so
        // a slow frame between two keys of a run is not a pause.
        let since = *waiting.get_or_insert_with(std::time::Instant::now);
        let key = match next()? {
            Event::Key(key) if key.kind == KeyEventKind::Press => key,
            // Pasted text answers nothing, whatever it holds.
            // Nor does the wait for it count as a pause before a key that comes with it.
            Event::Paste(_) => {
                (selected, typed, waiting) = (NO, 2, None);
                continue;
            }
            _ => continue,
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return Ok(None),
            KeyCode::Char('c' | 'd') if ctrl => return Ok(None),
            _ if shown.elapsed() < ALONE => {
                (selected, typed, waiting) = (NO, 2, None);
                continue;
            }
            _ => {}
        }
        // A line typed ahead, or pasted, arrives in a run. A person choosing again pauses first.
        if since.elapsed() >= ALONE && matches!(key.code, KeyCode::Char(_)) {
            typed = 0;
        }
        waiting = None;
        match key.code {
            KeyCode::Enter => return Ok(ANSWERS[selected].3),
            // An Enter typed before the terminal left line mode arrives as a line feed.
            KeyCode::Char('j') if ctrl => return Ok(ANSWERS[selected].3),
            KeyCode::Up | KeyCode::BackTab => (selected, typed) = (selected.saturating_sub(1), 0),
            KeyCode::Down | KeyCode::Tab => (selected, typed) = ((selected + 1).min(NO), 0),
            KeyCode::Backspace => (selected, typed) = (NO, 0),
            // A letter answers only as the whole of what was typed: a line
            // typed ahead or pasted here by mistake lands on "No", whatever it ends with.
            KeyCode::Char(c) => {
                typed += 1;
                let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
                selected = ANSWERS.iter().position(|a| typed == 1 && plain && a.0 == c.to_ascii_lowercase()).unwrap_or(NO);
            }
            _ => {}
        }
    }
}

/// How much of the card a size has room for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fit {
    /// Everything, with each answer's meaning wrapped.
    Full,
    /// The warning and one row an answer.
    Brief,
    /// The answers and the keys.
    Answers,
    /// The answer selected and the keys.
    Selected,
}

fn render(frame: &mut Frame, project: &Path, selected: usize) {
    let area = frame.area();
    let width = area.width.saturating_sub(4) as usize;
    if width < 8 || area.height < 3 {
        return;
    }
    // A short terminal keeps the selected answer and the keys: what explains goes first.
    let room = area.height as usize - 2;
    let lines = [Fit::Full, Fit::Brief, Fit::Answers, Fit::Selected]
        .into_iter()
        .map(|fit| rows(project, selected, width, fit))
        .find(|lines| lines.len() <= room)
        .unwrap_or_else(|| rows(project, selected, width, Fit::Selected).split_off(1));
    // The card is as tall as what it says.
    let area = Rect { height: (lines.len() + 2).min(area.height as usize) as u16, ..area };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER))
        .padding(Padding::horizontal(1))
        .title(Span::styled(" Trust this project? ", theme::ACCENT_BOLD));
    let inner = block.inner(area);
    block.render(area, frame.buffer_mut());
    Paragraph::new(lines).render(inner, frame.buffer_mut());
}

/// The end of `text` that `width` cells hold: a path keeps the folder it names.
fn tail(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_owned();
    }
    let mut kept = 0;
    let start = text.char_indices().rev().take_while(|(_, c)| {
        kept += unicode_width::UnicodeWidthChar::width(*c).unwrap_or(0);
        kept < width
    }).last().map_or(text.len(), |(i, _)| i);
    format!("…{}", &text[start..])
}

/// The card's rows at `width`, as much of them as `fit` keeps.
fn rows(project: &Path, selected: usize, width: usize, fit: Fit) -> Vec<Line<'static>> {
    let dim = Style::new().fg(theme::DIM);
    let hidden = |c: char| {
        c.is_control()
            || matches!(
                c,
                '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
            )
    };
    let shown: String = open_max_core::text::one_line(&super::text::strip_escapes(&project.display().to_string()))
        .chars()
        .filter(|c| !hidden(*c))
        .collect();
    let mut lines = vec![Line::from(Span::styled(tail(&shown, width), Style::new().add_modifier(Modifier::BOLD)))];
    if matches!(fit, Fit::Full | Fit::Brief) {
        for part in wrap("Open Max can execute repository code with your user authority.", width) {
            lines.push(Line::from(Span::styled(part, dim)));
        }
    }
    if fit == Fit::Full {
        lines.push(Line::default());
    }
    let name_width = ANSWERS.iter().map(|a| a.1.len()).max().unwrap_or(0);
    for (i, (key, name, means, _)) in ANSWERS.iter().enumerate() {
        if fit == Fit::Selected && i != selected {
            continue;
        }
        let base = if i == selected { theme::ACCENT_BOLD } else { Style::new() };
        let lead = format!("{} {key}  {}  ", if i == selected { "▸" } else { " " }, pad_right(name, name_width));
        let room = width.saturating_sub(lead.chars().count());
        let means = if fit == Fit::Full { wrap(means, room.max(8)) } else { vec![clip(means, room)] };
        for (n, part) in means.into_iter().enumerate() {
            let lead = if n == 0 { lead.clone() } else { " ".repeat(lead.chars().count()) };
            lines.push(Line::from(vec![Span::styled(lead, base), Span::styled(part, base.fg(theme::DIM))]));
        }
    }
    if fit == Fit::Full {
        lines.push(Line::default());
        for part in wrap("The mode is saved for this project; change it later with /permissions.", width) {
            lines.push(Line::from(Span::styled(part, dim)));
        }
        lines.push(Line::default());
    }
    let keys = "↑/↓ or y/a/r/n choose · enter confirm · esc quit";
    lines.push(Line::from(Span::styled(if keys.width() <= width { keys } else { "y/a/r/n · enter confirm" }, dim)));
    lines
}

#[cfg(test)]
pub(crate) fn test_render(frame: &mut Frame, project: &Path, selected: usize) {
    render(frame, project, selected);
}

#[cfg(test)]
pub(crate) fn test_rows(project: &Path, selected: usize, width: usize) -> Vec<Line<'static>> {
    rows(project, selected, width, Fit::Full)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    /// The card at every small size: it never breaks a frame, and where it
    /// has room it shows every answer with the selection on the one given.
    #[test]
    fn the_card_draws_at_any_size() {
        let project = Path::new("/a/project/with a long path/that will not fit a narrow terminal");
        for (width, height) in (1..100).flat_map(|w| (1..20).map(move |h| (w, h))) {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| render(frame, project, NO)).unwrap();
            let text: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
            // The selected answer and the confirm key are there from 4 rows up, every answer from 8, the warning from 9.
            if width >= 30 && height >= 4 {
                assert!(text.contains("▸ n  No") && text.contains("enter confirm"), "{width}x{height}");
            }
            if width >= 30 && height >= 8 {
                assert!(ANSWERS.iter().all(|a| text.contains(a.1)), "{width}x{height}");
                assert!(text.contains("that will not fit a narrow terminal") || text.contains("narrow terminal │"), "{width}x{height}");
            }
            if width >= 70 && height >= 9 {
                assert!(text.contains("can execute repository code"), "{width}x{height}");
            }
            assert_eq!(text.contains("/permissions"), width >= 20 && height >= rows(project, NO, width as usize - 4, Fit::Full).len() as u16 + 2, "{width}x{height}");
        }
    }

    #[test]
    fn buffered_typeahead_before_settle_never_grants_trust() {
        use crossterm::event::KeyEvent;
        let press = |code, mods| Event::Key(KeyEvent::new(code, mods));
        let repeat = |code| Event::Key(KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat));
        let cases: &[&[Event]] = &[
            &[press(KeyCode::Char('y'), KeyModifiers::NONE), press(KeyCode::Enter, KeyModifiers::NONE)],
            &[press(KeyCode::Char('y'), KeyModifiers::NONE), press(KeyCode::Char('j'), KeyModifiers::CONTROL)],
            &[press(KeyCode::Char('a'), KeyModifiers::NONE), press(KeyCode::Enter, KeyModifiers::NONE)],
            &[press(KeyCode::Char('r'), KeyModifiers::NONE), press(KeyCode::Enter, KeyModifiers::NONE)],
            &[press(KeyCode::Up, KeyModifiers::NONE), press(KeyCode::Enter, KeyModifiers::NONE)],
            &[press(KeyCode::BackTab, KeyModifiers::NONE), press(KeyCode::Enter, KeyModifiers::NONE)],
            &[repeat(KeyCode::Char('y')), repeat(KeyCode::Enter)],
            &[press(KeyCode::Esc, KeyModifiers::NONE)],
            &[press(KeyCode::Char('c'), KeyModifiers::CONTROL)],
            &[press(KeyCode::Char('d'), KeyModifiers::CONTROL)],
        ];
        for (idx, events) in cases.iter().enumerate() {
            let mut term = Terminal::new(ShadowBackend::fixed(
                crate::FrameWriter::new(Vec::<u8>::new(), 4096),
                ratatui::layout::Size::new(80, 24),
                false,
            ))
            .unwrap();
            let mut it = events.iter().cloned();
            let started = std::time::Instant::now();
            let granted = ask(&mut term, Path::new("/tmp/safe"), || {
                Ok(it.next().unwrap_or_else(|| press(KeyCode::Esc, KeyModifiers::NONE)))
            })
            .unwrap();
            assert_eq!(granted, None, "case {idx} granted {granted:?} before settle");
            assert!(started.elapsed() < ALONE, "case {idx} did not cancel immediately");
        }
    }

    #[test]
    fn deliberate_choice_after_settle_grants_and_ignores_repeat() {
        use crossterm::event::KeyEvent;
        let mut term = Terminal::new(ShadowBackend::fixed(
            crate::FrameWriter::new(Vec::<u8>::new(), 4096),
            ratatui::layout::Size::new(80, 24),
            false,
        ))
        .unwrap();
        let mut step = 0usize;
        let granted = ask(&mut term, Path::new("/tmp/safe"), || {
            step += 1;
            if step == 1 {
                std::thread::sleep(ALONE + std::time::Duration::from_millis(20));
                Ok(Event::Key(KeyEvent::new_with_kind(
                    KeyCode::Char('y'),
                    KeyModifiers::NONE,
                    KeyEventKind::Repeat,
                )))
            } else if step == 2 {
                Ok(Event::Key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE)))
            } else {
                Ok(Event::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)))
            }
        })
        .unwrap();
        assert_eq!(granted, Some(ApprovalMode::Ask));
    }
}
