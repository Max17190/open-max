use std::path::Path;

use open_max_core::providers;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::text::{clip, pad_right};
use crate::{completion, theme};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    pub provider: Option<String>,
    pub id: String,
    pub name: String,
    pub active: bool,
}

pub struct ModelPickerState {
    pub items: Vec<ModelChoice>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub query: String,
}

impl ModelPickerState {
    pub fn load(
        data_dir: &Path,
        active_provider: Option<&str>,
        active_model: &str,
        has_flat_endpoint: bool,
    ) -> Self {
        let catalogs = providers::load_providers(data_dir);
        let active_provider = active_provider.map(str::trim).filter(|n| !n.is_empty());
        let active_model = active_model.trim();
        let active_configured =
            active_provider.map_or(has_flat_endpoint, |n| catalogs.contains_key(n));
        let mut items = Vec::new();
        for (provider, config) in catalogs {
            for model in config.models.into_iter().filter(|m| !m.id.is_empty()) {
                let active = active_provider == Some(provider.as_str()) && model.id == active_model;
                items.push(ModelChoice {
                    provider: Some(provider.clone()),
                    name: model.name.unwrap_or_else(|| model.id.clone()),
                    id: model.id,
                    active,
                });
            }
        }
        if active_configured && !active_model.is_empty() && !items.iter().any(|i| i.active) {
            items.push(ModelChoice {
                provider: active_provider.map(str::to_string),
                id: active_model.to_string(),
                name: active_model.to_string(),
                active: true,
            });
        }
        items.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| a.provider.cmp(&b.provider))
        });
        let filtered = (0..items.len()).collect();
        Self {
            items,
            filtered,
            selected: 0,
            query: String::new(),
        }
    }

    pub fn selected_choice(&self) -> Option<&ModelChoice> {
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
        if !self.filtered.is_empty() {
            self.selected = (self.selected + 1) % self.filtered.len();
        }
    }

    pub fn prev(&mut self) {
        if !self.filtered.is_empty() {
            self.selected = (self.selected + self.filtered.len() - 1) % self.filtered.len();
        }
    }

    fn refilter(&mut self) {
        let query = self.query.trim();
        let mut scored: Vec<(i32, usize)> = self
            .items
            .iter()
            .enumerate()
            .filter_map(|(i, item)| {
                let text = format!(
                    "{} {} {}",
                    item.provider.as_deref().unwrap_or("direct"),
                    item.name,
                    item.id
                );
                completion::fuzzy_score(&text, query).map(|score| (score, i))
            })
            .collect();
        scored.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| self.items[b.1].active.cmp(&self.items[a.1].active))
                .then_with(|| a.1.cmp(&b.1))
        });
        self.filtered = scored.into_iter().map(|(_, i)| i).collect();
        self.selected = 0;
    }
}

pub fn render(frame: &mut Frame, area: Rect, state: &ModelPickerState) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER))
        .title(Span::styled(" Model ", theme::ACCENT_BOLD));
    let inner = block.inner(area);
    block.render(area, frame.buffer_mut());

    let mut lines = vec![Line::from(vec![
        Span::styled("⌕ ", Style::new().fg(theme::ACCENT)),
        if state.query.is_empty() {
            Span::styled("type to filter", theme::DIM_ITALIC)
        } else {
            Span::raw(state.query.clone())
        },
    ])];

    let rows = inner.height.saturating_sub(2) as usize;
    let visible = state.filtered.len().min(rows);
    let first = state
        .selected
        .saturating_sub(visible.saturating_sub(1))
        .min(state.filtered.len().saturating_sub(visible));
    let row_width = inner.width as usize;
    let (name_width, provider_width) = match row_width {
        72.. => (24, 14),
        48.. => (18, 10),
        40.. => (10, 10),
        _ => (10, 8),
    };
    let id_width = row_width.saturating_sub(4 + name_width + provider_width);

    for (row, item_index) in state.filtered.iter().enumerate().skip(first).take(visible) {
        let item = &state.items[*item_index];
        let selected = row == state.selected;
        let provider = item.provider.as_deref().unwrap_or("direct");
        let marker = if selected { "▸" } else { " " };
        let active = if item.active { "●" } else { " " };
        let base = if selected {
            theme::ACCENT_BOLD
        } else {
            Style::new()
        };
        lines.push(Line::from(vec![
            Span::styled(format!("{marker} {active} "), base),
            Span::styled(
                pad_right(&clip(&item.name, name_width.saturating_sub(1)), name_width),
                base,
            ),
            Span::styled(
                pad_right(
                    &clip(provider, provider_width.saturating_sub(1)),
                    provider_width,
                ),
                base.fg(theme::DIM),
            ),
            Span::styled(clip(&item.id, id_width), base.fg(theme::DIM)),
        ]));
    }
    if state.filtered.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no matching configured models",
            theme::DIM_ITALIC,
        )));
    }
    lines.push(Line::from(Span::styled(
        "↑/↓ navigate · enter select · type to filter · esc close",
        Style::new().fg(theme::DIM),
    )));
    Paragraph::new(lines).render(inner, frame.buffer_mut());
    if inner.width > 2 && inner.height > 0 {
        let cursor_x = inner
            .x
            .saturating_add(2)
            .saturating_add(state.query.as_str().width() as u16)
            .min(inner.right().saturating_sub(1));
        frame.set_cursor_position(Position::new(cursor_x, inner.y));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picker_loads_orders_filters_and_wraps() {
        let dir = crate::test_temp_dir("openmax-model-picker");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("providers.json"),
            r#"{"providers":{"beta":{"base_url":"http://b/v1","models":[{"id":"org/m/2","name":"Model Two"},{"id":"shared"}]},"alpha":{"base_url":"http://a/v1","models":[{"id":"one","name":"Model One"},{"id":"shared"}]}}}"#,
        )
        .unwrap();
        providers::invalidate_providers_cache();

        let state = ModelPickerState::load(&dir, Some(" beta "), " org/m/2 ", false);
        assert!(state.items[0].active && state.items[0].provider.as_deref() == Some("beta") && state.items[0].id == "org/m/2");
        let unlisted = ModelPickerState::load(&dir, Some(" alpha "), "custom/unlisted", false);
        assert!(unlisted.items[0].active && unlisted.items[0].id == "custom/unlisted");
        let direct = ModelPickerState::load(&dir, Some("  "), "direct/current", true);
        assert!(direct.selected_choice().unwrap().provider.is_none());
        let shared: Vec<_> = direct.items.iter().filter(|i| i.id == "shared").map(|i| i.provider.as_deref().unwrap()).collect();
        assert_eq!(shared, vec!["alpha", "beta"]);

        let mut st = ModelPickerState::load(&dir, Some("alpha"), "one", false);
        assert_eq!(st.items.len(), 4);
        st.prev();
        assert_eq!(st.selected, 3);
        st.next();
        assert_eq!(st.selected, 0);
        for c in "two".chars() { st.push(c); }
        assert_eq!(st.selected_choice().unwrap().name, "Model Two");
        let _ = std::fs::remove_dir_all(dir);
    }
}
