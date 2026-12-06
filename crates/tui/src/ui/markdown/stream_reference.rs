// The streaming renderer as it was before the tail read its rows in place and the partial line grew a row at a time,
// kept verbatim as the reference the differential tests hold the current one to.
use ratatui::text::Line;

use super::{push_line, LineState};
use crate::ui::transcript::wrap_lines;

#[derive(Default)]
pub struct OldStreamingMarkdown {
    width: u16,
    text_len: usize,
    committed_bytes: usize,
    state: LineState,
    complete_md: Vec<Line<'static>>,
    complete_wrapped: Vec<Line<'static>>,
    wrapped_md: usize,
    partial_wrapped: Vec<Line<'static>>,
}

impl OldStreamingMarkdown {
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn text_len(&self) -> usize {
        self.text_len
    }

    pub fn update(&mut self, text: &str, width: u16) {
        if text.len() < self.text_len {
            self.clear();
        }
        let width_changed = width != self.width;
        self.width = width;
        let redrawn = self.commit_complete_lines(text);

        if width_changed || redrawn < self.wrapped_md {
            self.complete_wrapped = wrap_lines(&self.complete_md, width);
            self.wrapped_md = self.complete_md.len();
        } else if self.wrapped_md < self.complete_md.len() {
            self.complete_wrapped
                .extend(wrap_lines(&self.complete_md[self.wrapped_md..], width));
            self.wrapped_md = self.complete_md.len();
        }

        self.partial_wrapped.clear();
        let partial = &text[self.committed_bytes..];
        if !partial.is_empty() {
            if let Some(line) = self.state.preview(partial).0 {
                self.partial_wrapped = wrap_lines(&[line], width);
            }
        }
        self.text_len = text.len();
    }

    /// Gives the first line drawn before this call that it drew again: a table's rows, when one widens.
    fn commit_complete_lines(&mut self, text: &str) -> usize {
        let mut redrawn = usize::MAX;
        let Some(last_nl) = text[self.committed_bytes..].rfind('\n') else {
            return redrawn;
        };
        let commit_end = self.committed_bytes + last_nl + 1;
        for raw in text[self.committed_bytes..commit_end].split_inclusive('\n') {
            let line = raw
                .strip_suffix('\n')
                .map_or(raw, |l| l.strip_suffix('\r').unwrap_or(l));
            redrawn = redrawn.min(push_line(line, &mut self.state, &mut self.complete_md));
        }
        self.committed_bytes = commit_end;
        redrawn
    }

    pub fn sync_into(&self, out: &mut Vec<Line<'static>>, stable_complete: usize) -> usize {
        let stable = stable_complete
            .min(self.complete_wrapped.len())
            .min(out.len());
        out.truncate(stable);
        out.reserve(self.complete_wrapped.len() - stable + self.partial_wrapped.len());
        out.extend(self.complete_wrapped[stable..].iter().cloned());
        out.extend(self.partial_wrapped.iter().cloned());
        self.complete_wrapped.len()
    }

    pub fn finish(&mut self, text: &str) -> Vec<Line<'static>> {
        if text.len() < self.text_len {
            self.clear();
        }
        self.commit_complete_lines(text);
        let partial = &text[self.committed_bytes..];
        if !partial.is_empty() {
            push_line(partial, &mut self.state, &mut self.complete_md);
        }
        let finished = std::mem::take(&mut self.complete_md);
        self.clear();
        finished
    }
}
