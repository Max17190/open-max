//! Single-line UTF-8 text editor and generic filtered-list picker for TUI overlays.
use std::ops::Range;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LineEdit {
    pub text: String,
    pub cursor: usize,
    pub max_bytes: Option<usize>,
}
impl LineEdit {
    pub fn set(&mut self, text: impl Into<String>) {
        self.text = text.into();
        self.cursor = self.text.len();
    }
    pub fn insert_str(&mut self, s: &str) -> bool {
        let ok = self.text.len().saturating_add(s.len()) <= self.max_bytes.unwrap_or(usize::MAX);
        if ok {
            self.text.insert_str(self.cursor, s);
            self.cursor += s.len();
        }
        ok
    }
    pub fn push_char(&mut self, c: char) -> bool {
        self.insert_str(c.encode_utf8(&mut [0u8; 4]))
    }
    pub fn backspace(&mut self) -> bool {
        self.remove_range(self.step(self.cursor, -1), self.cursor)
    }
    pub fn delete(&mut self) -> bool {
        self.remove_range(self.cursor, self.step(self.cursor, 1))
    }
    pub fn delete_word_back(&mut self) -> bool {
        let k = self.text[..self.cursor].trim_end();
        let at = k.rfind(char::is_whitespace).map_or(0, |i| self.step(i, 1));
        self.remove_range(at, self.cursor)
    }
    pub fn move_left(&mut self) {
        self.cursor = self.step(self.cursor, -1);
    }
    pub fn move_right(&mut self) {
        self.cursor = self.step(self.cursor, 1);
    }
    fn remove_range(&mut self, lo: usize, hi: usize) -> bool {
        let ok = lo < hi;
        if ok {
            self.text.drain(lo..hi);
            self.cursor = lo;
        }
        ok
    }
    fn step(&self, pos: usize, d: isize) -> usize {
        let mut i = pos.saturating_add_signed(d).min(self.text.len());
        while !self.text.is_char_boundary(i) {
            i = i.saturating_add_signed(d);
        }
        i
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FilterPicker<T> {
    pub items: Vec<T>,
    pub query: LineEdit,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub scroll: usize,
    pub wrap: bool,
}
impl<T> FilterPicker<T> {
    pub fn new(items: Vec<T>) -> Self {
        let filtered = (0..items.len()).collect();
        Self {
            items,
            query: LineEdit::default(),
            filtered,
            selected: 0,
            scroll: 0,
            wrap: false,
        }
    }
    pub fn selected_item(&self) -> Option<&T> {
        self.filtered.get(self.selected).map(|&i| &self.items[i])
    }
    pub fn move_up(&mut self) {
        self.shift(false);
    }
    pub fn move_down(&mut self) {
        self.shift(true);
    }
    fn shift(&mut self, down: bool) {
        let n = self.filtered.len();
        self.selected = match (n, self.wrap, down) {
            (0, _, _) => 0,
            (_, true, true) => (self.selected + 1) % n,
            (_, true, false) => (self.selected + n - 1) % n,
            (_, false, true) => (self.selected + 1).min(n - 1),
            (_, false, false) => self.selected.saturating_sub(1),
        };
    }
    pub fn page_up(&mut self, step: usize) {
        self.selected = self.selected.saturating_sub(step);
    }
    pub fn page_down(&mut self, step: usize) {
        let last = self.filtered.len().saturating_sub(1);
        self.selected = self.selected.saturating_add(step).min(last);
    }
    pub fn push_char(&mut self, c: char) -> bool {
        self.query.push_char(c)
    }
    pub fn backspace(&mut self) -> bool {
        self.query.backspace()
    }
    pub fn refilter_by<K: Ord>(&mut self, mut score: impl FnMut(&T, &str) -> Option<K>) {
        let q = self.query.text.trim();
        let f = |(i, x)| score(x, q).map(|k| (k, i));
        let mut s: Vec<_> = self.items.iter().enumerate().filter_map(f).collect();
        s.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        self.filtered = s.into_iter().map(|(_, i)| i).collect();
        (self.selected, self.scroll) = (0, 0);
    }
    pub fn visible_window(&self, height: usize) -> Range<usize> {
        let (n, vis) = (self.filtered.len(), self.filtered.len().min(height));
        if vis == 0 {
            return 0..0;
        }
        let s = self.selected.min(n - 1);
        let (lo, hi) = ((s + 1).saturating_sub(vis), s.min(n - vis));
        let start = self.scroll.clamp(lo, hi);
        start..start + vis
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_edit_utf8_editing() {
        let mut ed = LineEdit {
            max_bytes: Some(16),
            ..LineEdit::default()
        };
        assert!(ed.text.is_empty());
        assert!(!ed.backspace() && !ed.delete());
        assert!(ed.insert_str("café 🦀"));
        assert_eq!((ed.text.as_str(), ed.cursor), ("café 🦀", "café 🦀".len()));

        ed.move_left();
        assert_eq!(ed.cursor, "café ".len());
        assert!(ed.push_char('!'));
        assert_eq!(ed.text, "café !🦀");
        ed.move_right();
        assert!(ed.backspace());
        assert_eq!(ed.text, "café !");
        ed.cursor = 0;
        assert!(ed.delete());
        assert_eq!(ed.text, "afé !");
        ed.cursor = ed.text.len();
        assert!(ed.delete_word_back());
        assert_eq!(ed.text, "afé ");
        assert!(ed.delete_word_back());
        assert_eq!(ed.text, "");
        ed.set("abc");
        assert_eq!((ed.text.as_str(), ed.cursor), ("abc", 3));
        ed.set("");
        assert_eq!((ed.text.as_str(), ed.cursor), ("", 0));

        assert!(ed.insert_str("12345678901234"));
        assert!(!ed.push_char('🦀'));
    }

    #[test]
    fn filter_picker_navigation_filtering_and_window() {
        let items: Vec<String> = (0..12).map(|i| format!("item-{i:02}")).collect();
        let mut p = FilterPicker::new(items);
        assert_eq!(p.filtered.len(), 12);
        assert_eq!(p.selected_item().map(String::as_str), Some("item-00"));

        p.move_up();
        assert_eq!(p.selected, 0);
        p.page_down(5);
        assert_eq!(p.selected, 5);
        assert_eq!(p.visible_window(4), 2..6);
        p.scroll = p.visible_window(4).start;
        p.move_up();
        assert_eq!((p.selected, p.visible_window(4)), (4, 2..6));
        p.page_up(10);
        assert_eq!((p.selected, p.visible_window(4)), (0, 0..4));
        p.page_down(100);
        assert_eq!(p.selected, 11);
        p.move_down();
        assert_eq!(p.selected, 11);

        let mut w = FilterPicker::new(vec!["a", "b", "c"]);
        w.wrap = true;
        w.move_up();
        assert_eq!(w.selected, 2);
        w.move_down();
        assert_eq!(w.selected, 0);

        p.push_char('1');
        p.refilter_by(|item, q| item.contains(q).then_some(i32::from(item.ends_with(q))));
        assert_eq!(p.filtered, vec![1, 11, 10]);
        assert_eq!(p.selected_item().map(String::as_str), Some("item-01"));
        assert!(p.backspace());
        p.refilter_by(|_, _| Some(0i32));
        assert_eq!(p.filtered.len(), 12);

        let mut empty: FilterPicker<&str> = FilterPicker::new(Vec::new());
        empty.wrap = true;
        empty.move_up();
        empty.move_down();
        empty.page_down(5);
        assert_eq!(
            (empty.visible_window(5), empty.selected_item()),
            (0..0, None)
        );
    }
}
