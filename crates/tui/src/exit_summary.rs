//! What an interactive session leaves on the shell once it ends. The session
//! runs on the alternate screen, so its conversation goes with it; when the
//! session was saved, the shell keeps the last answer as plain text (the
//! text `/export` writes for it, bounded), a count of the files the edit and
//! write tools changed, and the command that resumes the session. A session
//! that saved nothing leaves nothing.

use unicode_segmentation::UnicodeSegmentation;

use crate::ui::diff;
use crate::ui::text::{cell_width, strip_escapes, TAB_WIDTH};
use crate::ui::transcript::Transcript;

/// The terminal rows the last answer may fill on the shell.
const ANSWER_ROWS: usize = 20;

/// The lines printed once the session has ended, in two parts: `head`
/// before the report of processes left running, `resume` after it, so the
/// command that resumes the session is the last line on the shell.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ExitSummary {
    pub head: Vec<String>,
    pub resume: Option<String>,
}

impl ExitSummary {
    /// The summary of the session `saved` names, the session with history
    /// on disk, or nothing when no session was saved. `columns` is the
    /// shell's width, which bounds the answer in rows.
    pub(crate) fn of(saved: Option<&str>, transcript: &Transcript, compacted: bool, columns: u16) -> Self {
        let Some(id) = saved else { return Self::default() };
        let mut head = Vec::new();
        if let Some(text) = transcript.last_assistant_text() {
            head.extend(answer(&text, usize::from(columns.max(1)), ANSWER_ROWS));
        }
        head.extend(diff::exit_line(transcript.file_changes(), compacted).map(|line| format!("openmax: {line}")));
        Self { head, resume: Some(format!("openmax: resume this session: {} --session {id}", program())) }
    }
}

/// The answer as lines for the shell: a header, then as many of the text's
/// lines as fit in `rows` rows `columns` wide, each with its escape
/// sequences and control characters taken out, then how many lines were
/// left out and where the rest is. Nothing for an answer with no text.
fn answer(text: &str, columns: usize, rows: usize) -> Vec<String> {
    let lines: Vec<String> = text.lines().map(plain).collect();
    let start = lines.iter().position(|l| !l.trim().is_empty()).unwrap_or(lines.len());
    let end = lines.iter().rposition(|l| !l.trim().is_empty()).map_or(start, |i| i + 1);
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
            // Its head fills the rows left; the line still counts as not shown.
            if left > 0 {
                out.push(fit(line, columns, left));
            }
            break;
        }
        out.push(line.clone());
        left -= need;
        whole += 1;
    }
    let more = lines.len() - whole;
    if more > 0 {
        let noun = if more == 1 { "line" } else { "lines" };
        out.push(format!("openmax: {more} more {noun} of it not shown; /export in the resumed session writes it all"));
    }
    out
}

/// One line of the answer as the shell should show it: no escape sequence,
/// tabs as the transcript draws them, and no other control character.
fn plain(line: &str) -> String {
    let line = strip_escapes(line).replace('\t', &" ".repeat(TAB_WIDTH));
    line.chars().filter(|c| !c.is_control()).collect()
}

/// The terminal rows `line` takes `columns` wide, wrapped a grapheme at a
/// time as a terminal wraps it: a grapheme wider than the room left on a row
/// starts the next one. At least one row, an empty line's.
fn rows_of(line: &str, columns: usize) -> usize {
    wrap(line, columns, usize::MAX).0
}

/// The head of `line` that fits in `rows` rows `columns` wide.
fn fit(line: &str, columns: usize, rows: usize) -> String {
    line[..wrap(line, columns, rows).1].to_string()
}

/// Wraps `line` at `columns` until it would need more than `rows` rows: the
/// rows it took and the byte length of what fit in them.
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

/// The program as the shell ran it, so the resume command runs the same
/// binary: its name when it came from the path, its path otherwise, quoted
/// where the shell would split or expand it.
fn program() -> String {
    let Some(arg0) = std::env::args_os().next().and_then(|a| a.into_string().ok()).filter(|a| !a.is_empty()) else {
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
        let text = format!("\n{}\n\n", (1..=30).map(|i| format!("line {i}")).collect::<Vec<_>>().join("\n"));
        let out = answer(&text, 80, 20);
        assert_eq!(out[0], "openmax: the last answer:");
        assert_eq!(out[1], "line 1");
        assert_eq!(out[20], "line 20");
        assert_eq!(out[21], "openmax: 10 more lines of it not shown; /export in the resumed session writes it all");
        assert_eq!(out.len(), 22);

        // A line wider than the rows left is cut to them, and counted as not shown.
        let wide = format!("short\n{}\nlast", "x".repeat(200));
        let out = answer(&wide, 60, 3);
        assert_eq!(out[1], "short");
        assert_eq!(out[2], "x".repeat(120));
        assert_eq!(out[3], "openmax: 2 more lines of it not shown; /export in the resumed session writes it all");

        // Rows are counted as the terminal wraps: two-cell characters fill
        // a 61-column row with 30 of them, so 610 of them need 21 rows.
        let wide = "\u{4e2d}".repeat(610);
        assert_eq!(rows_of(&wide, 61), 21);
        let out = answer(&wide, 61, 20);
        assert_eq!(out[1].chars().count(), 600);
        assert_eq!(out[2], "openmax: 1 more line of it not shown; /export in the resumed session writes it all");
        assert_eq!(rows_of("", 61), 1);
        assert_eq!(rows_of(&"x".repeat(61), 61), 1);
        assert_eq!(rows_of(&"x".repeat(62), 61), 2);

        // Escape sequences and control characters never reach the shell.
        let out = answer("\u{1b}[31mred\u{1b}[0m\u{7}\tend", 80, 20);
        assert_eq!(out, vec!["openmax: the last answer:".to_string(), format!("red{}end", " ".repeat(TAB_WIDTH))]);
        assert!(answer("\n  \n", 80, 20).is_empty());
    }
}
