use std::path::Path;
use std::sync::Arc;

use ignore::WalkBuilder;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;
use crate::ui::text::clip;

pub const MAX_VISIBLE: usize = 6;
const MAX_FILES: usize = 20_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub args: &'static str,
    pub description: &'static str,
    pub submits: bool,
}

const fn command(
    name: &'static str,
    args: &'static str,
    description: &'static str,
    submits: bool,
) -> CommandSpec {
    CommandSpec {
        name,
        args,
        description,
        submits,
    }
}

pub const COMMANDS: &[CommandSpec] = &[
    command("help", "", "keybindings and commands", true),
    command(
        "login",
        "[provider]",
        "sign in or configure a provider",
        true,
    ),
    command(
        "logout",
        "[provider]",
        "remove saved provider credentials",
        true,
    ),
    command(
        "model",
        "[id]",
        "pick a configured model or use an exact id",
        true,
    ),
    command(
        "effort",
        "[level]",
        "choose reasoning effort (model-dependent)",
        true,
    ),
    command(
        "provider",
        "[name]",
        "pick a configured provider and model",
        false,
    ),
    command(
        "permissions",
        "[auto|ask|readonly]",
        "choose saved project permissions",
        true,
    ),
    command(
        "approvals",
        "auto|ask|readonly",
        "alias for /permissions",
        false,
    ),
    command("new", "", "start a fresh session", true),
    command("clear", "", "alias for /new", true),
    command(
        "fork",
        "",
        "branch this session into a new one and switch to it",
        true,
    ),
    command(
        "rewind",
        "[turn]",
        "list the turns, or branch at the end of one and switch to it",
        false,
    ),
    command(
        "resume",
        "",
        "pick an earlier session in this project",
        true,
    ),
    command("copy", "", "copy the latest assistant response", true),
    command(
        "diff",
        "[all]",
        "files the edit and write tools changed · all: the combined diff",
        true,
    ),
    command(
        "gate",
        "[check|off]",
        "hold each turn's end to a check · alone: the gate's state · off: remove it",
        false,
    ),
    command(
        "export",
        "[path]",
        "write the whole transcript to a markdown file",
        true,
    ),
    command("tools", "", "list tools frozen for this session", true),
    command("skills", "", "list skills frozen for this session", true),
    command(
        "memory",
        "",
        "list what the agent remembers in this project",
        true,
    ),
    command(
        "reload",
        "",
        "re-freeze tools, skills, and prompt from current config",
        true,
    ),
    command(
        "compact",
        "",
        "prune history to the compacted target now",
        true,
    ),
    command(
        "context",
        "",
        "prompt token costs, cache hits, and budget",
        true,
    ),
    command(
        "status",
        "",
        "endpoint, cache, tokens, performance, privacy, and network details",
        true,
    ),
    command(
        "usage",
        "",
        "tokens this session sent, of which cached, and received",
        true,
    ),
    command(
        "cost",
        "",
        "alias for /usage (tokens only, no prices)",
        true,
    ),
    command(
        "update",
        "",
        "update to the latest release and resume this session",
        true,
    ),
    command(
        "quit",
        "",
        "exit, leaving a saved session's last answer and resume command (/exit too)",
        true,
    ),
];

pub const TEMPLATE_WINS: &[&str] = &["diff", "gate"];

pub fn shadows_templates(name: &str) -> bool {
    COMMANDS.iter().any(|spec| spec.name == name) && !TEMPLATE_WINS.contains(&name)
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
    let (mut count, mut cursor_byte) = (0usize, line.len());
    for (b, _) in line.char_indices() {
        if count == col {
            cursor_byte = b;
            break;
        }
        count += 1;
    }
    let col = col.min(count);
    let mut start = col;
    let mut start_byte = 0usize;
    for (b, c) in line[..cursor_byte].char_indices().rev() {
        if c.is_whitespace() {
            start_byte = b + c.len_utf8();
            break;
        }
        start -= 1;
    }
    let token = &line[start_byte..cursor_byte];
    if first_row && start == 0 {
        if let Some(query) = token.strip_prefix('/') {
            if query
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            {
                return Some((Kind::Slash, start, query.to_string()));
            }
        }
    }
    if let Some(query) = token.strip_prefix('@') {
        return Some((Kind::File, start, query.to_string()));
    }
    None
}

pub fn slash_items(query: &str, templates: &[(String, String)]) -> Vec<Item> {
    let mut items: Vec<Item> = templates
        .iter()
        .filter(|(name, _)| name.starts_with(query) && !shadows_templates(name))
        .map(|(name, desc)| Item {
            insert: format!("/{name} "),
            label: format!("/{name}"),
            detail: if desc.is_empty() {
                "prompt template".to_string()
            } else {
                format!("{desc} · template")
            },
            submits: false,
        })
        .collect();
    items.extend(
        COMMANDS
            .iter()
            .filter(|spec| spec.name.starts_with(query) && !taken_by_template(spec.name, templates))
            .map(|spec| Item {
                insert: if spec.submits {
                    format!("/{}", spec.name)
                } else {
                    format!("/{} ", spec.name)
                },
                label: format!("/{}", spec.name),
                detail: if spec.args.is_empty() {
                    spec.description.to_string()
                } else {
                    format!("{} · {}", spec.args, spec.description)
                },
                submits: spec.submits,
            }),
    );
    items
}

pub fn file_items(files: &Arc<Vec<String>>, query: &str) -> (Vec<Item>, usize) {
    let mut scored: Vec<(i32, &String)> = files
        .iter()
        .filter_map(|path| fuzzy_score(path, query).map(|s| (s, path)))
        .collect();
    let total_matches = scored.len();
    let keep = MAX_VISIBLE * 3;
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
    let items = scored
        .into_iter()
        .map(|(_, path)| Item {
            insert: format!("@{path} "),
            label: path.clone(),
            detail: String::new(),
            submits: false,
        })
        .collect();
    (items, total_matches)
}

pub fn fuzzy_score(path: &str, query: &str) -> Option<i32> {
    if query.is_empty() {
        return Some(0);
    }
    let name_start = path.rfind('/').map_or(0, |i| i + 1);
    let mut score = 0i32;
    let mut chars = path.char_indices();
    let mut prev: Option<char> = None;
    let mut last_hit: Option<usize> = None;
    'query: for nc in query.chars().map(|c| c.to_ascii_lowercase()) {
        for (at, c) in chars.by_ref() {
            let lc = c.to_ascii_lowercase();
            if lc == nc {
                score += 1;
                if at >= name_start {
                    score += 8;
                }
                if last_hit == Some(at) {
                    score += 6;
                }
                if matches!(prev, None | Some('/' | '_' | '-' | '.')) {
                    score += 4;
                }
                last_hit = Some(at + c.len_utf8());
                prev = Some(lc);
                continue 'query;
            }
            prev = Some(lc);
        }
        return None;
    }
    Some(score)
}

pub fn scan_files(root: &Path) -> Vec<String> {
    let mut out = Vec::new();
    let walker = WalkBuilder::new(root)
        .hidden(true)
        .follow_links(false)
        .build();
    for entry in walker.flatten() {
        if !entry.file_type().is_some_and(|t| t.is_file()) {
            continue;
        }
        if let Ok(rel) = entry.path().strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
            if out.len() >= MAX_FILES {
                break;
            }
        }
    }
    let mut keyed: Vec<(usize, String)> = out
        .into_iter()
        .map(|p| (p.matches('/').count(), p))
        .collect();
    keyed.sort_unstable();
    keyed.into_iter().map(|(_, p)| p).collect()
}

pub fn render_lines(popup: &Popup, width: u16, indexing: bool) -> Vec<Line<'static>> {
    let width = width as usize;
    if indexing {
        return vec![Line::from(Span::styled(
            "  indexing files…",
            theme::DIM_ITALIC,
        ))];
    }
    if popup.items.is_empty() {
        return vec![Line::from(Span::styled("  no matches", theme::DIM_ITALIC))];
    }
    let visible = popup.items.len().min(MAX_VISIBLE);
    let first = popup
        .selected
        .saturating_sub(visible - 1)
        .min(popup.items.len().saturating_sub(visible));
    let mut lines = Vec::with_capacity(visible);
    for (i, item) in popup.items.iter().enumerate().skip(first).take(visible) {
        let selected = i == popup.selected;
        let marker = if selected {
            Span::styled("▸ ", Style::new().fg(theme::ACCENT))
        } else {
            Span::raw("  ")
        };
        let label_style = if selected {
            theme::ACCENT_BOLD
        } else {
            Style::new()
        };
        let label = clip(&item.label, width.saturating_sub(4));
        let label_width = crate::ui::text::width(&label);
        let mut spans = vec![marker, Span::styled(label, label_style)];
        if !item.detail.is_empty() {
            let room = width.saturating_sub(label_width + 6);
            if room > 4 {
                spans.push(Span::styled(
                    format!("  {}", clip(&item.detail, room)),
                    Style::new().fg(theme::DIM),
                ));
            }
        }
        lines.push(Line::from(spans));
    }
    if popup.total_matches > visible {
        lines.push(Line::from(Span::styled(
            format!("  … {} more (keep typing)", popup.total_matches - visible),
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
        for c in COMMANDS { assert!(seen.insert(c.name)); }
        let tmpl = vec![("review".into(), "r".into()), ("help".into(), "shadow".into())];
        let items = slash_items("", &tmpl);
        assert!(items.iter().any(|i| i.label == "/review") && items.iter().filter(|i| i.label == "/help").count() == 1);
        assert_eq!(slash_items("zz", &[]).len(), 0);
        assert!(slash_items("comp", &[]).iter().any(|i| i.label == "/compact" && i.submits));
        assert!(slash_items("pro", &[]).iter().any(|i| i.label == "/provider" && !i.submits));

        let mut p = Popup { kind: Kind::Slash, items: slash_items("m", &[]), selected: 0, token_start: 0, token_len: 2, total_matches: 2 };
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
        assert!(scanned.contains(&"src/a.rs".to_string()) && !scanned.iter().any(|f| f.starts_with("target")));
        let _ = std::fs::remove_dir_all(dir);

        let score_ref = |path: &str, q: &str| -> Option<i32> {
            let hay: Vec<char> = path.chars().map(|c| c.to_ascii_lowercase()).collect();
            let ns = path.rfind('/').map(|i| path[..=i].chars().count()).unwrap_or(0);
            let (mut s, mut hi, mut prev) = (0i32, 0usize, None);
            for nc in q.chars().map(|c| c.to_ascii_lowercase()) {
                let at = (hi..hay.len()).find(|&i| hay[i] == nc)?;
                s += 1 + i32::from(at >= ns) * 8 + i32::from(prev == Some(at.wrapping_sub(1))) * 6;
                if at == 0 || matches!(hay.get(at.wrapping_sub(1)), Some('/' | '_' | '-' | '.')) { s += 4; }
                (prev, hi) = (Some(at), at + 1);
            }
            Some(s)
        };
        for path in ["src/app.rs", "deep/UPPER_case/Mixed-Name.md", "docs/héllo.md", "漢字/ファイル.rs"] {
            for q in ["", "a", "app", "APP", "é", "ファ", "zz", "/"] {
                assert_eq!(fuzzy_score(path, q), score_ref(path, q));
            }
        }
        let files: Arc<Vec<String>> = Arc::new((0..300).map(|i| format!("d{}/f{:03}.rs", i % 5, i)).chain(["app.rs".into(), "src/app.rs".into()]).collect());
        for q in ["", "app", "f0", "rs"] {
            let (got_it, tot) = file_items(&files, q);
            let mut rf: Vec<_> = files.iter().filter_map(|p| fuzzy_score(p, q).map(|s| (s, p))).collect();
            assert_eq!(tot, rf.len());
            rf.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.len().cmp(&b.1.len())).then_with(|| a.1.cmp(b.1)));
            assert_eq!(got_it.into_iter().map(|i| i.label).collect::<Vec<_>>(), rf.into_iter().take(MAX_VISIBLE * 3).map(|(_, p)| p.clone()).collect::<Vec<_>>());
        }

        let trig_ref = |line: &str, col: usize, first: bool| -> Option<(Kind, usize, String)> {
            let cs: Vec<char> = line.chars().collect();
            let col = col.min(cs.len());
            let mut s = col;
            while s > 0 && !cs[s - 1].is_whitespace() { s -= 1; }
            let tok: String = cs[s..col].iter().collect();
            if first && s == 0 {
                if let Some(q) = tok.strip_prefix('/').filter(|q| q.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))) {
                    return Some((Kind::Slash, 0, q.into()));
                }
            }
            tok.strip_prefix('@').map(|q| (Kind::File, s, q.into()))
        };
        for line in ["", "/mo", "/a.b", "say /mo", "see @src/ma", "a@b", "héllo @wörld/ファイル.rs x"] {
            for col in 0..=line.chars().count() + 1 {
                for first in [true, false] { assert_eq!(trigger(line, col, first), trig_ref(line, col, first)); }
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
