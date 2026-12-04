use std::collections::HashMap;

use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::text::strip_escapes;
use super::transcript::FileChange;
use crate::theme;

const LIMIT: &str = "edit and write tools only; git diff shows what shell commands changed";
const COMPACTED: &str = "edits from before this session's compaction are not listed";

struct File<'a> {
    path: &'a str,
    added: usize,
    removed: usize,
    upper_bound: bool,
    changes: Vec<(&'a FileChange, Option<&'a str>)>,
}

fn by_file<'a>(
    changes: impl Iterator<Item = (&'a FileChange, Option<&'a str>)>,
) -> (Vec<File<'a>>, Vec<&'a str>) {
    let mut files: Vec<File<'a>> = Vec::new();
    let mut at: HashMap<&'a str, usize> = HashMap::new();
    let mut unchanged: Vec<&'a str> = Vec::new();
    for (change, diff) in changes {
        if change.added == 0 && change.removed == 0 {
            if !unchanged.contains(&change.path.as_str()) {
                unchanged.push(&change.path);
            }
            continue;
        }
        let i = *at.entry(change.path.as_str()).or_insert_with(|| {
            files.push(File {
                path: &change.path,
                added: 0,
                removed: 0,
                upper_bound: false,
                changes: Vec::new(),
            });
            files.len() - 1
        });
        let file = &mut files[i];
        file.added += change.added;
        file.removed += change.removed;
        file.upper_bound |= change.upper_bound;
        file.changes.push((change, diff));
    }
    unchanged.retain(|path| !at.contains_key(path));
    (files, unchanged)
}

fn unchanged_line(unchanged: &[&str], indent: &str) -> Option<Line<'static>> {
    (!unchanged.is_empty()).then(|| {
        dim(format!(
            "{indent}written with no line changed: {}",
            unchanged.join(", ")
        ))
    })
}

fn dim(text: String) -> Line<'static> {
    Line::from(Span::styled(text, Style::new().fg(theme::DIM)))
}

fn totals(files: &[File<'_>]) -> String {
    let (added, removed) = files
        .iter()
        .fold((0, 0), |(a, r), f| (a + f.added, r + f.removed));
    let s = if files.len() == 1 { "" } else { "s" };
    let bound = if files.iter().any(|f| f.upper_bound) {
        "at most "
    } else {
        ""
    };
    format!("{} file{s}, {bound}+{added} −{removed}", files.len())
}

fn none_yet(compacted: bool) -> Vec<Line<'static>> {
    if compacted {
        vec![
            dim(format!("no file changes listed. /diff lists {LIMIT}")),
            dim(COMPACTED.into()),
        ]
    } else {
        vec![dim(format!(
            "no file changes in this session yet. /diff lists {LIMIT}"
        ))]
    }
}

pub fn summary<'a>(
    changes: impl Iterator<Item = (&'a FileChange, Option<&'a str>)>,
    compacted: bool,
) -> Vec<Line<'static>> {
    let (files, unchanged) = by_file(changes);
    if files.is_empty() && unchanged.is_empty() {
        return none_yet(compacted);
    }
    let added_width = files
        .iter()
        .map(|f| f.added.to_string().len())
        .max()
        .unwrap_or(1);
    let removed_width = files
        .iter()
        .map(|f| f.removed.to_string().len())
        .max()
        .unwrap_or(1);
    let dim_style = Style::new().fg(theme::DIM);
    let mut lines = vec![Line::from(Span::styled(
        "Files the edit and write tools changed",
        theme::WARN_BOLD,
    ))];
    for file in &files {
        let mut row = vec![
            Span::raw("  "),
            Span::styled(
                format!("+{:<added_width$}", file.added),
                Style::new().fg(theme::OK),
            ),
            Span::raw(" "),
            Span::styled(
                format!("−{:<removed_width$}", file.removed),
                Style::new().fg(theme::ERR),
            ),
            Span::raw("  "),
            Span::raw(file.path.to_string()),
        ];
        if file.changes.len() > 1 {
            row.push(Span::styled(
                format!(" ({} changes)", file.changes.len()),
                dim_style,
            ));
        }
        if file.upper_bound {
            row.push(Span::styled(" · counts are an upper bound", dim_style));
        }
        lines.push(Line::from(row));
    }
    lines.extend(unchanged_line(&unchanged, "  "));
    lines.push(dim(format!(
        "  {} · /diff all opens the combined diff",
        totals(&files)
    )));
    lines.push(dim(format!("  {LIMIT}")));
    if compacted {
        lines.push(dim(format!("  {COMPACTED}")));
    }
    lines
}

pub fn exit_line<'a>(
    changes: impl Iterator<Item = (&'a FileChange, Option<&'a str>)>,
    compacted: bool,
) -> Option<String> {
    let (files, _) = by_file(changes);
    if files.is_empty() {
        return None;
    }
    let before = if compacted {
        "; edits from before its compaction are not counted"
    } else {
        ""
    };
    Some(format!(
        "the edit and write tools changed {}{before}",
        totals(&files)
    ))
}

pub fn combined<'a>(
    changes: impl Iterator<Item = (&'a FileChange, Option<&'a str>)>,
    compacted: bool,
) -> Vec<Line<'static>> {
    let (files, unchanged) = by_file(changes);
    if files.is_empty() && unchanged.is_empty() {
        return none_yet(compacted);
    }
    let mut lines = Vec::new();
    for file in &files {
        for (change, diff) in &file.changes {
            match diff {
                Some(diff) => lines.extend(diff.lines().map(diff_line)),
                None => lines.push(dim(format!(
                    "{}: +{} −{}, diff not kept across a resume",
                    file.path, change.added, change.removed
                ))),
            }
        }
    }
    lines.extend(unchanged_line(&unchanged, ""));
    lines.push(dim(format!("/diff lists {LIMIT}")));
    if compacted {
        lines.push(dim(COMPACTED.into()));
    }
    lines
}

fn diff_line(line: &str) -> Line<'static> {
    let line = strip_escapes(line).into_owned();
    let style = match line.as_bytes() {
        [b'+', b'+', b'+', ..] | [b'-', b'-', b'-', ..] => theme::ACCENT_BOLD,
        [b'@', b'@', ..] => Style::new().fg(theme::DIM),
        [b'+', ..] => Style::new().fg(theme::OK),
        [b'-', ..] => Style::new().fg(theme::ERR),
        _ => Style::new(),
    };
    Line::from(Span::styled(line, style))
}
