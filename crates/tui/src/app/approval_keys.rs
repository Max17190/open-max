//! Which keys answer the approval card.
//!
//! While a card waits, a sentence typed ahead of it must not answer it with
//! its first matching letter. The rule: a letter answers the card only when
//! a frame has shown the card for [`SETTLE`] and no letter arrived in the
//! [`SETTLE`] before it, and is not the terminal repeating a held key. Every
//! other letter goes to the draft, so nothing typed is lost. Widening the
//! project to auto is a step of its own, held to the same rule and confirmed
//! with another key than the one that opened it, so a held key cannot take
//! both steps: `a`, then `y`. Keys that are not letters,
//! such as Esc, answer at once; a click answers a card that has settled when
//! it is not part of a double click.

use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;

/// How long a card is on screen, and how long after the last letter, before
/// a letter answers it.
pub(super) const SETTLE: Duration = Duration::from_millis(300);

/// What the card is asking.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Step {
    /// Allow once, auto for the project, or deny.
    #[default]
    Choose,
    /// Whether to save auto for the project.
    ConfirmAuto,
}

/// What a key or a click on the card does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Answer {
    AllowOnce,
    /// Ask to confirm auto for the project.
    AskAuto,
    /// Save auto for the project and allow this call.
    ConfirmAuto,
    /// Leave the confirmation for the card's choices.
    Back,
    Deny,
}

impl Answer {
    /// Whether it allows the call, now or one step on.
    pub(super) fn affirmative(self) -> bool {
        matches!(self, Answer::AllowOnce | Answer::AskAuto | Answer::ConfirmAuto)
    }
}

/// When the card was shown and when the latest letter arrived.
#[derive(Debug, Default)]
pub(super) struct ApprovalKeys {
    shown: Option<Instant>,
    last_letter: Option<Instant>,
    step: Step,
}

impl ApprovalKeys {
    pub(super) fn step(&self) -> Step {
        self.step
    }

    /// Put `step` up. No key answers it until a frame has shown it.
    pub(super) fn show(&mut self, step: Step) {
        self.step = step;
        self.shown = None;
    }

    /// A frame showed the card at `now`; the first one counts.
    pub(super) fn drawn(&mut self, now: Instant) {
        self.shown.get_or_insert(now);
    }

    /// Whether the card has been on screen for [`SETTLE`].
    pub(super) fn settled(&self, now: Instant) -> bool {
        self.shown.is_some_and(|at| now.saturating_duration_since(at) >= SETTLE)
    }

    /// Record a letter arriving at `now`, wherever it goes, and say whether
    /// it may answer the card: only after a pause, on a settled card.
    pub(super) fn letter(&mut self, now: Instant) -> bool {
        let paused = self.last_letter.is_none_or(|at| now.saturating_duration_since(at) >= SETTLE);
        self.last_letter = Some(now);
        paused && self.settled(now)
    }

    /// Put the card on screen for the settle time already, with no letter
    /// since, as a person looking at it before they answer.
    #[cfg(test)]
    pub(super) fn settle(&mut self) {
        self.shown = Some(Instant::now() - 2 * SETTLE);
        self.last_letter = None;
    }
}

/// Whether the key types a character into the draft.
pub(super) fn is_letter(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Char(_)) && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Whether the key edits the draft within its line, as a correction to text
/// typed ahead of the card does: those go to the draft too.
pub(super) fn edits_draft(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Backspace | KeyCode::Delete | KeyCode::Left | KeyCode::Right | KeyCode::Home | KeyCode::End)
        && !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// The answer `key` gives at `step`, if any.
pub(super) fn key_answer(step: Step, key: &KeyEvent) -> Option<Answer> {
    let KeyCode::Char(c) = key.code else {
        return match (step, key.code) {
            (Step::Choose, KeyCode::Esc) => Some(Answer::Deny),
            (Step::ConfirmAuto, KeyCode::Esc) => Some(Answer::Back),
            _ => None,
        };
    };
    if !is_letter(key) {
        return None;
    }
    match (step, c.to_ascii_lowercase()) {
        (Step::Choose, 'y') => Some(Answer::AllowOnce),
        (Step::Choose, 'a') => Some(Answer::AskAuto),
        (Step::Choose, 'n') => Some(Answer::Deny),
        (Step::ConfirmAuto, 'y') => Some(Answer::ConfirmAuto),
        _ => None,
    }
}

/// The choice line's labels at `step`, in the order of its click targets.
fn labels(step: Step) -> &'static [&'static str] {
    match step {
        Step::Choose => &["[y] Allow once", " [a] Auto for project…", " [n] Deny"],
        Step::ConfirmAuto => &["[y] Yes, auto for project", " [esc] Back"],
    }
}

/// The answer a click on the `index`th label gives at `step`.
pub(super) fn click_answer(step: Step, index: usize) -> Option<Answer> {
    match (step, index) {
        (Step::Choose, 0) => Some(Answer::AllowOnce),
        (Step::Choose, 1) => Some(Answer::AskAuto),
        (Step::Choose, 2) => Some(Answer::Deny),
        (Step::ConfirmAuto, 0) => Some(Answer::ConfirmAuto),
        (Step::ConfirmAuto, 1) => Some(Answer::Back),
        _ => None,
    }
}

/// The line above the choices: what typing does, or what auto means.
pub(super) fn hint_line(step: Step, width: usize) -> Line<'static> {
    let text = match step {
        Step::Choose => "typing goes to the draft; pause before a key answers",
        Step::ConfirmAuto => "auto is saved for this project: no call asks again",
    };
    Line::from(Span::styled(crate::ui::text::clip(text, width), Style::default().fg(theme::DIM)))
}

/// The status line's hint while the card is up.
pub(super) fn status_hint(step: Step) -> &'static str {
    match step {
        Step::Choose => "y allow once · a then y: auto for project · n deny",
        Step::ConfirmAuto => "y confirm auto for project · esc back",
    }
}

/// The card's last line: the choices, the first one bold.
pub(super) fn choice_line(step: Step) -> Line<'static> {
    let spans = labels(step).iter().enumerate().map(|(index, label)| {
        let style = if index == 0 { theme::WARN_BOLD } else { Style::default().fg(theme::DIM) };
        Span::styled(*label, style)
    });
    Line::from(spans.collect::<Vec<_>>())
}

/// Where each label of the choice line drawn on `row` sits, clipped to it.
pub(super) fn hit_regions(step: Step, row: Rect) -> [Option<Rect>; 3] {
    let mut hits = [None; 3];
    if row.height == 0 {
        return hits;
    }
    let mut x = row.x;
    for (index, label) in labels(step).iter().enumerate() {
        let width = label.chars().count().min(row.right().saturating_sub(x) as usize);
        if width > 0 {
            hits[index] = Some(Rect { x, y: row.y, width: width as u16, height: 1 });
        }
        x = x.saturating_add(width as u16);
    }
    hits
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The rule on its own clock: a letter answers only on a card shown for
    /// the settle time, after a pause of as long since the last letter.
    #[test]
    fn a_letter_answers_only_after_the_card_settles_and_a_pause() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut keys = ApprovalKeys::default();
        keys.show(Step::Choose);
        assert!(!keys.letter(at(1_000)), "no frame has shown the card");
        keys.drawn(at(1_000));
        assert!(!keys.letter(at(1_200)), "a letter 200 ms after the last is typing");
        assert!(keys.letter(at(1_600)), "a letter after a pause on a settled card answers");
        keys.show(Step::Choose);
        keys.drawn(at(2_000));
        assert!(!keys.letter(at(2_100)), "a card up for 100 ms has not settled");
        keys.drawn(at(2_400));
        assert!(keys.letter(at(2_500)), "the first frame counts, not the latest");
        keys.show(Step::ConfirmAuto);
        keys.drawn(at(2_510));
        assert!(!keys.letter(at(2_700)), "the confirmation needs its own pause after the letter before");
        assert!(keys.letter(at(3_100)), "a pause on the settled confirmation answers it");
    }
}
