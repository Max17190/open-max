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
        .min(popup.total_matches - visible);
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
    use ratatui::style::Modifier;

    #[test]
    fn slash_triggers_only_at_message_start() {
        assert!(matches!(trigger("/mo", 3, true), Some((Kind::Slash, 0, q)) if q == "mo"));
        assert!(trigger("/mo", 3, false).is_none());
        assert!(trigger("say /mo", 7, true).is_none());
        assert!(trigger("/model foo", 10, true).is_none());
    }

    #[test]
    fn at_triggers_anywhere() {
        let got = trigger("look at @src/ma", 15, true);
        assert!(matches!(got, Some((Kind::File, 8, q)) if q == "src/ma"));
        assert!(matches!(trigger("@", 1, false), Some((Kind::File, 0, q)) if q.is_empty()));
        assert!(trigger("email me a@b", 12, true).is_none());
    }

    #[test]
    fn slash_items_filter_by_prefix() {
        let items = slash_items("mo", &[]);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["/model"]);
        assert_eq!(items[0].insert, "/model");
        assert!(items[0].submits);
    }

    #[test]
    fn slash_items_append_templates_but_never_shadow_builtins() {
        let templates = vec![
            ("fix-issue".to_string(), "fix a GitHub issue".to_string()),
            ("new".to_string(), "shadowed by the builtin".to_string()),
        ];
        let items = slash_items("", &templates);
        let labels: Vec<&str> = items.iter().map(|i| i.label.as_str()).collect();
        assert!(labels.contains(&"/fix-issue"));
        assert_eq!(labels.iter().filter(|l| **l == "/new").count(), 1);
        let tmpl = items.iter().find(|i| i.label == "/fix-issue").unwrap();
        assert_eq!(tmpl.insert, "/fix-issue ");
        assert!(!tmpl.submits);
        assert!(tmpl.detail.contains("template"));
        assert!(slash_items("fix", &templates)
            .iter()
            .any(|i| i.label == "/fix-issue"));
        assert!(!slash_items("zz", &templates)
            .iter()
            .any(|i| i.label == "/fix-issue"));
    }

    #[test]
    fn templates_lead_the_browse_list() {
        let templates = vec![("deploy".to_string(), "ship it".to_string())];
        let items = slash_items("", &templates);
        assert_eq!(items[0].label, "/deploy");
        assert!(items.iter().skip(1).any(|i| i.label == "/help"));
    }

    #[test]
    fn fuzzy_prefers_filename_and_runs() {
        let files = Arc::new(vec![
            "src/app.rs".to_string(),
            "crates/tui/src/main.rs".to_string(),
            "assets/apple.png".to_string(),
        ]);
        let (items, total) = file_items(&files, "app");
        assert_eq!(total, 2, "main.rs and app.rs both match");
        assert_eq!(items[0].label, "src/app.rs");
        assert_eq!(items[0].insert, "@src/app.rs ");
    }

    #[test]
    fn the_more_footer_counts_all_matches_not_the_cap() {
        let files = Arc::new(
            (0..100)
                .map(|i| format!("src/file_{i:03}.rs"))
                .collect::<Vec<_>>(),
        );
        let (items, total) = file_items(&files, "file");
        assert_eq!(items.len(), MAX_VISIBLE * 3);
        assert_eq!(total, 100);
        let p = Popup {
            kind: Kind::File,
            items,
            selected: 0,
            token_start: 0,
            token_len: 1,
            total_matches: total,
        };
        let lines = render_lines(&p, 80, false);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(text.contains("… 94 more"), "{text}");
    }

    #[test]
    fn one_match_over_the_cap_drops_only_the_lowest_ranked() {
        let keep = MAX_VISIBLE * 3;
        let files = Arc::new(
            (0..=keep)
                .map(|i| format!("src/file_{i:03}.rs"))
                .collect::<Vec<_>>(),
        );
        let (items, total) = file_items(&files, "file");
        assert_eq!(total, keep + 1);
        let labels: Vec<&str> = items.iter().map(|item| item.label.as_str()).collect();
        assert_eq!(labels, files[..keep]);
    }

    #[test]
    fn fuzzy_rejects_non_subsequences() {
        assert!(fuzzy_score("src/app.rs", "zzz").is_none());
        assert!(fuzzy_score("src/app.rs", "sar").is_some());
    }

    #[test]
    fn slash_names_take_dashes_and_underscores_and_nothing_else() {
        assert!(
            matches!(trigger("/fix-issue", 10, true), Some((Kind::Slash, 0, q)) if q == "fix-issue")
        );
        assert!(
            matches!(trigger("/my_check", 9, true), Some((Kind::Slash, 0, q)) if q == "my_check")
        );
        assert!(trigger("/a.b", 4, true).is_none());
    }

    #[test]
    fn scan_files_lists_every_file_shallowest_first() {
        let dir = crate::test_temp_dir("openmax-scan-files");
        std::fs::create_dir_all(dir.join("src/ui")).unwrap();
        for file in ["src/ui/view.rs", "README.md", "src/main.rs"] {
            std::fs::write(dir.join(file), "").unwrap();
        }
        assert_eq!(
            scan_files(&dir),
            ["README.md", "src/main.rs", "src/ui/view.rs"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_detail_takes_the_room_its_label_leaves() {
        let popup = Popup {
            kind: Kind::Slash,
            items: vec![Item {
                insert: "/abc".into(),
                label: "abc".into(),
                detail: "x".repeat(100),
                submits: false,
            }],
            selected: 0,
            token_start: 0,
            token_len: 1,
            total_matches: 1,
        };
        let detail = |width: u16| {
            let lines = render_lines(&popup, width, false);
            lines[0].spans.get(2).map(|span| span.content.to_string())
        };
        assert_eq!(detail(40), Some(format!("  {}…", "x".repeat(30))));
        assert_eq!(detail(14), Some("  xxxx…".to_string()));
        assert_eq!(detail(13), None);
    }

    #[test]
    fn popup_selection_wraps() {
        let items = slash_items("", &[]);
        let total_matches = items.len();
        let mut p = Popup {
            kind: Kind::Slash,
            items,
            selected: 0,
            token_start: 0,
            token_len: 1,
            total_matches,
        };
        p.prev();
        assert_eq!(p.selected, p.items.len() - 1);
        p.next();
        assert_eq!(p.selected, 0);
    }

    #[test]
    fn render_windows_around_selection() {
        let items = slash_items("", &[]);
        let total_matches = items.len();
        let mut p = Popup {
            kind: Kind::Slash,
            items,
            selected: 0,
            token_start: 0,
            token_len: 1,
            total_matches,
        };
        p.selected = p.items.len() - 1;
        let lines = render_lines(&p, 80, false);
        assert!(lines.len() <= MAX_VISIBLE + 1);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(text.contains("/quit"));
        let marked: Vec<_> = lines
            .iter()
            .filter(|line| line.spans.first().is_some_and(|span| span.content == "▸ "))
            .collect();
        assert_eq!(marked.len(), 1);
        assert!(marked[0].spans[1]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
    }

    fn fuzzy_score_reference(path: &str, query: &str) -> Option<i32> {
        if query.is_empty() {
            return Some(0);
        }
        let hay: Vec<char> = path.chars().map(|c| c.to_ascii_lowercase()).collect();
        let needle: Vec<char> = query.chars().map(|c| c.to_ascii_lowercase()).collect();
        let name_start = path
            .rfind('/')
            .map(|i| path[..=i].chars().count())
            .unwrap_or(0);
        let mut score = 0i32;
        let mut hi = 0usize;
        let mut prev_hit: Option<usize> = None;
        for &nc in &needle {
            let mut found = None;
            while hi < hay.len() {
                if hay[hi] == nc {
                    found = Some(hi);
                    break;
                }
                hi += 1;
            }
            let at = found?;
            score += 1;
            if at >= name_start {
                score += 8;
            }
            if prev_hit == Some(at.wrapping_sub(1)) {
                score += 6;
            }
            if at == 0
                || matches!(
                    hay.get(at.wrapping_sub(1)),
                    Some('/') | Some('_') | Some('-') | Some('.')
                )
            {
                score += 4;
            }
            prev_hit = Some(at);
            hi = at + 1;
        }
        Some(score)
    }

    #[test]
    fn streaming_fuzzy_score_matches_the_char_table_oracle() {
        let paths = [
            "src/app.rs",
            "crates/tui/src/main.rs",
            "assets/apple.png",
            "a",
            "no_slash_at_all.txt",
            "deep/UPPER_case/Mixed-Name.File.md",
            "docs/héllo wörld.md",
            "漢字/ファイル.rs",
            "dot.at.end.",
            "//odd//empty//segments",
        ];
        let queries = [
            "", "a", "app", "sar", "APP", "main", "rs", "é", "ファ", "zz", ".", "/", "_",
            "deep.md", "xyz",
        ];
        for path in paths {
            for query in queries {
                assert_eq!(
                    fuzzy_score(path, query),
                    fuzzy_score_reference(path, query),
                    "diverged on ({path:?}, {query:?})"
                );
            }
        }
    }

    fn trigger_reference(line: &str, col: usize, first_row: bool) -> Option<(Kind, usize, String)> {
        let chars: Vec<char> = line.chars().collect();
        let col = col.min(chars.len());
        let mut start = col;
        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }
        let token: String = chars[start..col].iter().collect();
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

    #[test]
    fn bounded_trigger_matches_the_char_table_oracle() {
        let lines = [
            "",
            "/mo",
            "/model foo",
            "say /mo",
            "look at @src/ma",
            "email me a@b",
            "@",
            "héllo @wörld/ファイル.rs tail",
            "  @indent",
            "@a @b @c",
        ];
        for line in lines {
            let max = line.chars().count() + 2;
            for col in 0..=max {
                for first_row in [true, false] {
                    assert_eq!(
                        trigger(line, col, first_row),
                        trigger_reference(line, col, first_row),
                        "diverged on ({line:?}, {col}, {first_row})"
                    );
                }
            }
        }
    }

    #[test]
    fn top_k_file_items_match_the_full_sort() {
        let files: Arc<Vec<String>> = Arc::new(
            (0..400)
                .map(|i| format!("dir{}/file{:03}.rs", i % 7, i))
                .chain(["app.rs".to_string(), "src/app.rs".to_string()])
                .collect(),
        );
        for query in ["", "app", "file0", "rs"] {
            let got: Vec<String> = file_items(&files, query)
                .0
                .into_iter()
                .map(|i| i.label)
                .collect();
            let mut reference: Vec<(i32, &String)> = files
                .iter()
                .filter_map(|p| fuzzy_score(p, query).map(|s| (s, p)))
                .collect();
            reference.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.len().cmp(&b.1.len()))
                    .then_with(|| a.1.cmp(b.1))
            });
            let want: Vec<String> = reference
                .into_iter()
                .take(MAX_VISIBLE * 3)
                .map(|(_, p)| p.clone())
                .collect();
            assert_eq!(got, want, "diverged on {query:?}");
        }
    }

    #[test]
    #[ignore]
    fn measure_file_filter_cost_per_keystroke() {
        use std::time::Instant;
        let files: Arc<Vec<String>> = Arc::new(
            (0..20_000)
                .map(|i| {
                    format!(
                        "crates/module{:02}/src/sub{:02}/feature_file_{:05}.rs",
                        i % 40,
                        i % 25,
                        i
                    )
                })
                .collect(),
        );
        for query in ["", "co", "core", "feature123"] {
            let t0 = Instant::now();
            let n = 20;
            for _ in 0..n {
                std::hint::black_box(file_items(&files, query));
            }
            let per_ms = t0.elapsed().as_secs_f64() * 1e3 / n as f64;
            println!("query {query:?}: {per_ms:.3} ms per keystroke");
        }
    }

    #[test]
    fn command_registry_is_unique_and_drives_copy_and_model_metadata() {
        let mut names: Vec<_> = COMMANDS.iter().map(|spec| spec.name).collect();
        let before = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), before);
        let model = COMMANDS.iter().find(|spec| spec.name == "model").unwrap();
        assert_eq!(model.usage(), "/model [id]");
        assert!(model.submits);
        assert!(COMMANDS.iter().any(|spec| spec.name == "copy"));
        for name in ["login", "logout"] {
            let command = COMMANDS.iter().find(|spec| spec.name == name).unwrap();
            assert_eq!(command.args, "[provider]");
            assert!(command.submits);
        }
    }
}
