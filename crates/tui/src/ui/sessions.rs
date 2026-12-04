use open_max_core::sessions::SessionMeta;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

use super::text::{clip, pad_right};
use crate::theme;

pub struct SessionsState {
    pub items: Vec<SessionMeta>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub query: String,
    pub confirm_delete: Option<String>,
}

impl SessionsState {
    pub fn new(items: Vec<SessionMeta>) -> Self {
        let filtered = (0..items.len()).collect();
        Self {
            items,
            filtered,
            selected: 0,
            query: String::new(),
            confirm_delete: None,
        }
    }

    pub fn selected_item(&self) -> Option<&SessionMeta> {
        self.filtered
            .get(self.selected)
            .and_then(|i| self.items.get(*i))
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
        if self.selected + 1 < self.filtered.len() {
            self.selected += 1;
        }
    }

    pub fn prev(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    pub fn remove(&mut self, id: &str) {
        let selected = self.selected;
        self.items.retain(|s| s.id != id);
        self.refilter();
        self.selected = selected.min(self.filtered.len().saturating_sub(1));
    }

    fn refilter(&mut self) {
        let query = self.query.trim();
        let mut scored: Vec<(i32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                crate::completion::fuzzy_score(&item.title, query).map(|score| (score, i))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.filtered = scored.into_iter().map(|(_, i)| i).collect();
        self.selected = 0;
    }
}

pub fn age(updated_at: u64, now: u64) -> String {
    let secs = now.saturating_sub(updated_at);
    match secs {
        0..=59 => "just now".into(),
        60..=3_599 => format!("{}m ago", secs / 60),
        3_600..=86_399 => format!("{}h ago", secs / 3_600),
        _ => format!("{}d ago", secs / 86_400),
    }
}

pub fn render(frame: &mut Frame, area: Rect, state: &SessionsState, now: u64) {
    let dim = Style::new().fg(theme::DIM);
    let count = if state.query.is_empty() {
        let s = if state.items.len() == 1 { "" } else { "s" };
        format!("  {} session{s} in this project", state.items.len())
    } else {
        format!("  {} of {} match", state.filtered.len(), state.items.len())
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled("resume", theme::ACCENT_BOLD),
            Span::styled(count, dim),
        ]),
        Line::from(vec![
            Span::styled("⌕ ", Style::new().fg(theme::ACCENT)),
            if state.query.is_empty() {
                Span::styled("type to filter by title", theme::DIM_ITALIC)
            } else {
                Span::raw(state.query.clone())
            },
        ]),
    ];

    let rows_budget = area.height.saturating_sub(4) as usize;
    let first = state.selected.saturating_sub(rows_budget.saturating_sub(1));
    for (row, index) in state
        .filtered
        .iter()
        .enumerate()
        .skip(first)
        .take(rows_budget)
    {
        lines.push(session_row(
            &state.items[*index],
            row == state.selected,
            now,
            area.width,
        ));
    }
    if state.filtered.is_empty() && rows_budget > 0 {
        lines.push(Line::from(Span::styled(
            "  no session title matches",
            theme::DIM_ITALIC,
        )));
    }

    if let Some(id) = &state.confirm_delete {
        let title = state
            .items
            .iter()
            .find(|s| &s.id == id)
            .map(row_title)
            .unwrap_or_else(|| id.clone());
        let keys = "  enter delete · esc keep";
        let room = (area.width as usize).saturating_sub("delete ".len() + 3 + keys.chars().count());
        lines.push(Line::from(vec![
            Span::styled(
                "delete ",
                Style::new().fg(theme::ERR).add_modifier(Modifier::BOLD),
            ),
            Span::raw(format!("\u{201c}{}\u{201d}?", clip(&title, room.max(8)))),
            Span::styled(keys, dim),
        ]));
    } else {
        let hint = if area.width >= 72 {
            "↑/↓ move · enter resume · type to filter · ctrl+d delete · esc close"
        } else {
            "↑/↓ move · enter resume · ctrl+d delete · esc close"
        };
        lines.push(Line::from(Span::styled(hint, dim)));
    }

    Paragraph::new(lines).render(area, frame.buffer_mut());
}

pub fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn row_title(item: &SessionMeta) -> String {
    match &item.forked_from {
        Some(from) => format!(
            "fork of {} at message {}: {}",
            short_id(&from.parent_id),
            from.message_index,
            item.title
        ),
        None => item.title.clone(),
    }
}

fn session_row(item: &SessionMeta, selected: bool, now: u64, width: u16) -> Line<'static> {
    let dim = Style::new().fg(theme::DIM);
    let age_txt = age(item.updated_at, now);
    let w = width as usize;
    if w < 2 + age_txt.len() {
        return Line::from(Span::styled(clip(&age_txt, w), dim));
    }
    let turns = item.turn_ends.as_ref().map(|ends| {
        let s = if ends.len() == 1 { "" } else { "s" };
        format!("{} turn{s}  ", ends.len())
    });
    let right = match turns {
        Some(t) if w >= 2 + 20 + 1 + t.len() + age_txt.len() => t + &age_txt,
        _ => age_txt,
    };
    let title_w = w.saturating_sub(2 + right.len() + 1).min(52);
    let marker = if selected {
        Span::styled("▸ ", Style::new().fg(theme::ACCENT))
    } else {
        Span::raw("  ")
    };
    let title_style = if selected {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    Line::from(vec![
        marker,
        Span::styled(
            pad_right(&clip(&row_title(item), title_w.saturating_sub(2)), title_w),
            title_style,
        ),
        Span::styled(right, dim),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrow_session_row_never_overflows_and_picker_filters() {
        let meta = |id: &str, title: &str| SessionMeta {
            id: id.into(), project: "/p".into(), title: title.into(),
            created_at: 0, updated_at: 0, resume_points: vec![], forked_from: None, turn_ends: None,
        };
        let long = meta("x", "a title long enough to be clipped at narrow widths for sure");
        for w in [5u16, 7, 15, 44] {
            let s: String = session_row(&long, w == 7, 15 * 60, w).spans.iter().map(|s| s.content.as_ref()).collect();
            assert!(s.chars().count() <= usize::from(w), "width {w}: {s:?}");
            if w >= 7 { assert!(s.ends_with("15m ago"), "width {w}: {s:?}"); }
        }
        let mut state = SessionsState::new(vec![meta("a", "refactor budget"), meta("b", "fix the parser")]);
        for c in "parser".chars() { state.push(c); }
        assert_eq!(state.selected_item().map(|s| s.id.as_str()), Some("b"));
    }
}
