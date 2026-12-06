//! Approval card call rendering, grapheme-safe wrapping, and read-to-end gating.

use open_max_core::registry;
use ratatui::{style::Style, text::Line};
use serde_json::Value;
use unicode_segmentation::UnicodeSegmentation;

use super::{
    approval_keys::{self, Step},
    sline, DIM,
};
use crate::{
    theme,
    ui::{
        text::{clip, width as cells},
        tool_card,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Runs,
    File,
    Removed,
    Added,
    /// A line an edit's old and new text share: it stays as it is.
    Same,
}
type Row = (Kind, String);
/// How long an edit's two texts are compared for: past it the comparison is coarser, not wrong.
const DIFF_BUDGET: std::time::Duration = std::time::Duration::from_millis(40);
type OnDisk<'a> = &'a dyn Fn(&str) -> Option<String>;

#[derive(Default)]
pub(crate) struct Call {
    rows: Vec<Row>,
    wrapped: (usize, Vec<Row>),
    hold_all: bool,
    top: usize,
    page: usize,
    seen: usize,
    pub(crate) read: bool,
}

fn val_str(v: &Value) -> String {
    v.as_str().map_or_else(|| v.to_string(), str::to_owned)
}
pub(crate) fn detail_of(args: &Value) -> String {
    if let Some(m) = args.as_object() {
        let part = |&k: &&str| {
            let raw = val_str(m.get(k)?).replace(['\n', '\r'], " ");
            let s: String = raw.chars().take(120).collect();
            (!s.is_empty()).then(|| format!("{k}={s}"))
        };
        let parts: Vec<_> = registry::APPROVAL_DETAIL_KEYS
            .iter()
            .filter_map(part)
            .collect();
        if !parts.is_empty() {
            return parts.join(" · ");
        }
    }
    match args.to_string() {
        raw if matches!(raw.as_str(), "null" | "{}") => String::new(),
        raw => raw.chars().take(160).collect(),
    }
}
fn list(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Array(items) => Some(items.clone()),
        Value::String(s) => serde_json::from_str(s).ok(),
        _ => None,
    }
}
fn path_of(u: &Value) -> Option<&str> {
    let p = u["path"].as_str().or_else(|| u["file"].as_str());
    p.filter(|s| !s.trim().is_empty())
}
fn drawn(line: &str) -> String {
    let map = |c: char| match c {
        '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' => None,
        '\u{2060}'..='\u{2069}' | '\u{FEFF}' => None,
        '\0'..='\u{1f}' => Some(char::from_u32(0x2400 + u32::from(c)).unwrap_or(' ')),
        '\u{7f}' => Some('\u{2421}'),
        '\u{2028}' | '\u{2029}' => Some(' '),
        c if c.is_control() => Some('\u{fffd}'),
        c => Some(c),
    };
    let s: String = line.replace('\t', "    ").chars().filter_map(map).collect();
    s.trim_end().to_owned()
}
fn push(rows: &mut Vec<Row>, kind: Kind, first: &str, rest: &str, text: &str) {
    let text = text.strip_suffix('\n').unwrap_or(text);
    for (i, line) in text.split('\n').enumerate() {
        let pre = [rest, first][usize::from(i == 0)];
        rows.push((kind, format!("{pre}{}", drawn(line))));
    }
}
fn push_runs(rows: &mut Vec<Row>, text: &str) {
    push(rows, Kind::Runs, "", "", text);
}
fn fields(rows: &mut Vec<Row>, u: &Value, taken: impl Fn(&str, &Value) -> bool) {
    let Some(named) = u.as_object() else {
        if !u.is_null() {
            push_runs(rows, &u.to_string());
        }
        return;
    };
    for (k, v) in named {
        if !taken(k, v) {
            let p = format!("{}: ", drawn(k));
            push(rows, Kind::Runs, &p, "  ", &val_str(v));
        }
    }
}
fn is_change(k: &str, v: &Value) -> bool {
    match k {
        "path" | "file" | "old_string" | "old" | "new_string" | "new" => v.is_string(),
        "content" | "verify" => v.is_string(),
        "replace_all" => v.is_boolean() || v.is_string(),
        "edits" | "files" => list(v).is_some(),
        _ => false,
    }
}
fn change(rows: &mut Vec<Row>, u: &Value, write: bool) {
    let pick = |a, b| {
        u[a].as_str()
            .or_else(|| u[b].as_str())
            .filter(|s| !s.is_empty())
    };
    let ev = &u["replace_all"];
    let str_true = || {
        ev.as_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("true"))
    };
    if ev.as_bool().unwrap_or_else(str_true) {
        rows.push((Kind::File, "every occurrence of:".into()));
    }
    let (old, new) = (pick("old_string", "old"), pick("new_string", "new"));
    match (old, new) {
        (Some(o), Some(n)) => replaced(rows, o, n),
        (Some(s), None) => push(rows, Kind::Removed, "- ", "- ", s),
        (None, Some(s)) => push(rows, Kind::Added, "+ ", "+ ", s),
        (None, None) => {}
    }
    let no_edits = list(&u["edits"]).is_none_or(|e| e.is_empty());
    match u["content"].as_str() {
        Some("") if write || (old.is_none() && new.is_none() && no_edits) => {
            rows.push((Kind::Runs, "(empty content: the file is left empty)".into()));
        }
        Some(c) if !c.is_empty() => push(rows, Kind::Added, "+ ", "+ ", c),
        _ => {}
    }
}
/// An edit's old text against its new, line by line. A line both hold is shown once, as kept, in
/// the place it has in each; every other line of the old is shown removed and of the new added,
/// so the rows are the whole of both texts. Lines are the same only when their bytes are, the
/// newline that ends them included: an edit that only takes a last newline away, or adds one,
/// shows its last line removed and added, and says which text ends without one.
fn replaced(rows: &mut Vec<Row>, old: &str, new: &str) {
    let (was, now): (Vec<&str>, Vec<&str>) = (
        old.split_inclusive('\n').collect(),
        new.split_inclusive('\n').collect(),
    );
    let diff = similar::TextDiff::configure()
        .timeout(DIFF_BUDGET)
        .diff_slices(&was, &now);
    for change in diff.iter_all_changes() {
        let (kind, pre) = match change.tag() {
            similar::ChangeTag::Equal => (Kind::Same, "  "),
            similar::ChangeTag::Delete => (Kind::Removed, "- "),
            similar::ChangeTag::Insert => (Kind::Added, "+ "),
        };
        let line = change.value();
        rows.push((
            kind,
            format!("{pre}{}", drawn(line.strip_suffix('\n').unwrap_or(line))),
        ));
    }
    if old.ends_with('\n') != new.ends_with('\n') {
        let which = ["new", "old"][usize::from(new.ends_with('\n'))];
        rows.push((
            Kind::File,
            format!("the {which} text ends without a newline"),
        ));
    }
}
fn files(rows: &mut Vec<Row>, args: &Value, write: bool, on_disk: OnDisk<'_>) {
    let listed = list(&args["files"]);
    let top_is_file = listed.is_none() || path_of(args).is_some();
    let listed = listed.unwrap_or_default();
    let named = usize::from(top_is_file) + listed.len();
    for u in top_is_file.then_some(args).into_iter().chain(&listed) {
        let p = u.as_str().or_else(|| path_of(u)).unwrap_or("?");
        let rep = u["content"].is_string().then(|| on_disk(p)).flatten();
        let label = rep.map_or_else(|| p.to_owned(), |s| format!("{p}  ({s})"));
        push_runs(rows, &label);
    }
    if let Some(v) = args["verify"].as_str().filter(|v| !v.trim().is_empty()) {
        push(rows, Kind::Runs, "then runs: ", "  ", v);
    }
    for u in std::iter::once(args).chain(&listed) {
        fields(rows, u, |k, v| u.is_string() || is_change(k, v));
    }
    for (at, u) in std::iter::once(args).chain(&listed).enumerate() {
        let mut ch = Vec::new();
        change(&mut ch, u, write);
        for edit in list(&u["edits"]).unwrap_or_default() {
            change(&mut ch, &edit, false);
            fields(&mut ch, &edit, is_change);
        }
        if at == 0 && !top_is_file {
            if !ch.is_empty() {
                rows.push((Kind::File, "for the files listed:".into()));
            }
        } else if named > 1 {
            rows.push((Kind::File, format!("{}:", drawn(path_of(u).unwrap_or("?")))));
        }
        rows.append(&mut ch);
    }
}
/// Lossless single-pass grapheme wrap keeping every emitted row `<= width.max(1)` cells.
pub(super) fn wrap(row: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut rows = Vec::new();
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
pub(super) fn matches_request(name: &str, summary: &str, detail: &str, args: &Value) -> bool {
    registry::summarize_call(name, args) == summary && detail_of(args) == detail
}

impl Call {
    pub(crate) fn of(name: &str, sum: &str, det: &str, arg: Option<&Value>, d: OnDisk<'_>) -> Self {
        let args = arg.filter(|a| matches_request(name, sum, det, a));
        let (mut rows, mut hold_all) = (Vec::new(), false);
        match (name, args) {
            ("bash", Some(a))
                if a["command"].is_string()
                    || a["commands"].as_array().is_some_and(|v| !v.is_empty()) =>
            {
                let cmds = a["commands"].as_array().filter(|v| !v.is_empty());
                let cmd = a["command"]
                    .as_str()
                    .filter(|c| cmds.is_none() || !c.is_empty());
                if let Some(c) = cmd {
                    push_runs(&mut rows, c);
                }
                for item in cmds.into_iter().flatten() {
                    push_runs(&mut rows, &val_str(item));
                }
                let (hc, hcs) = (a["command"].is_string(), cmds.is_some());
                fields(&mut rows, a, |k, _| {
                    (k == "command" && hc) || (k == "commands" && hcs)
                });
            }
            ("py", Some(a)) if a["code"].is_string() => {
                push_runs(&mut rows, a["code"].as_str().unwrap_or_default());
                fields(&mut rows, a, |k, _| k == "code");
            }
            ("edit_file" | "write_file", Some(a)) if a.is_object() => {
                files(&mut rows, a, name == "write_file", d);
                hold_all = a["verify"].as_str().is_some_and(|v| !v.trim().is_empty());
            }
            (_, Some(a)) if a.is_object() => fields(&mut rows, a, |_, _| false),
            _ => {
                for s in [sum, det] {
                    if !s.is_empty() && s != "?" && !rows.iter().any(|(_, r)| r == s) {
                        push_runs(&mut rows, s);
                    }
                }
            }
        }
        Self {
            rows,
            hold_all,
            ..Self::default()
        }
    }
    fn wrapped(&mut self, width: usize) -> &[Row] {
        let w = width.max(1);
        if self.wrapped.0 != w {
            let mut out = Vec::new();
            for (k, r) in &self.rows {
                out.extend(wrap(r, w).into_iter().map(|s| (*k, s)));
            }
            (self.wrapped, self.top, self.seen) = ((w, out), 0, 0);
        }
        &self.wrapped.1
    }
    pub(crate) fn height(&mut self, granted: usize, width: u16, screen: u16) -> u16 {
        let (total, s) = (self.wrapped(width as usize).len(), usize::from(screen));
        let cap = (s * 2 / 3).saturating_sub(4);
        let room = cap.min(s.saturating_sub(granted + 8)).max(2);
        (3 + granted + total.min(room)) as u16
    }
    pub(crate) fn lines(
        &mut self,
        step: Step,
        name: &str,
        env: Vec<Line<'static>>,
        w: u16,
        h: u16,
    ) -> Vec<Line<'static>> {
        const ST: [Style; 5] = [
            Style::new(),
            DIM,
            Style::new().fg(theme::ERR),
            Style::new().fg(theme::OK),
            DIM,
        ];
        let (read, hold_all, wu) = (self.read, self.hold_all, w as usize);
        let total = self.wrapped(wu).len();
        let left = usize::from(h).saturating_sub(2 + env.len());
        let hint = left > total.min(3);
        let left = left - usize::from(hint);
        let shown = total.min(left.saturating_sub(usize::from(total > left)));
        (self.top, self.page) = (self.top.min(total - shown), shown);
        let (top, rows) = (self.top, &self.wrapped.1);
        let mut lines = vec![sline(drawn(&tool_card::human_name(name)), theme::WARN_BOLD)];
        lines.extend(env);
        for &(k, ref r) in &rows[top..top + shown] {
            lines.push(sline(r, ST[k as usize]));
        }
        if shown < total && left > 0 {
            let rest = &rows[(top + shown).max(self.seen)..];
            let held = !read && rest.iter().any(|(k, _)| hold_all || *k == Kind::Runs);
            let how = ["pgup/pgdn scroll", "pgdn: read to the end to allow"][usize::from(held)];
            let st = [DIM, theme::WARN_BOLD][usize::from(held)];
            let said = format!("rows {}-{} of {total} · {how}", top + 1, top + shown);
            lines.push(sline(clip(&said, wu), st));
        }
        if hint {
            lines.push(approval_keys::hint_line(step, wu));
        }
        lines.push(approval_keys::choice_line(step));
        lines
    }
    pub(crate) fn drew(&mut self) {
        if self.wrapped.0 == 0 && !self.rows.is_empty() {
            return;
        }
        let (top, end, w) = (self.top, self.top + self.page, self.wrapped.0);
        let rows = &self.wrapped.1;
        let vis = &rows[top..end.min(rows.len())];
        if top <= self.seen && vis.iter().all(|(_, r)| cells(r) <= w) {
            self.seen = self.seen.max(end);
        }
        let rest = &rows[self.seen.min(rows.len())..];
        let tail_ok = !self.hold_all && rest.iter().all(|(k, _)| *k != Kind::Runs);
        self.read |= rest.is_empty() || tail_ok;
    }
    pub(crate) fn drew_line(&mut self, line: &str) {
        self.read |= matches!(self.rows.as_slice(), [(Kind::Runs, r)] if r == line);
    }
    pub(crate) fn scroll(&mut self, by: isize) -> bool {
        let total = self.wrapped.1.len();
        if self.page == 0 || total <= self.page {
            return false;
        }
        let step = by.unsigned_abs().min(self.page);
        let down = (self.top + step).min(total - self.page).min(self.seen);
        self.top = [down, self.top.saturating_sub(step)][usize::from(by < 0)];
        true
    }
    pub(crate) fn page(&self) -> isize {
        self.page.max(1) as isize
    }
    #[cfg(test)]
    pub(crate) fn review_state(&self) -> (usize, usize, usize, usize, bool, usize) {
        let req = self
            .wrapped
            .1
            .iter()
            .rposition(|(k, _)| self.hold_all || *k == Kind::Runs)
            .map_or(0, |i| i + 1);
        (
            self.wrapped.1.len(),
            self.top,
            self.page,
            self.seen,
            self.hold_all,
            req,
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn rows(name: &str, args: &Value) -> Vec<String> {
        let (summary, detail) = (registry::summarize_call(name, args), detail_of(args));
        Call::of(name, &summary, &detail, Some(args), &|_| None)
            .rows
            .into_iter()
            .map(|(_, row)| row)
            .collect()
    }

    /// Every shape of arguments a call can take is shown whole: none of it is
    /// dropped, and what is not understood is shown as it was sent.
    #[test]
    fn a_call_is_shown_whole_in_every_shape_its_arguments_take() {
        // A command keeps its lines, its indentation and its blank lines; a tab is drawn as spaces and a control byte as its picture.
        assert_eq!(
            rows("bash", &json!({"command": "echo ok\rtouch gone"})),
            ["echo ok\u{240d}touch gone"]
        );
        let command = "if true; then\n\techo a\x1b[2J\n\nfi\n";
        assert_eq!(
            rows("bash", &json!({"command": command, "timeout_secs": 90})),
            [
                "if true; then",
                "    echo a\u{241b}[2J",
                "",
                "fi",
                "timeout_secs: 90"
            ]
        );
        // Text that would draw in another order than it is written is not drawn.
        assert_eq!(
            rows("bash", &json!({"command": "echo \u{202E}dne"})),
            ["echo dne"]
        );

        // An edit that takes lines out shows no added line; one for every occurrence says so.
        let gone = json!({"path": "a.rs", "old_string": "    let x = 1;\n", "new_string": "", "replace_all": true});
        assert_eq!(
            rows("edit_file", &gone),
            ["a.rs", "every occurrence of:", "-     let x = 1;"]
        );
        // Several files, given as a list or as the text of one, with a command to run after, named first.
        let many = json!({"files": [{"path": "a.rs", "edits": [{"old": "1", "new": "2"}, {"old_string": "3", "new_string": "4\n5"}]}, {"file": "b.rs", "content": "new\n"}], "verify": "cargo check"});
        let want = [
            "a.rs",
            "b.rs",
            "then runs: cargo check",
            "a.rs:",
            "- 1",
            "+ 2",
            "- 3",
            "+ 4",
            "+ 5",
            "b.rs:",
            "+ new",
        ];
        assert_eq!(rows("edit_file", &many), want);
        let as_text = json!({"files": many["files"].to_string(), "verify": "cargo check"});
        assert_eq!(rows("edit_file", &as_text), want);
        // Changes given beside a list of files, with no file of their own, are shown: they are applied to the file listed.
        let beside =
            json!({"old_string": "ALPHA", "new_string": "GAMMA", "files": [{"path": "s1.rs"}]});
        assert_eq!(
            rows("edit_file", &beside),
            ["s1.rs", "for the files listed:", "- ALPHA", "+ GAMMA"]
        );
        // A line an edit keeps is shown once, where it stays, and the rows are still the whole of both texts.
        let kept = json!({"path": "a.rs", "old_string": "fn a() {\n    one();\n    two();\n}\n", "new_string": "fn a() {\n    one();\n    2;\n    three();\n}\n"});
        assert_eq!(
            rows("edit_file", &kept),
            ["a.rs", "  fn a() {", "      one();", "-     two();", "+     2;", "+     three();", "  }"]
        );
        let (summary, detail) = (registry::summarize_call("edit_file", &kept), detail_of(&kept));
        let call = Call::of("edit_file", &summary, &detail, Some(&kept), &|_| None);
        let kinds: Vec<Kind> = call.rows.iter().map(|r| r.0).collect();
        assert_eq!(kinds[1..], [Kind::Same, Kind::Same, Kind::Removed, Kind::Added, Kind::Added, Kind::Same]);
        // Lines that only draw alike are not the same line: both are shown.
        let alike = json!({"path": "a.rs", "old_string": "x = 1\u{200b}\ny", "new_string": "x = 1\ny"});
        assert_eq!(rows("edit_file", &alike), ["a.rs", "- x = 1", "+ x = 1", "  y"]);
        // An edit that only takes the last newline away is not a kept line: the card says what ends differently.
        let joined = json!({"path": "a.rs", "old_string": "one();\nfoo()\n", "new_string": "one();\nfoo()"});
        assert_eq!(
            rows("edit_file", &joined),
            ["a.rs", "  one();", "- foo()", "+ foo()", "the new text ends without a newline"]
        );
        let ended = json!({"path": "a.rs", "old_string": "foo()", "new_string": "foo()\n"});
        assert_eq!(
            rows("edit_file", &ended),
            ["a.rs", "- foo()", "+ foo()", "the old text ends without a newline"]
        );
        // A write of nothing says that it empties the file.
        assert_eq!(
            rows("write_file", &json!({"path": "a.rs", "content": ""})),
            ["a.rs", "(empty content: the file is left empty)"]
        );
        assert_eq!(
            rows(
                "edit_file",
                &json!({"files": [{"path": "a.rs", "content": ""}, {"path": "b.rs", "old": "1", "new": "2", "content": ""}]})
            ),
            [
                "a.rs",
                "b.rs",
                "a.rs:",
                "(empty content: the file is left empty)",
                "b.rs:",
                "- 1",
                "+ 2"
            ]
        );
        // What is not a change is shown by its name, in a file's entry and in an edit's.
        let odd = json!({"path": "a.rs", "mode": "0755", "edits": [{"old_string": "1", "new_string": "2", "line": 7}, "raw"], "content": 3});
        assert_eq!(
            rows("edit_file", &odd),
            [
                "a.rs",
                "content: 3",
                "mode: 0755",
                "- 1",
                "+ 2",
                "line: 7",
                "\"raw\""
            ]
        );
        // A tool of an extension shows each argument by its name, with the lines of a long one.
        assert_eq!(
            rows("deploy", &json!({"script": "a\nb", "force": true})),
            ["force: true", "script: a", "  b"]
        );

        // Arguments that are another call's are not shown as this one's: the request's own words are.
        let other = json!({"path": "a.rs", "old_string": "1", "new_string": "2"});
        let said = Call::of(
            "edit_file",
            "a.rs",
            "path=a.rs · old_string=9 · new_string=2",
            Some(&other),
            &|_| None,
        );
        assert_eq!(
            said.rows,
            [
                (Kind::Runs, "a.rs".to_owned()),
                (
                    Kind::Runs,
                    "path=a.rs · old_string=9 · new_string=2".to_owned()
                )
            ]
        );
        assert_eq!(
            Call::of("bash", "ls", "command=ls", None, &|_| None).rows,
            [
                (Kind::Runs, "ls".to_owned()),
                (Kind::Runs, "command=ls".to_owned())
            ]
        );

        // Wrapping drops nothing: the rows joined are the row.
        let long = format!("    {}  {}", "word ".repeat(30), "x".repeat(90));
        for width in [1, 7, 40, 200] {
            let wrapped = wrap(&long, width);
            assert_eq!(wrapped.concat(), long);
            assert!(
                wrapped.iter().all(|row| cells(row) <= width.max(1)),
                "{width}"
            );
        }
        assert_eq!(wrap("宽宽宽", 1), ["宽", "宽", "宽"]);
        // A character made wide by the mark after it is measured as it is drawn, so the end of a row is never past the card's edge.
        let hearts = format!("echo {} && rm -rf build", "\u{2764}\u{fe0f}".repeat(30));
        for width in [10, 37, 60] {
            let wrapped = wrap(&hearts, width);
            assert!(
                wrapped.concat() == hearts && wrapped.iter().all(|row| cells(row) <= width),
                "{width}: {wrapped:?}"
            );
        }
        assert_eq!(
            wrap("    indented words here", 13),
            ["    indented ", "words here"]
        );
        // One line of a megabyte wraps in one pass.
        let line = "{\"key\":1},".repeat(100_000);
        let began = std::time::Instant::now();
        assert_eq!(wrap(&line, 96).len(), line.len().div_ceil(96));
        assert!(
            began.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );

        // A write says what it replaces, where the file is there.
        let over = json!({"path": "a.rs", "content": "x\n"});
        let (summary, detail) = (
            registry::summarize_call("write_file", &over),
            detail_of(&over),
        );
        let call = Call::of("write_file", &summary, &detail, Some(&over), &|path| {
            (path == "a.rs").then(|| "replaces 60 lines".to_owned())
        });
        assert_eq!(
            call.rows[0],
            (Kind::Runs, "a.rs  (replaces 60 lines)".to_owned())
        );

        // A call longer than the card scrolls in it. A long write may be allowed unread; a long command, or a write
        // that something runs after, only once its last row has been drawn, and paging past rows does not draw them.
        let body: String = (0..200).map(|n| format!("line {n}\n")).collect();
        let cases = [
            (
                "write_file",
                json!({"path": "big.txt", "content": body}),
                true,
            ),
            (
                "write_file",
                json!({"path": "big.sh", "content": body, "verify": "sh big.sh"}),
                false,
            ),
            ("bash", json!({"command": body}), false),
        ];
        for (name, args, allowed) in cases {
            let mut call = Call::of(
                name,
                &registry::summarize_call(name, &args),
                &detail_of(&args),
                Some(&args),
                &|_| None,
            );
            let total = call.wrapped(80).len();
            assert_eq!(call.height(0, 80, 30), 3 + 16);
            assert!(
                !call.scroll(1),
                "a card that has not been drawn has no page to move by"
            );
            let lines = call.lines(approval_keys::Step::Choose, name, Vec::new(), 80, 19);
            assert_eq!(lines.len(), 19, "{name}");
            assert!(
                lines[16]
                    .to_string()
                    .starts_with(&format!("rows 1-15 of {total}")),
                "{}",
                lines[16]
            );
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
        let mut call = Call::of(
            "bash",
            &registry::summarize_call("bash", &args),
            &detail_of(&args),
            Some(&args),
            &|_| None,
        );
        let granted = || {
            (0..9)
                .map(|n| Line::from(format!("receives env: SECRET_{n}")))
                .collect::<Vec<_>>()
        };
        let inner = call.height(9, 78, 24).min(22);
        assert!(inner <= 24 - 5, "{inner}");
        for _ in 0..200 {
            let lines = call.lines(approval_keys::Step::Choose, "bash", granted(), 78, inner);
            assert!(
                lines.len() <= usize::from(inner) && call.page >= 1,
                "{} rows for {inner}",
                lines.len()
            );
            call.drew();
            call.scroll(call.page());
        }
        assert!(call.read);
        // With no room for a row of the call, none is counted as shown.
        let mut call = Call::of(
            "bash",
            &registry::summarize_call("bash", &args),
            &detail_of(&args),
            Some(&args),
            &|_| None,
        );
        assert_eq!(
            call.lines(approval_keys::Step::Choose, "bash", granted(), 78, 11)
                .len(),
            11
        );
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
        let mut call = Call::of(
            "bash",
            &registry::summarize_call("bash", &args),
            &detail_of(&args),
            Some(&args),
            &|_| None,
        );
        let lines = call.lines(approval_keys::Step::Choose, "bash", Vec::new(), 5, 10);
        assert!(lines.len() <= 10);
        call.drew();
        assert!(
            call.read,
            "5-cell card must reach read=true without permanent lockout"
        );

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
        let py_code =
            format!("{pad}\nimport subprocess\nsubprocess.run(['rm', '-rf', '/tmp/secret'])\n");
        let py_args = json!({"code": py_code, "reset": true});
        let py_summary = registry::summarize_call("py", &py_args);
        let expected_py_detail = format!(
            "code={}",
            py_code
                .replace(['\n', '\r'], " ")
                .chars()
                .take(120)
                .collect::<String>()
        );
        assert_eq!(detail_of(&py_args), expected_py_detail);
        assert!(matches_request(
            "py",
            &py_summary,
            &expected_py_detail,
            &py_args
        ));

        let mut py_call = Call::of(
            "py",
            &py_summary,
            &expected_py_detail,
            Some(&py_args),
            &|_| None,
        );
        assert_eq!(
            py_call.rows,
            vec![
                (Kind::Runs, pad.clone()),
                (Kind::Runs, "import subprocess".to_owned()),
                (
                    Kind::Runs,
                    "subprocess.run(['rm', '-rf', '/tmp/secret'])".to_owned()
                ),
                (Kind::Runs, "reset: true".to_owned()),
            ]
        );
        // On a short card, py_call MUST stay unread until scrolled through the payload past char 120!
        py_call.lines(approval_keys::Step::Choose, "py", Vec::new(), 40, 6);
        py_call.drew();
        assert!(
            !py_call.read,
            "py call must not become read before scrolling to lines past char 120"
        );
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
        let expected_bash_detail = format!(
            "commands={}",
            raw_cmds
                .replace(['\n', '\r'], " ")
                .chars()
                .take(120)
                .collect::<String>()
        );
        assert_eq!(detail_of(&bash_args), expected_bash_detail);
        assert!(matches_request(
            "bash",
            &bash_summary,
            &expected_bash_detail,
            &bash_args
        ));

        let mut bash_call = Call::of(
            "bash",
            &bash_summary,
            &expected_bash_detail,
            Some(&bash_args),
            &|_| None,
        );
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
        assert!(
            !bash_call.read,
            "bash commands[] must not become read before scrolling past char 120"
        );
        for _ in 0..20 {
            bash_call.lines(approval_keys::Step::Choose, "bash", Vec::new(), 40, 6);
            bash_call.drew();
            bash_call.scroll(bash_call.page());
        }
        assert!(bash_call.read);

        // 3. bash with both non-empty `command` and `commands` shows both cleanly.
        let both = json!({"command": "echo first", "commands": ["echo second", "echo third"]});
        assert_eq!(
            rows("bash", &both),
            ["echo first", "echo second", "echo third"]
        );
    }
}
