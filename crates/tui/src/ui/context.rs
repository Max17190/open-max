use open_max_core::prompt::PromptBreakdown;
use open_max_core::types::estimate_tokens as tok;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

use crate::theme;

// Fits longest core label ("system prompt (persisted)", 25) + 1.
const LABEL_W: usize = 26;

fn row(label: &str, tokens: usize, detail: &str) -> Line<'static> {
    measure(label, format!("~{tokens:>5} tok"), detail)
}

fn measure(label: &str, value: String, detail: &str) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            format!("  {label:<LABEL_W$}"),
            Style::new().fg(theme::ACCENT),
        ),
        Span::raw(value),
    ];
    if !detail.is_empty() {
        spans.push(Span::styled(
            format!("   {detail}"),
            Style::new().fg(theme::DIM),
        ));
    }
    Line::from(spans)
}

fn itemized<'a>(items: impl IntoIterator<Item = (&'a str, usize)>) -> String {
    items
        .into_iter()
        .map(|(name, chars)| format!("{name} {}", tok(chars)))
        .collect::<Vec<_>>()
        .join(" · ")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Provenance {
    Frozen,
    NewPreview,
    ResumedPending,
}

pub fn context_block(
    breakdown: &PromptBreakdown,
    provenance: Provenance,
    budget: Option<(usize, usize)>,
    cache_pct: Option<u8>,
    session_cache: Option<(u64, u64)>,
) -> Vec<Line<'static>> {
    let header = match provenance {
        Provenance::Frozen => {
            "context (frozen at session creation; later changes ride a note in the history until /reload)"
        }
        Provenance::NewPreview => "context (preview of the next new session)",
        Provenance::ResumedPending => {
            "context (preview from today's config; the resumed session's frozen context loads with its next message)"
        }
    };
    let mut lines = vec![Line::from(Span::styled(header, theme::DIM_ITALIC))];

    let mut total_chars = 0usize;
    for (label, chars) in &breakdown.components {
        total_chars += chars;
        lines.push(row(label, tok(*chars), ""));
    }

    let (mut builtin_count, mut builtin_chars) = (0usize, 0usize);
    let mut externals: Vec<(&str, usize)> = Vec::new();
    for (name, chars, ext) in &breakdown.tools {
        if *ext {
            externals.push((name.as_str(), *chars));
        } else {
            builtin_count += 1;
            builtin_chars += chars;
        }
    }
    total_chars += builtin_chars;
    lines.push(row(
        &format!("tools ({builtin_count} built-in)"),
        tok(builtin_chars),
        "",
    ));

    if !externals.is_empty() {
        let chars: usize = externals.iter().map(|t| t.1).sum();
        total_chars += chars;
        lines.push(row(
            &format!("external tools ({})", externals.len()),
            tok(chars),
            &itemized(externals),
        ));
    }

    for (what, items) in [("skills", &breakdown.skills), ("memory", &breakdown.memory)] {
        if !items.is_empty() {
            lines.push(row(
                &format!("{what} ({})", items.len()),
                0,
                &itemized(items.iter().map(|(n, c)| (n.as_str(), *c))),
            ));
        }
    }

    let dim = Style::new().fg(theme::DIM);
    if !breakdown.note.is_empty() {
        lines.push(Line::from(Span::styled(
            "  latest note (changes since the prompt; history, counted in the budget, not here)",
            dim,
        )));
        for (label, chars) in &breakdown.note {
            lines.push(row(label, tok(*chars), ""));
        }
    }

    lines.push(Line::from(Span::styled(
        format!("  {}", "─".repeat(38)),
        dim,
    )));
    lines.push(row("total per request", tok(total_chars), ""));

    if let Some(pct) = cache_pct {
        lines.push(measure("cache hit (last turn)", format!("{pct:>6} %"), ""));
    }
    if let Some((cached, prompt)) = session_cache.filter(|(_, p)| *p > 0) {
        let pct = (cached as f64 / prompt as f64 * 100.0).round() as u64;
        lines.push(measure(
            "cache hit (session)",
            format!("{pct:>6} %"),
            &format!("{cached} of {prompt} prompt tok"),
        ));
    }
    if let Some((used, total)) = budget {
        let pct = (used as f64 / total.max(1) as f64 * 100.0) as u32;
        lines.push(measure(
            "context used",
            format!("~{used:>5} tok"),
            &format!("of {total} ({pct}%)"),
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_block_totals_exclude_notes_and_distinguish_resumed_provenance() {
        let plain = |l: &Line<'_>| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>();
        let bd = PromptBreakdown {
            components: vec![("base rules".into(), 400)],
            note: vec![("note header".into(), 52), ("tool files".into(), 100)],
            tools: vec![("bash".into(), 200, false), ("ext".into(), 60, true)],
            skills: vec![("release".into(), 40)],
            memory: vec![("build".into(), 32)],
        };
        let lines: Vec<String> = context_block(&bd, Provenance::Frozen, Some((500, 2000)), Some(40), Some((30, 120)))
            .iter().map(plain).collect();
        assert!(lines.iter().any(|l| l.contains("total per request") && l.contains(&format!("~{:>5} tok", (400 + 200 + 60) / 4))));
        assert!(lines.iter().any(|l| l.contains("cache hit (session)") && l.contains("25 %")));
        assert!(lines.iter().any(|l| l.contains("context used") && l.contains("25%")));
        let resumed = plain(&context_block(&bd, Provenance::ResumedPending, None, None, None)[0]);
        assert!(resumed.contains("resumed session") && !resumed.contains("next new session"));
    }
}
