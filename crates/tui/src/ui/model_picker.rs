use std::ops::{Deref, DerefMut};
use std::path::Path;

use open_max_core::providers;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Widget};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use super::picker::FilterPicker;
use super::text::{clip, pad_right};
use crate::{completion, theme};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ModelChoice {
    pub provider: Option<String>,
    pub id: String,
    pub name: String,
    pub active: bool,
}
pub(crate) struct ModelPickerState {
    inner: FilterPicker<ModelChoice>,
    pub query: String,
}
impl Deref for ModelPickerState {
    type Target = FilterPicker<ModelChoice>;
    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}
impl DerefMut for ModelPickerState {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}
impl ModelPickerState {
    pub fn load(dir: &Path, prov: Option<&str>, model: &str, flat: bool) -> Self {
        let cats = providers::load_providers(dir);
        let (ap, am) = (prov.map(str::trim).filter(|n| !n.is_empty()), model.trim());
        let ok = ap.map_or(flat, |n| cats.contains_key(n));
        let mut items = Vec::new();
        for (p, cfg) in cats {
            for m in cfg.models.into_iter().filter(|m| !m.id.is_empty()) {
                let active = ap == Some(p.as_str()) && m.id == am;
                let name = m.name.unwrap_or_else(|| m.id.clone());
                items.push(ModelChoice {
                    provider: Some(p.clone()),
                    id: m.id,
                    name,
                    active,
                });
            }
        }
        if ok && !am.is_empty() && !items.iter().any(|i| i.active) {
            items.push(ModelChoice {
                provider: ap.map(str::to_string),
                id: am.into(),
                name: am.into(),
                active: true,
            });
        }
        items.sort_by(|a, b| {
            b.active
                .cmp(&a.active)
                .then_with(|| a.provider.cmp(&b.provider))
        });
        let mut inner = FilterPicker::new(items);
        inner.wrap = true;
        Self {
            inner,
            query: String::new(),
        }
    }
    pub fn selected_choice(&self) -> Option<&ModelChoice> {
        self.inner.selected_item()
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
    fn refilter(&mut self) {
        self.inner.query.set(&self.query);
        self.inner.refilter_by(|m, q| {
            let p = m.provider.as_deref().unwrap_or("direct");
            completion::fuzzy_score(&format!("{p} {} {}", m.name, m.id), q).map(|s| (s, m.active))
        });
    }
}
pub(crate) fn render(f: &mut Frame, area: Rect, st: &ModelPickerState) {
    // The box is as tall as its rows: the filter, every model there is, and the keys. It keeps
    // that height while the list is filtered, so it does not jump as a letter is typed.
    let rows = u16::try_from(st.items.len().max(1) + 2).unwrap_or(u16::MAX);
    let area = Rect { height: area.height.min(rows.saturating_add(2)), ..area };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(theme::BORDER))
        .title(Span::styled(" Model ", theme::ACCENT_BOLD));
    let inner = block.inner(area);
    block.render(area, f.buffer_mut());
    let q = if st.query.is_empty() {
        Span::styled("type to filter", theme::DIM_ITALIC)
    } else {
        Span::raw(st.query.clone())
    };
    let mut lines = vec![Line::from(vec![
        Span::styled("⌕ ", Style::new().fg(theme::ACCENT)),
        q,
    ])];
    let w = inner.width as usize;
    let (nw, pw) = match w {
        72.. => (24, 14),
        48.. => (18, 10),
        40.. => (10, 10),
        _ => (10, 8),
    };
    let iw = w.saturating_sub(4 + nw + pw);
    for row in st
        .inner
        .visible_window(inner.height.saturating_sub(2) as usize)
    {
        let m = &st.items[st.filtered[row]];
        let sel = row == st.selected;
        let base = [Style::new(), theme::ACCENT_BOLD][usize::from(sel)];
        let dim = base.fg(theme::DIM);
        let mk = format!(
            "{} {} ",
            [" ", "▸"][usize::from(sel)],
            [" ", "●"][usize::from(m.active)]
        );
        let p = m.provider.as_deref().unwrap_or("direct");
        let nm = pad_right(&clip(&m.name, nw.saturating_sub(1)), nw);
        let pv = pad_right(&clip(p, pw.saturating_sub(1)), pw);
        let s = [
            Span::styled(mk, base),
            Span::styled(nm, base),
            Span::styled(pv, dim),
            Span::styled(clip(&m.id, iw), dim),
        ];
        lines.push(Line::from(s.to_vec()));
    }
    if st.filtered.is_empty() {
        lines.push(Line::from(Span::styled(
            "  no matching configured models",
            theme::DIM_ITALIC,
        )));
    }
    let hint = "↑/↓ navigate · enter select · type to filter · esc close";
    lines.push(Line::from(Span::styled(hint, Style::new().fg(theme::DIM))));
    Paragraph::new(lines).render(inner, f.buffer_mut());
    if inner.width > 2 && inner.height > 0 {
        let x = inner
            .x
            .saturating_add(2)
            .saturating_add(st.query.as_str().width() as u16)
            .min(inner.right().saturating_sub(1));
        f.set_cursor_position(Position::new(x, inner.y));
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
        assert!(
            state.items[0].active
                && state.items[0].provider.as_deref() == Some("beta")
                && state.items[0].id == "org/m/2"
        );
        let unlisted = ModelPickerState::load(&dir, Some(" alpha "), "custom/unlisted", false);
        assert!(unlisted.items[0].active && unlisted.items[0].id == "custom/unlisted");
        let direct = ModelPickerState::load(&dir, Some("  "), "direct/current", true);
        assert!(direct.selected_choice().unwrap().provider.is_none());
        let shared: Vec<_> = direct
            .items
            .iter()
            .filter(|i| i.id == "shared")
            .map(|i| i.provider.as_deref().unwrap())
            .collect();
        assert_eq!(shared, vec!["alpha", "beta"]);

        let mut st = ModelPickerState::load(&dir, Some("alpha"), "one", false);
        assert_eq!(st.items.len(), 4);
        st.prev();
        assert_eq!(st.selected, 3);
        st.next();
        assert_eq!(st.selected, 0);
        for c in "two".chars() {
            st.push(c);
        }
        assert_eq!(st.selected_choice().unwrap().name, "Model Two");
        let _ = std::fs::remove_dir_all(dir);
    }
}
