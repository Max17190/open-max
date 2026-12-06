use std::ops::{Deref, DerefMut};

use open_max_core::sessions::SessionMeta;
use open_max_core::util::{format_age, plural};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

use super::picker::FilterPicker;
use super::text::{clip, pad_right};
use crate::theme;

pub(crate) struct SessionsState {
    inner: FilterPicker<SessionMeta>,
    pub query: String,
    pub confirm_delete: Option<String>,
}
impl Deref for SessionsState {
    type Target = FilterPicker<SessionMeta>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl DerefMut for SessionsState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
impl SessionsState {
    pub fn new(items: Vec<SessionMeta>) -> Self {
        Self {
            inner: FilterPicker::new(items),
            query: String::new(),
            confirm_delete: None,
        }
    }
    pub fn push(&mut self, c: char) {
        self.query.push(c);
        self.refilter();
    }
    pub fn backspace(&mut self) {
        self.query.pop();
        self.refilter();
    }
    pub fn next(&mut self) {
        self.inner.move_down();
    }
    pub fn prev(&mut self) {
        self.inner.move_up();
    }
    pub fn remove(&mut self, id: &str) {
        let sel = self.inner.selected;
        self.inner.items.retain(|s| s.id != id);
        self.refilter();
        self.inner.selected = sel.min(self.inner.filtered.len().saturating_sub(1));
    }
    fn refilter(&mut self) {
        self.inner.query.set(&self.query);
        self.inner
            .refilter_by(|s, q| crate::completion::fuzzy_score(&s.title, q));
    }
}
pub fn age(updated_at: u64, now: u64) -> String {
    format_age(now.saturating_sub(updated_at))
}
pub(crate) fn render(f: &mut Frame, area: Rect, st: &SessionsState, now: u64) {
    let (dim, n) = (Style::new().fg(theme::DIM), st.items.len());
    let count = if st.query.is_empty() {
        format!("  {n} session{} in this project", plural(n, "", "s"))
    } else {
        format!("  {} of {n} match", st.filtered.len())
    };
    let q = if st.query.is_empty() {
        Span::styled("type to filter by title", theme::DIM_ITALIC)
    } else {
        Span::raw(st.query.clone())
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled("resume", theme::ACCENT_BOLD),
            Span::styled(count, dim),
        ]),
        Line::from(vec![Span::styled("⌕ ", Style::new().fg(theme::ACCENT)), q]),
    ];
    let rows = area.height.saturating_sub(4) as usize;
    for r in st.inner.visible_window(rows) {
        lines.push(session_row(
            &st.items[st.filtered[r]],
            r == st.selected,
            now,
            area.width,
        ));
    }
    if st.filtered.is_empty() && rows > 0 {
        lines.push(Line::from(Span::styled(
            "  no session title matches",
            theme::DIM_ITALIC,
        )));
    }
    if let Some(id) = &st.confirm_delete {
        let title = st
            .items
            .iter()
            .find(|s| &s.id == id)
            .map_or_else(|| id.clone(), row_title);
        let keys = "  enter delete · esc keep";
        let room = (area.width as usize).saturating_sub(10 + keys.chars().count());
        let del = Span::styled(
            "delete ",
            Style::new().fg(theme::ERR).add_modifier(Modifier::BOLD),
        );
        let ask = Span::raw(format!("\u{201c}{}\u{201d}?", clip(&title, room.max(8))));
        lines.push(Line::from(vec![del, ask, Span::styled(keys, dim)]));
    } else {
        let h = [
            "↑/↓ move · enter resume · ctrl+d delete · esc close",
            "↑/↓ move · enter resume · type to filter · ctrl+d delete · esc close",
        ][usize::from(area.width >= 72)];
        lines.push(Line::from(Span::styled(h, dim)));
    }
    Paragraph::new(lines).render(area, f.buffer_mut());
}
pub fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}
fn row_title(item: &SessionMeta) -> String {
    match &item.forked_from {
        Some(f) => format!(
            "fork of {} at message {}: {}",
            short_id(&f.parent_id),
            f.message_index,
            item.title
        ),
        None => item.title.clone(),
    }
}
fn session_row(item: &SessionMeta, sel: bool, now: u64, width: u16) -> Line<'static> {
    let (dim, age_txt, w) = (
        Style::new().fg(theme::DIM),
        age(item.updated_at, now),
        width as usize,
    );
    if w < 2 + age_txt.len() {
        return Line::from(Span::styled(clip(&age_txt, w), dim));
    }
    let turns = item
        .turn_ends
        .as_ref()
        .map(|e| format!("{} turn{}  ", e.len(), plural(e.len(), "", "s")));
    let right = match turns {
        Some(t) if w >= 23 + t.len() + age_txt.len() => t + &age_txt,
        _ => age_txt,
    };
    let tw = w.saturating_sub(3 + right.len()).min(52);
    let mk = if sel {
        Span::styled("▸ ", Style::new().fg(theme::ACCENT))
    } else {
        Span::raw("  ")
    };
    let st = [Style::new(), Style::new().add_modifier(Modifier::BOLD)][usize::from(sel)];
    let title = pad_right(&clip(&row_title(item), tw.saturating_sub(2)), tw);
    Line::from(vec![mk, Span::styled(title, st), Span::styled(right, dim)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_session_row_never_overflows_and_picker_filters() {
        let meta = |id: &str, title: &str| SessionMeta {
            id: id.into(),
            project: "/p".into(),
            title: title.into(),
            created_at: 0,
            updated_at: 0,
            resume_points: vec![],
            forked_from: None,
            turn_ends: None,
        };
        let long = meta(
            "x",
            "a title long enough to be clipped at narrow widths for sure",
        );
        for w in [5u16, 7, 15, 44] {
            let s: String = session_row(&long, w == 7, 15 * 60, w)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert!(s.chars().count() <= usize::from(w), "width {w}: {s:?}");
            if w >= 7 {
                assert!(s.ends_with("15m ago"), "width {w}: {s:?}");
            }
        }
        let mut state = SessionsState::new(vec![
            meta("a", "refactor budget"),
            meta("b", "fix the parser"),
        ]);
        for c in "parser".chars() {
            state.push(c);
        }
        assert_eq!(state.selected_item().map(|s| s.id.as_str()), Some("b"));
    }
}
