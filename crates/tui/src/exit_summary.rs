use unicode_segmentation::UnicodeSegmentation;

use crate::ui::diff;
use crate::ui::text::{cell_width, strip_escapes, TAB_WIDTH};
use crate::ui::transcript::Transcript;

const ANSWER_ROWS: usize = 20;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExitSummary {
    pub head: Vec<String>,
    pub resume: Option<String>,
}

impl ExitSummary {
    pub(crate) fn of(
        saved: Option<&str>,
        transcript: &Transcript,
        compacted: bool,
        columns: u16,
    ) -> Self {
        let Some(id) = saved else {
            return Self::default();
        };
        let mut head = Vec::new();
        if let Some(text) = transcript.last_assistant_text() {
            head.extend(answer(&text, usize::from(columns.max(1)), ANSWER_ROWS));
        }
        head.extend(
            diff::exit_line(transcript.file_changes(), compacted)
                .map(|line| format!("openmax: {line}")),
        );
        Self {
            head,
            resume: Some(format!(
                "openmax: resume this session: {} --session {id}",
                program()
            )),
        }
    }
}

fn answer(text: &str, columns: usize, rows: usize) -> Vec<String> {
    let lines: Vec<String> = text.lines().map(plain).collect();
    let start = lines
        .iter()
        .position(|l| !l.trim().is_empty())
        .unwrap_or(lines.len());
    let end = lines
        .iter()
        .rposition(|l| !l.trim().is_empty())
        .map_or(start, |i| i + 1);
    let lines = &lines[start..end];
    if lines.is_empty() {
        return Vec::new();
    }
    let mut out = vec!["openmax: the last answer:".to_string()];
    let mut left = rows;
    let mut whole = 0;
    for line in lines {
        let need = rows_of(line, columns);
        if need > left {
            if left > 0 {
                out.push(line[..wrap(line, columns, left).1].to_string());
            }
            break;
        }
        out.push(line.clone());
        left -= need;
        whole += 1;
    }
    let more = lines.len() - whole;
    if more > 0 {
        let s = if more == 1 { "" } else { "s" };
        out.push(format!(
            "openmax: {more} more line{s} of it not shown; /export in the resumed session writes it all"
        ));
    }
    out
}

fn plain(line: &str) -> String {
    strip_escapes(line)
        .replace('\t', &" ".repeat(TAB_WIDTH))
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

fn rows_of(line: &str, columns: usize) -> usize {
    wrap(line, columns, usize::MAX).0
}

fn wrap(line: &str, columns: usize, rows: usize) -> (usize, usize) {
    let (mut row, mut used, mut end) = (1, 0, 0);
    for (at, g) in line.grapheme_indices(true) {
        let cells = cell_width(g);
        if used + cells > columns && used > 0 {
            if row == rows {
                break;
            }
            row += 1;
            used = 0;
        }
        used += cells;
        end = at + g.len();
    }
    (row, end)
}

fn program() -> String {
    let Some(arg0) = std::env::args_os()
        .next()
        .and_then(|a| a.into_string().ok())
        .filter(|a| !a.is_empty())
    else {
        return "openmax".to_string();
    };
    let safe = |c: char| c.is_ascii_alphanumeric() || "_-./+@%:,=".contains(c);
    if arg0.chars().all(safe) {
        arg0
    } else {
        format!("'{}'", arg0.replace('\'', r"'\''"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_answer_is_cut_at_its_rows_and_points_to_export() {
        let text = format!(
            "\n{}\n\n",
            (1..=30)
                .map(|i| format!("line {i}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        let out = answer(&text, 80, 20);
        assert_eq!(out[0], "openmax: the last answer:");
        assert_eq!(out[1], "line 1");
        assert_eq!(out[20], "line 20");
        assert_eq!(
            out[21],
            "openmax: 10 more lines of it not shown; /export in the resumed session writes it all"
        );
        assert_eq!(out.len(), 22);

        let wide = format!("short\n{}\nlast", "x".repeat(200));
        let out = answer(&wide, 60, 3);
        assert_eq!(out[1], "short");
        assert_eq!(out[2], "x".repeat(120));
        assert_eq!(
            out[3],
            "openmax: 2 more lines of it not shown; /export in the resumed session writes it all"
        );

        let wide = "\u{4e2d}".repeat(610);
        assert_eq!(rows_of(&wide, 61), 21);
        let out = answer(&wide, 61, 20);
        assert_eq!(out[1].chars().count(), 600);
        assert_eq!(
            out[2],
            "openmax: 1 more line of it not shown; /export in the resumed session writes it all"
        );
        assert_eq!(rows_of("", 61), 1);
        assert_eq!(rows_of(&"x".repeat(61), 61), 1);
        assert_eq!(rows_of(&"x".repeat(62), 61), 2);

        let out = answer("\u{1b}[31mred\u{1b}[0m\u{7}\tend", 80, 20);
        assert_eq!(
            out,
            vec![
                "openmax: the last answer:".to_string(),
                format!("red{}end", " ".repeat(TAB_WIDTH))
            ]
        );
        assert!(answer("\n  \n", 80, 20).is_empty());
    }
}
