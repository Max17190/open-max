use std::time::Duration;

use open_max_core::{text::one_line, util::plural};
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::text::{clip_inline, strip_escapes};
use crate::theme;

pub fn tool_block(
    name: &str,
    summary: &str,
    ok: bool,
    output: &str,
    diff: Option<&DiffText>,
) -> Vec<Line<'static>> {
    tool_block_timed(name, summary, ok, output, diff, None)
}
pub fn tool_block_timed(
    name: &str,
    summary: &str,
    ok: bool,
    output: &str,
    diff: Option<&DiffText>,
    dur: Option<Duration>,
) -> Vec<Line<'static>> {
    let fg = |c| Style::new().fg(c);
    let dim = fg(theme::DIM);
    let (g, gc) = [("✗ ", theme::ERR), ("✓ ", theme::OK)][usize::from(ok)];
    let mut h = vec![
        Span::styled(g, fg(gc)),
        Span::styled(human_name(name), theme::ACCENT_BOLD),
    ];
    if let Some(d) = diff {
        let p = format!(" {}", clip_inline(&d.path, 90));
        let (a, r) = (format!("  +{}", d.added), format!(" −{}", d.removed));
        h.extend([
            Span::styled(p, dim),
            Span::styled(a, fg(theme::OK)),
            Span::styled(r, fg(theme::ERR)),
        ]);
    } else {
        h.push(Span::styled(format!(" {}", clip_inline(summary, 90)), dim));
    }
    // A call that took no time a person would notice shows none.
    if let Some(d) = dur.filter(|d| *d >= SHOWN_FROM) {
        let el = if d.as_secs() > 0 {
            format!("  {:.1}s", d.as_secs_f64())
        } else {
            format!("  {}ms", d.as_millis())
        };
        h.push(Span::styled(el, dim));
    }
    let mut out = vec![Line::from(h)];
    if !ok {
        if let Some(r) = output
            .lines()
            .map(strip_escapes)
            .find(|l| !l.trim().is_empty())
        {
            let err = format!("  {}", clip_inline(reader_words(&r), 110));
            out.push(Line::from(Span::styled(err, fg(theme::ERR))));
        }
    }
    out
}
/// The shortest time a finished call shows beside its name.
const SHOWN_FROM: Duration = Duration::from_millis(100);
/// What the row says to the person reading it, where the call's result is a sentence written
/// for the model about what that person did. A saved session holds a failed call's result after
/// `Error: `, so the sentence is known in that form too.
pub(crate) fn reader_words(result: &str) -> &str {
    use open_max_core::agent::{APPROVAL_TIMEOUT_MESSAGE, DECLINED_MESSAGE, USER_CANCELLED};
    match result.strip_prefix("Error: ").unwrap_or(result) {
        DECLINED_MESSAGE => "declined",
        APPROVAL_TIMEOUT_MESSAGE => "approval timed out",
        USER_CANCELLED => "cancelled",
        _ => result,
    }
}
pub fn running_line(name: &str, summary: &str) -> Line<'static> {
    let fg = |c| Style::new().fg(c);
    let s = format!(" {}", clip_inline(summary, 90));
    Line::from(vec![
        Span::styled("⚙ ", fg(theme::WARN)),
        Span::styled(human_name(name), fg(theme::ACCENT)),
        Span::styled(s, fg(theme::DIM)),
    ])
}
pub fn progress_line(line: &str, lines: u64, width: usize) -> Line<'static> {
    let (s, clean) = (
        plural(lines as usize, "", "s"),
        one_line(&strip_escapes(line)),
    );
    let t = clean.trim();
    let tail = if t.is_empty() {
        String::new()
    } else {
        format!(" · {t}")
    };
    let shown = format!(
        "  └ {}",
        clip_inline(&format!("{lines} line{s}{tail}"), width.saturating_sub(4))
    );
    Line::from(Span::styled(shown, Style::new().fg(theme::DIM)))
}
pub fn human_name(name: &str) -> String {
    match name {
        "read_file" => "Read".into(),
        "write_file" => "Write".into(),
        "edit_file" => "Edit".into(),
        "list_dir" => "List".into(),
        "grep" => "Search".into(),
        "glob" => "Find".into(),
        "bash" => "Shell".into(),
        _ => {
            let mut s = name.replace('_', " ");
            if let Some(i) = s.get_mut(0..1) {
                i.make_ascii_uppercase();
            }
            s
        }
    }
}
pub struct DiffText {
    pub path: String,
    pub diff: String,
    pub added: usize,
    pub removed: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_block_bounds_output_and_strips_ansi() {
        let plain = |lines: &[Line<'static>]| {
            lines
                .iter()
                .map(|l| {
                    l.spans
                        .iter()
                        .map(|s| s.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let ok = tool_block_timed(
            "read_file",
            "src/main.rs",
            true,
            "one\ntwo",
            None,
            Some(Duration::from_millis(42)),
        );
        assert_eq!(ok.len(), 1);
        // A time under a tenth of a second is not shown; one a person would notice is.
        assert!(!plain(&ok).contains("ms") && !plain(&ok).contains("one"));
        let timed = |ms| plain(&tool_block_timed("bash", "make", true, "", None, Some(Duration::from_millis(ms))));
        assert!(timed(99).ends_with("make") && timed(100).ends_with("make  100ms") && timed(1_250).ends_with("make  1.2s"));
        // A result written for the model about what the person did is said to the person in a word.
        let declined = tool_block("bash", "make", false, open_max_core::agent::DECLINED_MESSAGE, None);
        assert_eq!(plain(&declined[1..]), "  declined");
        let fail = tool_block_timed(
            "bash",
            "cargo build",
            false,
            "\u{1b}[0m\n\u{1b}[1;31merror\u{1b}[0m: linking failed\nmore",
            None,
            None,
        );
        assert_eq!(
            (fail.len(), plain(&fail[1..]).as_str()),
            (2, "  error: linking failed")
        );
    }
}
