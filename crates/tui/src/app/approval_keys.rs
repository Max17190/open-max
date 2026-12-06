//! Approval-card key settle guard, two-step auto confirmation, and hit regions.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    layout::Rect,
    text::{Line, Span},
};

use super::{sline, DIM};
use crate::{theme, ui::text::clip};

pub(crate) const SETTLE: Duration = Duration::from_millis(300);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Step {
    #[default]
    Choose,
    ConfirmAuto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    AllowOnce,
    AskAuto,
    ConfirmAuto,
    Back,
    Deny,
}
use Answer::*;

impl Answer {
    pub(crate) fn affirmative(self) -> bool {
        matches!(self, AllowOnce | AskAuto | ConfirmAuto)
    }
}

type Spec = (
    &'static [(&'static str, Answer)],
    &'static str,
    &'static str,
);
const STEPS: [Spec; 2] = [
    (
        &[
            ("[y] Allow once", AllowOnce),
            (" [a] Auto for project…", AskAuto),
            (" [n] Deny", Deny),
        ],
        "typing goes to the draft; pause before a key answers",
        "y allow once · a then y: auto for project · n deny",
    ),
    (
        &[
            ("[y] Yes, auto for project", ConfirmAuto),
            (" [esc] Back", Back),
        ],
        "auto is saved for this project: no call asks again",
        "y confirm auto for project · esc back",
    ),
];

#[derive(Debug, Default)]
pub(crate) struct ApprovalKeys {
    shown: Option<Instant>,
    last_letter: Option<Instant>,
    step: Step,
}
impl ApprovalKeys {
    pub(crate) fn step(&self) -> Step {
        self.step
    }
    pub(crate) fn show(&mut self, step: Step) {
        (self.step, self.shown) = (step, None);
    }
    pub(crate) fn drawn(&mut self, now: Instant) {
        self.shown.get_or_insert(now);
    }
    pub(crate) fn settled(&self, now: Instant) -> bool {
        self.shown
            .is_some_and(|t| now.saturating_duration_since(t) >= SETTLE)
    }
    pub(crate) fn letter(&mut self, now: Instant) -> bool {
        let ok = self
            .last_letter
            .is_none_or(|t| now.saturating_duration_since(t) >= SETTLE);
        self.last_letter = Some(now);
        ok && self.settled(now)
    }
    #[cfg(test)]
    pub(crate) fn settle(&mut self) {
        (self.shown, self.last_letter) = (Some(Instant::now() - 2 * SETTLE), None);
    }
}

fn plain(k: &KeyEvent) -> bool {
    !k.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}
pub(crate) fn is_letter(k: &KeyEvent) -> bool {
    matches!(k.code, KeyCode::Char(_)) && plain(k)
}
pub(crate) fn edits_draft(k: &KeyEvent) -> bool {
    use KeyCode::*;
    matches!(k.code, Backspace | Delete | Left | Right | Home | End) && plain(k)
}
pub(crate) fn key_answer(step: Step, key: &KeyEvent) -> Option<Answer> {
    let ch = match key.code {
        KeyCode::Esc => '\x1b',
        KeyCode::Char(c) if is_letter(key) => c.to_ascii_lowercase(),
        _ => return None,
    };
    match (step, ch) {
        (Step::Choose, 'y') => Some(AllowOnce),
        (Step::Choose, 'a') => Some(AskAuto),
        (Step::Choose, 'n' | '\x1b') => Some(Deny),
        (Step::ConfirmAuto, 'y') => Some(ConfirmAuto),
        (Step::ConfirmAuto, '\x1b') => Some(Back),
        _ => None,
    }
}
pub(super) fn click_answer(step: Step, i: usize) -> Option<Answer> {
    STEPS[step as usize].0.get(i).map(|&(_, a)| a)
}
pub(super) fn hint_line(step: Step, w: usize) -> Line<'static> {
    sline(clip(STEPS[step as usize].1, w), DIM)
}
pub(super) fn status_hint(step: Step) -> &'static str {
    STEPS[step as usize].2
}
pub(super) fn choice_line(step: Step) -> Line<'static> {
    let st = [theme::WARN_BOLD, DIM];
    let it = STEPS[step as usize].0.iter().enumerate();
    Line::from(
        it.map(|(i, &(l, _))| Span::styled(l, st[usize::from(i > 0)]))
            .collect::<Vec<_>>(),
    )
}
pub(super) fn hit_regions(step: Step, row: Rect) -> [Option<Rect>; 3] {
    let mut hits = [None; 3];
    if row.height == 0 {
        return hits;
    }
    let mut x = row.x;
    for (i, &(label, _)) in STEPS[step as usize].0.iter().enumerate() {
        let rem = row.right().saturating_sub(x) as usize;
        let w = label.chars().count().min(rem);
        if w > 0 {
            hits[i] = Some(Rect::new(x, row.y, w as u16, 1));
        }
        x = x.saturating_add(w as u16);
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_letter_answers_only_after_the_card_settles_and_a_pause() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut keys = ApprovalKeys::default();
        keys.show(Step::Choose);
        assert!(!keys.letter(at(1_000)));
        keys.drawn(at(1_000));
        assert!(!keys.letter(at(1_200)));
        assert!(keys.letter(at(1_600)));
        keys.show(Step::Choose);
        keys.drawn(at(2_000));
        assert!(!keys.letter(at(2_100)));
        keys.drawn(at(2_400));
        assert!(keys.letter(at(2_500)));
        keys.show(Step::ConfirmAuto);
        keys.drawn(at(2_510));
        assert!(!keys.letter(at(2_700)));
        assert!(keys.letter(at(3_100)));
    }
}
