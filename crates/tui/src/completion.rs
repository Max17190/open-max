use std::path::Path;
use std::sync::Arc;

use ignore::WalkBuilder;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::{theme, ui::text::clip};

pub const MAX_VISIBLE: usize = 6;
const MAX_FILES: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
    pub submits: bool,
}
macro_rules! cmds {
    ($($n:literal, $a:literal, $d:literal, $s:literal;)*) => {
        &[$(CommandSpec { name: $n, args: $a, description: $d, submits: $s }),*]
    };
}
pub const COMMANDS: &[CommandSpec] = cmds! {
    "help", "", "keybindings and commands", true;
    "login", "[provider]", "sign in or configure a provider", true;
    "logout", "[provider]", "remove saved provider credentials", true;
    "model", "[id]", "pick a configured model or use an exact id", true;
    "effort", "[level]", "choose reasoning effort (model-dependent)", true;
    "provider", "[name]", "pick a configured provider and model", false;
    "permissions", "[auto|ask|readonly]", "choose saved project permissions", true;
    "approvals", "auto|ask|readonly", "alias for /permissions", false;
    "new", "", "start a fresh session", true;
    "clear", "", "alias for /new", true;
    "fork", "", "branch this session into a new one and switch to it", true;
    "rewind", "[turn]", "list the turns, or branch at the end of one and switch to it", false;
    "resume", "", "pick an earlier session in this project", true;
    "copy", "", "copy the latest assistant response", true;
    "diff", "[all]", "files the edit and write tools changed · all: the combined diff", true;
    "gate", "[check|off]", "hold each turn's end to a check · alone: the gate's state · off: remove it", false;
    "export", "[path]", "write the whole transcript to a markdown file", true;
    "tools", "", "list tools frozen for this session", true;
    "skills", "", "list skills frozen for this session", true;
    "memory", "", "list what the agent remembers in this project", true;
    "reload", "", "re-freeze tools, skills, and prompt from current config", true;
    "compact", "", "prune history to the compacted target now", true;
    "context", "", "prompt token costs, cache hits, and budget", true;
    "status", "", "endpoint, cache, tokens, performance, privacy, and network details", true;
    "usage", "", "tokens this session sent, of which cached, and received", true;
    "cost", "", "alias for /usage (tokens only, no prices)", true;
    "update", "", "update to the latest release and resume this session", true;
    "quit", "", "exit, leaving a saved session's last answer and resume command (/exit too)", true;
};
pub const TEMPLATE_WINS: &[&str] = &["diff", "gate"];
pub fn shadows_templates(name: &str) -> bool {
    COMMANDS.iter().any(|s| s.name == name) && !TEMPLATE_WINS.contains(&name)
}
pub fn taken_by_template(name: &str, templates: &[(String, String)]) -> bool {
    TEMPLATE_WINS.contains(&name) && templates.iter().any(|(t, _)| t == name)
}
impl CommandSpec {
    pub fn usage(self) -> String {
        if self.args.is_empty() {
            format!("/{}", self.name)
        } else {
            format!("/{} {}", self.name, self.args)
        }
    }
}
#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Slash,
    File,
}
#[derive(Clone)]
pub struct Item {
    pub insert: String,
    pub label: String,
    pub detail: String,
    pub submits: bool,
}
pub struct Popup {
    pub kind: Kind,
    pub items: Vec<Item>,
    pub selected: usize,
    pub token_start: usize,
    pub token_len: usize,
    pub total_matches: usize,
}
impl Popup {
    pub fn next(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + 1) % self.items.len();
        }
    }
    pub fn prev(&mut self) {
        if !self.items.is_empty() {
            self.selected = (self.selected + self.items.len() - 1) % self.items.len();
        }
    }
    pub fn selected_item(&self) -> Option<&Item> {
        self.items.get(self.selected)
    }
}
pub fn trigger(line: &str, col: usize, first_row: bool) -> Option<(Kind, usize, String)> {
    let end = line.char_indices().enumerate().find(|&(i, _)| i == col);
    let (eb, col) = end.map_or_else(
        || (line.len(), line.chars().count()),
        |(_, (b, _))| (b, col),
    );
    let ws = line[..eb]
        .char_indices()
        .rev()
        .enumerate()
        .find(|(_, (_, c))| c.is_whitespace());
    let (sb, start) = ws.map_or((0, 0), |(k, (b, c))| (b + c.len_utf8(), col - k));
    let tok = &line[sb..eb];
    let ok = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    if first_row && start == 0 {
        if let Some(q) = tok.strip_prefix('/').filter(|q| q.bytes().all(ok)) {
            return Some((Kind::Slash, 0, q.into()));
        }
    }
    tok.strip_prefix('@').map(|q| (Kind::File, start, q.into()))
}
pub fn slash_items(query: &str, templates: &[(String, String)]) -> Vec<Item> {
    let mut out = Vec::new();
    for (n, d) in templates {
        if n.starts_with(query) && !shadows_templates(n) {
            let detail = if d.is_empty() {
                "prompt template".into()
            } else {
                format!("{d} · template")
            };
            out.push(Item {
                insert: format!("/{n} "),
                label: format!("/{n}"),
                detail,
                submits: false,
            });
        }
    }
    for s in COMMANDS {
        if s.name.starts_with(query) && !taken_by_template(s.name, templates) {
            let sp = [" ", ""][usize::from(s.submits)];
            let detail = if s.args.is_empty() {
                s.description.into()
            } else {
                format!("{} · {}", s.args, s.description)
            };
            out.push(Item {
                insert: format!("/{}{sp}", s.name),
                label: format!("/{}", s.name),
                detail,
                submits: s.submits,
            });
        }
    }
    out
}
pub fn file_items(files: &Arc<Vec<String>>, query: &str) -> (Vec<Item>, usize) {
    let mut scored: Vec<_> = files
        .iter()
        .filter_map(|p| fuzzy_score(p, query).map(|s| (s, p)))
        .collect();
    let (total, keep) = (scored.len(), MAX_VISIBLE * 3);
    let rank = |a: &(i32, &String), b: &(i32, &String)| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.len().cmp(&b.1.len()))
            .then_with(|| a.1.cmp(b.1))
    };
    if scored.len() > keep {
        scored.select_nth_unstable_by(keep - 1, rank);
        scored.truncate(keep);
    }
    scored.sort_unstable_by(rank);
    let mk = |(_, p): (i32, &String)| Item {
        insert: format!("@{p} "),
        label: p.clone(),
        detail: String::new(),
        submits: false,
    };
    (scored.into_iter().map(mk).collect(), total)
}
pub fn fuzzy_score(path: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let ns = path.rfind('/').map_or(0, |i| i + 1);
    let (mut score, mut chars, mut prev, mut hit_end) = (0i32, path.char_indices(), None, None);
    'q: for nc in query.chars().map(|c| c.to_ascii_lowercase()) {
        for (at, c) in chars.by_ref() {
            let lc = c.to_ascii_lowercase();
            let hit = lc == nc;
            if hit {
                let bound = matches!(prev, None | Some('/' | '_' | '-' | '.'));
                score += 1
                    + i32::from(at >= ns) * 8
                    + i32::from(hit_end == Some(at)) * 6
                    + i32::from(bound) * 4;
                hit_end = Some(at + c.len_utf8());
            }
            prev = Some(lc);
            if hit {
                continue 'q;
            }
        }
        return None;
    }
    Some(score)
}
pub fn scan_files(root: &Path) -> Vec<String> {
    let mut keyed = Vec::new();
    for e in WalkBuilder::new(root)
        .hidden(true)
        .follow_links(false)
        .build()
        .flatten()
    {
        if !e.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Ok(rel) = e.path().strip_prefix(root) {
            let p = rel.to_string_lossy().replace('\\', "/");
            keyed.push((p.matches('/').count(), p));
            if keyed.len() >= MAX_FILES {
                break;
            }
        }
    }
    keyed.sort_unstable();
    keyed.into_iter().map(|(_, p)| p).collect()
}
pub fn render_lines(popup: &Popup, width: u16, indexing: bool) -> Vec<Line<'static>> {
    let w = width as usize;
    if indexing || popup.items.is_empty() {
        let msg = ["  no matches", "  indexing files…"][usize::from(indexing)];
        return vec![Line::from(Span::styled(msg, theme::DIM_ITALIC))];
    }
    let vis = popup.items.len().min(MAX_VISIBLE);
    let first = popup
        .selected
        .saturating_sub(vis - 1)
        .min(popup.items.len().saturating_sub(vis));
    let mut lines = Vec::with_capacity(vis + 1);
    for (i, item) in popup.items.iter().enumerate().skip(first).take(vis) {
        let sel = i == popup.selected;
        let mk = if sel {
            Span::styled("▸ ", Style::new().fg(theme::ACCENT))
        } else {
            Span::raw("  ")
        };
        let st = [Style::new(), theme::ACCENT_BOLD][usize::from(sel)];
        let lbl = clip(&item.label, w.saturating_sub(4));
        let room = w.saturating_sub(crate::ui::text::width(&lbl) + 6);
        let mut spans = vec![mk, Span::styled(lbl, st)];
        if !item.detail.is_empty() && room > 4 {
            spans.push(Span::styled(
                format!("  {}", clip(&item.detail, room)),
                Style::new().fg(theme::DIM),
            ));
        }
        lines.push(Line::from(spans));
    }
    if popup.total_matches > vis {
        lines.push(Line::from(Span::styled(
            format!("  … {} more (keep typing)", popup.total_matches - vis),
            theme::DIM_ITALIC,
        )));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_templates_popup_scan_fuzzy_and_trigger_oracles() {
        let mut seen = std::collections::HashSet::new();
        for c in COMMANDS {
            assert!(seen.insert(c.name));
        }
        let tmpl = vec![
            ("review".into(), "r".into()),
            ("help".into(), "shadow".into()),
        ];
        let items = slash_items("", &tmpl);
        assert!(
            items.iter().any(|i| i.label == "/review")
                && items.iter().filter(|i| i.label == "/help").count() == 1
        );
        assert_eq!(slash_items("zz", &[]).len(), 0);
        assert!(slash_items("comp", &[])
            .iter()
            .any(|i| i.label == "/compact" && i.submits));
        assert!(slash_items("pro", &[])
            .iter()
            .any(|i| i.label == "/provider" && !i.submits));

        let mut p = Popup {
            kind: Kind::Slash,
            items: slash_items("m", &[]),
            selected: 0,
            token_start: 0,
            token_len: 2,
            total_matches: 2,
        };
        let n = p.items.len();
        p.prev();
        assert_eq!(p.selected, n - 1);
        p.next();
        assert_eq!(p.selected, 0);

        let dir = crate::test_temp_dir("openmax-completion");
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join(".gitignore"), "target/\n").unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::create_dir_all(dir.join("target")).unwrap();
        std::fs::write(dir.join("src/a.rs"), "").unwrap();
        std::fs::write(dir.join("target/b.rs"), "").unwrap();
        let scanned = scan_files(&dir);
        assert!(
            scanned.contains(&"src/a.rs".to_string())
                && !scanned.iter().any(|f| f.starts_with("target"))
        );
        let _ = std::fs::remove_dir_all(dir);

        let score_ref = |path: &str, q: &str| -> Option<i32> {
            let hay: Vec<char> = path.chars().map(|c| c.to_ascii_lowercase()).collect();
            let ns = path
                .rfind('/')
                .map(|i| path[..=i].chars().count())
                .unwrap_or(0);
            let (mut s, mut hi, mut prev) = (0i32, 0usize, None);
            for nc in q.chars().map(|c| c.to_ascii_lowercase()) {
                let at = (hi..hay.len()).find(|&i| hay[i] == nc)?;
                s += 1 + i32::from(at >= ns) * 8 + i32::from(prev == Some(at.wrapping_sub(1))) * 6;
                if at == 0 || matches!(hay.get(at.wrapping_sub(1)), Some('/' | '_' | '-' | '.')) {
                    s += 4;
                }
                (prev, hi) = (Some(at), at + 1);
            }
            Some(s)
        };
        for path in [
            "src/app.rs",
            "deep/UPPER_case/Mixed-Name.md",
            "docs/héllo.md",
            "漢字/ファイル.rs",
        ] {
            for q in ["", "a", "app", "APP", "é", "ファ", "zz", "/"] {
                assert_eq!(fuzzy_score(path, q), score_ref(path, q));
            }
        }
        let files: Arc<Vec<String>> = Arc::new(
            (0..300)
                .map(|i| format!("d{}/f{:03}.rs", i % 5, i))
                .chain(["app.rs".into(), "src/app.rs".into()])
                .collect(),
        );
        for q in ["", "app", "f0", "rs"] {
            let (got_it, tot) = file_items(&files, q);
            let mut rf: Vec<_> = files
                .iter()
                .filter_map(|p| fuzzy_score(p, q).map(|s| (s, p)))
                .collect();
            assert_eq!(tot, rf.len());
            rf.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.len().cmp(&b.1.len()))
                    .then_with(|| a.1.cmp(b.1))
            });
            assert_eq!(
                got_it.into_iter().map(|i| i.label).collect::<Vec<_>>(),
                rf.into_iter()
                    .take(MAX_VISIBLE * 3)
                    .map(|(_, p)| p.clone())
                    .collect::<Vec<_>>()
            );
        }

        let trig_ref = |line: &str, col: usize, first: bool| -> Option<(Kind, usize, String)> {
            let cs: Vec<char> = line.chars().collect();
            let col = col.min(cs.len());
            let mut s = col;
            while s > 0 && !cs[s - 1].is_whitespace() {
                s -= 1;
            }
            let tok: String = cs[s..col].iter().collect();
            if first && s == 0 {
                if let Some(q) = tok.strip_prefix('/').filter(|q| {
                    q.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                }) {
                    return Some((Kind::Slash, 0, q.into()));
                }
            }
            tok.strip_prefix('@').map(|q| (Kind::File, s, q.into()))
        };
        for line in [
            "",
            "/mo",
            "/a.b",
            "say /mo",
            "see @src/ma",
            "a@b",
            "héllo @wörld/ファイル.rs x",
        ] {
            for col in 0..=line.chars().count() + 1 {
                for first in [true, false] {
                    assert_eq!(trigger(line, col, first), trig_ref(line, col, first));
                }
            }
        }
    }

    #[test]
    fn render_lines_bounds_scroll_to_items_len_without_underflow() {
        let mk_items = |n: usize| -> Vec<Item> {
            (0..n)
                .map(|i| Item {
                    insert: format!("@f{i} "),
                    label: format!("f{i}.rs"),
                    detail: String::new(),
                    submits: false,
                })
                .collect()
        };

        // total_matches < visible must not underflow.
        let under = Popup {
            kind: Kind::File,
            items: mk_items(4),
            selected: 3,
            token_start: 0,
            token_len: 1,
            total_matches: 1,
        };
        let lines = render_lines(&under, 40, false);
        assert_eq!(lines.len(), 4);

        // total_matches > items.len() with high selected must still slice within items.
        let capped = Popup {
            kind: Kind::File,
            items: mk_items(MAX_VISIBLE * 3),
            selected: 50,
            token_start: 0,
            token_len: 1,
            total_matches: 100,
        };
        let lines = render_lines(&capped, 40, false);
        assert_eq!(lines.len(), MAX_VISIBLE + 1);
    }
}
