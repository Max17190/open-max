//! The /resume picker: past sessions in this project, newest first, rendered
//! as an overlay mode like the models panel.

use open_max_core::sessions::SessionMeta;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};
use ratatui::Frame;

use crate::theme;

pub struct SessionsState {
    pub items: Vec<SessionMeta>,
    /// Indices into `items` whose title matches `query`, best match first.
    pub filtered: Vec<usize>,
    /// Position in `filtered`.
    pub selected: usize,
    /// What has been typed to filter the list. Letters only ever filter:
    /// no letter acts on a session, so a word typed here cannot delete one.
    pub query: String,
    /// Session id pending delete confirmation.
    pub confirm_delete: Option<String>,
}

impl SessionsState {
    pub fn new(items: Vec<SessionMeta>) -> Self {
        let filtered = (0..items.len()).collect();
        Self { items, filtered, selected: 0, query: String::new(), confirm_delete: None }
    }

    pub fn selected_item(&self) -> Option<&SessionMeta> {
        self.filtered.get(self.selected).and_then(|index| self.items.get(*index))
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

    /// Drop session `id` from the list, keeping the selection in range.
    pub fn remove(&mut self, id: &str) {
        let selected = self.selected;
        self.items.retain(|s| s.id != id);
        self.refilter();
        self.selected = selected.min(self.filtered.len().saturating_sub(1));
    }

    /// Match titles against the query the way the model picker matches its
    /// rows; ties keep the index's newest-first order.
    fn refilter(&mut self) {
        let query = self.query.trim();
        let mut scored: Vec<(i32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| crate::completion::fuzzy_score(&item.title, query).map(|score| (score, index)))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.filtered = scored.into_iter().map(|(_, index)| index).collect();
        self.selected = 0;
    }
}

/// "just now", "5m ago", "3h ago", "2d ago" from epoch seconds.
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
    let mut lines: Vec<Line> = Vec::new();
    let count = if state.query.is_empty() {
        format!("  {} session{} in this project", state.items.len(), if state.items.len() == 1 { "" } else { "s" })
    } else {
        format!("  {} of {} match", state.filtered.len(), state.items.len())
    };
    lines.push(Line::from(vec![
        Span::styled("resume", theme::ACCENT_BOLD),
        Span::styled(count, Style::default().fg(theme::DIM)),
    ]));
    lines.push(Line::from(vec![
        Span::styled("⌕ ", Style::default().fg(theme::ACCENT)),
        if state.query.is_empty() {
            Span::styled("type to filter by title", theme::DIM_ITALIC)
        } else {
            Span::raw(state.query.clone())
        },
    ]));

    let rows_budget = area.height.saturating_sub(4) as usize;
    let first = state.selected.saturating_sub(rows_budget.saturating_sub(1));
    for (row, index) in state.filtered.iter().enumerate().skip(first).take(rows_budget) {
        lines.push(session_row(&state.items[*index], row == state.selected, now, area.width));
    }
    if state.filtered.is_empty() && rows_budget > 0 {
        lines.push(Line::from(Span::styled("  no session title matches", theme::DIM_ITALIC)));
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
            Span::styled("delete ", Style::default().fg(theme::ERR).add_modifier(Modifier::BOLD)),
            Span::raw(format!("\u{201c}{}\u{201d}?", clip(&title, room.max(8)))),
            Span::styled(keys, Style::default().fg(theme::DIM)),
        ]));
    } else {
        let hint = if area.width >= 72 {
            "↑/↓ move · enter resume · type to filter · ctrl+d delete · esc close"
        } else {
            "↑/↓ move · enter resume · ctrl+d delete · esc close"
        };
        lines.push(Line::from(Span::styled(hint, Style::default().fg(theme::DIM))));
    }

    Paragraph::new(lines).render(area, frame.buffer_mut());
}

fn clip(s: &str, max: usize) -> String {
    super::text::clip(s, max)
}

/// The first eight characters of a session id: enough to tell sessions
/// apart in one project, short enough for a picker row.
pub fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

/// A row's title, naming the parent of a fork and where it branched. A
/// fork shares its parent's title, so the label goes first: clipping a narrow
/// row cuts the shared part, never the part that tells the two apart.
fn row_title(item: &SessionMeta) -> String {
    match &item.forked_from {
        Some(from) => format!("fork of {} at message {}: {}", short_id(&from.parent_id), from.message_index, item.title),
        None => item.title.clone(),
    }
}

/// One picker row: marker, title, age. The title yields cells to the age at
/// narrow widths: recency is the panel's only ordering signal, and the
/// leading half of a title is its unique half, so the age must never be the
/// part that falls off the edge.
fn session_row(item: &SessionMeta, selected: bool, now: u64, width: u16) -> Line<'static> {
    let marker = if selected {
        Span::styled("▸ ", Style::default().fg(theme::ACCENT))
    } else {
        Span::raw("  ")
    };
    let title_style = if selected {
        Style::default().add_modifier(Modifier::BOLD)
    } else {
        Style::default()
    };
    let age_txt = age(item.updated_at, now);
    // Below marker + age nothing else can fit: emit the age alone, clipped
    // as a last resort, so no width class ever overflows the panel. Above
    // that, no floor: the title goes first, whole. A floored title column
    // would push the age off the edge, and the age is the one cell-for-cell
    // reservation this row exists to keep.
    if (width as usize) < 2 + age_txt.len() {
        return Line::from(Span::styled(
            clip(&age_txt, width as usize),
            Style::default().fg(theme::DIM),
        ));
    }
    // The turn count, where the index records one, goes before the age
    // while the title keeps at least 20 cells; narrower, it is what yields.
    let turns = item.turn_ends.as_ref().map(|ends| match ends.len() {
        1 => "1 turn  ".to_string(),
        n => format!("{n} turns  "),
    });
    let right = match turns {
        Some(turns) if (width as usize) >= 2 + 20 + 1 + turns.len() + age_txt.len() => turns + &age_txt,
        _ => age_txt,
    };
    let title_w = (width as usize)
        .saturating_sub(2 + right.len() + 1)
        .min(52);
    Line::from(vec![
        marker,
        Span::styled(
            super::text::pad_right(&clip(&row_title(item), title_w.saturating_sub(2)), title_w),
            title_style,
        ),
        Span::styled(right, Style::default().fg(theme::DIM)),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_naturally() {
        assert_eq!(age(1_000, 1_030), "just now");
        assert_eq!(age(1_000, 1_000 + 5 * 60), "5m ago");
        assert_eq!(age(1_000, 1_000 + 3 * 3_600), "3h ago");
        assert_eq!(age(1_000, 1_000 + 2 * 86_400), "2d ago");
    }

    /// A fork's row names its parent and the fork point ahead of the
    /// title it shares with that parent; any other row is its title alone.
    #[test]
    fn a_fork_row_names_its_parent() {
        let mut meta = SessionMeta {
            id: "child".into(),
            project: "/p".into(),
            title: "fix the parser".into(),
            created_at: 0,
            updated_at: 0,
            resume_points: vec![],
            forked_from: Some(open_max_core::sessions::ForkedFrom { parent_id: "0123456789abcdef".into(), message_index: 3, root_id: None }),
            turn_ends: None,
        };
        let row: String = session_row(&meta, false, 0, 80).spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(row.contains("fork of 01234567 at message 3: fix the parser"), "{row:?}");
        meta.forked_from = None;
        let row: String = session_row(&meta, false, 0, 80).spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!row.contains("fork of") && row.contains("fix the parser"), "{row:?}");
    }

    /// At narrow widths the age must survive whole and the row must fit:
    /// recency is the panel's only ordering signal, so the title is what
    /// yields. Wide panels keep the fixed 52-cell title column.
    #[test]
    fn a_narrow_panel_keeps_the_age_and_yields_title_cells() {
        let meta = SessionMeta {
            id: "x".into(),
            project: "/p".into(),
            title: "a title long enough to be clipped at narrow widths for sure".into(),
            created_at: 0,
            updated_at: 0,
            resume_points: vec![],
            forked_from: None,
            turn_ends: None,
        };
        let now = 15 * 60; // renders as "15m ago"
        let plain: String = session_row(&meta, false, now, 44)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(plain.ends_with("15m ago"), "the age fell off the row: {plain:?}");
        assert!(plain.chars().count() <= 44, "row overflows the panel: {plain:?}");

        // Narrower than marker + any title + age: the title goes first,
        // whole; the age still paints inside the panel.
        let tiny: String = session_row(&meta, false, now, 15)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(tiny.ends_with("15m ago"), "the age fell off at 15 cols: {tiny:?}");
        assert!(tiny.chars().count() <= 15, "row overflows a 15-col panel: {tiny:?}");

        // Below marker + age the row degrades to the age alone; at any
        // width the row must fit, and while the age physically fits it
        // must be whole.
        for w in [8u16, 7] {
            let bare: String = session_row(&meta, true, now, w)
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect();
            assert_eq!(bare, "15m ago", "width {w}: {bare:?}");
        }
        let clipped: String = session_row(&meta, false, now, 5)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert!(clipped.chars().count() <= 5, "width 5 overflows: {clipped:?}");

        let wide: String = session_row(&meta, false, now, 140)
            .spans
            .iter()
            .map(|s| s.content.as_ref())
            .collect();
        assert_eq!(wide.chars().count(), 2 + 52 + "15m ago".len());
    }

    /// At 60, 80 and 120 columns every row of the picker fits: the filter,
    /// each session with its age and, where the index records them, its
    /// turns, the keys, and a delete question that names the session.
    #[test]
    fn the_picker_fits_60_80_and_120_columns_and_its_question_names_the_session() {
        use ratatui::backend::TestBackend;
        use ratatui::Terminal;

        let meta = |id: &str, title: &str, turn_ends: Option<Vec<u64>>| SessionMeta {
            id: id.into(),
            project: "/p".into(),
            title: title.into(),
            created_at: 0,
            updated_at: 0,
            resume_points: vec![],
            forked_from: None,
            turn_ends,
        };
        let mut state = SessionsState::new(vec![
            meta("a", "refactor the request budget so retries share one clock", Some(vec![2, 5, 9])),
            meta("b", "fix the parser", Some(vec![4])),
            meta("c", "an entry from an older index", None),
        ]);
        let draw = |state: &SessionsState, width: u16| -> Vec<String> {
            let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
            terminal.draw(|frame| render(frame, frame.area(), state, 15 * 60)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..10).map(|y| (0..width).map(|x| buffer[(x, y)].symbol()).collect::<String>().trim_end().to_string()).collect()
        };
        for width in [60u16, 80, 120] {
            let rows = draw(&state, width);
            assert!(rows[1].contains("type to filter"), "{width}: {rows:?}");
            assert!(rows[2].ends_with("3 turns  15m ago"), "{width}: {rows:?}");
            assert!(rows[3].ends_with("1 turn  15m ago"), "{width}: {rows:?}");
            assert!(rows[4].ends_with("15m ago") && !rows[4].contains("turn"), "{width}: {rows:?}");
            assert!(rows[5].contains("ctrl+d delete") && rows[5].ends_with("esc close"), "{width}: {rows:?}");
        }
        for c in "parser".chars() {
            state.push(c);
        }
        state.confirm_delete = state.selected_item().map(|s| s.id.clone());
        for width in [60u16, 80, 120] {
            let rows = draw(&state, width);
            assert!(rows[0].contains("1 of 3 match"), "{width}: {rows:?}");
            assert!(rows[2].contains("fix the parser") && !rows[3].contains("refactor"), "{width}: {rows:?}");
            assert!(rows[3].contains("delete \u{201c}fix the parser\u{201d}?") && rows[3].ends_with("enter delete · esc keep"), "{width}: {rows:?}");
        }
    }
}
