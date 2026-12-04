use std::path::Path;

use open_max_core::registry::{Registry, ToolKind};
use open_max_core::sessions::UsageFile;
use open_max_core::skills::SkillSpec;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;

fn split_base_url(base_url: &str) -> Option<(&str, &str, &str)> {
    let s = base_url.trim();
    let (scheme, rest) = match s.split_once("://") {
        Some((raw, rest)) if raw.eq_ignore_ascii_case("https") => ("https://", rest),
        Some((raw, rest)) if raw.eq_ignore_ascii_case("http") => ("http://", rest),
        _ => ("", s),
    };
    if rest.is_empty() {
        return None;
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], &rest[i..]),
        None => (rest, ""),
    };
    Some((scheme, authority, path))
}

fn strip_userinfo(authority: &str) -> &str {
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

pub fn endpoint_host(base_url: &str) -> Option<String> {
    let authority = split_base_url(base_url)?.1.trim();
    if authority.is_empty() || authority.contains(' ') {
        return None;
    }
    let hostport = strip_userinfo(authority);
    let host = match hostport.rsplit_once(':') {
        Some((h, "80" | "443")) => h,
        _ => hostport,
    };
    (!host.is_empty()).then(|| host.to_string())
}

pub fn display_base_url(base_url: &str) -> String {
    match split_base_url(base_url) {
        Some((scheme, authority, path)) => format!("{scheme}{}{path}", strip_userinfo(authority)),
        None => String::new(),
    }
}

pub fn short_model(model: &str) -> &str {
    model
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(model)
}

fn recorded(usage: Option<&UsageFile>, tool: bool, name: &str) -> Option<String> {
    let usage = usage?;
    let entry = if tool {
        usage.tools.get(name)
    } else {
        usage.skills.get(name)
    };
    let n = entry.map_or(0, |e| e.calls);
    let s = if n == 1 { "" } else { "s" };
    Some(match (tool, n) {
        (true, 0) => "no calls recorded".into(),
        (true, _) => format!("{n} call{s} · {} failed", entry.map_or(0, |e| e.err)),
        (false, 0) => "body never read".into(),
        (false, _) => format!("{n} body read{s}"),
    })
}

const USE_FOOTER: &str =
    "  use: what this project recorded across sessions, not a rating · openmax --spec usage";

fn finish_listing(lines: &mut Vec<Line<'static>>, summary: String, show_use: bool) {
    lines.push(aside(summary));
    if show_use {
        lines.push(aside(USE_FOOTER));
    }
    lines.push(aside("  token cost: /context"));
}

pub fn tools_block(
    registry: &Registry,
    frozen: bool,
    usage: Option<&UsageFile>,
) -> Vec<Line<'static>> {
    let mut lines = vec![aside(if frozen {
        "tools (loaded now; the frozen tools array takes a new one at /reload)"
    } else {
        "tools (preview of the next new session)"
    })];
    let mut external_n = 0;
    for spec in &registry.tools {
        let external = !matches!(spec.kind, ToolKind::Builtin);
        external_n += usize::from(external);
        let kind = if external { "external" } else { "built-in" };
        let flags = if spec.mutating {
            format!("{kind} · mut")
        } else {
            kind.into()
        };
        let used = external
            .then(|| recorded(usage, true, &spec.name))
            .flatten();
        lines.push(entry(
            &spec.name,
            14,
            &flags,
            16,
            used,
            &spec.description,
            60,
        ));
    }
    let summary = format!(
        "  {} tools · {external_n} external · drop TOML in .openmax/tools/ or ~/.openmax/tools/",
        registry.tools.len()
    );
    finish_listing(&mut lines, summary, external_n > 0 && usage.is_some());
    lines
}

pub fn skills_block(
    skills: &[SkillSpec],
    project_root: &Path,
    frozen: bool,
    usage: Option<&UsageFile>,
) -> Vec<Line<'static>> {
    let mut lines = vec![aside(if frozen {
        "skills (loaded now; the frozen prompt takes a new one at /reload)"
    } else {
        "skills (preview of the next new session)"
    })];
    if skills.is_empty() {
        lines.push(aside("  (none loaded)"));
    }
    let project_skills = project_root.join(".agents").join("skills");
    for skill in skills {
        let scope = if skill.path.starts_with(&project_skills) {
            "project"
        } else {
            "global"
        };
        let used = recorded(usage, false, &skill.name);
        lines.push(entry(
            &skill.name,
            16,
            scope,
            9,
            used,
            &skill.description,
            56,
        ));
    }
    let summary = format!(
        "  {} skills · SKILL.md under .agents/skills/ or ~/.openmax/skills/",
        skills.len()
    );
    finish_listing(&mut lines, summary, !skills.is_empty() && usage.is_some());
    lines
}

pub(super) fn aside(text: impl Into<String>) -> Line<'static> {
    Line::from(Span::styled(text.into(), theme::DIM_ITALIC))
}

fn entry(
    name: &str,
    name_w: usize,
    tag: &str,
    tag_w: usize,
    used: Option<String>,
    description: &str,
    max: usize,
) -> Line<'static> {
    let dim = Style::default().fg(theme::DIM);
    let mut spans = vec![
        Span::styled(
            format!("  {}", super::text::pad_right(name, name_w)),
            theme::ACCENT_BOLD,
        ),
        Span::styled(format!("{tag:<tag_w$}"), dim),
    ];
    if let Some(used) = used {
        spans.push(Span::raw(format!("{used:<19} ")));
    }
    spans.push(Span::styled(
        super::text::clip_inline(description, max),
        dim,
    ));
    Line::from(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use open_max_core::registry::Registry;

    #[test]
    fn endpoint_host_parses_common_urls() {
        assert_eq!(
            endpoint_host("http://127.0.0.1:11434/v1").as_deref(),
            Some("127.0.0.1:11434")
        );
        assert_eq!(
            endpoint_host("https://api.example.com/v1").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            endpoint_host("https://api.example.com:443/v1/chat").as_deref(),
            Some("api.example.com")
        );
        assert_eq!(
            endpoint_host("https://user:secret@api.example.com:8443/v1").as_deref(),
            Some("api.example.com:8443")
        );
        assert_eq!(endpoint_host("not a url"), None);
        assert_eq!(endpoint_host(""), None);
    }

    #[test]
    fn display_base_url_strips_userinfo() {
        assert_eq!(
            display_base_url("https://user:secret@api.example.com/v1"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            display_base_url("http://127.0.0.1:11434/v1"),
            "http://127.0.0.1:11434/v1"
        );
        assert_eq!(
            display_base_url("HTTPS://alice:secret@api.example.com/v1"),
            "https://api.example.com/v1"
        );
        assert_eq!(
            endpoint_host("HtTpS://alice:secret@api.example.com:8443/v1").as_deref(),
            Some("api.example.com:8443")
        );
    }

    #[test]
    fn short_model_takes_last_segment() {
        assert_eq!(short_model("Qwen/Qwen2.5-Coder-7B"), "Qwen2.5-Coder-7B");
        assert_eq!(short_model("gpt-oss-20b"), "gpt-oss-20b");
    }

    #[test]
    fn tools_block_lists_builtins() {
        let reg = Registry::builtin_only();
        let lines = tools_block(&reg, false, None);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("built-in") || text.contains("read_file") || text.contains("bash"));
        assert!(text.contains("preview") || text.contains("tools"));
        assert!(
            text.contains(&format!("{} tools · 0 external", reg.tools.len())),
            "{text}"
        );
    }

    #[test]
    fn skills_block_empty_is_quiet() {
        let lines = skills_block(&[], Path::new("/tmp/proj"), true, None);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter().map(|s| s.content.as_ref()))
            .collect();
        assert!(text.contains("none loaded"));
        assert!(text.contains("frozen"));
    }
}
