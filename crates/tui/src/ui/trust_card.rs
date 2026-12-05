//! The question a first launch in a project asks, drawn in the app's own
//! screen before anything of the project loads: whether to trust it, and in
//! which approval mode.

use std::io::Write;
use std::path::Path;

use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use open_max_core::config::ApprovalMode;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Widget};
use ratatui::{Frame, Terminal};

use super::screen::ShadowBackend;
use super::setup_panel::wrap;
use super::text::{clip, pad_right};
use crate::theme;

/// Each answer: its key, its name, what it means, and the mode it grants.
const ANSWERS: [(char, &str, &str, Option<ApprovalMode>); 4] = [
    ('y', "Yes, auto", "tools and extensions run without asking (deny rules and hooks still apply)", Some(ApprovalMode::Auto)),
    ('a', "Yes, ask", "mutating calls wait for your approval", Some(ApprovalMode::Ask)),
    ('r', "Yes, readonly", "mutating calls are refused", Some(ApprovalMode::Readonly)),
    ('n', "No", "leave the project untrusted and quit", None),
];
const NO: usize = ANSWERS.len() - 1;

/// Asks until an answer is confirmed, and gives the mode it grants: none for
/// a refusal. The selection starts on "No" and only Enter confirms. An
/// arrow moves the selection, and so does an answer's letter typed by
/// itself; anything typed around a letter moves it back to "No", so stray
/// input grants nothing. Backspace starts over.
pub fn ask<W: Write>(
    terminal: &mut Terminal<ShadowBackend<crate::FrameWriter<W>>>,
    project: &Path,
    mut next: impl FnMut() -> std::io::Result<Event>,
) -> std::io::Result<Option<ApprovalMode>> {
    let mut selected = NO;
    // What was typed since the selection last moved another way.
    let mut typed = 0usize;
    loop {
        crossterm::queue!(terminal.backend_mut(), crossterm::terminal::BeginSynchronizedUpdate)?;
        terminal.draw(|frame| render(frame, project, selected))?;
        crossterm::queue!(terminal.backend_mut(), crossterm::terminal::EndSynchronizedUpdate)?;
        terminal.backend_mut().flush()?;
        let Event::Key(key) = next()? else { continue };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Enter => return Ok(ANSWERS[selected].3),
            // An Enter typed before the terminal left line mode arrives as a line feed.
            KeyCode::Char('j') if ctrl => return Ok(ANSWERS[selected].3),
            KeyCode::Esc => return Ok(None),
            KeyCode::Char('c' | 'd') if ctrl => return Ok(None),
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

fn render(frame: &mut Frame, project: &Path, selected: usize) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER))
        .padding(Padding::horizontal(1))
        .title(Span::styled(" Trust this project? ", theme::ACCENT_BOLD));
    let area = frame.area();
    let inner = block.inner(area);
    block.render(area, frame.buffer_mut());
    let width = inner.width as usize;
    if width < 8 {
        return;
    }
    // A short terminal keeps the answers and the keys: the explanations go first.
    let roomy = rows(project, selected, width, false);
    let lines = if roomy.len() <= inner.height as usize { roomy } else { rows(project, selected, width, true) };
    Paragraph::new(lines).render(inner, frame.buffer_mut());
}

/// The card's rows at `width`; `compact` keeps one row an answer and drops what only explains.
fn rows(project: &Path, selected: usize, width: usize, compact: bool) -> Vec<Line<'static>> {
    let dim = Style::new().fg(theme::DIM);
    let mut lines = vec![Line::from(Span::styled(clip(&project.display().to_string(), width), Style::new().add_modifier(Modifier::BOLD)))];
    if !compact {
        for part in wrap("Open Max can execute repository code with your user authority.", width) {
            lines.push(Line::from(Span::styled(part, dim)));
        }
        lines.push(Line::default());
    }
    let name_width = ANSWERS.iter().map(|a| a.1.len()).max().unwrap_or(0);
    for (i, (key, name, means, _)) in ANSWERS.iter().enumerate() {
        let base = if i == selected { theme::ACCENT_BOLD } else { Style::new() };
        let lead = format!("{} {key}  {}  ", if i == selected { "▸" } else { " " }, pad_right(name, name_width));
        let room = width.saturating_sub(lead.chars().count());
        let means = if compact { vec![clip(means, room)] } else { wrap(means, room.max(8)) };
        for (n, part) in means.into_iter().enumerate() {
            let lead = if n == 0 { lead.clone() } else { " ".repeat(lead.chars().count()) };
            lines.push(Line::from(vec![Span::styled(lead, base), Span::styled(part, base.fg(theme::DIM))]));
        }
    }
    if !compact {
        lines.push(Line::default());
        for part in wrap("The mode is saved for this project; change it later with /permissions.", width) {
            lines.push(Line::from(Span::styled(part, dim)));
        }
        lines.push(Line::default());
    }
    lines.push(Line::from(Span::styled(if compact { "enter confirm · esc quit" } else { "↑/↓ or y/a/r/n choose · enter confirm · esc quit" }, dim)));
    lines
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
            // Every answer and the confirm key are there from 8 rows up; the explanations need more.
            if width >= 30 && height >= 8 {
                assert!(ANSWERS.iter().all(|a| text.contains(a.1)) && text.contains("▸ n  No") && text.contains("enter confirm"), "{width}x{height}");
            }
            assert_eq!(text.contains("/permissions"), width >= 20 && height >= rows(project, NO, width as usize - 4, false).len() as u16 + 2, "{width}x{height}");
        }
    }
}
