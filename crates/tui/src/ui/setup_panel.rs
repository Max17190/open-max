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
/// How far Page Up and Page Down move in a list.
const PAGE: usize = 10;

enum Row {
    /// A question and what was answered: the question's own label, the one
    /// shown for it, and the value as given and as shown. A refused answer
    /// stays in its place, unseen, until it is given again.
    Answer { key: String, label: String, value: String, shown: String, secret: bool, refused: bool },
    Note(String),
}

type Ended = Result<Option<Selection>, String>;
/// A running wizard: what it sends, the way to tell it to stop, and its end.
type Wizard = (mpsc::UnboundedReceiver<PanelMsg>, watch::Sender<bool>, tokio::task::JoinHandle<Ended>);
/// Starts a wizard that takes the answers given, each with its question's label, as its first.
type Again = Box<dyn FnMut(Vec<(String, String)>) -> Wizard + Send>;

pub struct SetupPanel {
    pub action: Action,
    /// Starts the wizard again with the answers it is to take as given.
    again: Again,
    rx: mpsc::UnboundedReceiver<PanelMsg>,
    /// Tells the wizard to stop at its next wait.
    cancel: watch::Sender<bool>,
    cancelled: bool,
    task: tokio::task::JoinHandle<Ended>,
    /// A wizard a step back left behind, until it has stopped: it may have
    /// something to say about what it had already done.
    left: Option<tokio::task::JoinHandle<Ended>>,
    trail: Vec<Row>,
    /// Outcomes the transcript takes when the panel closes.
    pub kept: Vec<String>,
    /// Why the panel opened, shown with its first question.
    pub intro: Option<&'static str>,
    ask: Option<Ask>,
    text: String,
    /// Where in `text` the next key lands, in bytes.
    cursor: usize,
    selected: usize,
    /// Whether something the user keeps has happened: from then Esc closes the panel, since a step back would do it again.
    settled: bool,
    /// What the question a step back returns to starts as.
    prefill: Option<String>,
    /// What the wizard waits on.
    progress: Option<String>,
    /// When the last answer left, until something follows it.
    sent: Option<Instant>,
    saving: bool,
    /// What the last copy or paste came to, for the foot of the panel until the next key.
    pub notice: Option<&'static str>,
}

/// Where a step back goes.
enum Back {
    /// To the answer at this place in the trail, asked again.
    To(usize),
    /// To what came before a question asked a second time: every answer stands, and the wizard runs to where it was.
    Again,
}

/// What a key did to the panel.
#[derive(PartialEq, Eq, Debug)]
pub enum Key {
    Stay,
    /// An answer went to the wizard, or a step back restarted it: a question follows.
    Sent,
    Close,
    /// A link to copy.
    Copy(String),
}

impl SetupPanel {
    pub fn start(dir: PathBuf, action: Action, target: Option<String>) -> Self {
        let again = move |replay| {
            let (tx, rx) = mpsc::unbounded_channel();
            let (cancel, asked) = watch::channel(false);
            (rx, cancel, tokio::spawn(setup::run_in_panel(dir.clone(), action, target.clone(), tx, asked, replay)))
        };
        Self::over(action, again(Vec::new()), Box::new(again))
    }

    /// A panel over `wizard`, which `again` starts over.
    fn over(action: Action, (rx, cancel, task): Wizard, again: Again) -> Self {
        Self {
            action,
            again,
            rx,
            cancel,
            cancelled: false,
            task,
            left: None,
            trail: Vec::new(),
            kept: Vec::new(),
            intro: None,
            ask: None,
            text: String::new(),
            cursor: 0,
            selected: 0,
            settled: false,
            prefill: None,
            progress: None,
            sent: Some(Instant::now()),
            saving: false,
            notice: None,
        }
    }

    pub fn title(&self) -> &'static str {
        match self.action {
            Action::Login => "Connect a provider",
            Action::Logout => "Disconnect a provider",
        }
    }

    /// Takes the wizard's next message; the wizard's result once it has ended.
    pub async fn next(&mut self) -> Option<Ended> {
        let message = tokio::select! {
            biased;
            message = self.rx.recv() => message,
            ended = async { self.left.as_mut().expect("polled while set").await }, if self.left.is_some() => {
                self.left = None;
                return self.left_ended(ended.ok());
            }
        };
        self.progress = None;
        match message {
            Some(PanelMsg::Note(text)) => self.note(&text),
            Some(PanelMsg::Progress(text)) => self.progress = Some(text),
            Some(PanelMsg::Took(asked, taken)) => {
                for row in &mut self.trail {
                    if let Row::Answer { key, value, shown, secret: false, .. } = row {
                        if *key == asked {
                            (*value, *shown) = (taken.clone(), taken.clone());
                        }
                    }
                }
            }
            Some(PanelMsg::Outcome(text)) => {
                self.trail.push(Row::Note(text.clone()));
                self.kept.push(text);
                self.settled = true;
            }
            // A question that crossed the cancel goes unanswered, which cancels the wizard there.
            Some(PanelMsg::Ask(_)) if self.cancelled => {}
            Some(PanelMsg::Ask(ask)) => {
                let asked = setup::label(&ask.title).0;
                // A refused answer is not one: its row waits, unseen, for the answer that replaces it.
                if ask.error.is_some() && ask.choices.is_none() {
                    for row in &mut self.trail {
                        if let Row::Answer { key, refused, .. } = row {
                            *refused |= key == asked;
                        }
                    }
                }
                let start = self.prefill.take().filter(|_| !ask.secret).or_else(|| ask.initial.clone());
                (self.text, self.selected) = match (&ask.choices, start) {
                    (Some(choices), Some(id)) => (String::new(), choices.iter().position(|(c, _)| *c == id).unwrap_or(0)),
                    (None, Some(text)) => (text, 0),
                    (_, None) => (String::new(), 0),
                };
                self.cursor = self.text.len();
                (self.ask, self.sent) = (Some(ask), None);
            }
            Some(PanelMsg::Commit(go)) => self.saving = !self.cancelled && go.send(()).is_ok(),
            None => {
                // A wizard a step back left behind has stopped by now, or stops at its next wait. Each
                // handle is awaited where it stays, and let go of once it has ended: this future may be
                // dropped at either wait and run again.
                if let Some(left) = self.left.as_mut() {
                    let ended = left.await.ok();
                    self.left = None;
                    if let Some(done) = self.left_ended(ended) {
                        return Some(done);
                    }
                }
                let ended = (&mut self.task).await;
                return Some(ended.unwrap_or_else(|e| Err(format!("provider setup stopped: {e}"))));
            }
        }
        None
    }

    /// Takes how a wizard that a step back left behind ended. It stops
    /// cancelled unless it had gone past what a cancel undoes: then what it
    /// did stands, and the panel closes on it or says what is left to do.
    fn left_ended(&mut self, ended: Option<Ended>) -> Option<Ended> {
        match ended? {
            Ok(done) => Some(Ok(done)),
            Err(said) if said == "Cancelled" => None,
            Err(said) => {
                self.note(&said);
                self.kept.push(said);
                None
            }
        }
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
        setup::label(title)
    }

    /// What the trail calls the answer to `ask`.
    fn label_of<'a>(&self, ask: &'a Ask) -> &'a str {
        if ask.title == self.title() { "Provider" } else { Self::label(&ask.title).0 }
    }

    /// Where the open question's earlier answer is in the trail.
    fn asked_before(&self) -> Option<usize> {
        let asked = setup::label(&self.ask.as_ref()?.title).0;
        self.trail.iter().position(|row| matches!(row, Row::Answer { key, .. } if key == asked))
    }

    /// Where the answers are in the trail, in the order the wizard asked for them.
    fn answers(&self) -> Vec<usize> {
        (0..self.trail.len()).filter(|&i| matches!(self.trail[i], Row::Answer { .. })).collect()
    }

    /// Where a step back goes: to the question before the open one, or to
    /// the last one answered while the wizard works. None from the first
    /// question, and once something the user keeps has happened.
    fn before(&self) -> Option<Back> {
        if self.settled {
            return None;
        }
        let answers = self.answers();
        match self.asked_before() {
            Some(at) if answers.last() != Some(&at) => Some(Back::Again),
            Some(at) => answers.iter().position(|&i| i == at)?.checked_sub(1).map(|n| Back::To(answers[n])),
            None => answers.last().map(|&last| Back::To(last)),
        }
    }

    /// Steps back: the wizard runs again with the answers before the
    /// question returned to, and asks it with what was answered there to
    /// correct. The wizard that was running stops at its next wait.
    fn back(&mut self, to: Back) {
        let upto = match to {
            Back::To(at) => at,
            Back::Again => self.trail.len(),
        };
        let replay = self.trail[..upto].iter().filter_map(|row| match row {
            Row::Answer { key, value, .. } => Some((key.clone(), value.clone())),
            Row::Note(_) => None,
        });
        let replay: Vec<(String, String)> = replay.collect();
        if let Some(Row::Answer { value, secret: false, .. }) = self.trail.get(upto) {
            self.prefill = Some(value.clone());
        }
        self.trail.truncate(upto);
        // The run that replaces this one says again what still applies.
        self.trail.retain_mut(|row| match row {
            Row::Answer { refused, .. } => {
                *refused = false;
                true
            }
            Row::Note(_) => false,
        });
        let _ = self.cancel.send(true);
        let (rx, cancel, task) = (self.again)(replay);
        if let Some(left) = self.left.replace(std::mem::replace(&mut self.task, task)) {
            left.abort();
        }
        (self.rx, self.cancel) = (rx, cancel);
        (self.ask, self.progress, self.notice, self.sent) = (None, None, None, Some(Instant::now()));
        self.text.clear();
        self.cursor = 0;
    }

    fn answer(&mut self, value: String, shown: String) {
        let at = self.asked_before();
        let Some(ask) = self.ask.take() else { return };
        // What to do after a failed check is a way on, not an answer to keep.
        if !(ask.error.is_some() && ask.choices.is_some()) {
            let (key, label) = (setup::label(&ask.title).0.to_owned(), self.label_of(&ask).to_owned());
            let row = Row::Answer { key, label, value: value.clone(), shown, secret: ask.secret, refused: false };
            // An answer given again takes the place of the one before it, and the notes on that one go.
            match at {
                Some(at) => {
                    self.trail[at] = row;
                    let mut i = 0;
                    self.trail.retain(|row| {
                        i += 1;
                        i <= at + 1 || matches!(row, Row::Answer { .. })
                    });
                }
                None => self.trail.push(row),
            }
        }
        self.sent = Some(Instant::now());
        self.text.clear();
        self.cursor = 0;
        let _ = ask.reply.send(value);
    }

    pub fn note(&mut self, text: &str) {
        if !matches!(self.trail.last(), Some(Row::Note(last)) if last == text) {
            self.trail.push(Row::Note(text.to_owned()));
        }
    }

    pub fn paste(&mut self, pasted: &str) {
        if self.ask.is_none() {
        } else if setup::pastes(self.text.len(), pasted) {
            self.insert(pasted.trim());
            self.notice = None;
        } else {
            self.notice = Some("paste not taken: one line, 4096 bytes at most");
        }
    }

    fn insert(&mut self, text: &str) {
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.selected = 0;
    }

    /// The byte where the character before, or after, the cursor starts.
    fn beside(&self, forward: bool) -> usize {
        if forward {
            self.text[self.cursor..].chars().next().map_or(self.cursor, |c| self.cursor + c.len_utf8())
        } else {
            self.text[..self.cursor].chars().next_back().map_or(0, |c| self.cursor - c.len_utf8())
        }
    }

    /// Removes the text from byte `from` up to the cursor.
    fn cut(&mut self, from: usize) {
        self.text.replace_range(from..self.cursor, "");
        (self.cursor, self.selected) = (from, 0);
    }

    pub fn key(&mut self, key: KeyEvent) -> Key {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        self.notice = None;
        if key.code == KeyCode::Esc {
            // A save in flight ends by itself; leaving here would call a saved connection cancelled.
            return match self.before() {
                _ if self.saving || self.cancelled => Key::Stay,
                Some(to) => {
                    self.back(to);
                    Key::Sent
                }
                None => Key::Close,
            };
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
        let listed = shown.is_some();
        match key.code {
            // A line feed is the Enter of a line typed before the terminal was the app's.
            KeyCode::Enter | KeyCode::Char('j' | '\n') if key.code == KeyCode::Enter || ctrl => {
                let (value, shown) = match &shown {
                    Some(shown) => match shown.get(self.selected) {
                        Some((id, label)) => (id.clone(), Self::label(label).0.to_owned()),
                        None => return Key::Stay,
                    },
                    None => {
                        let typed = self.text.trim();
                        let value = if typed.is_empty() { ask.offer.clone().unwrap_or_default() } else { typed.to_owned() };
                        let shown = match ask.secret {
                            _ if value.is_empty() => "none".into(),
                            true => "•".repeat(8),
                            false => value.clone(),
                        };
                        (value, shown)
                    }
                };
                self.answer(value, shown);
                return Key::Sent;
            }
            KeyCode::Up | KeyCode::BackTab => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down | KeyCode::Tab => self.selected = (self.selected + 1).min(last),
            KeyCode::PageUp if listed => self.selected = self.selected.saturating_sub(PAGE),
            KeyCode::PageDown if listed => self.selected = (self.selected + PAGE).min(last),
            KeyCode::Home if listed => self.selected = 0,
            KeyCode::End if listed => self.selected = last,
            KeyCode::Left => self.cursor = self.beside(false),
            KeyCode::Right => self.cursor = self.beside(true),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = self.text.len(),
            KeyCode::Backspace => self.cut(self.beside(false)),
            KeyCode::Delete => {
                let end = self.beside(true);
                self.text.replace_range(self.cursor..end, "");
                self.selected = 0;
            }
            KeyCode::Char('u') if ctrl => {
                self.cursor = self.text.len();
                self.cut(0);
            }
            KeyCode::Char('w') if ctrl => {
                let kept = self.text[..self.cursor].trim_end();
                self.cut(
                    kept.rfind(char::is_whitespace)
                        .map_or(0, |at| at + kept[at..].chars().next().map_or(0, char::len_utf8)),
                );
            }
            KeyCode::Char(c) if plain && !setup::is_disallowed_line_char(c) && self.text.len() < 4096 => self.insert(c.encode_utf8(&mut [0; 4])),
            _ => {}
        }
        Key::Stay
    }

    /// The link in the latest line that has one, for a browser sign-in.
    fn link(&self) -> Option<&str> {
        self.trail.iter().rev().find_map(|row| match row {
            Row::Note(text) => text.split_whitespace().find(|w| w.starts_with("https://") || w.starts_with("http://")).map(|w| w.trim_end_matches(['.', ',', ')'])),
            Row::Answer { .. } => None,
        })
    }
}

/// A panel dropped with its wizard still running is the app quitting: closing
/// one goes through `cancel`, which lets a save finish.
impl Drop for SetupPanel {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(left) = self.left.take() {
            left.abort();
        }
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

/// The part of `text` a field `width` cells wide shows so that the cursor at
/// byte `cursor` is in it, and the cursor's cell there. A secret shows a dot
/// for each character.
fn field(text: &str, cursor: usize, secret: bool, width: usize) -> (String, usize) {
    let dots;
    let (text, cursor) = if secret {
        dots = "•".repeat(text.chars().count());
        (dots.as_str(), text[..cursor].chars().count() * "•".len())
    } else {
        (text, cursor)
    };
    // The window ends at the cursor when the text before it is wider than the field.
    let mut start = cursor;
    let mut before = 0;
    for (i, c) in text[..cursor].char_indices().rev() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if before + w >= width.max(1) {
            break;
        }
        (start, before) = (i, before + w);
    }
    let mut end = cursor;
    let mut shown = before;
    for (i, c) in text[cursor..].char_indices() {
        let w = unicode_width::UnicodeWidthChar::width(c).unwrap_or(0);
        if shown + w > width {
            break;
        }
        (end, shown) = (cursor + i + c.len_utf8(), shown + w);
    }
    (text[start..end].to_owned(), before)
}

pub fn render(frame: &mut Frame, area: Rect, panel: &SetupPanel, spinner: &str) {
    let dim = Style::new().fg(theme::DIM);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER))
        .padding(Padding::horizontal(1))
        .title(Span::styled(format!(" {} ", panel.title()), theme::ACCENT_BOLD));
    let (width, height) = (block.inner(area).width as usize, block.inner(area).height as usize);
    if width < 4 || height == 0 {
        return block.render(area, frame.buffer_mut());
    }
    // What the wizard says it waits on shows at once; a wait it has not named shows once it has lasted.
    let busy = panel.ask.is_none() && (panel.progress.is_some() || panel.sent.is_none_or(|at| at.elapsed() >= QUIET));

    let label_width = panel.trail.iter().filter_map(|row| match row {
        Row::Answer { label, refused: false, .. } => Some(label.width()),
        _ => None,
    }).max().unwrap_or(0).min(width / 2);
    let mut trail: Vec<Line> = Vec::new();
    for row in &panel.trail {
        match row {
            Row::Answer { refused: true, .. } => {}
            Row::Answer { label, shown, .. } => trail.push(Line::from(vec![
                Span::styled("✓ ", Style::new().fg(theme::OK)),
                Span::styled(pad_right(&clip(label, label_width), label_width + 2), dim),
                Span::raw(clip(shown, width.saturating_sub(label_width + 4))),
            ])),
            Row::Note(text) => {
                for part in wrap(text, width.saturating_sub(2)) {
                    trail.push(Line::from(Span::styled(format!("  {part}"), dim)));
                }
            }
        }
    }
    if busy {
        let what = match &panel.progress {
            Some(what) => what.as_str(),
            None if panel.saving => "Saving...",
            None if panel.link().is_some() => "Waiting for the sign-in to finish in your browser...",
            None => "Working...",
        };
        trail.push(Line::from(vec![Span::styled(format!("{spinner} "), theme::ACCENT_BOLD), Span::raw(what.to_owned())]));
    }

    let mut body: Vec<Line> = Vec::new();
    let mut cursor = None;
    if let Some(ask) = &panel.ask {
        let (label, hint) = SetupPanel::label(&ask.title);
        if ask.title != panel.title() {
            body.push(Line::from(Span::styled(label.to_owned(), Style::new().add_modifier(Modifier::BOLD))));
        } else if let Some(intro) = panel.intro.filter(|_| panel.trail.is_empty()) {
            for part in wrap(intro, width) {
                body.push(Line::from(Span::styled(part, dim)));
            }
            body.push(Line::default());
        }
        let (typed, at) = field(&panel.text, panel.cursor, ask.secret, width.saturating_sub(3));
        // A short list shows its filter once something is typed into it.
        if ask.choices.as_ref().is_none_or(|c| c.len() > SHORT || !typed.is_empty()) {
            cursor = Some((2 + at, body.len()));
            let mark = if ask.choices.is_some() { "⌕ " } else { "❯ " };
            let empty = match (&ask.choices, &ask.offer) {
                _ if !typed.is_empty() => None,
                (Some(_), _) => Some("type to filter".to_owned()),
                // A secret that an empty answer stands for is never drawn.
                (None, offer) => offer.as_ref().filter(|_| !ask.secret).map(|offer| clip(offer, width.saturating_sub(3))),
            };
            body.push(Line::from(vec![
                Span::styled(mark, Style::new().fg(theme::ACCENT)),
                empty.map_or_else(|| Span::raw(typed), |text| Span::styled(text, theme::DIM_ITALIC)),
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
    // Esc steps back while there is a question to step back to, and closes the panel from the first.
    let back = panel.before().is_some();
    let listed = panel.ask.as_ref().and_then(|ask| ask.choices.as_ref()).map(Vec::len);
    // Each key with how soon a narrow panel drops it: the way out stays longest.
    let mut keys: Vec<(&str, u8)> = match (&panel.ask, listed) {
        _ if panel.saving || panel.cancelled => Vec::new(),
        (Some(_), Some(many)) => vec![("↑/↓ navigate", 3), ("enter select", 4), (if many > SHORT { "type to filter" } else { "" }, 1)],
        (Some(_), None) => vec![("enter confirm", 4), ("ctrl+u clear", 1)],
        (None, _) => vec![(if panel.link().is_some() && panel.notice.is_none() { "c copy the link" } else { "" }, 4)],
    };
    if let Some(notice) = panel.notice {
        keys = vec![(notice, 6)];
    }
    if !(panel.saving || panel.cancelled) {
        keys.extend(if back { vec![("esc back", 5), ("ctrl+c close", 2)] } else { vec![("esc close", 5)] });
    }
    keys.retain(|(key, _)| !key.is_empty());
    let joined = |keys: &[(&str, u8)]| keys.iter().map(|(key, _)| *key).collect::<Vec<_>>().join(" · ");
    while joined(&keys).width() > width && keys.len() > 1 {
        let first = keys.iter().enumerate().min_by_key(|(_, (_, rank))| *rank).map_or(0, |(i, _)| i);
        keys.remove(first);
    }
    let foot = joined(&keys);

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
        // A list longer than its rows gives one of them to where the selection is in it.
        let visible = if shown.len() > rows { rows.saturating_sub(1).max(1) } else { shown.len() };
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
        } else if shown.len() > visible && rows > 1 {
            lines.push(Line::from(Span::styled(format!("  {} of {}", selected + 1, shown.len()), dim)));
        }
    }
    if !foot.is_empty() {
        if lines.len() + 1 < height {
            lines.push(Line::default());
        }
        lines.push(Line::from(Span::styled(foot, dim)));
    }
    // The panel is as tall as what it says, from the top of its area.
    let area = Rect { height: (lines.len() + 2).min(area.height as usize) as u16, ..area };
    let inner = block.inner(area);
    block.render(area, frame.buffer_mut());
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
        ask_from(title, secret, choices, error, None, None)
    }

    fn ask_from(title: &str, secret: bool, choices: Option<&[&str]>, error: Option<&str>, initial: Option<&str>, offer: Option<&str>) -> (PanelMsg, oneshot::Receiver<String>) {
        let (reply, answer) = oneshot::channel();
        let choices = choices.map(|c| c.iter().map(|id| ((*id).to_owned(), format!("{id} (detail)"))).collect());
        let (error, initial, offer) = (error.map(str::to_owned), initial.map(str::to_owned), offer.map(str::to_owned));
        (PanelMsg::Ask(Ask { title: title.into(), secret, choices, error, initial, offer, reply }), answer)
    }

    type End = oneshot::Sender<Ended>;
    type Replays = std::sync::Arc<std::sync::Mutex<Vec<Vec<(String, String)>>>>;

    /// A scripted wizard: the panel's side of it, and the test's.
    fn wizard() -> (Wizard, mpsc::UnboundedSender<PanelMsg>, watch::Receiver<bool>, End) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (end, ended) = oneshot::channel::<Ended>();
        let (cancel, asked) = watch::channel(false);
        ((rx, cancel, tokio::spawn(async move { ended.await.unwrap() })), tx, asked, end)
    }

    /// A panel over the first of `wizards`; each step back takes the next and records the answers it replays.
    fn panel(action: Action, mut wizards: Vec<Wizard>) -> (SetupPanel, Replays) {
        let replays = Replays::default();
        let seen = replays.clone();
        let first = wizards.remove(0);
        let again = move |replay| {
            seen.lock().unwrap().push(replay);
            wizards.remove(0)
        };
        (SetupPanel::over(action, first, Box::new(again)), replays)
    }

    fn typed(panel: &mut SetupPanel, text: &str) {
        for c in text.chars() {
            assert_eq!(panel.key(KeyEvent::from(Char(c))), Key::Stay);
        }
    }

    fn pair(label: &str, value: &str) -> (String, String) {
        (label.to_owned(), value.to_owned())
    }

    /// The panel against a scripted wizard: what it shows and keeps of each
    /// answer, that a refused answer comes back to be corrected and leaves
    /// no row behind, that a secret is never drawn, that Esc steps back one
    /// question and never crosses a save, and that no size it is given
    /// breaks a frame.
    #[tokio::test]
    async fn the_panel_keeps_answers_hides_secrets_steps_back_and_never_cancels_a_save() {
        let (first, tx, _asked, end) = wizard();
        let (second, tx2, _asked2, _end2) = wizard();
        let (third, tx3, _asked3, _end3) = wizard();
        let (mut panel, replays) = panel(Action::Login, vec![first, second, third]);
        panel.intro = Some("Why the panel opened.");

        let (list, answer) = ask("Connect a provider", false, Some(&["openai", "custom"]), None);
        tx.send(list).unwrap();
        assert!(panel.next().await.is_none() && panel.asking());
        let list = shown(&panel, 60, 12);
        assert!(list.contains("▸ openai  detail") && list.contains("  custom  detail") && !list.contains("⌕"));
        assert!(list.contains("Why the panel opened.") && list.contains("esc close") && !list.contains("esc back"));
        typed(&mut panel, "cus");
        assert!(shown(&panel, 60, 12).contains("⌕ cus") && !shown(&panel, 60, 12).contains("openai"));
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "custom");
        assert!(shown(&panel, 60, 12).contains("✓ Provider  custom") && panel.waiting());

        // An empty answer stands for what the question offers; the trail shows what the wizard took an answer as.
        let (url, answer) = ask("API base URL (with /v1)", false, None, None);
        tx.send(url).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 12).contains("  with /v1"));
        panel.paste("two\nlines");
        assert!(shown(&panel, 60, 12).contains("paste not taken"));
        panel.paste("  localhost:1/v1 ");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "localhost:1/v1");
        tx.send(PanelMsg::Took("API base URL".into(), "http://localhost:1/v1".into())).unwrap();
        let (name, answer) = ask_from("Connection name (letters only; Enter accepts local)", false, None, None, None, Some("local"));
        tx.send(name).unwrap();
        assert!(panel.next().await.is_none() && panel.next().await.is_none());
        let offered = shown(&panel, 60, 12);
        assert!(offered.contains("✓ API base URL  http://localhost:1/v1") && offered.contains("❯ local") && offered.contains("esc back · ctrl+c close"));
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "local");
        assert!(shown(&panel, 60, 12).contains("✓ Connection name  local"));

        // A refused answer is asked again with the reason and comes back to be corrected; its row is gone meanwhile.
        let (again, answer) = ask_from("Connection name (letters only; Enter accepts local)", false, None, Some("a name is letters"), Some("bad name"), Some("local"));
        tx.send(again).unwrap();
        assert!(panel.next().await.is_none());
        let refused = shown(&panel, 60, 12);
        assert!(refused.contains("✗ a name is letters") && refused.contains("❯ bad name") && !refused.contains("✓ Connection name") && !refused.contains("letters only"));
        // The field edits where its cursor is: word and character deletes, and keys that move it.
        assert_eq!(panel.key(KeyEvent::new(Char('w'), KeyModifiers::CONTROL)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Backspace)), Key::Stay);
        typed(&mut panel, "-mine");
        // Delete takes the character after the cursor, and nothing at the end of the field.
        for code in [KeyCode::Delete, KeyCode::Home, KeyCode::Delete, KeyCode::Right, KeyCode::Right, KeyCode::Left] {
            assert_eq!(panel.key(KeyEvent::from(code)), Key::Stay);
        }
        typed(&mut panel, "X");
        assert!(shown(&panel, 60, 12).contains("❯ aXd-mine"));
        assert_eq!(panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::new(Char('e'), KeyModifiers::CONTROL)), Key::Stay);
        typed(&mut panel, "mine");
        // A line feed confirms as Enter does.
        assert_eq!(panel.key(KeyEvent::new(Char('j'), KeyModifiers::CONTROL)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "mine");

        // A secret is drawn as dots while typed and after; what the wizard waits on shows until it says more.
        tx.send(PanelMsg::Progress("Checking access".into())).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 14).contains("Checking access"));
        let (key, answer) = ask("API key (hidden)", true, None, None);
        tx.send(key).unwrap();
        assert!(panel.next().await.is_none());
        typed(&mut panel, "hunter2");
        let masked = shown(&panel, 60, 14);
        assert!(masked.contains("❯ •••••••") && !masked.contains("hunter2") && !masked.contains("Checking access"));
        assert_eq!(panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)), Key::Stay);
        typed(&mut panel, "s3cret");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "s3cret");
        let kept = shown(&panel, 60, 14);
        assert!(kept.contains("✓ API key          ••••••••") && !kept.contains("s3cret") && kept.contains("✓ Connection name  mine"));

        // What to do after a failed check is not an answer the trail keeps.
        let (next, answer) = ask("The check did not pass", false, Some(&["retry", "url"]), Some("could not reach it"));
        tx.send(next).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 14).contains("✗ could not reach it"));
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Down)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "url");
        assert!(!shown(&panel, 60, 14).contains("✓ The check"));

        // A question asked a second time changes its row in place.
        let (url, answer) = ask_from("API base URL (with /v1)", false, None, None, Some("http://localhost:1/v1"), None);
        tx.send(url).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 14).contains("❯ http://localhost:1/v1"));
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Backspace)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Backspace)), Key::Stay);
        typed(&mut panel, "v2");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "http://localhost:1/v2");
        let changed = shown(&panel, 60, 14);
        let rows: Vec<&str> = changed.lines().filter(|row| row.contains('✓')).map(|row| row.split_whitespace().nth(2).unwrap()).collect();
        assert_eq!(rows, ["Provider", "API", "Connection", "API"], "{changed}");
        assert!(changed.contains("http://localhost:1/v2"));

        // No size breaks a frame, whatever the panel is showing; a long list says where the selection is in it.
        let many: Vec<String> = (0..40).map(|n| format!("model-{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let (wide, _unanswered) = ask("Choose a model (type to filter)", false, Some(&many), Some("a long reason that has to wrap over more than one row of a narrow panel"));
        tx.send(wide).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 20).contains("⌕ type to filter"));
        assert_eq!(panel.key(KeyEvent::from(KeyCode::PageDown)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Down)), Key::Stay);
        assert!(shown(&panel, 60, 20).contains("▸ model-11") && shown(&panel, 60, 20).contains("12 of 40"));
        assert_eq!(panel.key(KeyEvent::from(KeyCode::End)), Key::Stay);
        assert!(shown(&panel, 60, 20).contains("▸ model-39"));
        for (width, height) in (1..48).flat_map(|w| (1..16).map(move |h| (w, h))) {
            shown(&panel, width, height);
        }

        // Esc steps back to the question before: the wizard starts over with
        // the answers up to it, and asks it again. A secret is typed again.
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Sent);
        assert_eq!(*replays.lock().unwrap(), [vec![pair("Connect a provider", "custom"), pair("API base URL", "http://localhost:1/v2"), pair("Connection name", "mine")]]);
        let back = shown(&panel, 60, 14);
        assert!(back.contains("✓ Connection name  mine") && !back.contains("✓ API key"));
        end.send(Err("Cancelled".into())).unwrap();
        let (key, answer) = ask("API key (hidden)", true, None, None);
        tx2.send(key).unwrap();
        while !panel.asking() {
            assert!(panel.next().await.is_none());
        }
        assert!(shown(&panel, 60, 14).contains("❯ ") && !shown(&panel, 60, 14).contains("s3cret"));
        // And again, to a question whose answer comes back to be changed.
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Sent);
        assert_eq!(replays.lock().unwrap()[1], [pair("Connect a provider", "custom"), pair("API base URL", "http://localhost:1/v2")]);
        assert!(answer.await.is_err());
        let (name, _unanswered) = ask_from("Connection name (letters only; Enter accepts local)", false, None, None, None, Some("local"));
        tx3.send(name).unwrap();
        while !panel.asking() {
            assert!(panel.next().await.is_none());
        }
        let back = shown(&panel, 60, 14);
        assert!(back.contains("❯ mine") && back.contains("✓ API base URL") && !back.contains("✓ Connection name"));
    }

    /// Esc closes from the first question and once something is kept; a
    /// cancel refuses what crosses it; a save in flight is never left.
    #[tokio::test]
    async fn the_panel_closes_from_the_first_question_and_never_cancels_a_save() {
        let (first, tx, _asked, end) = wizard();
        let (mut panel, _replays) = panel(Action::Login, vec![first]);
        let (list, answer) = ask("Connect a provider", false, Some(&["chatgpt", "custom"]), None);
        tx.send(list).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "chatgpt");

        // A link in the latest line can be copied while the wizard works, without the stop that ends its sentence.
        tx.send(PanelMsg::Note("Sign in with your browser:\nhttps://example.test/sign-in?state=1.".into())).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Char('c'))), Key::Copy("https://example.test/sign-in?state=1".into()));
        assert!(shown(&panel, 70, 14).contains("c copy the link · esc back"));

        // Once the wizard is told to save, Esc waits for it; the outcome reaches the transcript's lines.
        let (go, gone) = oneshot::channel();
        tx.send(PanelMsg::Commit(go)).unwrap();
        assert!(panel.next().await.is_none() && gone.await.is_ok());
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Stay);
        tx.send(PanelMsg::Outcome("Signed in.".into())).unwrap();
        assert!(panel.next().await.is_none());
        drop(tx);
        end.send(Ok(None)).unwrap();
        assert_eq!(panel.next().await, Some(Ok(None)));
        assert_eq!(panel.kept, ["Signed in."]);

        // After something is kept, Esc closes: a step back would do it again.
        let (first, tx, _asked, _end) = wizard();
        let (mut panel, _replays) = panel_of(first, Action::Login);
        let (list, answer) = ask("Connect a provider", false, Some(&["chatgpt"]), None);
        tx.send(list).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "chatgpt");
        tx.send(PanelMsg::Outcome("Signed in.".into())).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Close);

        // A cancel tells the wizard, leaves its open question unanswered, and
        // refuses a question or a save that crosses it; the panel stays until the wizard ends.
        let (first, tx, mut asked, end) = wizard();
        let (mut panel, _replays) = panel_of(first, Action::Logout);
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
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Stay);
        drop(tx);
        end.send(Err("Cancelled".into())).unwrap();
        assert_eq!(panel.next().await, Some(Err("Cancelled".into())));
    }

    fn panel_of(first: Wizard, action: Action) -> (SetupPanel, Replays) {
        panel(action, vec![first])
    }

    #[tokio::test]
    async fn ctrl_w_multibyte_whitespace_and_unicode_line_separators() {
        let (first, tx, _asked, _end) = wizard();
        let (mut panel, _replays) = panel_of(first, Action::Login);
        let (q, _ans) = ask("API base URL", false, None, None);
        tx.send(q).unwrap();
        assert!(panel.next().await.is_none());

        for (input, after_ctrl_w) in [
            ("a\u{00A0}b", "a\u{00A0}"),
            ("\u{3000}", ""),
            ("a\u{3000}b", "a\u{3000}"),
            ("a\u{00A0}b\u{00A0}", "a\u{00A0}"),
        ] {
            assert_eq!(panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)), Key::Stay);
            typed(&mut panel, input);
            assert_eq!(panel.key(KeyEvent::new(Char('w'), KeyModifiers::CONTROL)), Key::Stay);
            assert_eq!(panel.text, after_ctrl_w, "input={input:?}");
            assert_eq!(panel.cursor, panel.text.len());
        }

        // Line/paragraph separators must be refused both via key press and paste.
        assert_eq!(panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(Char('\u{2028}'))), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(Char('\u{2029}'))), Key::Stay);
        assert!(panel.text.is_empty());
        panel.paste("a\u{2028}b");
        assert!(panel.text.is_empty() && panel.notice.is_some());
        panel.paste("a\u{2029}b");
        assert!(panel.text.is_empty() && panel.notice.is_some());
    }

    #[tokio::test]
    async fn back_and_drop_abort_leftover_wizard_tasks() {
        struct DropSignal(Option<oneshot::Sender<()>>);
        impl Drop for DropSignal {
            fn drop(&mut self) {
                if let Some(tx) = self.0.take() {
                    let _ = tx.send(());
                }
            }
        }
        fn hanging_wizard() -> (Wizard, mpsc::UnboundedSender<PanelMsg>, oneshot::Receiver<()>) {
            let (tx, rx) = mpsc::unbounded_channel();
            let (cancel, _asked) = watch::channel(false);
            let (drop_tx, drop_rx) = oneshot::channel();
            let guard = DropSignal(Some(drop_tx));
            let task = tokio::spawn(async move {
                let _guard = guard;
                std::future::pending::<Ended>().await
            });
            ((rx, cancel, task), tx, drop_rx)
        }

        let (w1, tx1, dropped1) = hanging_wizard();
        let (w2, tx2, dropped2) = hanging_wizard();
        let (w3, _tx3, dropped3) = hanging_wizard();
        // Let all spawned tasks start polling so we verify aborting live pending tasks.
        tokio::task::yield_now().await;
        let (mut panel, _replays) = panel(Action::Login, vec![w1, w2, w3]);

        // Answer two questions so we can step back twice without waiting for w1 to exit.
        let (q1, _a1) = ask("Connect a provider", false, Some(&["custom"]), None);
        tx1.send(q1).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        let (q2, _a2) = ask("API base URL", false, None, None);
        tx1.send(q2).unwrap();
        assert!(panel.next().await.is_none());
        typed(&mut panel, "http://localhost:1/v1");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);

        // First Esc moves w1 into self.left and starts w2.
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Sent);
        // Receive a question on w2 and step back again while w1 is still pending in self.left.
        let (q2b, _a2b) = ask("API base URL", false, None, None);
        tx2.send(q2b).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Sent);

        // w1 must be aborted when overwritten in self.left.
        tokio::time::timeout(Duration::from_secs(1), dropped1)
            .await
            .expect("replaced self.left task must be aborted")
            .unwrap();

        // Dropping the panel must abort BOTH self.task (w3) and self.left (w2).
        drop(panel);
        tokio::time::timeout(Duration::from_secs(1), dropped2)
            .await
            .expect("self.left task must be aborted on Drop")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), dropped3)
            .await
            .expect("self.task must be aborted on Drop")
            .unwrap();
    }
}
