use std::time::Duration;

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
    duration: Option<Duration>,
) -> Vec<Line<'static>> {
    let dim = Style::new().fg(theme::DIM);
    let (glyph, glyph_style) = if ok {
        ("✓", Style::new().fg(theme::OK))
    } else {
        ("✗", Style::new().fg(theme::ERR))
    };
    let mut header = vec![
        Span::styled(glyph, glyph_style),
        Span::raw(" "),
        Span::styled(human_name(name), theme::ACCENT_BOLD),
        Span::raw(" "),
    ];
    match diff {
        Some(d) => header.extend([
            Span::styled(clip_inline(&d.path, 90), dim),
            Span::raw("  "),
            Span::styled(format!("+{}", d.added), Style::new().fg(theme::OK)),
            Span::raw(" "),
            Span::styled(format!("−{}", d.removed), Style::new().fg(theme::ERR)),
        ]),
        None => header.push(Span::styled(clip_inline(summary, 90), dim)),
    }
    if let Some(d) = duration {
        let elapsed = if d.as_secs() > 0 {
            format!("{:.1}s", d.as_secs_f64())
        } else {
            format!("{}ms", d.as_millis())
        };
        header.extend([Span::raw("  "), Span::styled(elapsed, dim)]);
    }
    let mut lines = vec![Line::from(header)];
    if !ok {
        if let Some(reason) = output
            .lines()
            .map(strip_escapes)
            .find(|l| !l.trim().is_empty())
        {
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(clip_inline(&reason, 110), Style::new().fg(theme::ERR)),
            ]));
        }
    }
    lines
}

pub fn running_line(name: &str, summary: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled("⚙ ", Style::new().fg(theme::WARN)),
        Span::styled(human_name(name), Style::new().fg(theme::ACCENT)),
        Span::raw(" "),
        Span::styled(clip_inline(summary, 90), Style::new().fg(theme::DIM)),
    ])
}

pub fn progress_line(line: &str, lines: u64, width: usize) -> Line<'static> {
    let s = if lines == 1 { "" } else { "s" };
    let clean: String = strip_escapes(line)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let text = if clean.trim().is_empty() {
        format!("{lines} line{s}")
    } else {
        format!("{lines} line{s} · {}", clean.trim())
    };
    Line::from(Span::styled(
        format!("  └ {}", clip_inline(&text, width.saturating_sub(4))),
        Style::new().fg(theme::DIM),
    ))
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
        other => {
            let mut label = other.replace('_', " ");
            if let Some(initial) = label.get_mut(0..1) {
                initial.make_ascii_uppercase();
            }
            label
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

    fn plain(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.as_ref())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn successful_tool_is_one_line_with_human_label_and_duration() {
        let lines = tool_block_timed(
            "read_file",
            "src/main.rs",
            true,
            "one\ntwo\nthree\nfour",
            None,
            Some(Duration::from_millis(42)),
        );
        let text = plain(&lines);
        assert!(text.contains("✓ Read"));
        assert!(text.contains("42ms"));
        assert!(!text.contains("one"));
        assert_eq!(lines.len(), 1);
    }

    #[test]
    fn failure_keeps_only_the_first_diagnostic_line() {
        let output = "permission denied\n2\n3\n4\n5\n6\n7";
        let lines = tool_block_timed("bash", "cargo test", false, output, None, None);
        assert_eq!(lines[1].spans[1].style.fg, Some(theme::ERR));
        assert!(plain(&lines).contains("permission denied"));
        assert!(!plain(&lines).contains("\n  2"));
        assert_eq!(lines.len(), 2);
    }

    #[test]
    fn the_diagnostic_line_is_shown_without_escape_sequences() {
        let output = "\u{1b}[0m\n\u{1b}[1;31merror\u{1b}[0m: linking failed\nmore";
        let lines = tool_block_timed("bash", "cargo build", false, output, None, None);
        assert_eq!(lines.len(), 2);
        assert_eq!(plain(&lines[1..]), "  error: linking failed");
    }

    #[test]
    fn edit_summary_and_diff_preview_are_bounded() {
        let diff = (0..20)
            .map(|index| format!("+line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let edit = DiffText {
            path: "src/app.rs".into(),
            diff,
            added: 20,
            removed: 3,
        };
        let lines = tool_block_timed("edit_file", "ignored", true, "", Some(&edit), None);
        let text = plain(&lines);
        assert!(text.contains("src/app.rs"));
        assert!(text.contains("+20"));
        assert!(text.contains("−3"));
        assert_eq!(lines.len(), 1);
    }
}
