//! The provider wizard inside the app: `setup::run_in_panel` asks, this panel
//! draws each question over the conversation's area and sends the answer back.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Padding, Paragraph, Widget};
use ratatui::Frame;
use tokio::sync::{mpsc, watch};
use unicode_width::UnicodeWidthStr;

use super::text::{clip, pad_right};
use crate::setup::{self, Action, Ask, PanelMsg, Selection};
use crate::theme;

/// How long an answered question stays as it was before the panel shows that
/// it is waiting: most steps follow at once, and a flash between two is noise.
const QUIET: Duration = Duration::from_millis(120);
/// The longest list that shows no filter row until something is typed.
const SHORT: usize = 6;

enum Row {
    /// A question and what was answered.
    Answer(String, String),
    Note(String),
}

pub struct SetupPanel {
    pub action: Action,
    rx: mpsc::UnboundedReceiver<PanelMsg>,
    /// Tells the wizard to stop at its next wait.
    cancel: watch::Sender<bool>,
    cancelled: bool,
    task: tokio::task::JoinHandle<Result<Option<Selection>, String>>,
    trail: Vec<Row>,
    /// Outcomes the transcript takes when the panel closes.
    pub kept: Vec<String>,
    ask: Option<Ask>,
    text: String,
    selected: usize,
    /// When the last answer left, until something follows it.
    sent: Option<Instant>,
    saving: bool,
    /// What the last copy of a link came to, for the foot of the panel.
    pub copied: Option<&'static str>,
}

/// What a key did to the panel.
#[derive(PartialEq, Eq, Debug)]
pub enum Key {
    Stay,
    /// An answer went to the wizard.
    Sent,
    Close,
    /// A link to copy.
    Copy(String),
}

impl SetupPanel {
    pub fn start(dir: PathBuf, action: Action, target: Option<String>) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let (cancel, asked) = watch::channel(false);
        Self::over(action, rx, cancel, tokio::spawn(setup::run_in_panel(dir, action, target, tx, asked)))
    }

    /// A panel over a wizard that sends on `rx`'s channel and ends with `task`.
    fn over(action: Action, rx: mpsc::UnboundedReceiver<PanelMsg>, cancel: watch::Sender<bool>, task: tokio::task::JoinHandle<Result<Option<Selection>, String>>) -> Self {
        Self {
            cancel,
            cancelled: false,
            action,
            rx,
            task,
            trail: Vec::new(),
            kept: Vec::new(),
            ask: None,
            text: String::new(),
            selected: 0,
            sent: Some(Instant::now()),
            saving: false,
            copied: None,
        }
    }

    pub fn title(&self) -> &'static str {
        match self.action {
            Action::Login => "Connect a provider",
            Action::Logout => "Disconnect a provider",
        }
    }

    /// Takes the wizard's next message; the wizard's result once it has ended.
    pub async fn next(&mut self) -> Option<Result<Option<Selection>, String>> {
        match self.rx.recv().await {
            Some(PanelMsg::Note(text)) => self.note(&text),
            Some(PanelMsg::Outcome(text)) => {
                self.trail.push(Row::Note(text.clone()));
                self.kept.push(text);
            }
            // A question that crossed the cancel goes unanswered, which cancels the wizard there.
            Some(PanelMsg::Ask(_)) if self.cancelled => {}
            Some(PanelMsg::Ask(ask)) => {
                if ask.error.is_some() {
                    self.unanswer(Self::label(&ask.title).0);
                }
                (self.ask, self.sent) = (Some(ask), None);
                self.text.clear();
                self.selected = 0;
            }
            Some(PanelMsg::Commit(go)) => self.saving = !self.cancelled && go.send(()).is_ok(),
            None => {
                let ended = (&mut self.task).await;
                return Some(ended.unwrap_or_else(|e| Err(format!("provider setup stopped: {e}"))));
            }
        }
        None
    }

    /// Asks the wizard to stop. It ends cancelled at its next wait, having
    /// saved nothing, unless a save had already begun: then it finishes, and
    /// the panel stays to show how it ended.
    pub fn cancel(&mut self) {
        (self.cancelled, self.ask) = (true, None);
        let _ = self.cancel.send(true);
    }

    pub fn asking(&self) -> bool {
        self.ask.is_some()
    }

    /// Whether the panel is waiting on the wizard and shows it, so a frame is due as time passes.
    pub fn waiting(&self) -> bool {
        self.sent.is_some()
    }

    fn label(title: &str) -> (&str, &str) {
        title.split_once(" (").map_or((title, ""), |(label, hint)| (label, hint.trim_end_matches(')')))
    }

    /// Drops what `label` was answered before, with the progress that followed it: the answer was refused, or is given again.
    fn unanswer(&mut self, label: &str) {
        if let Some(at) = self.trail.iter().rposition(|row| matches!(row, Row::Answer(l, _) if l == label)) {
            let mut i = 0;
            self.trail.retain(|row| {
                i += 1;
                i <= at || (i > at + 1 && matches!(row, Row::Answer(..)))
            });
        }
    }

    fn answer(&mut self, value: String, shown: String) {
        let Some(ask) = self.ask.take() else { return };
        let label = if ask.title == self.title() { "Provider" } else { Self::label(&ask.title).0 };
        // What to do after a failed check is a way on, not an answer to keep.
        if !(ask.error.is_some() && ask.choices.is_some()) {
            self.unanswer(label);
            self.trail.push(Row::Answer(label.to_owned(), shown));
        }
        self.sent = Some(Instant::now());
        self.text.clear();
        let _ = ask.reply.send(value);
    }

    pub fn note(&mut self, text: &str) {
        if !matches!(self.trail.last(), Some(Row::Note(last)) if last == text) {
            self.trail.push(Row::Note(text.to_owned()));
        }
    }

    pub fn paste(&mut self, pasted: &str) {
        if self.ask.is_some() && setup::pastes(self.text.len(), pasted) {
            self.text.push_str(pasted.trim());
            self.selected = 0;
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> Key {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if key.code == KeyCode::Esc {
            // A save in flight ends by itself; closing here would call a saved connection cancelled.
            return if self.saving { Key::Stay } else { Key::Close };
        }
        let Some(ask) = &self.ask else {
            if key.code == KeyCode::Char('c') && plain {
                if let Some(link) = self.link() {
                    return Key::Copy(link.to_owned());
                }
            }
            return Key::Stay;
        };
        let shown = ask.choices.as_deref().map(|choices| setup::matching(choices, &self.text));
        let last = shown.as_ref().map_or(0, |s| s.len().saturating_sub(1));
        match key.code {
            KeyCode::Enter => {
                let (value, shown) = match &shown {
                    Some(shown) => match shown.get(self.selected) {
                        Some((id, label)) => (id.clone(), Self::label(label).0.to_owned()),
                        None => return Key::Stay,
                    },
                    None => {
                        let value = self.text.trim().to_owned();
                        let shown = match (ask.secret, value.is_empty()) {
                            (_, true) => "none".into(),
                            (true, false) => "•".repeat(8),
                            (false, false) => value.clone(),
                        };
                        (value, shown)
                    }
                };
                self.answer(value, shown);
                return Key::Sent;
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::BackTab => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => self.selected = (self.selected + 1).min(last),
            KeyCode::Backspace => {
                self.text.pop();
                self.selected = 0;
            }
            KeyCode::Char('u') if ctrl => {
                self.text.clear();
                self.selected = 0;
            }
            KeyCode::Char(c) if plain && !c.is_control() && self.text.len() < 4096 => {
                self.text.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        Key::Stay
    }

    /// The link in the latest line that has one, for a browser sign-in.
    fn link(&self) -> Option<&str> {
        self.trail.iter().rev().find_map(|row| match row {
            Row::Note(text) => text.split_whitespace().find(|w| w.starts_with("https://") || w.starts_with("http://")),
            Row::Answer(..) => None,
        })
    }
}

/// A panel dropped with its wizard still running is the app quitting: closing
/// one goes through `cancel`, which lets a save finish.
impl Drop for SetupPanel {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// `text` as rows of at most `width` cells, broken at spaces where it can be.
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    for line in text.lines() {
        let mut row = String::new();
        for word in line.split(' ') {
            let mut word = word;
            if !row.is_empty() && row.width() + 1 + word.width() > width {
                rows.push(std::mem::take(&mut row));
            }
            // A word wider than the row, such as a link, breaks where the row ends.
            while word.width() > width.max(1) {
                let cut = word.char_indices().map(|(i, c)| i + c.len_utf8()).take_while(|&end| word[..end].width() <= width.max(1)).last().unwrap_or(word.len());
                rows.push(word[..cut].to_owned());
                word = &word[cut..];
            }
            if !row.is_empty() {
                row.push(' ');
            }
            row.push_str(word);
        }
        rows.push(row);
    }
    rows
}

pub fn render(frame: &mut Frame, area: Rect, panel: &SetupPanel, spinner: &str) {
    let dim = Style::new().fg(theme::DIM);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER))
        .padding(Padding::horizontal(1))
        .title(Span::styled(format!(" {} ", panel.title()), theme::ACCENT_BOLD));
    let inner = block.inner(area);
    block.render(area, frame.buffer_mut());
    let (width, height) = (inner.width as usize, inner.height as usize);
    if width < 4 || height == 0 {
        return;
    }
    let busy = panel.ask.is_none() && panel.sent.is_none_or(|at| at.elapsed() >= QUIET);

    let label_width = panel.trail.iter().filter_map(|row| match row {
        Row::Answer(label, _) => Some(label.width()),
        Row::Note(_) => None,
    }).max().unwrap_or(0).min(width / 2);
    let mut trail: Vec<Line> = Vec::new();
    for (i, row) in panel.trail.iter().enumerate() {
        match row {
            Row::Answer(label, value) => trail.push(Line::from(vec![
                Span::styled("✓ ", dim),
                Span::styled(pad_right(&clip(label, label_width), label_width + 2), dim),
                Span::raw(clip(value, width.saturating_sub(label_width + 4))),
            ])),
            Row::Note(text) => {
                let latest = busy && i + 1 == panel.trail.len();
                for (n, part) in wrap(text, width.saturating_sub(2)).into_iter().enumerate() {
                    let mark = if latest && n == 0 { format!("{spinner} ") } else { "  ".into() };
                    trail.push(Line::from(vec![Span::styled(mark, theme::ACCENT_BOLD), Span::styled(part, dim)]));
                }
            }
        }
    }
    if busy && !matches!(panel.trail.last(), Some(Row::Note(_))) {
        let what = if panel.saving { "Saving" } else { "Working" };
        trail.push(Line::from(vec![Span::styled(format!("{spinner} "), theme::ACCENT_BOLD), Span::styled(what, dim)]));
    }

    let mut body: Vec<Line> = Vec::new();
    let mut cursor = None;
    if let Some(ask) = &panel.ask {
        let (label, hint) = SetupPanel::label(&ask.title);
        if ask.title != panel.title() {
            body.push(Line::from(Span::styled(label.to_owned(), Style::new().add_modifier(Modifier::BOLD))));
        }
        let typed = if ask.secret { "•".repeat(panel.text.chars().count().min(width.saturating_sub(3))) } else { clip(&panel.text, width.saturating_sub(3)) };
        // A short list shows its filter once something is typed into it.
        if ask.choices.as_ref().is_none_or(|c| c.len() > SHORT || !typed.is_empty()) {
            cursor = Some((2 + typed.width(), body.len()));
            let mark = if ask.choices.is_some() { "⌕ " } else { "❯ " };
            body.push(Line::from(vec![
                Span::styled(mark, Style::new().fg(theme::ACCENT)),
                if typed.is_empty() && ask.choices.is_some() { Span::styled("type to filter", theme::DIM_ITALIC) } else { Span::raw(typed) },
            ]));
        }
        if let Some(why) = &ask.error {
            for (n, part) in wrap(why, width.saturating_sub(2)).into_iter().enumerate() {
                let mark = if n == 0 { "✗ " } else { "  " };
                body.push(Line::from(Span::styled(format!("{mark}{part}"), Style::new().fg(theme::ERR).add_modifier(Modifier::BOLD))));
            }
        } else if ask.choices.is_none() && !hint.is_empty() {
            for part in wrap(hint, width.saturating_sub(2)) {
                body.push(Line::from(Span::styled(format!("  {part}"), dim)));
            }
        }
    }
    let foot = match &panel.ask {
        Some(ask) if ask.choices.as_ref().is_some_and(|c| c.len() <= SHORT) => "↑/↓ navigate · enter select · esc cancel",
        Some(ask) if ask.choices.is_some() => "↑/↓ navigate · enter select · type to filter · esc cancel",
        Some(_) => "enter confirm · ctrl+u clear · esc cancel",
        None if panel.saving => "",
        None if panel.copied.is_some() => panel.copied.unwrap_or_default(),
        None if panel.link().is_some() => "c copy the link · esc cancel",
        None => "esc cancel",
    };

    // The question keeps its rows; a list takes what is left after the latest
    // of the trail, and the rest of the trail scrolls off the top.
    let choices = panel.ask.as_ref().and_then(|ask| ask.choices.as_deref()).map(|choices| setup::matching(choices, &panel.text));
    let fixed = body.len() + 3;
    let list_min = choices.as_ref().map_or(0, |c| c.len().clamp(1, 6));
    let trail_rows = trail.len().min(height.saturating_sub(fixed + list_min + 1));
    let mut lines: Vec<Line> = trail.split_off(trail.len() - trail_rows);
    if !lines.is_empty() && panel.ask.is_some() {
        lines.push(Line::default());
    }
    let top = lines.len();
    lines.append(&mut body);
    if let Some(shown) = &choices {
        let rows = height.saturating_sub(lines.len() + 2).max(1);
        let visible = shown.len().min(rows);
        let selected = panel.selected.min(shown.len().saturating_sub(1));
        let first = selected.saturating_sub(visible.saturating_sub(1)).min(shown.len().saturating_sub(visible));
        let name_width = shown.iter().map(|(_, label)| SetupPanel::label(label).0.width()).max().unwrap_or(0).min(width.saturating_sub(2));
        for (i, (_, label)) in shown.iter().enumerate().skip(first).take(visible) {
            let (name, detail) = SetupPanel::label(label);
            let base = if i == selected { theme::ACCENT_BOLD } else { Style::new() };
            lines.push(Line::from(vec![
                Span::styled(if i == selected { "▸ " } else { "  " }, base),
                Span::styled(pad_right(&clip(name, name_width), name_width), base),
                Span::styled(clip(&format!("  {detail}"), width.saturating_sub(2 + name_width)), base.fg(theme::DIM)),
            ]));
        }
        if shown.is_empty() {
            lines.push(Line::from(Span::styled("  nothing matches", theme::DIM_ITALIC)));
        }
    }
    if !foot.is_empty() {
        if lines.len() + 1 < height {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(foot, dim)));
    }
    Paragraph::new(lines).render(inner, frame.buffer_mut());
    if let Some((x, y)) = cursor {
        let (x, y) = (inner.x + (x as u16).min(inner.width - 1), inner.y + (top + y) as u16);
        if y < inner.bottom() {
            frame.set_cursor_position(Position::new(x, y));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode::{Char, Enter, Esc};
    use ratatui::{backend::TestBackend, Terminal};
    use tokio::sync::oneshot;

    fn shown(panel: &SetupPanel, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| render(frame, frame.area(), panel, "*")).unwrap();
        let buffer = terminal.backend().buffer().clone();
        buffer.content.chunks(width as usize).map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>() + "\n").collect()
    }

    fn ask(title: &str, secret: bool, choices: Option<&[&str]>, error: Option<&str>) -> (PanelMsg, oneshot::Receiver<String>) {
        let (reply, answer) = oneshot::channel();
        let choices = choices.map(|c| c.iter().map(|id| ((*id).to_owned(), format!("{id} (detail)"))).collect());
        (PanelMsg::Ask(Ask { title: title.into(), secret, choices, error: error.map(str::to_owned), reply }), answer)
    }

    fn typed(panel: &mut SetupPanel, text: &str) {
        for c in text.chars() {
            assert_eq!(panel.key(KeyEvent::from(Char(c))), Key::Stay);
        }
    }

    /// The panel against a scripted wizard: what it shows and keeps of each
    /// answer, that a refused answer leaves no row behind, that a secret is
    /// never drawn, that Esc cancels a question and never a save, and that
    /// no size it is given breaks a frame.
    #[tokio::test]
    async fn the_panel_keeps_answers_hides_secrets_and_never_cancels_a_save() {
        let (tx, rx) = mpsc::unbounded_channel();
        let (end, ended) = oneshot::channel::<Result<Option<Selection>, String>>();
        let (cancel, _asked) = watch::channel(false);
        let mut panel = SetupPanel::over(Action::Login, rx, cancel, tokio::spawn(async move { ended.await.unwrap() }));

        let (first, answer) = ask("Connect a provider", false, Some(&["openai", "custom"]), None);
        tx.send(first).unwrap();
        assert!(panel.next().await.is_none() && panel.asking());
        let list = shown(&panel, 60, 12);
        assert!(list.contains("▸ openai  detail") && list.contains("  custom  detail") && !list.contains("⌕"));
        typed(&mut panel, "cus");
        assert!(shown(&panel, 60, 12).contains("⌕ cus") && !shown(&panel, 60, 12).contains("openai"));
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "custom");
        assert!(shown(&panel, 60, 12).contains("✓ Provider  custom") && panel.waiting());

        // A refused answer is asked again with the reason, and its row is gone.
        let (name, answer) = ask("Connection name (letters only)", false, None, None);
        tx.send(name).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 12).contains("  letters only"));
        panel.paste("two\nlines");
        panel.paste("  bad name ");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "bad name");
        let (again, answer) = ask("Connection name (letters only)", false, None, Some("a name is letters"));
        tx.send(again).unwrap();
        assert!(panel.next().await.is_none());
        let refused = shown(&panel, 60, 12);
        assert!(refused.contains("✗ a name is letters") && !refused.contains("bad name") && !refused.contains("letters only"));
        typed(&mut panel, "mine");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "mine");

        // A secret is drawn as dots while typed and after, and a line that repeats is shown once.
        for _ in 0..2 {
            tx.send(PanelMsg::Note("Checking access".into())).unwrap();
            assert!(panel.next().await.is_none());
        }
        let (key, answer) = ask("API key (hidden)", true, None, None);
        tx.send(key).unwrap();
        assert!(panel.next().await.is_none());
        typed(&mut panel, "hunter2");
        let masked = shown(&panel, 60, 14);
        assert!(masked.contains("❯ •••••••") && !masked.contains("hunter2") && masked.matches("Checking access").count() == 1);
        assert_eq!(panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)), Key::Stay);
        typed(&mut panel, "s3cret");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "s3cret");
        let kept = shown(&panel, 60, 14);
        assert!(kept.contains("✓ API key          ••••••••") && !kept.contains("s3cret") && kept.contains("✓ Connection name  mine"));

        // What to do after a failed check is not an answer the trail keeps.
        let (next, answer) = ask("The check did not pass", false, Some(&["retry", "cancel"]), Some("could not reach it"));
        tx.send(next).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 14).contains("✗ could not reach it"));
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "retry");
        assert!(!shown(&panel, 60, 14).contains("✓ The check"));

        // A link in the latest line can be copied while the wizard works.
        tx.send(PanelMsg::Note("Continue in your browser:\nhttps://example.test/sign-in?state=1".into())).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Char('c'))), Key::Copy("https://example.test/sign-in?state=1".into()));

        // No size breaks a frame, whatever the panel is showing.
        let (wide, _unanswered) = ask("Choose a model (type to filter)", false, Some(&["a", "b", "c", "d", "e", "f", "g", "h"]), Some("a long reason that has to wrap over more than one row of a narrow panel"));
        tx.send(wide).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 20).contains("⌕ type to filter"));
        for (width, height) in (1..48).flat_map(|w| (1..16).map(move |h| (w, h))) {
            shown(&panel, width, height);
        }
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Close);

        // Once the wizard is told to save, Esc waits for it; the outcome reaches the transcript's lines.
        let (go, gone) = oneshot::channel();
        tx.send(PanelMsg::Commit(go)).unwrap();
        assert!(panel.next().await.is_none() && gone.await.is_ok());
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Stay);
        tx.send(PanelMsg::Outcome("Saved connection mine.".into())).unwrap();
        assert!(panel.next().await.is_none());
        drop(tx);
        end.send(Ok(Some(("mine".into(), "a".into())))).unwrap();
        assert_eq!(panel.next().await, Some(Ok(Some(("mine".into(), "a".into())))));
        assert_eq!(panel.kept, ["Saved connection mine."]);

        // A cancel tells the wizard, leaves its open question unanswered, and
        // refuses a question or a save that crosses it; the panel stays until the wizard ends.
        let (tx, rx) = mpsc::unbounded_channel();
        let (end, ended) = oneshot::channel::<Result<Option<Selection>, String>>();
        let (cancel, mut asked) = watch::channel(false);
        let mut panel = SetupPanel::over(Action::Logout, rx, cancel, tokio::spawn(async move { ended.await.unwrap() }));
        let (open, unanswered) = ask("Disconnect it?", false, Some(&["cancel", "disconnect"]), None);
        tx.send(open).unwrap();
        assert!(panel.next().await.is_none() && panel.asking());
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Close);
        panel.cancel();
        assert!(asked.wait_for(|asked| *asked).await.is_ok() && unanswered.await.is_err() && !panel.asking());
        let (late, unanswered) = ask("Disconnect it?", false, None, None);
        let (go, gone) = oneshot::channel();
        tx.send(late).unwrap();
        tx.send(PanelMsg::Commit(go)).unwrap();
        assert!(panel.next().await.is_none() && panel.next().await.is_none());
        assert!(unanswered.await.is_err() && gone.await.is_err() && !panel.asking());
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Close);
        drop(tx);
        end.send(Err("Cancelled".into())).unwrap();
        assert_eq!(panel.next().await, Some(Err("Cancelled".into())));
    }
}
