//! In-app provider setup panel driven by `setup::run_in_panel`.
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Padding, Paragraph, Widget};
use ratatui::Frame;
use tokio::sync::{mpsc, watch};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::picker::FilterPicker;
use super::text::{clip, pad_right};
use crate::setup::{self, Action, Ask, Choice, PanelMsg, Selection};
use crate::theme;

const QUIET: Duration = Duration::from_millis(120);
const SHORT: usize = 6;
const PAGE: usize = 10;

// (key, label, value, shown, secret, refused)
struct Ans(String, String, String, String, bool, bool);
enum Row {
    Ans(Ans),
    Note(String),
}
type Ended = Result<Option<Selection>, String>;
type Wizard = (
    mpsc::UnboundedReceiver<PanelMsg>,
    watch::Sender<bool>,
    tokio::task::JoinHandle<Ended>,
);
type Again = Box<dyn FnMut(Vec<(String, String)>) -> Wizard + Send>;

pub struct SetupPanel {
    pub action: Action,
    again: Again,
    rx: mpsc::UnboundedReceiver<PanelMsg>,
    cancel: watch::Sender<bool>,
    cancelled: bool,
    task: tokio::task::JoinHandle<Ended>,
    left: Option<tokio::task::JoinHandle<Ended>>,
    trail: Vec<Row>,
    pub kept: Vec<String>,
    pub intro: Option<&'static str>,
    ask: Option<Ask>,
    picker: FilterPicker<Choice>,
    settled: bool,
    prefill: Option<String>,
    progress: Option<String>,
    sent: Option<Instant>,
    saving: bool,
    pub notice: Option<&'static str>,
}
enum Back {
    To(usize),
    Again,
}
#[derive(PartialEq, Eq, Debug)]
pub enum Key {
    Stay,
    Sent,
    Close,
    Copy(String),
}
fn new_picker(cs: Vec<Choice>) -> FilterPicker<Choice> {
    let mut p = FilterPicker::new(cs);
    p.query.max_bytes = Some(4096);
    p
}
impl SetupPanel {
    pub fn start(dir: PathBuf, action: Action, target: Option<String>) -> Self {
        let again = move |replay| {
            let (tx, rx) = mpsc::unbounded_channel();
            let (cancel, asked) = watch::channel(false);
            let fut = setup::run_in_panel(dir.clone(), action, target.clone(), tx, asked, replay);
            (rx, cancel, tokio::spawn(fut))
        };
        Self::over(action, again(Vec::new()), Box::new(again))
    }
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
            picker: new_picker(Vec::new()),
            settled: false,
            prefill: None,
            progress: None,
            sent: Some(Instant::now()),
            saving: false,
            notice: None,
        }
    }
    pub fn title(&self) -> &'static str {
        ["Disconnect a provider", "Connect a provider"][usize::from(self.action == Action::Login)]
    }
    pub async fn next(&mut self) -> Option<Ended> {
        let msg = tokio::select! {
            biased;
            m = self.rx.recv() => m,
            e = async { self.left.as_mut().expect("polled while set").await }, if self.left.is_some() => {
                self.left = None;
                return self.left_ended(e.ok());
            }
        };
        self.progress = None;
        match msg {
            Some(PanelMsg::Note(t)) => self.note(&t),
            Some(PanelMsg::Progress(t)) => self.progress = Some(t),
            Some(PanelMsg::Took(k, v)) => {
                for r in &mut self.trail {
                    if let Row::Ans(a) = r {
                        if !a.4 && a.0 == k {
                            (a.2, a.3) = (v.clone(), v.clone());
                        }
                    }
                }
            }
            Some(PanelMsg::Outcome(t)) => {
                self.trail.push(Row::Note(t.clone()));
                self.kept.push(t);
                self.settled = true;
            }
            Some(PanelMsg::Ask(_)) if self.cancelled => {}
            Some(PanelMsg::Ask(ask)) => {
                let k = setup::label(&ask.title).0;
                if ask.error.is_some() && ask.choices.is_none() {
                    for r in &mut self.trail {
                        if let Row::Ans(a) = r {
                            a.5 |= a.0 == k;
                        }
                    }
                }
                let pre = self.prefill.take().filter(|_| !ask.secret);
                let start = pre.or_else(|| ask.initial.clone());
                self.picker = new_picker(ask.choices.clone().unwrap_or_default());
                match (&ask.choices, start) {
                    (Some(cs), Some(id)) => {
                        self.picker.selected = cs.iter().position(|(c, _)| *c == id).unwrap_or(0);
                    }
                    (None, Some(t)) => self.picker.query.set(t),
                    _ => {}
                }
                (self.ask, self.sent) = (Some(ask), None);
            }
            Some(PanelMsg::Commit(go)) => self.saving = !self.cancelled && go.send(()).is_ok(),
            None => {
                if let Some(left) = self.left.take() {
                    if let Some(done) = self.left_ended(left.await.ok()) {
                        return Some(done);
                    }
                }
                let e = (&mut self.task).await;
                return Some(e.unwrap_or_else(|e| Err(format!("provider setup stopped: {e}"))));
            }
        }
        None
    }
    fn left_ended(&mut self, ended: Option<Ended>) -> Option<Ended> {
        match ended? {
            Ok(done) => Some(Ok(done)),
            Err(s) if s == "Cancelled" => None,
            Err(s) => {
                self.note(&s);
                self.kept.push(s);
                None
            }
        }
    }
    pub fn cancel(&mut self) {
        (self.cancelled, self.ask) = (true, None);
        let _ = self.cancel.send(true);
    }
    pub fn asking(&self) -> bool {
        self.ask.is_some()
    }
    pub fn waiting(&self) -> bool {
        self.sent.is_some()
    }
    fn asked_before(&self) -> Option<usize> {
        let k = setup::label(&self.ask.as_ref()?.title).0;
        self.trail
            .iter()
            .position(|r| matches!(r, Row::Ans(a) if a.0 == k))
    }
    fn before(&self) -> Option<Back> {
        if self.settled {
            return None;
        }
        let is_a = |&i: &usize| matches!(self.trail[i], Row::Ans(_));
        let ans: Vec<_> = (0..self.trail.len()).filter(is_a).collect();
        match self.asked_before() {
            Some(at) if ans.last() != Some(&at) => Some(Back::Again),
            Some(at) => Some(Back::To(
                ans[ans.iter().position(|&i| i == at)?.checked_sub(1)?],
            )),
            None => ans.last().map(|&last| Back::To(last)),
        }
    }
    fn back(&mut self, to: Back) {
        let upto = match to {
            Back::To(at) => at,
            Back::Again => self.trail.len(),
        };
        let mut replay = Vec::new();
        for r in &self.trail[..upto] {
            if let Row::Ans(a) = r {
                replay.push((a.0.clone(), a.2.clone()));
            }
        }
        if let Some(Row::Ans(a)) = self.trail.get(upto) {
            if !a.4 {
                self.prefill = Some(a.2.clone());
            }
        }
        self.trail.truncate(upto);
        self.trail.retain_mut(|r| match r {
            Row::Ans(a) => {
                a.5 = false;
                true
            }
            Row::Note(_) => false,
        });
        let _ = self.cancel.send(true);
        let (rx, cancel, task) = (self.again)(replay);
        if let Some(left) = self.left.replace(std::mem::replace(&mut self.task, task)) {
            left.abort();
        }
        (self.rx, self.cancel, self.ask) = (rx, cancel, None);
        (self.progress, self.notice, self.sent) = (None, None, Some(Instant::now()));
        self.picker = new_picker(Vec::new());
    }
    fn answer(&mut self, value: String, shown: String) {
        let (at, title) = (self.asked_before(), self.title());
        let Some(ask) = self.ask.take() else { return };
        if !(ask.error.is_some() && ask.choices.is_some()) {
            let k = setup::label(&ask.title).0;
            let lbl = if ask.title == title { "Provider" } else { k };
            let row = Row::Ans(Ans(
                k.into(),
                lbl.into(),
                value.clone(),
                shown,
                ask.secret,
                false,
            ));
            match at {
                Some(at) => {
                    self.trail[at] = row;
                    let mut i = 0;
                    self.trail.retain(|r| {
                        i += 1;
                        i <= at + 1 || matches!(r, Row::Ans(_))
                    });
                }
                None => self.trail.push(row),
            }
        }
        self.sent = Some(Instant::now());
        self.picker = new_picker(Vec::new());
        let _ = ask.reply.send(value);
    }
    pub fn note(&mut self, text: &str) {
        if !matches!(self.trail.last(), Some(Row::Note(last)) if last == text) {
            self.trail.push(Row::Note(text.into()));
        }
    }
    fn refilter(&mut self) {
        if self.ask.as_ref().is_some_and(|a| a.choices.is_some()) {
            setup::refilter_choices(&mut self.picker);
        } else {
            self.picker.selected = 0;
        }
    }
    pub fn paste(&mut self, pasted: &str) {
        if self.ask.is_none() {
        } else if setup::pastes(self.picker.query.text.len(), pasted) {
            self.picker.query.insert_str(pasted.trim());
            self.refilter();
            self.notice = None;
        } else {
            self.notice = Some("paste not taken: one line, 4096 bytes at most");
        }
    }
    pub fn key(&mut self, key: KeyEvent) -> Key {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        self.notice = None;
        if key.code == KeyCode::Esc {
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
            let copy = key.code == KeyCode::Char('c') && plain;
            return copy
                .then(|| self.link())
                .flatten()
                .map_or(Key::Stay, |u| Key::Copy(u.into()));
        };
        let listed = ask.choices.is_some();
        if key.code == KeyCode::Enter || (ctrl && matches!(key.code, KeyCode::Char('j' | '\n'))) {
            let (val, shown) = if listed {
                let Some((id, lbl)) = self.picker.selected_item() else {
                    return Key::Stay;
                };
                (id.clone(), setup::label(lbl).0.into())
            } else {
                let t = self.picker.query.text.trim();
                let v = if t.is_empty() {
                    ask.offer.clone().unwrap_or_default()
                } else {
                    t.into()
                };
                let s = match ask.secret {
                    _ if v.is_empty() => "none".into(),
                    true => "•".repeat(8),
                    false => v.clone(),
                };
                (v, s)
            };
            self.answer(val, shown);
            return Key::Sent;
        }
        let p = &mut self.picker;
        match key.code {
            KeyCode::Up | KeyCode::BackTab => p.move_up(),
            KeyCode::Down | KeyCode::Tab => p.move_down(),
            KeyCode::PageUp if listed => p.page_up(PAGE),
            KeyCode::PageDown if listed => p.page_down(PAGE),
            KeyCode::Home if listed => p.selected = 0,
            KeyCode::End if listed => p.selected = p.filtered.len().saturating_sub(1),
            KeyCode::Left => p.query.move_left(),
            KeyCode::Right => p.query.move_right(),
            KeyCode::Home => p.query.cursor = 0,
            KeyCode::End => p.query.cursor = p.query.text.len(),
            KeyCode::Char('a') if ctrl => p.query.cursor = 0,
            KeyCode::Char('e') if ctrl => p.query.cursor = p.query.text.len(),
            _ => {
                let ed = match key.code {
                    KeyCode::Backspace => p.query.backspace(),
                    KeyCode::Delete => p.query.delete(),
                    KeyCode::Char('w') if ctrl => p.query.delete_word_back(),
                    KeyCode::Char('u') if ctrl => {
                        p.query.set("");
                        true
                    }
                    KeyCode::Char(c) if plain && !setup::is_disallowed_line_char(c) => {
                        p.query.push_char(c)
                    }
                    _ => false,
                };
                if ed {
                    self.refilter();
                }
            }
        }
        Key::Stay
    }
    fn link(&self) -> Option<&str> {
        let http = |w: &&str| w.starts_with("https://") || w.starts_with("http://");
        for r in self.trail.iter().rev() {
            if let Row::Note(t) = r {
                if let Some(u) = t.split_whitespace().find(http) {
                    return Some(u.trim_end_matches(['.', ',', ')']));
                }
            }
        }
        None
    }
}
impl Drop for SetupPanel {
    fn drop(&mut self) {
        self.task.abort();
        if let Some(left) = self.left.take() {
            left.abort();
        }
    }
}
pub(super) fn wrap(text: &str, width: usize) -> Vec<String> {
    let (mut rows, max) = (Vec::new(), width.max(1));
    for line in text.lines() {
        let mut row = String::new();
        for mut word in line.split(' ') {
            if !row.is_empty() && row.width() + 1 + word.width() > width {
                rows.push(std::mem::take(&mut row));
            }
            while word.width() > max {
                let ends = word.char_indices().map(|(i, c)| i + c.len_utf8());
                let cut = ends
                    .take_while(|&e| word[..e].width() <= max)
                    .last()
                    .unwrap_or(word.len());
                rows.push(word[..cut].into());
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
fn field(text: &str, cursor: usize, secret: bool, width: usize) -> (String, usize) {
    let dots;
    let (text, cursor) = if secret {
        dots = "•".repeat(text.chars().count());
        (dots.as_str(), text[..cursor].chars().count() * "•".len())
    } else {
        (text, cursor)
    };
    let (mut start, mut before) = (cursor, 0);
    for (i, c) in text[..cursor].char_indices().rev() {
        let w = c.width().unwrap_or(0);
        if before + w >= width.max(1) {
            break;
        }
        (start, before) = (i, before + w);
    }
    let (mut end, mut shown) = (cursor, before);
    for (i, c) in text[cursor..].char_indices() {
        let w = c.width().unwrap_or(0);
        if shown + w > width {
            break;
        }
        (end, shown) = (cursor + i + c.len_utf8(), shown + w);
    }
    (text[start..end].into(), before)
}
fn ln(t: impl Into<String>, s: Style) -> Line<'static> {
    Line::from(Span::styled(t.into(), s))
}
fn push_wrap(out: &mut Vec<Line<'static>>, t: &str, w: usize, p0: &str, p1: &str, s: Style) {
    for (i, p) in wrap(t, w).into_iter().enumerate() {
        out.push(ln(format!("{}{p}", [p1, p0][usize::from(i == 0)]), s));
    }
}
pub fn render(frame: &mut Frame, area: Rect, panel: &SetupPanel, spinner: &str) {
    let fg = |c| Style::new().fg(c);
    let dim = fg(theme::DIM);
    let ttl = Span::styled(format!(" {} ", panel.title()), theme::ACCENT_BOLD);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(fg(theme::BORDER))
        .padding(Padding::horizontal(1))
        .title(ttl);
    let inn = block.inner(area);
    let (w, h) = (inn.width as usize, inn.height as usize);
    if w < 4 || h == 0 {
        return block.render(area, frame.buffer_mut());
    }
    let late = panel.progress.is_some() || panel.sent.is_none_or(|t| t.elapsed() >= QUIET);
    let mut lw = 0usize;
    for r in &panel.trail {
        if let Row::Ans(a) = r {
            if !a.5 {
                lw = lw.max(a.1.width());
            }
        }
    }
    lw = lw.min(w / 2);
    let mut trail = Vec::new();
    for row in &panel.trail {
        match row {
            Row::Ans(a) if a.5 => {}
            Row::Ans(a) => {
                let lbl = pad_right(&clip(&a.1, lw), lw + 2);
                let val = clip(&a.3, w.saturating_sub(lw + 4));
                let s = [
                    Span::styled("✓ ", fg(theme::OK)),
                    Span::styled(lbl, dim),
                    Span::raw(val),
                ];
                trail.push(Line::from(s.to_vec()));
            }
            Row::Note(t) => push_wrap(&mut trail, t, w.saturating_sub(2), "  ", "  ", dim),
        }
    }
    if panel.ask.is_none() && late {
        let what = match &panel.progress {
            Some(s) => s.as_str(),
            None if panel.saving => "Saving...",
            None if panel.link().is_some() => {
                "Waiting for the sign-in to finish in your browser..."
            }
            None => "Working...",
        };
        let sp = Span::styled(format!("{spinner} "), theme::ACCENT_BOLD);
        trail.push(Line::from(vec![sp, Span::raw(what.to_owned())]));
    }
    let (mut body, mut cur) = (Vec::new(), None);
    if let Some(ask) = &panel.ask {
        let (lbl, hint) = setup::label(&ask.title);
        if ask.title != panel.title() {
            body.push(ln(lbl, Style::new().add_modifier(Modifier::BOLD)));
        } else if let Some(intro) = panel.intro.filter(|_| panel.trail.is_empty()) {
            push_wrap(&mut body, intro, w, "", "", dim);
            body.push(Line::default());
        }
        let q = &panel.picker.query;
        let (typed, at) = field(&q.text, q.cursor, ask.secret, w.saturating_sub(3));
        if ask
            .choices
            .as_ref()
            .is_none_or(|c| c.len() > SHORT || !typed.is_empty())
        {
            cur = Some((2 + at, body.len()));
            let mk = ["❯ ", "⌕ "][usize::from(ask.choices.is_some())];
            let empty = match (&ask.choices, &ask.offer) {
                _ if !typed.is_empty() => None,
                (Some(_), _) => Some("type to filter".into()),
                (None, o) => o
                    .as_ref()
                    .filter(|_| !ask.secret)
                    .map(|o| clip(o, w.saturating_sub(3))),
            };
            let r = empty.map_or_else(|| Span::raw(typed), |t| Span::styled(t, theme::DIM_ITALIC));
            body.push(Line::from(vec![Span::styled(mk, fg(theme::ACCENT)), r]));
        }
        if let Some(why) = &ask.error {
            let st = fg(theme::ERR).add_modifier(Modifier::BOLD);
            push_wrap(&mut body, why, w.saturating_sub(2), "✗ ", "  ", st);
        } else if ask.choices.is_none() && !hint.is_empty() {
            push_wrap(&mut body, hint, w.saturating_sub(2), "  ", "  ", dim);
        }
    }
    let locked = panel.saving || panel.cancelled;
    let listed = panel
        .ask
        .as_ref()
        .and_then(|a| a.choices.as_ref())
        .map(Vec::len);
    let mut keys: Vec<(&str, u8)> = match (&panel.ask, listed) {
        _ if locked => Vec::new(),
        (Some(_), Some(n)) => {
            let f = ["", "type to filter"][usize::from(n > SHORT)];
            vec![("↑/↓ navigate", 3), ("enter select", 4), (f, 1)]
        }
        (Some(_), None) => vec![("enter confirm", 4), ("ctrl+u clear", 1)],
        (None, _) => {
            let c = panel.link().is_some() && panel.notice.is_none();
            vec![(["", "c copy the link"][usize::from(c)], 4)]
        }
    };
    if let Some(n) = panel.notice {
        keys = vec![(n, 6)];
    }
    if !locked {
        if panel.before().is_some() {
            keys.extend([("esc back", 5), ("ctrl+c close", 2)]);
        } else {
            keys.push(("esc close", 5));
        }
    }
    keys.retain(|(k, _)| !k.is_empty());
    let join = |ks: &[(&str, u8)]| ks.iter().map(|(k, _)| *k).collect::<Vec<_>>().join(" · ");
    while join(&keys).width() > w && keys.len() > 1 {
        let i = keys
            .iter()
            .enumerate()
            .min_by_key(|x| x.1 .1)
            .map_or(0, |x| x.0);
        keys.remove(i);
    }
    let foot = join(&keys);
    let p = &panel.picker;
    let list_min = [0, p.filtered.len().clamp(1, 6)][usize::from(listed.is_some())];
    let keep = trail.len().min(h.saturating_sub(body.len() + 4 + list_min));
    let mut lines: Vec<Line> = trail.split_off(trail.len() - keep);
    if !lines.is_empty() && panel.ask.is_some() {
        lines.push(Line::default());
    }
    let top = lines.len();
    lines.append(&mut body);
    if listed.is_some() {
        let rows = h.saturating_sub(lines.len() + 2).max(1);
        let vis = if p.filtered.len() > rows {
            rows.saturating_sub(1).max(1)
        } else {
            p.filtered.len()
        };
        let sel = p.selected.min(p.filtered.len().saturating_sub(1));
        let lbl_w = |&i: &usize| setup::label(&p.items[i].1).0.width();
        let nw = p
            .filtered
            .iter()
            .map(lbl_w)
            .max()
            .unwrap_or(0)
            .min(w.saturating_sub(2));
        for r in p.visible_window(vis) {
            let (name, det) = setup::label(&p.items[p.filtered[r]].1);
            let st = [Style::new(), theme::ACCENT_BOLD][usize::from(r == sel)];
            let mk = ["  ", "▸ "][usize::from(r == sel)];
            let nm = pad_right(&clip(name, nw), nw);
            let d = clip(&format!("  {det}"), w.saturating_sub(2 + nw));
            let s = [
                Span::styled(mk, st),
                Span::styled(nm, st),
                Span::styled(d, st.fg(theme::DIM)),
            ];
            lines.push(Line::from(s.to_vec()));
        }
        if p.filtered.is_empty() {
            lines.push(ln("  nothing matches", theme::DIM_ITALIC));
        } else if p.filtered.len() > vis && rows > 1 {
            lines.push(ln(format!("  {} of {}", sel + 1, p.filtered.len()), dim));
        }
    }
    if !foot.is_empty() {
        if lines.len() + 1 < h {
            lines.push(Line::default());
        }
        lines.push(ln(foot, dim));
    }
    let mut area = area;
    area.height = (lines.len() + 2).min(area.height as usize) as u16;
    let inner = block.inner(area);
    block.render(area, frame.buffer_mut());
    Paragraph::new(lines).render(inner, frame.buffer_mut());
    if let Some((x, y)) = cur {
        let y = inner.y + (top + y) as u16;
        if y < inner.bottom() {
            let x = inner.x + (x as u16).min(inner.width - 1);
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
        terminal
            .draw(|frame| render(frame, frame.area(), panel, "*"))
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        buffer
            .content
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>() + "\n")
            .collect()
    }

    fn ask(
        title: &str,
        secret: bool,
        choices: Option<&[&str]>,
        error: Option<&str>,
    ) -> (PanelMsg, oneshot::Receiver<String>) {
        ask_from(title, secret, choices, error, None, None)
    }

    fn ask_from(
        title: &str,
        secret: bool,
        choices: Option<&[&str]>,
        error: Option<&str>,
        initial: Option<&str>,
        offer: Option<&str>,
    ) -> (PanelMsg, oneshot::Receiver<String>) {
        let (reply, answer) = oneshot::channel();
        let choices = choices.map(|c| {
            c.iter()
                .map(|id| ((*id).to_owned(), format!("{id} (detail)")))
                .collect()
        });
        let (error, initial, offer) = (
            error.map(str::to_owned),
            initial.map(str::to_owned),
            offer.map(str::to_owned),
        );
        (
            PanelMsg::Ask(Ask {
                title: title.into(),
                secret,
                choices,
                error,
                initial,
                offer,
                reply,
            }),
            answer,
        )
    }

    type End = oneshot::Sender<Ended>;
    type Replays = std::sync::Arc<std::sync::Mutex<Vec<Vec<(String, String)>>>>;

    /// A scripted wizard: the panel's side of it, and the test's.
    fn wizard() -> (
        Wizard,
        mpsc::UnboundedSender<PanelMsg>,
        watch::Receiver<bool>,
        End,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (end, ended) = oneshot::channel::<Ended>();
        let (cancel, asked) = watch::channel(false);
        (
            (
                rx,
                cancel,
                tokio::spawn(async move { ended.await.unwrap() }),
            ),
            tx,
            asked,
            end,
        )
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

        let (list, answer) = ask(
            "Connect a provider",
            false,
            Some(&["openai", "custom"]),
            None,
        );
        tx.send(list).unwrap();
        assert!(panel.next().await.is_none() && panel.asking());
        let list = shown(&panel, 60, 12);
        assert!(
            list.contains("▸ openai  detail")
                && list.contains("  custom  detail")
                && !list.contains("⌕")
        );
        assert!(
            list.contains("Why the panel opened.")
                && list.contains("esc close")
                && !list.contains("esc back")
        );
        typed(&mut panel, "cus");
        assert!(
            shown(&panel, 60, 12).contains("⌕ cus") && !shown(&panel, 60, 12).contains("openai")
        );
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
        tx.send(PanelMsg::Took(
            "API base URL".into(),
            "http://localhost:1/v1".into(),
        ))
        .unwrap();
        let (name, answer) = ask_from(
            "Connection name (letters only; Enter accepts local)",
            false,
            None,
            None,
            None,
            Some("local"),
        );
        tx.send(name).unwrap();
        assert!(panel.next().await.is_none() && panel.next().await.is_none());
        let offered = shown(&panel, 60, 12);
        assert!(
            offered.contains("✓ API base URL  http://localhost:1/v1")
                && offered.contains("❯ local")
                && offered.contains("esc back · ctrl+c close")
        );
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "local");
        assert!(shown(&panel, 60, 12).contains("✓ Connection name  local"));

        // A refused answer is asked again with the reason and comes back to be corrected; its row is gone meanwhile.
        let (again, answer) = ask_from(
            "Connection name (letters only; Enter accepts local)",
            false,
            None,
            Some("a name is letters"),
            Some("bad name"),
            Some("local"),
        );
        tx.send(again).unwrap();
        assert!(panel.next().await.is_none());
        let refused = shown(&panel, 60, 12);
        assert!(
            refused.contains("✗ a name is letters")
                && refused.contains("❯ bad name")
                && !refused.contains("✓ Connection name")
                && !refused.contains("letters only")
        );
        // The field edits where its cursor is: word and character deletes, and keys that move it.
        assert_eq!(
            panel.key(KeyEvent::new(Char('w'), KeyModifiers::CONTROL)),
            Key::Stay
        );
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Backspace)), Key::Stay);
        typed(&mut panel, "-mine");
        // Delete takes the character after the cursor, and nothing at the end of the field.
        for code in [
            KeyCode::Delete,
            KeyCode::Home,
            KeyCode::Delete,
            KeyCode::Right,
            KeyCode::Right,
            KeyCode::Left,
        ] {
            assert_eq!(panel.key(KeyEvent::from(code)), Key::Stay);
        }
        typed(&mut panel, "X");
        assert!(shown(&panel, 60, 12).contains("❯ aXd-mine"));
        assert_eq!(
            panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)),
            Key::Stay
        );
        assert_eq!(
            panel.key(KeyEvent::new(Char('e'), KeyModifiers::CONTROL)),
            Key::Stay
        );
        typed(&mut panel, "mine");
        // A line feed confirms as Enter does.
        assert_eq!(
            panel.key(KeyEvent::new(Char('j'), KeyModifiers::CONTROL)),
            Key::Sent
        );
        assert_eq!(answer.await.unwrap(), "mine");

        // A secret is drawn as dots while typed and after; what the wizard waits on shows until it says more.
        tx.send(PanelMsg::Progress("Checking access".into()))
            .unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 14).contains("Checking access"));
        let (key, answer) = ask("API key (hidden)", true, None, None);
        tx.send(key).unwrap();
        assert!(panel.next().await.is_none());
        typed(&mut panel, "hunter2");
        let masked = shown(&panel, 60, 14);
        assert!(
            masked.contains("❯ •••••••")
                && !masked.contains("hunter2")
                && !masked.contains("Checking access")
        );
        assert_eq!(
            panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)),
            Key::Stay
        );
        typed(&mut panel, "s3cret");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "s3cret");
        let kept = shown(&panel, 60, 14);
        assert!(
            kept.contains("✓ API key          ••••••••")
                && !kept.contains("s3cret")
                && kept.contains("✓ Connection name  mine")
        );

        // What to do after a failed check is not an answer the trail keeps.
        let (next, answer) = ask(
            "The check did not pass",
            false,
            Some(&["retry", "url"]),
            Some("could not reach it"),
        );
        tx.send(next).unwrap();
        assert!(
            panel.next().await.is_none() && shown(&panel, 60, 14).contains("✗ could not reach it")
        );
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Down)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "url");
        assert!(!shown(&panel, 60, 14).contains("✓ The check"));

        // A question asked a second time changes its row in place.
        let (url, answer) = ask_from(
            "API base URL (with /v1)",
            false,
            None,
            None,
            Some("http://localhost:1/v1"),
            None,
        );
        tx.send(url).unwrap();
        assert!(
            panel.next().await.is_none()
                && shown(&panel, 60, 14).contains("❯ http://localhost:1/v1")
        );
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Backspace)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Backspace)), Key::Stay);
        typed(&mut panel, "v2");
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "http://localhost:1/v2");
        let changed = shown(&panel, 60, 14);
        let rows: Vec<&str> = changed
            .lines()
            .filter(|row| row.contains('✓'))
            .map(|row| row.split_whitespace().nth(2).unwrap())
            .collect();
        assert_eq!(rows, ["Provider", "API", "Connection", "API"], "{changed}");
        assert!(changed.contains("http://localhost:1/v2"));

        // No size breaks a frame, whatever the panel is showing; a long list says where the selection is in it.
        let many: Vec<String> = (0..40).map(|n| format!("model-{n}")).collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();
        let (wide, _unanswered) = ask(
            "Choose a model (type to filter)",
            false,
            Some(&many),
            Some("a long reason that has to wrap over more than one row of a narrow panel"),
        );
        tx.send(wide).unwrap();
        assert!(panel.next().await.is_none() && shown(&panel, 60, 20).contains("⌕ type to filter"));
        assert_eq!(panel.key(KeyEvent::from(KeyCode::PageDown)), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(KeyCode::Down)), Key::Stay);
        assert!(
            shown(&panel, 60, 20).contains("▸ model-11")
                && shown(&panel, 60, 20).contains("12 of 40")
        );
        assert_eq!(panel.key(KeyEvent::from(KeyCode::End)), Key::Stay);
        assert!(shown(&panel, 60, 20).contains("▸ model-39"));
        for (width, height) in (1..48).flat_map(|w| (1..16).map(move |h| (w, h))) {
            shown(&panel, width, height);
        }

        // Esc steps back to the question before: the wizard starts over with
        // the answers up to it, and asks it again. A secret is typed again.
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Sent);
        assert_eq!(
            *replays.lock().unwrap(),
            [vec![
                pair("Connect a provider", "custom"),
                pair("API base URL", "http://localhost:1/v2"),
                pair("Connection name", "mine")
            ]]
        );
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
        assert_eq!(
            replays.lock().unwrap()[1],
            [
                pair("Connect a provider", "custom"),
                pair("API base URL", "http://localhost:1/v2")
            ]
        );
        assert!(answer.await.is_err());
        let (name, _unanswered) = ask_from(
            "Connection name (letters only; Enter accepts local)",
            false,
            None,
            None,
            None,
            Some("local"),
        );
        tx3.send(name).unwrap();
        while !panel.asking() {
            assert!(panel.next().await.is_none());
        }
        let back = shown(&panel, 60, 14);
        assert!(
            back.contains("❯ mine")
                && back.contains("✓ API base URL")
                && !back.contains("✓ Connection name")
        );
    }

    /// Esc closes from the first question and once something is kept; a
    /// cancel refuses what crosses it; a save in flight is never left.
    #[tokio::test]
    async fn the_panel_closes_from_the_first_question_and_never_cancels_a_save() {
        let (first, tx, _asked, end) = wizard();
        let (mut panel, _replays) = panel(Action::Login, vec![first]);
        let (list, answer) = ask(
            "Connect a provider",
            false,
            Some(&["chatgpt", "custom"]),
            None,
        );
        tx.send(list).unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(panel.key(KeyEvent::from(Enter)), Key::Sent);
        assert_eq!(answer.await.unwrap(), "chatgpt");

        // A link in the latest line can be copied while the wizard works, without the stop that ends its sentence.
        tx.send(PanelMsg::Note(
            "Sign in with your browser:\nhttps://example.test/sign-in?state=1.".into(),
        ))
        .unwrap();
        assert!(panel.next().await.is_none());
        assert_eq!(
            panel.key(KeyEvent::from(Char('c'))),
            Key::Copy("https://example.test/sign-in?state=1".into())
        );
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
        let (open, unanswered) = ask(
            "Disconnect it?",
            false,
            Some(&["cancel", "disconnect"]),
            None,
        );
        tx.send(open).unwrap();
        assert!(panel.next().await.is_none() && panel.asking());
        assert_eq!(panel.key(KeyEvent::from(Esc)), Key::Close);
        panel.cancel();
        assert!(
            asked.wait_for(|asked| *asked).await.is_ok()
                && unanswered.await.is_err()
                && !panel.asking()
        );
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
            assert_eq!(
                panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)),
                Key::Stay
            );
            typed(&mut panel, input);
            assert_eq!(
                panel.key(KeyEvent::new(Char('w'), KeyModifiers::CONTROL)),
                Key::Stay
            );
            assert_eq!(panel.picker.query.text, after_ctrl_w, "input={input:?}");
            assert_eq!(panel.picker.query.cursor, panel.picker.query.text.len());
        }

        // Line/paragraph separators must be refused both via key press and paste.
        assert_eq!(
            panel.key(KeyEvent::new(Char('u'), KeyModifiers::CONTROL)),
            Key::Stay
        );
        assert_eq!(panel.key(KeyEvent::from(Char('\u{2028}'))), Key::Stay);
        assert_eq!(panel.key(KeyEvent::from(Char('\u{2029}'))), Key::Stay);
        assert!(panel.picker.query.text.is_empty());
        panel.paste("a\u{2028}b");
        assert!(panel.picker.query.text.is_empty() && panel.notice.is_some());
        panel.paste("a\u{2029}b");
        assert!(panel.picker.query.text.is_empty() && panel.notice.is_some());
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
        fn hanging_wizard() -> (
            Wizard,
            mpsc::UnboundedSender<PanelMsg>,
            oneshot::Receiver<()>,
        ) {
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
