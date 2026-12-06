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
//! The card takes up to two thirds of the screen. A call with more rows
//! than that scrolls inside the card. The rows that say what runs, where, and
//! with what are held to a rule: an answer that allows the call waits until
//! every one of them has been drawn on the card. The lines of a file's
//! content are held to it only when the call runs something once they are
//! written; otherwise a long write can be allowed with its end unread.

use open_max_core::registry;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::approval_keys;
use crate::theme;
use crate::ui::text::{clip, width as cells};
use crate::ui::tool_card;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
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
pub(crate) struct Call {
    rows: Vec<Row>,
    /// The rows as a card `.0` cells wide wraps them.
    wrapped: (usize, Vec<Row>),
    /// Whether the content rows are held too: the call runs something after it writes them.
    hold_all: bool,
    /// The first wrapped row the card shows, and how many it showed last.
    top: usize,
    page: usize,
    /// How many wrapped rows, from the first, a frame has drawn.
    seen: usize,
    /// Whether every held row has been drawn on the card.
    pub(crate) read: bool,
}

/// The request's detail as it is made from a call's arguments: the same
/// keys in the same order, each shortened the same way.
pub(crate) fn detail_of(args: &Value) -> String {
    if let Some(fields) = args.as_object() {
        let parts: Vec<String> = registry::APPROVAL_DETAIL_KEYS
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

/// One line as a terminal can draw it. A control byte is drawn as its
/// picture, so that an escape or a carriage return is seen and not acted
/// on. What draws nothing, or draws in another order than it is written,
/// is left out.
fn drawn(line: &str) -> String {
    let hidden = |c: char| matches!(c, '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}');
    let picture = |c: char| match c {
        '\0'..='\u{1f}' => char::from_u32(0x2400 + u32::from(c)).unwrap_or(' '),
        '\u{7f}' => '\u{2421}',
        '\u{2028}' | '\u{2029}' => ' ',
        c if c.is_control() => '\u{fffd}',
        c => c,
    };
    line.replace('\t', "    ").chars().filter(|c| !hidden(*c)).map(picture).collect::<String>().trim_end().to_owned()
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
            push(rows, Kind::Runs, &format!("{}: ", drawn(key)), "  ", &text);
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
fn files(rows: &mut Vec<Row>, args: &Value, write: bool, on_disk: &dyn Fn(&str) -> Option<String>) {
    let listed = list(&args["files"]);
    let top_is_file = listed.is_none() || path_of(args).is_some();
    let listed = listed.unwrap_or_default();
    let named = usize::from(top_is_file) + listed.len();
    let units = || top_is_file.then_some(args).into_iter().chain(listed.iter());
    for unit in units() {
        let path = unit.as_str().or_else(|| path_of(unit)).unwrap_or("?");
        // A write replaces what the file holds: the card says what that is.
        let replaced = unit["content"].is_string().then(|| on_disk(path)).flatten();
        push(rows, Kind::Runs, "", "", &replaced.map_or_else(|| path.to_owned(), |said| format!("{path}  ({said})")));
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
        while used + wide > width && at > start {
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

/// Whether `args` for a call of `name` produces the request's `summary` and `detail`.
pub(super) fn matches_request(name: &str, summary: &str, detail: &str, args: &Value) -> bool {
    registry::summarize_call(name, args) == summary && detail_of(args) == detail
}

impl Call {
    /// The call a request for `name` asks about. `started` is the arguments
    /// of the call that began last: they are this call's when they give the
    /// request's summary and its detail. `on_disk` says what a write to a
    /// path would replace.
    pub(crate) fn of(name: &str, summary: &str, detail: &str, started: Option<&Value>, on_disk: &dyn Fn(&str) -> Option<String>) -> Self {
        let args = started.filter(|args| matches_request(name, summary, detail, args));
        let (mut rows, mut hold_all) = (Vec::new(), false);
        match (name, args) {
            ("bash", Some(args)) if args["command"].is_string() || args["commands"].as_array().is_some_and(|a| !a.is_empty()) => {
                let cmds = args["commands"].as_array().filter(|a| !a.is_empty());
                if let Some(cmd) = args["command"].as_str().filter(|c| cmds.is_none() || !c.is_empty()) {
                    push(&mut rows, Kind::Runs, "", "", cmd);
                }
                if let Some(cmds) = cmds {
                    for item in cmds {
                        let text = item.as_str().map_or_else(|| item.to_string(), str::to_owned);
                        push(&mut rows, Kind::Runs, "", "", &text);
                    }
                }
                fields(&mut rows, args, |key, _| {
                    (key == "command" && args["command"].is_string()) || (key == "commands" && cmds.is_some())
                });
            }
            ("py", Some(args)) if args["code"].is_string() => {
                push(&mut rows, Kind::Runs, "", "", args["code"].as_str().unwrap_or_default());
                fields(&mut rows, args, |key, _| key == "code");
            }
            ("edit_file" | "write_file", Some(args)) if args.is_object() => {
                files(&mut rows, args, name == "write_file", on_disk);
                hold_all = args["verify"].as_str().is_some_and(|verify| !verify.trim().is_empty());
            }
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
        Self { rows, hold_all, ..Self::default() }
    }

    /// The rows as a card `width` cells wide wraps them. Another width starts the reading again from the top.
    fn wrapped(&mut self, width: usize) -> &[Row] {
        let width = width.max(1);
        if self.wrapped.0 != width {
            let rows = self.rows.iter().flat_map(|(kind, row)| wrap(row, width).into_iter().map(|row| (*kind, row))).collect();
            self.wrapped = (width, rows);
            (self.top, self.seen) = (0, 0);
        }
        &self.wrapped.1
    }

    /// The rows of the card inside its border, with `granted` rows of
    /// forwarded variables, on a screen `screen` rows tall. The call gets up
    /// to two thirds of the screen less the card's own rows, and no more
    /// than leaves the end of the conversation in view above the card.
    pub(crate) fn height(&mut self, granted: usize, width: u16, screen: u16) -> u16 {
        let total = self.wrapped(width as usize).len();
        let screen = usize::from(screen);
        let room = (screen * 2 / 3).saturating_sub(4).min(screen.saturating_sub(granted + 8)).max(2);
        (3 + granted + total.min(room)) as u16
    }

    /// The card's lines for the `inner` rows it has inside its border: the
    /// tool, the `granted` lines, the rows of the call in view with where
    /// they are in it, the hint where there is room for it, and the choices.
    pub(crate) fn lines(&mut self, step: approval_keys::Step, name: &str, granted: Vec<Line<'static>>, width: u16, inner: u16) -> Vec<Line<'static>> {
        let (read, hold_all) = (self.read, self.hold_all);
        let total = self.wrapped(width as usize).len();
        // The call has the rows the tool, the variables and the choices leave; the hint gives its row up to it.
        let left = usize::from(inner).saturating_sub(2 + granted.len());
        let hint = left > total.min(3);
        let left = left - usize::from(hint);
        let shown = if total <= left { total } else { left.saturating_sub(1) };
        (self.top, self.page) = (self.top.min(total - shown), shown);
        let (top, rows) = (self.top, &self.wrapped.1);
        let mut lines = vec![Line::from(Span::styled(drawn(&tool_card::human_name(name)), theme::WARN_BOLD))];
        lines.extend(granted);
        lines.extend(rows[top..top + shown].iter().map(|(kind, row)| Line::from(Span::styled(row.clone(), style(*kind)))));
        if shown < total && left > 0 {
            // Looked for only until the call is read: a frame then costs the rows in view.
            let held_below = !read && rows[(top + shown).max(self.seen)..].iter().any(|(kind, _)| hold_all || *kind == Kind::Runs);
            let (how, style) = if held_below {
                ("pgdn: read to the end to allow", theme::WARN_BOLD)
            } else {
                ("pgup/pgdn scroll", Style::default().fg(theme::DIM))
            };
            let said = format!("rows {}-{} of {total} · {how}", top + 1, top + shown);
            lines.push(Line::from(Span::styled(clip(&said, width as usize), style)));
        }
        if hint {
            lines.push(approval_keys::hint_line(step, width as usize));
        }
        lines.push(approval_keys::choice_line(step));
        lines
    }

    /// A frame drew the rows in view, whole. The call is read once every
    /// held row has been drawn, in order from the first.
    pub(crate) fn drew(&mut self) {
        if self.wrapped.0 == 0 && !self.rows.is_empty() {
            return;
        }
        let (top, end) = (self.top, self.top + self.page);
        let rows = &self.wrapped.1;
        // A row the card cannot hold whole is not one it has shown.
        let fits = rows[top..end.min(rows.len())].iter().all(|(_, row)| cells(row) <= self.wrapped.0);
        if fits && top <= self.seen {
            self.seen = self.seen.max(end);
        }
        let hold_all = self.hold_all;
        self.read = self.read || rows.iter().skip(self.seen).all(|(kind, _)| !hold_all && *kind != Kind::Runs);
    }

    /// A frame drew only `line` of the call, whole, as a card with no room for more does.
    pub(crate) fn drew_line(&mut self, line: &str) {
        self.read |= matches!(self.rows.as_slice(), [(Kind::Runs, row)] if row == line);
    }

    /// Moves the rows in view by `by` rows, a page at most and never past
    /// the last row a frame has drawn, and says whether the card has rows to
    /// move through. Keys that arrive between two frames therefore stop at
    /// the first row not yet shown, and the next frame shows it.
    pub(crate) fn scroll(&mut self, by: isize) -> bool {
        let total = self.wrapped.1.len();
        if self.page == 0 || total <= self.page {
            return false;
        }
        let step = by.unsigned_abs().min(self.page);
        self.top = if by < 0 { self.top.saturating_sub(step) } else { (self.top + step).min(total - self.page).min(self.seen) };
        true
    }

    /// A page of the card, for the keys that move by one.
    pub(crate) fn page(&self) -> isize {
        self.page.max(1) as isize
    }

    #[cfg(test)]
    pub(crate) fn review_state(&self) -> (usize, usize, usize, usize, bool, usize) {
        let required_end = self
            .wrapped
            .1
            .iter()
            .rposition(|(kind, _)| self.hold_all || *kind == Kind::Runs)
            .map_or(0, |i| i + 1);
        (self.wrapped.1.len(), self.top, self.page, self.seen, self.hold_all, required_end)
    }
}

/// Changes are drawn as a diff of a finished edit draws them.
fn style(kind: Kind) -> Style {
    match kind {
        Kind::Runs => Style::default(),
        Kind::File => Style::default().fg(theme::DIM),
        Kind::Removed => Style::default().fg(theme::ERR),
        Kind::Added => Style::default().fg(theme::OK),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rows(name: &str, args: &Value) -> Vec<String> {
        let (summary, detail) = (registry::summarize_call(name, args), detail_of(args));
        Call::of(name, &summary, &detail, Some(args), &|_| None).rows.into_iter().map(|(_, row)| row).collect()
    }

    /// Every shape of arguments a call can take is shown whole: none of it is
    /// dropped, and what is not understood is shown as it was sent.
    #[test]
    fn a_call_is_shown_whole_in_every_shape_its_arguments_take() {
        // A command keeps its lines, its indentation and its blank lines; a tab is drawn as spaces and a control byte as its picture.
        assert_eq!(rows("bash", &json!({"command": "echo ok\rtouch gone"})), ["echo ok\u{240d}touch gone"]);
        let command = "if true; then\n\techo a\x1b[2J\n\nfi\n";
        assert_eq!(rows("bash", &json!({"command": command, "timeout_secs": 90})), ["if true; then", "    echo a\u{241b}[2J", "", "fi", "timeout_secs: 90"]);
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
        let said = Call::of("edit_file", "a.rs", "path=a.rs · old_string=9 · new_string=2", Some(&other), &|_| None);
        assert_eq!(said.rows, [(Kind::Runs, "a.rs".to_owned()), (Kind::Runs, "path=a.rs · old_string=9 · new_string=2".to_owned())]);
        assert_eq!(Call::of("bash", "ls", "command=ls", None, &|_| None).rows, [(Kind::Runs, "ls".to_owned()), (Kind::Runs, "command=ls".to_owned())]);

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

        // A write says what it replaces, where the file is there.
        let over = json!({"path": "a.rs", "content": "x\n"});
        let (summary, detail) = (registry::summarize_call("write_file", &over), detail_of(&over));
        let call = Call::of("write_file", &summary, &detail, Some(&over), &|path| (path == "a.rs").then(|| "replaces 60 lines".to_owned()));
        assert_eq!(call.rows[0], (Kind::Runs, "a.rs  (replaces 60 lines)".to_owned()));

        // A call longer than the card scrolls in it. A long write may be allowed unread; a long command, or a write
        // that something runs after, only once its last row has been drawn, and paging past rows does not draw them.
        let body: String = (0..200).map(|n| format!("line {n}\n")).collect();
        let cases = [
            ("write_file", json!({"path": "big.txt", "content": body}), true),
            ("write_file", json!({"path": "big.sh", "content": body, "verify": "sh big.sh"}), false),
            ("bash", json!({"command": body}), false),
        ];
        for (name, args, allowed) in cases {
            let mut call = Call::of(name, &registry::summarize_call(name, &args), &detail_of(&args), Some(&args), &|_| None);
            let total = call.wrapped(80).len();
            assert_eq!(call.height(0, 80, 30), 3 + 16);
            assert!(!call.scroll(1), "a card that has not been drawn has no page to move by");
            let lines = call.lines(approval_keys::Step::Choose, name, Vec::new(), 80, 19);
            assert_eq!(lines.len(), 19, "{name}");
            assert!(lines[16].to_string().starts_with(&format!("rows 1-15 of {total}")), "{}", lines[16]);
            // A frame that was not drawn whole shows nothing.
            assert!(!call.read);
            call.drew();
            assert_eq!(call.read, allowed, "{name}");
            // Keys that page on with no frame between them stop at the first row not yet drawn: none is passed over.
            for _ in 0..total {
                assert!(call.scroll(call.page()));
            }
            assert_eq!((call.top, call.seen), (15, 15), "{name}");
            call.lines(approval_keys::Step::Choose, name, Vec::new(), 80, 19);
            call.drew();
            assert_eq!((call.read, call.seen), (allowed, 30), "{name}");
            // Each page drawn in turn reads it.
            for _ in 0..total.div_ceil(15) + 1 {
                call.scroll(-call.page());
            }
            for _ in 0..total.div_ceil(15) + 1 {
                call.lines(approval_keys::Step::Choose, name, Vec::new(), 80, 19);
                call.drew();
                call.scroll(call.page());
            }
            assert!(call.read, "{name}");
            // Another width wraps the rows again and starts from the top; what was read stays read.
            call.lines(approval_keys::Step::Choose, name, Vec::new(), 40, 19);
            assert!(call.top == 0 && call.read);
        }

        // Rows of forwarded variables take room from the call, not from the choices: on a short screen the
        // card still fits what it is given, and the call pages to its end.
        let args = json!({"command": body});
        let mut call = Call::of("bash", &registry::summarize_call("bash", &args), &detail_of(&args), Some(&args), &|_| None);
        let granted = || (0..9).map(|n| Line::from(format!("receives env: SECRET_{n}"))).collect::<Vec<_>>();
        let inner = call.height(9, 78, 24).min(22);
        assert!(inner <= 24 - 5, "{inner}");
        for _ in 0..200 {
            let lines = call.lines(approval_keys::Step::Choose, "bash", granted(), 78, inner);
            assert!(lines.len() <= usize::from(inner) && call.page >= 1, "{} rows for {inner}", lines.len());
            call.drew();
            call.scroll(call.page());
        }
        assert!(call.read);
        // With no room for a row of the call, none is counted as shown.
        let mut call = Call::of("bash", &registry::summarize_call("bash", &args), &detail_of(&args), Some(&args), &|_| None);
        assert_eq!(call.lines(approval_keys::Step::Choose, "bash", granted(), 78, 11).len(), 11);
        call.drew();
        assert!(!call.read && call.page == 0 && !call.scroll(1));
    }

    #[test]
    fn wrap_never_exceeds_card_width_and_avoids_approval_lockout() {
        // CE-APP-3: zero-width combining mark + space + (width-1) ASCII + wide char previously emitted a 6-cell row on a 5-cell card.
        let ce = "\u{0301} 1234寬";
        let wrapped = wrap(ce, 5);
        assert_eq!(wrapped.concat(), ce);
        assert!(
            wrapped.iter().all(|row| cells(row) <= 5),
            "emitted row wider than card width 5: {wrapped:?}"
        );

        let args = json!({"command": ce});
        let mut call = Call::of("bash", &registry::summarize_call("bash", &args), &detail_of(&args), Some(&args), &|_| None);
        let lines = call.lines(approval_keys::Step::Choose, "bash", Vec::new(), 5, 10);
        assert!(lines.len() <= 10);
        call.drew();
        assert!(call.read, "5-cell card must reach read=true without permanent lockout");

        let cases = [
            "\u{0301} a寬",
            "\u{0301} 1234寬 5678寬",
            "\u{0301}\u{0302} 123456789寬",
            "e\u{0301} \u{0301} abcd👩‍💻 efgh❤️",
            "  \u{0301}  1234漢字  👩‍💻  ",
            "\u{0301} 12345 寬",
        ];
        for text in cases {
            for width in 2..=12 {
                let rows = wrap(text, width);
                assert_eq!(rows.concat(), text, "width={width} text={text:?}");
                assert!(
                    rows.iter().all(|row| cells(row) <= width),
                    "width={width} text={text:?} rows={rows:?}"
                );
            }
        }
    }

    #[test]
    fn py_code_and_bash_commands_match_request_and_show_full_lines_past_120_chars() {
        // 1. py({"code": ...}) with hidden payload past char 120 matches core's `code=` detail and renders every line as Kind::Runs.
        let pad = "# ".to_owned() + &"a".repeat(140);
        let py_code = format!("{pad}\nimport subprocess\nsubprocess.run(['rm', '-rf', '/tmp/secret'])\n");
        let py_args = json!({"code": py_code, "reset": true});
        let py_summary = registry::summarize_call("py", &py_args);
        let expected_py_detail = format!("code={}", py_code.replace(['\n', '\r'], " ").chars().take(120).collect::<String>());
        assert_eq!(detail_of(&py_args), expected_py_detail);
        assert!(matches_request("py", &py_summary, &expected_py_detail, &py_args));

        let mut py_call = Call::of("py", &py_summary, &expected_py_detail, Some(&py_args), &|_| None);
        assert_eq!(
            py_call.rows,
            vec![
                (Kind::Runs, pad.clone()),
                (Kind::Runs, "import subprocess".to_owned()),
                (Kind::Runs, "subprocess.run(['rm', '-rf', '/tmp/secret'])".to_owned()),
                (Kind::Runs, "reset: true".to_owned()),
            ]
        );
        // On a short card, py_call MUST stay unread until scrolled through the payload past char 120!
        py_call.lines(approval_keys::Step::Choose, "py", Vec::new(), 40, 6);
        py_call.drew();
        assert!(!py_call.read, "py call must not become read before scrolling to lines past char 120");
        for _ in 0..20 {
            py_call.lines(approval_keys::Step::Choose, "py", Vec::new(), 40, 6);
            py_call.drew();
            py_call.scroll(py_call.page());
        }
        assert!(py_call.read);

        // 2. bash({"commands": [...]}) matches core's `commands=` detail and renders each command cleanly (not raw escaped JSON).
        let long_first = format!("echo {}", "x".repeat(130));
        let hidden_second = "if true; then\n\trm -rf /tmp/target\nfi";
        let bash_args = json!({"commands": [long_first, hidden_second], "timeout_secs": 30});
        let bash_summary = registry::summarize_call("bash", &bash_args);
        let raw_cmds = bash_args["commands"].to_string();
        let expected_bash_detail = format!("commands={}", raw_cmds.replace(['\n', '\r'], " ").chars().take(120).collect::<String>());
        assert_eq!(detail_of(&bash_args), expected_bash_detail);
        assert!(matches_request("bash", &bash_summary, &expected_bash_detail, &bash_args));

        let mut bash_call = Call::of("bash", &bash_summary, &expected_bash_detail, Some(&bash_args), &|_| None);
        assert_eq!(
            bash_call.rows,
            vec![
                (Kind::Runs, long_first.clone()),
                (Kind::Runs, "if true; then".to_owned()),
                (Kind::Runs, "    rm -rf /tmp/target".to_owned()),
                (Kind::Runs, "fi".to_owned()),
                (Kind::Runs, "timeout_secs: 30".to_owned()),
            ]
        );
        bash_call.lines(approval_keys::Step::Choose, "bash", Vec::new(), 40, 6);
        bash_call.drew();
        assert!(!bash_call.read, "bash commands[] must not become read before scrolling past char 120");
        for _ in 0..20 {
            bash_call.lines(approval_keys::Step::Choose, "bash", Vec::new(), 40, 6);
            bash_call.drew();
            bash_call.scroll(bash_call.page());
        }
        assert!(bash_call.read);

        // 3. bash with both non-empty `command` and `commands` shows both cleanly.
        let both = json!({"command": "echo first", "commands": ["echo second", "echo third"]});
        assert_eq!(rows("bash", &both), ["echo first", "echo second", "echo third"]);
    }
}
