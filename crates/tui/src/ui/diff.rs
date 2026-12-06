use std::collections::HashMap;

use open_max_core::util::plural;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use super::text::strip_escapes;
use super::transcript::FileChange;
use crate::theme;

const LIMIT: &str = "edit and write tools only; git diff shows what shell commands changed";
const COMPACTED: &str = "edits from before this session's compaction are not listed";
type Change<'a> = (&'a FileChange, Option<&'a str>);

#[derive(Default)]
struct File<'a> {
    path: &'a str,
    added: usize,
    removed: usize,
    upper_bound: bool,
    changes: Vec<Change<'a>>,
}
fn by_file<'a>(changes: impl Iterator<Item = Change<'a>>) -> (Vec<File<'a>>, Vec<&'a str>) {
    let (mut files, mut at, mut unch) = (Vec::<File<'a>>::new(), HashMap::new(), Vec::new());
    for (c, diff) in changes {
        let p = c.path.as_str();
        if c.added == 0 && c.removed == 0 {
            if !unch.contains(&p) {
                unch.push(p);
            }
            continue;
        }
        let i = *at.entry(p).or_insert_with(|| {
            files.push(File {
                path: p,
                ..Default::default()
            });
            files.len() - 1
        });
        let f = &mut files[i];
        (f.added, f.removed, f.upper_bound) = (
            f.added + c.added,
            f.removed + c.removed,
            f.upper_bound || c.upper_bound,
        );
        f.changes.push((c, diff));
    }
    unch.retain(|p| !at.contains_key(p));
    (files, unch)
}
fn dim(text: String) -> Line<'static> {
    Line::from(Span::styled(text, Style::new().fg(theme::DIM)))
}
fn push_tail(out: &mut Vec<Line<'static>>, unch: &[&str], pad: &str, pre: &str, comp: bool) {
    if !unch.is_empty() {
        out.push(dim(format!(
            "{pad}written with no line changed: {}",
            unch.join(", ")
        )));
    }
    if !pre.is_empty() {
        out.push(dim(pre.into()));
    }
    out.push(dim(if pad.is_empty() {
        format!("/diff lists {LIMIT}")
    } else {
        format!("{pad}{LIMIT}")
    }));
    if comp {
        out.push(dim(format!("{pad}{COMPACTED}")));
    }
}
fn totals(files: &[File<'_>]) -> String {
    let (a, r) = files
        .iter()
        .fold((0, 0), |(a, r), f| (a + f.added, r + f.removed));
    let b = ["", "at most "][usize::from(files.iter().any(|f| f.upper_bound))];
    format!(
        "{} file{}, {b}+{a} −{r}",
        files.len(),
        plural(files.len(), "", "s")
    )
}
fn none_yet(compacted: bool) -> Vec<Line<'static>> {
    let h = [
        "no file changes in this session yet",
        "no file changes listed",
    ][usize::from(compacted)];
    let mut lines = vec![dim(format!("{h}. /diff lists {LIMIT}"))];
    if compacted {
        lines.push(dim(COMPACTED.into()));
    }
    lines
}
pub fn summary<'a>(
    changes: impl Iterator<Item = Change<'a>>,
    compacted: bool,
) -> Vec<Line<'static>> {
    let (files, unch) = by_file(changes);
    if files.is_empty() && unch.is_empty() {
        return none_yet(compacted);
    }
    let w = |g: fn(&File<'_>) -> usize| {
        files
            .iter()
            .map(|x| g(x).to_string().len())
            .max()
            .unwrap_or(1)
    };
    let (aw, rw) = (w(|f| f.added), w(|f| f.removed));
    let fg = |c| Style::new().fg(c);
    let (ok, err, dm) = (fg(theme::OK), fg(theme::ERR), fg(theme::DIM));
    let mut lines = vec![Line::from(Span::styled(
        "Files the edit and write tools changed",
        theme::WARN_BOLD,
    ))];
    for f in &files {
        let (a, r) = (format!("+{:<aw$}", f.added), format!("−{:<rw$}", f.removed));
        let mut row = vec![
            Span::raw("  "),
            Span::styled(a, ok),
            Span::raw(" "),
            Span::styled(r, err),
            Span::raw("  "),
            Span::raw(f.path.to_string()),
        ];
        if f.changes.len() > 1 {
            row.push(Span::styled(format!(" ({} changes)", f.changes.len()), dm));
        }
        if f.upper_bound {
            row.push(Span::styled(" · counts are an upper bound", dm));
        }
        lines.push(Line::from(row));
    }
    push_tail(
        &mut lines,
        &unch,
        "  ",
        &format!("  {} · /diff all opens the combined diff", totals(&files)),
        compacted,
    );
    lines
}
pub fn exit_line<'a>(changes: impl Iterator<Item = Change<'a>>, compacted: bool) -> Option<String> {
    let (files, _) = by_file(changes);
    let b = ["", "; edits from before its compaction are not counted"][usize::from(compacted)];
    (!files.is_empty()).then(|| format!("the edit and write tools changed {}{b}", totals(&files)))
}
pub fn combined<'a>(
    changes: impl Iterator<Item = Change<'a>>,
    compacted: bool,
) -> Vec<Line<'static>> {
    let (files, unch) = by_file(changes);
    if files.is_empty() && unch.is_empty() {
        return none_yet(compacted);
    }
    let mut lines = Vec::new();
    for f in &files {
        for (c, diff) in &f.changes {
            match diff {
                Some(d) => lines.extend(d.lines().map(diff_line)),
                None => lines.push(dim(format!(
                    "{}: +{} −{}, diff not kept across a resume",
                    f.path, c.added, c.removed
                ))),
            }
        }
    }
    push_tail(&mut lines, &unch, "", "", compacted);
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
