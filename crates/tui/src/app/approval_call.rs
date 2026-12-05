//! The call an approval card asks about, as rows of text.
//!
//! The request names the tool and gives a one-line summary and a shortened
//! detail of its arguments. The call's start, which comes just before it,
//! carries the arguments themselves. From those the card shows the whole
//! call: a command with its own lines, an edit as the lines it removes and
//! adds under the files it changes, any other call as its arguments by name.
//! Nothing of the arguments is left out: what is not understood is shown as
//! it was sent.
//!
//! The rows that say what runs, where, and with what are held to a rule: an
//! answer that allows the call waits until every one of them has been in
//! front of the user, in the card or in the transcript. The lines of a file's
//! content are not: a long write says how many rows the card leaves out.

use open_max_core::registry;
use open_max_core::text::one_line;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::approval_keys;
use crate::theme;
use crate::ui::text::{clip, width as cells};
use crate::ui::tool_card;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// What runs, where, or with what.
    Runs,
    /// A file's name over its changes.
    File,
    /// A line an edit takes out.
    Removed,
    /// A line an edit or a write puts in.
    Added,
}

type Row = (Kind, String);

/// The call a card asks about, and how much of it has been shown.
#[derive(Default)]
pub(super) struct Call {
    rows: Vec<Row>,
    /// The rows as a card `.0` cells wide wraps them.
    wrapped: (usize, Vec<Row>),
    /// Whether every row that says what runs has been in front of the user.
    pub(super) read: bool,
    /// Whether the card as last drawn left rows out.
    cut: bool,
    /// Whether the whole call has been put in the transcript.
    in_transcript: bool,
}

/// The request's detail as it is made from a call's arguments: the same
/// keys in the same order, each shortened the same way.
fn detail_of(args: &Value) -> String {
    const KEYS: [&str; 10] = ["path", "files", "command", "verify", "old_string", "new_string", "edits", "content", "pattern", "glob"];
    if let Some(fields) = args.as_object() {
        let parts: Vec<String> = KEYS
            .iter()
            .filter_map(|key| {
                let value = fields.get(*key)?;
                let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
                let short: String = text.replace(['\n', '\r'], " ").chars().take(120).collect();
                (!short.is_empty()).then(|| format!("{key}={short}"))
            })
            .collect();
        if !parts.is_empty() {
            return parts.join(" · ");
        }
    }
    let raw = args.to_string();
    if matches!(raw.as_str(), "null" | "{}") {
        String::new()
    } else {
        raw.chars().take(160).collect()
    }
}

/// A list given as one, or as the text of one.
fn list(value: &Value) -> Option<Vec<Value>> {
    match value {
        Value::Array(items) => Some(items.clone()),
        Value::String(text) => serde_json::from_str(text).ok(),
        _ => None,
    }
}

fn path_of(unit: &Value) -> Option<&str> {
    unit["path"].as_str().or_else(|| unit["file"].as_str()).filter(|path| !path.trim().is_empty())
}

/// One line as a terminal can draw it: nothing it would act on, and nothing
/// that draws in another order than it is written.
fn drawn(line: &str) -> String {
    let hidden = |c: char| matches!(c, '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}');
    one_line(&line.replace('\t', "    ")).chars().filter(|c| !hidden(*c)).collect::<String>().trim_end().to_owned()
}

/// `text` as rows: the first after `first`, the others after `rest`. The
/// end of the last line is not a line of its own.
fn push(rows: &mut Vec<Row>, kind: Kind, first: &str, rest: &str, text: &str) {
    let text = text.strip_suffix('\n').unwrap_or(text);
    for (at, line) in text.split('\n').enumerate() {
        rows.push((kind, format!("{}{}", if at == 0 { first } else { rest }, drawn(line))));
    }
}

/// The arguments of `unit` that `taken` does not claim, each by its name.
fn fields(rows: &mut Vec<Row>, unit: &Value, taken: impl Fn(&str, &Value) -> bool) {
    let Some(named) = unit.as_object() else {
        if !unit.is_null() {
            push(rows, Kind::Runs, "", "", &unit.to_string());
        }
        return;
    };
    for (key, value) in named {
        if !taken(key, value) {
            let text = value.as_str().map_or_else(|| value.to_string(), str::to_owned);
            push(rows, Kind::Runs, &format!("{key}: "), "  ", &text);
        }
    }
}

/// Whether an edit or a write shows `key` as a change, not by its name.
fn is_change(key: &str, value: &Value) -> bool {
    match key {
        "path" | "file" | "old_string" | "old" | "new_string" | "new" | "content" | "verify" => value.is_string(),
        "replace_all" => value.is_boolean() || value.is_string(),
        "edits" | "files" => list(value).is_some(),
        _ => false,
    }
}

/// What one edit, or one file's entry, takes out and puts in. A write of
/// nothing says so: it empties the file.
fn change(rows: &mut Vec<Row>, unit: &Value, write: bool) {
    let text = |keys: [&str; 2]| keys.iter().find_map(|key| unit[*key].as_str()).filter(|text| !text.is_empty());
    let every = &unit["replace_all"];
    if every.as_bool().unwrap_or_else(|| every.as_str().is_some_and(|text| text.trim().eq_ignore_ascii_case("true"))) {
        rows.push((Kind::File, "every occurrence of:".into()));
    }
    let (old, new) = (text(["old_string", "old"]), text(["new_string", "new"]));
    if let Some(old) = old {
        push(rows, Kind::Removed, "- ", "- ", old);
    }
    if let Some(new) = new {
        push(rows, Kind::Added, "+ ", "+ ", new);
    }
    match unit["content"].as_str() {
        Some("") if write || (old.is_none() && new.is_none() && list(&unit["edits"]).is_none_or(|edits| edits.is_empty())) => {
            rows.push((Kind::Runs, "(empty content: the file is left empty)".into()));
        }
        Some(content) if !content.is_empty() => push(rows, Kind::Added, "+ ", "+ ", content),
        _ => {}
    }
}

/// An edit or a write: the files and what runs after first, then each
/// file's changes. Changes given beside a list of files, with no file of
/// their own, are shown too: they are applied to a file of the list.
fn files(rows: &mut Vec<Row>, args: &Value, write: bool) {
    let listed = list(&args["files"]);
    let top_is_file = listed.is_none() || path_of(args).is_some();
    let listed = listed.unwrap_or_default();
    let named = usize::from(top_is_file) + listed.len();
    let units = || top_is_file.then_some(args).into_iter().chain(listed.iter());
    for unit in units() {
        match unit.as_str() {
            Some(path) => push(rows, Kind::Runs, "", "", path),
            None => push(rows, Kind::Runs, "", "", path_of(unit).unwrap_or("?")),
        }
    }
    if let Some(verify) = args["verify"].as_str().filter(|verify| !verify.trim().is_empty()) {
        push(rows, Kind::Runs, "then runs: ", "  ", verify);
    }
    for unit in std::iter::once(args).chain(listed.iter()) {
        fields(rows, unit, |key, value| unit.is_string() || is_change(key, value));
    }
    for (at, unit) in std::iter::once(args).chain(listed.iter()).enumerate() {
        let mut changes = Vec::new();
        change(&mut changes, unit, write);
        for edit in list(&unit["edits"]).unwrap_or_default() {
            change(&mut changes, &edit, false);
            fields(&mut changes, &edit, is_change);
        }
        if at == 0 && !top_is_file {
            if !changes.is_empty() {
                rows.push((Kind::File, "for the files listed:".into()));
            }
        } else if named > 1 {
            rows.push((Kind::File, format!("{}:", drawn(path_of(unit).unwrap_or("?")))));
        }
        rows.append(&mut changes);
    }
}

/// `row` over rows `width` cells wide with nothing of it dropped: its
/// indentation and its runs of spaces stay, and a row ends after a space
/// where one follows a word. One pass over the row, however long it is,
/// by the characters as a terminal draws them: marks that join the one
/// before them, or widen it, are measured with it.
fn wrap(row: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
    // Where the row being filled starts, its cells so far, the last place it may end, and whether it holds a word yet.
    let (mut start, mut used, mut space, mut inked) = (0, 0, None::<usize>, false);
    for (at, c) in row.grapheme_indices(true) {
        let wide = cells(c);
        if used + wide > width && at > start {
            let cut = space.take().unwrap_or(at);
            used = cells(&row[cut..at]);
            rows.push(row[start..cut].to_owned());
            (start, inked) = (cut, cut < at);
        }
        used += wide;
        if c != " " {
            inked = true;
        } else if inked {
            space = Some(at + 1);
        }
    }
    if start < row.len() || rows.is_empty() {
        rows.push(row[start..].to_owned());
    }
    rows
}

impl Call {
    /// The call a request for `name` asks about. `started` is the arguments
    /// of the call that began last: they are this call's when they give the
    /// request's summary and its detail.
    pub(super) fn of(name: &str, summary: &str, detail: &str, started: Option<&Value>) -> Self {
        let args = started.filter(|args| registry::summarize_call(name, args) == summary && detail_of(args) == detail);
        let mut rows = Vec::new();
        match (name, args) {
            ("bash", Some(args)) if args["command"].is_string() => {
                push(&mut rows, Kind::Runs, "", "", args["command"].as_str().unwrap_or_default());
                fields(&mut rows, args, |key, _| key == "command");
            }
            ("edit_file" | "write_file", Some(args)) if args.is_object() => files(&mut rows, args, name == "write_file"),
            (_, Some(args)) if args.is_object() => fields(&mut rows, args, |_, _| false),
            // Without the arguments, what the request says of the call.
            _ => {
                for said in [summary, detail] {
                    if !said.is_empty() && said != "?" && !rows.iter().any(|(_, row)| row == said) {
                        push(&mut rows, Kind::Runs, "", "", said);
                    }
                }
            }
        }
        Self { rows, ..Self::default() }
    }

    fn wrapped(&mut self, width: usize) -> &[Row] {
        let width = width.max(1);
        if self.wrapped.0 != width {
            let rows = self.rows.iter().flat_map(|(kind, row)| wrap(row, width).into_iter().map(|row| (*kind, row))).collect();
            self.wrapped = (width, rows);
        }
        &self.wrapped.1
    }

    /// How many of `total` rows a screen `screen` rows tall gives the card:
    /// half of it, less the card's own rows.
    fn shown(total: usize, screen: u16) -> usize {
        let room = usize::from(screen / 2).saturating_sub(5).max(2);
        if total > room {
            room - 1
        } else {
            total
        }
    }

    /// The rows of the card inside its border, with `granted` rows of
    /// forwarded variables.
    pub(super) fn height(&mut self, granted: usize, width: u16, screen: u16) -> u16 {
        let total = self.wrapped(width as usize).len();
        let shown = Self::shown(total, screen);
        (3 + granted + shown + usize::from(shown < total)) as u16
    }

    /// The card's lines: the tool, the `granted` lines, the call, the hint
    /// and the choices. Returns with them whether every row that says what
    /// runs is among them, and whether any row of the call is not.
    pub(super) fn lines(&mut self, step: approval_keys::Step, name: &str, granted: Vec<Line<'static>>, width: u16, screen: u16) -> (Vec<Line<'static>>, bool, bool) {
        let in_transcript = self.in_transcript;
        let rows = self.wrapped(width as usize);
        let shown = Self::shown(rows.len(), screen);
        let mut lines = vec![Line::from(Span::styled(tool_card::human_name(name), theme::WARN_BOLD))];
        lines.extend(granted);
        lines.extend(rows[..shown].iter().map(|(kind, row)| Line::from(Span::styled(row.clone(), style(*kind)))));
        // A row the card cannot hold whole counts as one it does not show.
        let all_runs = rows[shown..].iter().all(|(kind, _)| *kind != Kind::Runs) && rows[..shown].iter().all(|(kind, row)| *kind != Kind::Runs || cells(row) <= usize::from(width));
        let cut = shown < rows.len();
        if cut {
            let how = if in_transcript { "the whole call is in the transcript" } else { "ctrl+o shows the whole call" };
            let said = format!("… {} more rows · {how}", rows.len() - shown);
            let style = if all_runs || in_transcript { Style::default().fg(theme::DIM) } else { theme::WARN_BOLD };
            lines.push(Line::from(Span::styled(clip(&said, width as usize), style)));
        }
        lines.push(approval_keys::hint_line(step, width as usize));
        lines.push(approval_keys::choice_line(step));
        (lines, all_runs, cut)
    }

    /// Whether the call is one line, `line`, and nothing else says what runs.
    pub(super) fn is_line(&self, line: &str) -> bool {
        matches!(self.rows.as_slice(), [(Kind::Runs, row)] if row == line)
    }

    /// Records what a frame showed: whether every row that says what runs
    /// was in it, and whether it left any row out.
    pub(super) fn drew(&mut self, all_runs: bool, cut: bool) {
        self.read |= all_runs;
        self.cut = cut;
    }

    /// Whether ctrl+o has more of the call to show than the card does.
    pub(super) fn has_more(&self) -> bool {
        self.cut && !self.in_transcript
    }

    /// The whole call as lines for the transcript, which then holds it.
    pub(super) fn show_whole(&mut self) -> Vec<Line<'static>> {
        (self.read, self.in_transcript) = (true, true);
        let mut lines = vec![Line::from(Span::styled("• the call awaiting approval:", Style::default().fg(theme::DIM)))];
        lines.extend(self.rows.iter().map(|(kind, row)| Line::from(Span::styled(format!("  {row}"), style(*kind)))));
        lines
    }
}

fn style(kind: Kind) -> Style {
    match kind {
        Kind::Runs | Kind::Added => Style::default(),
        Kind::File | Kind::Removed => Style::default().fg(theme::DIM),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rows(name: &str, args: &Value) -> Vec<String> {
        let (summary, detail) = (registry::summarize_call(name, args), detail_of(args));
        Call::of(name, &summary, &detail, Some(args)).rows.into_iter().map(|(_, row)| row).collect()
    }

    /// Every shape of arguments a call can take is shown whole: none of it is
    /// dropped, and what is not understood is shown as it was sent.
    #[test]
    fn a_call_is_shown_whole_in_every_shape_its_arguments_take() {
        // A command keeps its lines, its indentation and its blank lines; a tab and a control byte are drawn as spaces.
        let command = "if true; then\n\techo a\x1b[2J\n\nfi\n";
        assert_eq!(rows("bash", &json!({"command": command, "timeout_secs": 90})), ["if true; then", "    echo a [2J", "", "fi", "timeout_secs: 90"]);
        // Text that would draw in another order than it is written is not drawn.
        assert_eq!(rows("bash", &json!({"command": "echo \u{202E}dne"})), ["echo dne"]);

        // An edit that takes lines out shows no added line; one for every occurrence says so.
        let gone = json!({"path": "a.rs", "old_string": "    let x = 1;\n", "new_string": "", "replace_all": true});
        assert_eq!(rows("edit_file", &gone), ["a.rs", "every occurrence of:", "-     let x = 1;"]);
        // Several files, given as a list or as the text of one, with a command to run after, named first.
        let many = json!({"files": [{"path": "a.rs", "edits": [{"old": "1", "new": "2"}, {"old_string": "3", "new_string": "4\n5"}]}, {"file": "b.rs", "content": "new\n"}], "verify": "cargo check"});
        let want = ["a.rs", "b.rs", "then runs: cargo check", "a.rs:", "- 1", "+ 2", "- 3", "+ 4", "+ 5", "b.rs:", "+ new"];
        assert_eq!(rows("edit_file", &many), want);
        let as_text = json!({"files": many["files"].to_string(), "verify": "cargo check"});
        assert_eq!(rows("edit_file", &as_text), want);
        // Changes given beside a list of files, with no file of their own, are shown: they are applied to the file listed.
        let beside = json!({"old_string": "ALPHA", "new_string": "GAMMA", "files": [{"path": "s1.rs"}]});
        assert_eq!(rows("edit_file", &beside), ["s1.rs", "for the files listed:", "- ALPHA", "+ GAMMA"]);
        // A write of nothing says that it empties the file.
        assert_eq!(rows("write_file", &json!({"path": "a.rs", "content": ""})), ["a.rs", "(empty content: the file is left empty)"]);
        assert_eq!(rows("edit_file", &json!({"files": [{"path": "a.rs", "content": ""}, {"path": "b.rs", "old": "1", "new": "2", "content": ""}]})), ["a.rs", "b.rs", "a.rs:", "(empty content: the file is left empty)", "b.rs:", "- 1", "+ 2"]);
        // What is not a change is shown by its name, in a file's entry and in an edit's.
        let odd = json!({"path": "a.rs", "mode": "0755", "edits": [{"old_string": "1", "new_string": "2", "line": 7}, "raw"], "content": 3});
        assert_eq!(rows("edit_file", &odd), ["a.rs", "content: 3", "mode: 0755", "- 1", "+ 2", "line: 7", "\"raw\""]);
        // A tool of an extension shows each argument by its name, with the lines of a long one.
        assert_eq!(rows("deploy", &json!({"script": "a\nb", "force": true})), ["force: true", "script: a", "  b"]);

        // Arguments that are another call's are not shown as this one's: the request's own words are.
        let other = json!({"path": "a.rs", "old_string": "1", "new_string": "2"});
        let said = Call::of("edit_file", "a.rs", "path=a.rs · old_string=9 · new_string=2", Some(&other));
        assert_eq!(said.rows, [(Kind::Runs, "a.rs".to_owned()), (Kind::Runs, "path=a.rs · old_string=9 · new_string=2".to_owned())]);
        assert_eq!(Call::of("bash", "ls", "command=ls", None).rows, [(Kind::Runs, "ls".to_owned()), (Kind::Runs, "command=ls".to_owned())]);

        // Wrapping drops nothing: the rows joined are the row.
        let long = format!("    {}  {}", "word ".repeat(30), "x".repeat(90));
        for width in [1, 7, 40, 200] {
            let wrapped = wrap(&long, width);
            assert_eq!(wrapped.concat(), long);
            assert!(wrapped.iter().all(|row| cells(row) <= width.max(1)), "{width}");
        }
        assert_eq!(wrap("宽宽宽", 1), ["宽", "宽", "宽"]);
        // A character made wide by the mark after it is measured as it is drawn, so the end of a row is never past the card's edge.
        let hearts = format!("echo {} && rm -rf build", "\u{2764}\u{fe0f}".repeat(30));
        for width in [10, 37, 60] {
            let wrapped = wrap(&hearts, width);
            assert!(wrapped.concat() == hearts && wrapped.iter().all(|row| cells(row) <= width), "{width}: {wrapped:?}");
        }
        assert_eq!(wrap("    indented words here", 13), ["    indented ", "words here"]);
        // One line of a megabyte wraps in one pass.
        let line = "{\"key\":1},".repeat(100_000);
        let began = std::time::Instant::now();
        assert_eq!(wrap(&line, 96).len(), line.len().div_ceil(96));
        assert!(began.elapsed() < std::time::Duration::from_secs(10), "{:?}", began.elapsed());

        // A long write is cut by the card and may be allowed; a long command may not until it has been shown.
        let body: String = (0..200).map(|n| format!("line {n}\n")).collect();
        for (name, args, allowed) in [("write_file", json!({"path": "big.txt", "content": body}), true), ("bash", json!({"command": body}), false)] {
            let mut call = Call::of(name, &registry::summarize_call(name, &args), &detail_of(&args), Some(&args));
            assert_eq!(call.height(0, 80, 30), 3 + 9 + 1);
            let (lines, all_runs, cut) = call.lines(approval_keys::Step::Choose, name, Vec::new(), 80, 30);
            assert_eq!((lines.len(), all_runs, cut), (13, allowed, true), "{name}");
            call.drew(all_runs, cut);
            assert!(call.read == allowed && call.has_more());
            assert_eq!(call.show_whole().len(), 201 + usize::from(name == "write_file"));
            assert!(call.read && !call.has_more());
        }
    }
}
