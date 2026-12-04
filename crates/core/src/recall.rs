use std::collections::{HashMap, HashSet};
use std::io::Read as _;
use std::path::Path;

use crate::sessions;
use crate::state::Core;
use crate::text::{ceil_char_boundary, floor_char_boundary};
use crate::types::estimate_tokens;

const DEFAULT_K: usize = 8;
const DEFAULT_BUDGET_TOKENS: usize = 2_000;
const MAX_K: usize = 50;
const MAX_BUDGET_TOKENS: usize = 20_000;
const EXCERPT_CHARS: usize = 480;
const MAX_SCAN_BYTES: usize = 64 * 1024 * 1024;
const MAX_CHUNK_BYTES: usize = 512 * 1024;
const MEMORY_SCAN_BYTES: usize = 4 * 1024 * 1024;
const PAGE_CHARS: usize = 1_200;
const PAGE_OVERLAP: usize = 200;
const EPISODE_COV_P: f64 = 0.5;
const BM25_K1: f64 = 1.2;
const BM25_B: f64 = 0.4;
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "did", "do", "does", "for", "from",
    "had", "has", "have", "how", "i", "if", "in", "is", "it", "of", "on", "or", "our", "so",
    "that", "the", "then", "this", "to", "was", "we", "were", "what", "when", "where", "which",
    "who", "why", "will", "with", "you",
];

#[derive(Debug, Clone, serde::Serialize)]
pub struct RecallHit {
    pub score: f64,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub age_hours: u64,
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<usize>,
    pub excerpt: String,
}

#[derive(Debug, Default, serde::Serialize)]
pub struct RecallReport {
    pub query: String,
    pub hits: Vec<RecallHit>,
    pub matched: usize,
    pub truncated: usize,
    pub sessions_scanned: usize,
    pub sessions_skipped: usize,
    pub sessions_unreadable: usize,
    #[serde(skip_serializing_if = "usize_is_zero")]
    pub sessions_partial: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub clamped: Vec<Clamp>,
    pub candidates: usize,
    pub bytes_scanned: usize,
    pub elapsed_ms: u128,
}
fn usize_is_zero(n: &usize) -> bool { *n == 0 }

#[derive(Default)]
struct Chunk {
    kind: &'static str,
    role: Option<String>,
    session: Option<String>,
    title: Option<String>,
    age_hours: u64,
    source: String,
    line: Option<usize>,
    // Distinct per record (source + line or memory path) so sibling pages collapse without dropping sibling messages.
    doc: String,
    text: String,
    paths: Vec<String>,
}

struct Query {
    terms: Vec<String>,
    path_filters: Vec<String>,
    session_filters: Vec<String>,
    k: usize,
    budget_tokens: usize,
    excerpt_chars: usize,
    clamped: Vec<Clamp>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Clamp { pub knob: &'static str, pub requested: usize, pub applied: usize }

fn parse_query(raw: &str) -> Result<Query, String> {
    let (mut clamped, mut terms, mut path_filters, mut session_filters) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let (mut k, mut budget, mut excerpt) = (DEFAULT_K, DEFAULT_BUDGET_TOKENS, EXCERPT_CHARS);
    for word in raw.split_whitespace() {
        if let Some(p) = word.strip_prefix("path:") {
            if !p.is_empty() { path_filters.push(p.to_lowercase()); }
        } else if let Some(s) = word.strip_prefix("session:") {
            if !s.is_empty() { session_filters.push(s.to_lowercase()); }
        } else if let Some((tag, n, dst)) = [("k:", &mut k), ("budget:", &mut budget), ("excerpt:", &mut excerpt)]
            .into_iter().find_map(|(tag, dst)| word.strip_prefix(tag).map(|n| (tag, n, dst)))
        {
            *dst = n.parse::<usize>().map_err(|_| format!("{tag} wants a number, got '{n}'"))?;
        } else {
            for tok in tokenize(word) {
                if !terms.contains(&tok) { terms.push(tok); }
            }
        }
    }
    let content: Vec<_> = terms.iter().filter(|t| !STOPWORDS.contains(&t.as_str())).cloned().collect();
    if !content.is_empty() { terms = content; }
    if terms.is_empty() && path_filters.is_empty() && session_filters.is_empty() {
        return Err("recall wants search terms, e.g. openmax --recall \"deploy port path:infra/\"".into());
    }
    let mut clamp = |knob: &'static str, requested: usize, low: usize, high: usize| {
        let applied = requested.clamp(low, high);
        if applied != requested { clamped.push(Clamp { knob, requested, applied }); }
        applied
    };
    Ok(Query {
        terms, path_filters, session_filters,
        k: clamp("k", k, 1, MAX_K),
        budget_tokens: clamp("budget", budget, 100, MAX_BUDGET_TOKENS),
        excerpt_chars: clamp("excerpt", excerpt, 120, PAGE_CHARS),
        clamped,
    })
}

fn tokenize(text: &str) -> Vec<String> {
    let lower = |s: &[char]| -> String {
        if s.iter().all(|c| c.is_ascii()) { s.iter().map(char::to_ascii_lowercase).collect() }
        else { s.iter().collect::<String>().to_lowercase() }
    };
    let mut out = Vec::new();
    for seg in text.split(|c: char| !c.is_alphanumeric()) {
        if seg.len() < 2 { continue; }
        let run: Vec<char> = seg.chars().take(64).collect();
        if run.len() < 2 { continue; }
        let whole = lower(&run);
        let (mut parts, mut start) = (Vec::new(), 0usize);
        for i in 1..run.len() {
            let (prev, cur) = (run[i - 1], run[i]);
            let boundary = (cur.is_uppercase() && (prev.is_lowercase() || prev.is_numeric()))
                || (prev.is_uppercase() && cur.is_uppercase() && run.get(i + 1).is_some_and(|n| n.is_lowercase()));
            if boundary {
                if i - start >= 2 { parts.push(lower(&run[start..i])); }
                start = i;
            }
        }
        if start > 0 && run.len() - start >= 2 { parts.push(lower(&run[start..])); }
        // Keep compound only when no camel part already reaches it via the >=5-char prefix rule.
        if !parts.iter().any(|p| p.chars().count() >= 5 && whole.starts_with(p.as_str())) {
            out.push(whole);
        }
        out.extend(parts);
    }
    out
}

fn fold_plural(t: &str) -> &str {
    if t.len() > 3 && t.ends_with('s') && !t.ends_with("ss") && !t.ends_with("us") && !t.ends_with("is") {
        &t[..t.len() - 1]
    } else { t }
}

fn terms_match(query_term: &str, token: &str) -> bool {
    if query_term == token { return true; }
    let (q, t) = (fold_plural(query_term), fold_plural(token));
    if q == t { return true; }
    let (short, long) = if q.len() <= t.len() { (q, t) } else { (t, q) };
    short.len() >= 5 && long.starts_with(short)
}

fn find_ci(text: &str, needle_lower: &str) -> Option<usize> {
    if needle_lower.is_empty() { return Some(0); }
    if text.is_ascii() && needle_lower.is_ascii() {
        return text.as_bytes().windows(needle_lower.len()).position(|w| w.eq_ignore_ascii_case(needle_lower.as_bytes()));
    }
    // Map lowered byte indices back to original offsets (handles byte-expanding case folds like İ).
    let (mut lowered, mut back) = (String::with_capacity(text.len()), Vec::with_capacity(text.len() + 8));
    for (orig_idx, ch) in text.char_indices() {
        for lc in ch.to_lowercase() {
            let start = lowered.len();
            lowered.push(lc);
            back.resize(back.len() + lowered.len() - start, orig_idx);
        }
    }
    lowered.find(needle_lower).map(|i| back[i])
}

fn pages(text: &str) -> Vec<&str> {
    if text.len() <= PAGE_CHARS + PAGE_CHARS / 2 { return vec![text]; }
    let (mut out, mut start) = (Vec::new(), 0usize);
    while start < text.len() {
        start = ceil_char_boundary(text, start);
        let mut end = ceil_char_boundary(text, start + PAGE_CHARS);
        if end < text.len() {
            let w = ceil_char_boundary(text, end.saturating_sub(PAGE_CHARS / 5).max(start + 1));
            if w < end {
                if let Some(ws) = text[w..end].rfind(char::is_whitespace) { end = w + ws; }
            }
        }
        if start >= end { break; }
        out.push(&text[start..end]);
        if end >= text.len() { break; }
        start = end.saturating_sub(PAGE_OVERLAP);
    }
    out
}

fn bounded(text: String) -> String {
    if text.len() <= MAX_CHUNK_BYTES { text } else { text[..floor_char_boundary(&text, MAX_CHUNK_BYTES)].to_string() }
}

fn bounded_jsonl<T: serde::de::DeserializeOwned>(path: &Path, io_budget: usize) -> (Vec<(usize, T)>, bool) {
    let Ok(file) = std::fs::File::open(path) else { return (Vec::new(), false) };
    let mut buf = Vec::new();
    if file.take(io_budget as u64 + 1).read_to_end(&mut buf).is_err() { return (Vec::new(), false); }
    let tail_cut = buf.len() > io_budget;
    if tail_cut { buf.truncate(io_budget); }
    let values = String::from_utf8_lossy(&buf)
        .lines().enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .filter_map(|(i, l)| serde_json::from_str(l).ok().map(|v| (i + 1, v)))
        .collect();
    (values, tail_cut)
}

struct Collected { chunks: Vec<Chunk>, scanned: usize, skipped: usize, partial: usize, unreadable: usize, bytes: usize }

fn collect_chunks(core: &Core, project_root: &Path, now: u64, scan_ceiling: usize, session_filters: &[String]) -> Collected {
    let hours = |ts: u64| now.saturating_sub(ts) / 3600;
    let (mut chunks, mut bytes, root) = (Vec::new(), 0usize, project_root.display().to_string());
    let mem_cap = if session_filters.is_empty() { scan_ceiling.min(MEMORY_SCAN_BYTES) } else { 0 };
    let mem_dir = project_root.join(crate::memory::MEMORY_DIR);
    if let Some((mem_root, rd)) = crate::memory::project_memory_dir(project_root)
        .and_then(|(r, d)| std::fs::read_dir(d).ok().map(|rd| (r, rd)))
    {
        for entry in rd.flatten() {
            if bytes >= mem_cap { break; }
            let path = entry.path();
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or_default();
            if path.extension().and_then(|e| e.to_str()) != Some("md") || name.starts_with('.') { continue; }
            let Some(target) = crate::memory::local_path(&mem_root, &path) else { continue };
            let Ok((file, meta)) = crate::tools::open_regular(&target) else { continue };
            let mut buf = Vec::new();
            if file.take(MAX_CHUNK_BYTES as u64).read_to_end(&mut buf).is_err() { continue; }
            let text = String::from_utf8_lossy(&buf).into_owned();
            let ts = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(now, |d| d.as_secs());
            bytes += text.len();
            let source = mem_dir.join(entry.file_name()).display().to_string();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
            for page in pages(&text) {
                chunks.push(Chunk {
                    kind: "memory", age_hours: hours(ts), doc: source.clone(), source: source.clone(),
                    text: page.into(), paths: vec![stem.clone()], ..Default::default()
                });
            }
        }
    }
    let mut metas = sessions::list(core, &root).unwrap_or_default();
    let mut seen_ids = HashSet::new();
    metas.retain(|m| seen_ids.insert(m.id.clone()));
    let (mut scanned, mut skipped, mut partial, mut unreadable) = (0, 0, 0, 0);
    for meta in &metas {
        if !session_filters.is_empty() && !session_filters.iter().any(|f| meta.id.to_lowercase().starts_with(f.as_str())) {
            continue;
        }
        if bytes >= scan_ceiling { skipped += 1; continue; }
        let stores = [
            sessions::messages_display(core, &meta.id),
            sessions::archive_display(core, &meta.id),
            sessions::compaction_display(core, &meta.id),
        ];
        if !stores.iter().any(|p| Path::new(p).exists()) { unreadable += 1; continue; }
        scanned += 1;
        let (mut cut, age) = (false, hours(meta.updated_at));
        let io_budget = |b: usize| scan_ceiling.saturating_sub(b).saturating_add(MAX_CHUNK_BYTES);
        let (records, tail_cut) = bounded_jsonl::<sessions::CompactionRecord>(Path::new(&stores[2]), io_budget(bytes));
        cut |= tail_cut;
        for (line, r) in records {
            if bytes >= scan_ceiling { cut = true; break; }
            let text = bounded(format!("{} {}", r.digest, r.paths.join(" ")));
            bytes += text.len();
            let source = stores[2].clone();
            chunks.push(Chunk {
                kind: "digest", session: Some(meta.id.clone()), title: Some(meta.title.clone()),
                age_hours: hours(r.ts), doc: format!("{source}#{line}"), source, line: Some(line),
                text, paths: r.paths, ..Default::default()
            });
        }
        for (kind, source) in [("message", &stores[0]), ("archive", &stores[1])] {
            let (records, tail_cut) = bounded_jsonl::<crate::types::ChatMessage>(Path::new(source), io_budget(bytes));
            cut |= tail_cut;
            for (line, msg) in records {
                if bytes >= scan_ceiling { cut = true; break; }
                if kind == "message" && msg.role == "system" { continue; }
                let Some(content) = msg.content.filter(|c| !c.trim().is_empty()) else { continue };
                let content = bounded(content);
                bytes += content.len();
                for page in pages(&content) {
                    chunks.push(Chunk {
                        kind, role: Some(msg.role.clone()), session: Some(meta.id.clone()),
                        title: Some(meta.title.clone()), age_hours: age, doc: format!("{source}#{line}"),
                        source: source.clone(), line: Some(line), text: page.into(), ..Default::default()
                    });
                }
            }
        }
        if cut { partial += 1; }
    }
    Collected { chunks, scanned, skipped, partial, unreadable, bytes }
}

fn excerpt_around(text: &str, terms_by_rarity: &[&str], width: usize) -> String {
    let hit = terms_by_rarity.iter().find_map(|t| find_ci(text, t)).unwrap_or(0);
    let start = floor_char_boundary(text, hit.saturating_sub(width / 4));
    let end = ceil_char_boundary(text, start + width);
    let (pre, suf) = (if start > 0 { "…" } else { "" }, if end < text.len() { "…" } else { "" });
    let body = text[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{pre}{body}{suf}")
}

pub fn recall(core: &Core, project_root: &Path, raw_query: &str) -> Result<RecallReport, String> {
    let started = std::time::Instant::now();
    let query = parse_query(raw_query)?;
    if let Some(reason) = sessions::index_diagnostic(core) {
        return Err(format!("{reason}; recall cannot see past sessions until it is fixed"));
    }
    let Collected { chunks, scanned, skipped, partial, unreadable, bytes } =
        collect_chunks(core, project_root, sessions::unix_now(), MAX_SCAN_BYTES, &query.session_filters);

    let path_pass: Vec<bool> = if query.path_filters.is_empty() {
        vec![true; chunks.len()]
    } else {
        let hit = |c: &Chunk, f: &str| c.paths.iter().any(|p| find_ci(p, f).is_some()) || find_ci(&c.text, f).is_some();
        let mut matched: Option<HashSet<&str>> = None;
        for f in &query.path_filters {
            let set: HashSet<&str> = chunks.iter().filter(|c| hit(c, f)).filter_map(|c| c.session.as_deref()).collect();
            matched = Some(matched.map_or(set.clone(), |prev| prev.intersection(&set).copied().collect()));
        }
        let matched = matched.unwrap_or_default();
        chunks.iter().map(|c| match c.session.as_deref() {
            Some(id) => matched.contains(id),
            None => query.path_filters.iter().all(|f| hit(c, f)),
        }).collect()
    };

    let n_terms = query.terms.len();
    let (mut df, mut tf_buf, mut doc_tfs) = (vec![0usize; n_terms], vec![0usize; n_terms], Vec::with_capacity(chunks.len()));
    let (mut total_len, mut candidates, mut episode_terms) = (0usize, 0usize, HashMap::<&str, HashSet<usize>>::new());
    fn ep_key(c: &Chunk) -> &str { c.session.as_deref().unwrap_or(c.source.as_str()) }
    for (idx, chunk) in chunks.iter().enumerate() {
        if !path_pass[idx] { doc_tfs.push(None); continue; }
        candidates += 1;
        let tokens = tokenize(&chunk.text);
        total_len += tokens.len();
        tf_buf.fill(0);
        for tok in &tokens {
            if let Some(i) = query.terms.iter().position(|t| terms_match(t, tok)) { tf_buf[i] += 1; }
        }
        let tf: Vec<_> = tf_buf.iter().enumerate().filter(|&(_, &c)| c > 0).map(|(i, &c)| (i, c)).collect();
        for &(i, _) in &tf { df[i] += 1; }
        if !tf.is_empty() {
            episode_terms.entry(ep_key(chunk)).or_default().extend(tf.iter().map(|&(i, _)| i));
        }
        doc_tfs.push((!tf.is_empty() || query.terms.is_empty()).then_some((tf, tokens.len())));
    }
    let n_docs = candidates.max(1) as f64;
    let avg_len = (total_len as f64 / n_docs).max(1.0);
    let term_idf: Vec<f64> = df.iter()
        .map(|&d| if d == 0 { 0.0 } else { (1.0 + (n_docs - d as f64 + 0.5) / (d as f64 + 0.5)).ln() })
        .collect();
    let idf_total: f64 = term_idf.iter().sum();
    let episode_cov: HashMap<&str, f64> = episode_terms.iter().map(|(&ep, m)| {
        let sum: f64 = m.iter().map(|&i| term_idf[i]).sum();
        (ep, if idf_total > 0.0 { (sum / idf_total).powf(EPISODE_COV_P) } else { 1.0 })
    }).collect();

    let mut scored = Vec::new();
    let mut max_lex = 0.0f64;
    for (i, entry) in doc_tfs.iter().enumerate() {
        let Some((tf, len)) = entry else { continue };
        let (mut lex, mut idf_matched, norm) = (0.0, 0.0, 1.0 - BM25_B + BM25_B * (*len as f64 / avg_len));
        for &(term_i, count) in tf {
            let (idf, tf_f) = (term_idf[term_i], count as f64);
            idf_matched += idf;
            lex += idf * (tf_f * (BM25_K1 + 1.0)) / (tf_f + BM25_K1 * norm);
        }
        if idf_total > 0.0 {
            lex *= (idf_matched / idf_total).sqrt() * episode_cov.get(ep_key(&chunks[i])).copied().unwrap_or(1.0);
        }
        max_lex = max_lex.max(lex);
        scored.push((lex, i));
    }
    for (score, i) in &mut scored {
        let lex_norm = if max_lex > 0.0 { *score / max_lex } else { 0.0 };
        *score = lex_norm + 0.25 * (chunks[*i].age_hours.max(1) as f64).powf(-0.5);
    }
    scored.sort_by(|a, b| {
        b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| chunks[a.1].source.cmp(&chunks[b.1].source))
            .then_with(|| a.1.cmp(&b.1))
    });

    let mut order: Vec<usize> = (0..n_terms).collect();
    order.sort_by_key(|&i| if df[i] == 0 { usize::MAX } else { df[i] });
    let terms_by_rarity: Vec<&str> = order.into_iter().map(|i| query.terms[i].as_str()).collect();

    let matched = scored.len();
    let (mut hits, mut seen_excerpts, mut per_doc, mut spent) = (Vec::new(), Vec::<String>::new(), HashSet::new(), 0usize);
    for (score, i) in scored {
        if hits.len() >= query.k { break; }
        let chunk = &chunks[i];
        if per_doc.contains(&chunk.doc) { continue; }
        let mut excerpt = excerpt_around(&chunk.text, &terms_by_rarity, query.excerpt_chars);
        if seen_excerpts.iter().any(|e| e == &excerpt) { continue; }
        let mut cost = estimate_tokens(excerpt.len() + chunk.source.len() + 48);
        if spent + cost > query.budget_tokens {
            if !hits.is_empty() { break; }
            let width = (query.budget_tokens * 4).saturating_sub(chunk.source.len() + 192).max(40);
            excerpt = excerpt_around(&chunk.text, &terms_by_rarity, width);
            excerpt.truncate(floor_char_boundary(&excerpt, width));
            cost = estimate_tokens(excerpt.len() + chunk.source.len() + 48);
        }
        spent += cost;
        seen_excerpts.push(excerpt.clone());
        per_doc.insert(chunk.doc.clone());
        hits.push(RecallHit {
            score, kind: chunk.kind, role: chunk.role.clone(), line: chunk.line,
            session: chunk.session.clone(), title: chunk.title.clone(),
            age_hours: chunk.age_hours, source: chunk.source.clone(), excerpt,
        });
    }
    let truncated = matched.saturating_sub(hits.len());
    Ok(RecallReport {
        query: raw_query.into(), hits, matched, truncated,
        sessions_scanned: scanned, sessions_skipped: skipped, sessions_unreadable: unreadable,
        sessions_partial: partial, clamped: query.clamped, candidates, bytes_scanned: bytes,
        elapsed_ms: started.elapsed().as_millis(),
    })
}

pub fn render(report: &RecallReport) -> String {
    let mut notes = String::new();
    for c in &report.clamped {
        notes.push_str(&format!(", {}:{} answered as {}", c.knob, c.requested, c.applied));
        if c.knob == "excerpt" && c.applied < c.requested {
            notes.push_str(" (one page is the largest excerpt; read a hit's address for the whole record)");
        }
    }
    if report.truncated > 0 {
        notes.push_str(&format!(
            ", {} more match{} not shown (raise k:/budget: for more matches; read a hit's address for one whole record)",
            report.truncated, if report.truncated == 1 { "" } else { "es" }
        ));
    }
    for (n, label) in [
        (report.sessions_skipped, "older skipped past the scan cap"),
        (report.sessions_partial, "partly scanned (scan cap)"),
        (report.sessions_unreadable, "listed but unreadable (files missing)"),
    ] {
        if n > 0 { notes.push_str(&format!(", {n} {label}")); }
    }
    let pl = |n: usize| if n == 1 { "" } else { "s" };
    let mut out = format!(
        "recall: {} result{} for \"{}\" ({} session{} scanned{}, {} KB in {} ms)\n",
        report.hits.len(), pl(report.hits.len()), report.query,
        report.sessions_scanned, pl(report.sessions_scanned), notes,
        report.bytes_scanned / 1024, report.elapsed_ms,
    );
    for (i, hit) in report.hits.iter().enumerate() {
        let age = if hit.age_hours < 48 { format!("{}h", hit.age_hours) } else { format!("{}d", hit.age_hours / 24) };
        let who = match (&hit.session, &hit.title) {
            (Some(id), Some(title)) => format!("session {} \"{title}\"", &id[..floor_char_boundary(id, 8)]),
            _ => "project memory".into(),
        };
        let address = hit.line.map_or_else(|| hit.source.clone(), |l| format!("{}:{l}", hit.source));
        let what = hit.role.as_deref().map_or_else(|| hit.kind.into(), |r| format!("{}/{r}", hit.kind));
        out.push('\n');
        out.push_str(&crate::text::one_line(&format!("[{}] {what} {who} ({age} ago) - {address}", i + 1)));
        out.push_str(&format!("\n    {}\n", hit.excerpt));
    }
    if report.hits.is_empty() {
        let filtered = report.query.split_whitespace()
            .filter(|w| w.starts_with("path:") || w.starts_with("session:"))
            .collect::<Vec<_>>().join(" ");
        if report.candidates == 0 && !filtered.is_empty() {
            out.push_str(&format!(
                "nothing matched: {filtered} selected none of what was searched. path: keeps history that touched a matching file path; session: takes an id prefix. Without it the search widens to everything scanned."
            ));
        } else {
            out.push_str("nothing matched; try fewer or different terms, or read the addresses under ~/.openmax/sessions");
        }
        let omitted: Vec<_> = [
            (report.sessions_unreadable, "listed but unreadable"),
            (report.sessions_skipped, "past the scan cap"),
            (report.sessions_partial, "partly scanned"),
        ].into_iter().filter(|&(n, _)| n > 0).map(|(n, l)| format!("{n} {l}")).collect();
        if !omitted.is_empty() { out.push_str(&format!(" Not searched: {}.", omitted.join(", "))); }
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod quality;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChatMessage;

    use std::path::PathBuf;

    fn setup() -> (std::sync::Arc<Core>, PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("openmax-recall-{}", uuid::Uuid::new_v4()));
        let project = dir.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let (core, _rx) = Core::new(dir.join("data")).unwrap();
        (core, dir, project)
    }

    fn seed_session(core: &Core, project: &Path, title: &str, messages: Vec<ChatMessage>) -> String {
        let meta = sessions::create(core, project.display().to_string()).unwrap();
        sessions::set_title_if_new(core, &meta.id, title);
        let mut persisted = 0usize;
        sessions::save_messages(core, &meta.id, &messages, &mut persisted, false);
        meta.id
    }

    #[test]
    fn recall_finds_needles_across_every_store_with_provenance() {
        let (core, dir, project) = setup();
        let s1 = seed_session(
            &core,
            &project,
            "fix nginx healthcheck",
            vec![
                ChatMessage::system("system noise that must never match: zebra-needle"),
                ChatMessage::user("the deploy port is 7443, wire the healthcheck"),
                ChatMessage::assistant(Some("done: healthcheck hits /healthz on 7443".into()), None),
            ],
        );
        sessions::append_archive(
            &core,
            &s1,
            &[ChatMessage::tool("c1", "archived-fact: retry budget is 6 attempts")],
        );
        sessions::append_compaction(&core, &s1, &sessions::CompactionRecord {
            ts: sessions::unix_now(),
            message_count: 2,
            tools: vec!["edit_file".into()],
            paths: vec!["infra/nginx.conf".into()],
            user_snippets: vec![], prompts: Vec::new(), prompts_omitted: 0,
            digest: "[context note: wired the healthcheck port]".into(),
        });
        std::fs::create_dir_all(project.join(".openmax/memory")).unwrap();
        std::fs::write(
            project.join(".openmax/memory/deploy-port.md"),
            "# The deploy port is 7443\nSet in infra/nginx.conf.",
        )
        .unwrap();

        let report = recall(&core, &project, "deploy port 7443").unwrap();
        let kinds: Vec<&str> = report.hits.iter().map(|h| h.kind).collect();
        assert!(kinds.contains(&"memory"), "{kinds:?}");
        assert!(kinds.contains(&"message"), "{kinds:?}");
        assert_eq!(report.sessions_scanned, 1);
        let memory_hit = report.hits.iter().find(|h| h.kind == "memory").unwrap();
        assert!(memory_hit.source.ends_with(".openmax/memory/deploy-port.md"));
        let msg_hit = report.hits.iter().find(|h| h.kind == "message").unwrap();
        assert_eq!(msg_hit.session.as_deref(), Some(s1.as_str()));
        assert!(msg_hit.source.contains(&format!("{s1}.messages.json")));

        let archived = recall(&core, &project, "retry budget attempts").unwrap();
        assert!(
            archived.hits.iter().any(|h| h.kind == "archive" && h.excerpt.contains("6 attempts")),
            "archive must be searchable: {:?}",
            archived.hits
        );

        let system = recall(&core, &project, "zebra-needle").unwrap();
        assert!(system.hits.is_empty(), "system prompts are frozen noise, never hits");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn recall_is_project_isolated() {
        let (core, dir, project) = setup();
        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        seed_session(&core, &other, "other project", vec![ChatMessage::user(
            "leaky-fact belongs elsewhere",
        )]);
        let report = recall(&core, &project, "leaky-fact").unwrap();
        assert!(report.hits.is_empty(), "{:?}", report.hits);
        assert_eq!(report.sessions_scanned, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn path_filter_is_the_graph_hop() {
        let (core, dir, project) = setup();
        let mut nginx_session = String::new();
        for path in ["infra/nginx.conf", "src/auth.rs"] {
            let id = seed_session(&core, &project, path, vec![ChatMessage::user("touched a file")]);
            sessions::append_compaction(&core, &id, &sessions::CompactionRecord {
                ts: sessions::unix_now(),
                message_count: 1,
                tools: vec![],
                paths: vec![path.into()],
                user_snippets: vec![], prompts: Vec::new(), prompts_omitted: 0,
                digest: format!("[context note: edited {path}]"),
            });
            if path.contains("nginx") {
                nginx_session = id;
            }
        }
        let report = recall(&core, &project, "path:nginx").unwrap();
        assert!(!report.hits.is_empty());
        assert!(
            report.hits.iter().all(|h| h.session.as_deref() == Some(nginx_session.as_str())),
            "path: must select only the session that touched the file: {:?}",
            report.hits
        );
        // The hop's whole point: the transcript around a touch rarely repeats
        // the literal path, so the session's messages must ride along with
        // the digest that carried the structured path.
        let hopped = recall(&core, &project, "touched path:nginx").unwrap();
        assert!(
            hopped.hits.iter().any(|h| h.kind == "message"),
            "the hop must surface the touching session's transcript, not only its digest: {:?}",
            hopped.hits
        );
        assert!(hopped.hits.iter().all(|h| h.session.as_deref() == Some(nginx_session.as_str())));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The scan ceiling means what it says: enforced before every read, with
    /// a per-chunk cap and a memory sub-budget, so neither one pathological
    /// message nor an oversized memory directory can spend the allowance or
    /// evict session history.
    #[test]
    fn scan_stays_bounded_under_pathological_inputs() {
        let (core, dir, project) = setup();
        std::fs::create_dir_all(project.join(".openmax/memory")).unwrap();
        std::fs::write(
            project.join(".openmax/memory/huge.md"),
            format!("# huge memory\n{}", "m".repeat(5 * 1024 * 1024)),
        )
        .unwrap();
        seed_session(&core, &project, "real work", vec![ChatMessage::user(
            "the ceiling-needle survives the huge memory",
        )]);
        let c = collect_chunks(&core, &project, sessions::unix_now(), MAX_SCAN_BYTES, &[]);
        let (chunks, scanned, skipped) = (c.chunks, c.scanned, c.skipped);
        let bytes = c.bytes;
        assert_eq!(scanned, 1, "the session must still be scanned");
        assert_eq!(skipped, 0);
        let memory_chunk = chunks.iter().find(|c| c.kind == "memory").unwrap();
        assert!(
            memory_chunk.text.len() <= MAX_CHUNK_BYTES,
            "one chunk is capped, got {}",
            memory_chunk.text.len()
        );
        assert!(bytes <= MEMORY_SCAN_BYTES + MAX_CHUNK_BYTES + 4096, "accounting stays near budget");
        assert!(
            recall(&core, &project, "ceiling-needle").unwrap().hits.iter().any(|h| h.kind == "message"),
            "session content must remain findable next to a pathological memory"
        );

        // A tiny ceiling skips whole sessions, and every session is either
        // scanned or counted skipped - the report never loses one silently.
        seed_session(&core, &project, "second", vec![ChatMessage::user("x".repeat(4_000))]);
        let c = collect_chunks(&core, &project, sessions::unix_now(), 1_000, &[]);
        assert!(c.skipped >= 1, "a 1 KB ceiling must skip sessions, skipped {}", c.skipped);
        assert_eq!(c.scanned + c.skipped, 2, "every session is accounted for");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One oversized session must not scan without bound: the ceiling holds
    /// within one chunk of tolerance even when a single transcript is far
    /// larger than the whole allowance.
    #[test]
    fn one_oversized_session_cannot_blow_past_the_ceiling() {
        let (core, dir, project) = setup();
        let messages: Vec<ChatMessage> =
            (0..12).map(|i| ChatMessage::user(format!("{i} {}", "y".repeat(300_000)))).collect();
        seed_session(&core, &project, "huge", messages);
        let ceiling = 1024 * 1024;
        let c = collect_chunks(&core, &project, sessions::unix_now(), ceiling, &[]);
        assert_eq!(c.scanned, 1);
        assert!(
            c.bytes <= ceiling + MAX_CHUNK_BYTES,
            "overshoot must stay within one chunk of the ceiling, got {}",
            c.bytes
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A session the ceiling cuts inside is a third disclosure class:
    /// "scanned" would overclaim, "skipped" would underclaim, and a reader
    /// trusting "nothing matched" over an unsearched tail is the lie this
    /// surface exists to never tell. The cut is counted, rendered in the
    /// header, owned by the empty-result disclosure, and dropped from the
    /// JSON when there is nothing to disclose.
    #[test]
    fn a_partly_scanned_session_is_disclosed_not_claimed_whole() {
        let (core, dir, project) = setup();
        seed_session(&core, &project, "big", vec![
            ChatMessage::user(format!("head {}", "x ".repeat(600))),
            ChatMessage::user(format!("TAIL-NEEDLE {}", "y ".repeat(600))),
        ]);
        let c = collect_chunks(&core, &project, sessions::unix_now(), 1_000, &[]);
        assert_eq!(c.scanned, 1, "the session was entered");
        assert_eq!(c.skipped, 0, "and never skipped whole");
        assert_eq!(c.partial, 1, "the ceiling cut inside it, and the cut must be counted");
        assert!(
            !c.chunks.iter().any(|ch| ch.text.contains("TAIL-NEEDLE")),
            "the cut is real: the tail was never indexed"
        );
        // A session read to its end is whole, whatever the ceiling was.
        let whole = collect_chunks(&core, &project, sessions::unix_now(), MAX_SCAN_BYTES, &[]);
        assert_eq!(whole.partial, 0, "a fully read session is not partial");

        let mut report = RecallReport {
            sessions_scanned: 1,
            sessions_partial: 1,
            ..Default::default()
        };
        let text = render(&report);
        assert!(text.contains("1 partly scanned (scan cap)"), "the header owns the cut: {text}");
        assert!(
            text.contains("Not searched: 1 partly scanned"),
            "an empty result owns the cut: {text}"
        );
        assert!(
            serde_json::to_string(&report).unwrap().contains("sessions_partial"),
            "a consumer that trusts the JSON must see the cut"
        );
        report.sessions_partial = 0;
        assert!(
            !serde_json::to_string(&report).unwrap().contains("sessions_partial"),
            "and nothing to disclose stays out of the report"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The ceiling break is not the only bound that cuts inside a session:
    /// `bounded_jsonl` stops at its byte budget, and a record it dropped
    /// unparsed is unsearched history exactly like a skipped tail. A single
    /// record longer than the whole budget never raises the byte counter at
    /// all, so without the read reporting its own cut the session claims
    /// whole while its one record went unsearched.
    #[test]
    fn a_tail_cut_by_the_bounded_read_marks_the_session_partial() {
        let (core, dir, project) = setup();
        // One record wider than ceiling + MAX_CHUNK_BYTES: the bounded read
        // cuts inside it, it fails to parse, and no chunk is ever counted.
        seed_session(&core, &project, "wide", vec![ChatMessage::user(format!(
            "TAIL-NEEDLE {}",
            "z".repeat(1_000 + MAX_CHUNK_BYTES + 1_000)
        ))]);
        let c = collect_chunks(&core, &project, sessions::unix_now(), 1_000, &[]);
        assert!(
            !c.chunks.iter().any(|ch| ch.text.contains("TAIL-NEEDLE")),
            "the cut is real: the record was never indexed"
        );
        assert_eq!(c.scanned, 1, "the session was entered");
        assert_eq!(
            c.partial, 1,
            "a record the bounded read dropped must mark the session partial"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// One invalid-UTF-8 line must skip like any other corrupt line, not
    /// discard the transcript around it: the reader is lossy at the byte
    /// level and per-line at the parse level.
    /// A citation has to resolve. The line is what makes the address exact and
    /// bounded - `sed -n '<line>p'` piped through `head -c` - instead of a grep
    /// for a phrase guessed out of the excerpt, which returns whatever the
    /// record happens to weigh. So the number must survive the things a real
    /// log contains: blank lines and records that do not parse.
    /// The surface must not misdescribe itself. An agent cannot tell a policy
    /// cap from the end of a record, cannot resolve an address whose base it
    /// was never told, and will raise limits in a loop if told that is how to
    /// read one record whole. All three were measured on the real store.
    /// An empty result states two separate facts and guesses at neither:
    /// what the search found nothing in, and what it never reached. Every
    /// earlier version of this message picked a single cause and asserted it,
    /// and each guess was wrong for some corpus - a filter blamed for an
    /// unreadable store, an unreadable store declared when memory was
    /// searchable, a filter blamed for sessions past the scan cap.
    /// The contract is read by agents that cannot check it against the code,
    /// so it has to be checked here instead. Every claim below was wrong at
    /// some point in this stack: citations went absolute while the spec still
    /// said relative, and the spec promised `path:line` for every hit after
    /// memory files stopped having a line to give.
    #[test]
    fn the_recall_contract_describes_what_recall_actually_returns() {
        let (core, dir, project) = setup();
        seed_session(&core, &project, "work", vec![ChatMessage::user("wombat protocol")]);
        std::fs::create_dir_all(project.join(crate::memory::MEMORY_DIR)).unwrap();
        std::fs::write(
            project.join(crate::memory::MEMORY_DIR).join("fact.md"),
            "# the wombat protocol is documented here\n",
        )
        .unwrap();

        let report = recall(&core, &project, "wombat k:20").unwrap();
        let jsonl = report.hits.iter().find(|h| h.kind == "message").expect("a JSONL hit");
        let memory = report.hits.iter().find(|h| h.kind == "memory").expect("a memory hit");

        // What the contract promises, asserted against what recall returns.
        assert!(std::path::Path::new(&jsonl.source).is_absolute(), "absolute, every store");
        assert!(std::path::Path::new(&memory.source).is_absolute(), "absolute, every store");
        assert!(jsonl.line.is_some(), "a JSONL record is cited path:line");
        assert!(memory.line.is_none(), "a memory file is its own record");
        assert_eq!(jsonl.role.as_deref(), Some("user"), "a transcript hit names its speaker");
        assert_eq!(memory.role, None, "a memory file has no speaker to name");

        let spec = crate::spec::render("recall").expect("recall is a documented surface");
        assert!(spec.contains("absolute path"), "the contract must say addresses are absolute");
        assert!(
            spec.contains("no line to give"),
            "the contract must say memory hits carry no line, or an agent will look for one"
        );
        assert!(
            spec.contains("message/user"),
            "the contract must show how a speaker renders, or the field is invisible"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_empty_result_states_what_was_searched_and_what_was_not() {
        let (core, dir, project) = setup();
        let only = seed_session(&core, &project, "work", vec![ChatMessage::user(
            "the marmot telemetry pipeline was rewired",
        )]);

        // A filter that kept nothing names itself, scoped to what was searched.
        let filtered = recall(&core, &project, "marmot path:src/nowhere").unwrap();
        assert!(filtered.hits.is_empty());
        assert_eq!(filtered.candidates, 0);
        let text = render(&filtered);
        assert!(text.contains("path:src/nowhere"), "name the filter: {text}");
        assert!(text.contains("none of what was searched"), "scope the claim: {text}");
        assert!(!text.contains("try fewer or different terms"), "do not blame terms: {text}");
        assert!(!text.contains("Not searched"), "nothing was omitted here: {text}");
        assert!(
            !text.contains("search everything"),
            "dropping the filter reaches what was scanned, not what the cap skipped: {text}"
        );

        // Terms that match nothing still say so.
        let missing = recall(&core, &project, "zzzznotaword").unwrap();
        assert!(missing.candidates > 0, "the corpus was searchable");
        assert!(render(&missing).contains("try fewer or different terms"));

        // Anything the scan could not reach is disclosed, whichever branch ran.
        let ghost = seed_session(&core, &project, "ghost", vec![ChatMessage::user("marmot")]);
        for path in [
            sessions::messages_display(&core, &ghost),
            sessions::archive_display(&core, &ghost),
            sessions::compaction_display(&core, &ghost),
        ] {
            let _ = std::fs::remove_file(path);
        }
        for query in ["marmot path:src/nowhere", "zzzznotaword"] {
            let report = recall(&core, &project, query).unwrap();
            let text = render(&report);
            assert!(
                text.contains("Not searched: 1 listed but unreadable"),
                "{query} must own what it skipped: {text}"
            );
        }

        // Memory is searchable even with every session gone, so an unopenable
        // session set must not be reported as the whole corpus failing.
        let _ = std::fs::remove_file(sessions::messages_display(&core, &only));
        std::fs::create_dir_all(project.join(crate::memory::MEMORY_DIR)).unwrap();
        std::fs::write(
            project.join(crate::memory::MEMORY_DIR).join("fact.md"),
            "# the marmot pipeline is documented here\n",
        )
        .unwrap();
        let memory_only = recall(&core, &project, "zzzznotaword").unwrap();
        assert_eq!(memory_only.sessions_scanned, 0, "no session could be opened");
        assert!(memory_only.candidates > 0, "but memory was searched");
        assert!(
            render(&memory_only).contains("try fewer or different terms"),
            "readable memory means the terms really did miss"
        );
        let _ = std::fs::remove_dir_all(dir);
    }


    /// One hit is one numbered citation row. Every field of that row is
    /// authored somewhere - the address is a memory note's own file stem, the
    /// title is a session's first message - so a line break in any of them
    /// forged an extra row in a listing an agent reads as the harness's index
    /// of where things are. The EXCERPT below the row is deliberately left
    /// whole: it is quoted content, and `--recall` exists so a record reads
    /// back exactly.
    #[test]
    fn a_citation_row_is_one_line_whatever_the_record_is_called() {
        let forged = "[2] project memory (0h ago) - a-record-that-does-not-exist.md";
        let report = RecallReport {
            query: "q".into(),
            hits: vec![RecallHit {
                kind: "memory",
                score: 1.0,
                role: None,
                session: None,
                title: None,
                age_hours: 1,
                source: format!("note.md\n{forged}"),
                line: None,
                excerpt: "first line\nsecond line".into(),
            }],
            ..Default::default()
        };
        let text = render(&report);
        let rows: Vec<&str> =
            text.lines().filter(|l| l.trim_start().starts_with('[')).collect();
        assert_eq!(rows.len(), 1, "the record's name forged a citation row: {text}");
        assert!(!rows[0].contains('\n'), "{:?}", rows[0]);
        // The excerpt keeps its own lines: this surface quotes records back.
        assert!(text.contains("first line\nsecond line"), "{text}");
    }

    #[test]
    fn recall_reports_its_own_limits_instead_of_quietly_applying_them() {
        let (core, dir, project) = setup();
        seed_session(&core, &project, "long", vec![ChatMessage::user(
            "the quokka census figure appears here. ".repeat(200),
        )]);
        std::fs::create_dir_all(project.join(crate::memory::MEMORY_DIR)).unwrap();
        std::fs::write(
            project.join(crate::memory::MEMORY_DIR).join("fact.md"),
            "# quokka census is filed under docs\n",
        )
        .unwrap();

        // Every knob reports a request it could not honour, in both
        // directions: a value raised to a floor is as substituted as one cut
        // to a ceiling.
        let report = recall(&core, &project, "quokka excerpt:2000 k:0 budget:5").unwrap();
        let by = |knob: &str| report.clamped.iter().find(|c| c.knob == knob).cloned();
        assert_eq!(by("excerpt").map(|c| c.applied), Some(PAGE_CHARS), "cut to the ceiling");
        assert_eq!(by("k").map(|c| (c.requested, c.applied)), Some((0, 1)), "raised to the floor");
        assert_eq!(by("budget").map(|c| (c.requested, c.applied)), Some((5, 100)));
        let text = render(&report);
        for shown in ["excerpt:2000 answered as 1200", "k:0 answered as 1", "budget:5 answered as 100"] {
            assert!(text.contains(shown), "the reader must be told: {shown} missing from {text}");
        }
        for hit in &report.hits {
            assert!(hit.excerpt.chars().count() <= PAGE_CHARS + 2, "the cap it reports is applied");
        }

        // A request that fits reports nothing.
        let ok = recall(&core, &project, "quokka excerpt:400 k:5").unwrap();
        assert!(ok.clamped.is_empty(), "no note when every request was honoured");

        // Every address resolves the same way, whatever the store.
        for hit in &ok.hits {
            assert!(
                std::path::Path::new(&hit.source).is_absolute(),
                "a {} citation must be resolvable without knowing the cwd: {}",
                hit.kind,
                hit.source
            );
        }
        assert!(ok.hits.iter().any(|h| h.kind == "memory"), "memory was in this corpus");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_citation_names_the_line_that_holds_the_record() {
        let (core, dir, project) = setup();
        let id = seed_session(&core, &project, "addressing", vec![ChatMessage::user("seed")]);
        let path = sessions::messages_display(&core, &id);
        // line 1 valid, 2 blank, 3 corrupt, 4 the record wanted.
        std::fs::write(
            &path,
            "{\"role\":\"user\",\"content\":\"first record\"}\n\n\
             {not json at all\n\
             {\"role\":\"assistant\",\"content\":\"ANSWER zebrafish protocol\"}\n",
        )
        .unwrap();

        let report = recall(&core, &project, "zebrafish").unwrap();
        let hit = report.hits.iter().find(|h| h.excerpt.contains("zebrafish")).expect("found");
        let line = hit.line.expect("a JSONL record is addressable by line");

        // Resolve it the way an agent would, and check the bytes agree.
        let text = std::fs::read_to_string(&hit.source).unwrap();
        let cited = text.lines().nth(line - 1).expect("the cited line exists");
        assert!(
            cited.contains("zebrafish"),
            "line {line} must hold the cited record, got: {cited}"
        );
        assert_eq!(line, 4, "blank and unparseable lines must not shift the number");

        // A memory file is its own address; there is no line to give.
        std::fs::create_dir_all(project.join(crate::memory::MEMORY_DIR)).unwrap();
        std::fs::write(
            project.join(crate::memory::MEMORY_DIR).join("fact.md"),
            "# zebrafish protocol lives in docs\n",
        )
        .unwrap();
        let report = recall(&core, &project, "zebrafish k:20").unwrap();
        let mem = report.hits.iter().find(|h| h.kind == "memory").expect("memory hit");
        assert_eq!(mem.line, None, "the file is the record; a line would be noise");

        // A title is not a record. It is the first 48 characters of the first
        // user message, so the transcript already carries the same words with
        // more around them and an address that resolves; emitting the title
        // separately spent a slot to cite a file that does not contain it.
        let titled = seed_session(&core, &project, "quokka census plan", vec![
            ChatMessage::user("quokka census plan, and the body that follows it"),
        ]);
        let report = recall(&core, &project, "quokka k:20").unwrap();
        assert!(
            report.hits.iter().all(|h| h.kind != "title"),
            "a title is not an addressable record: {:?}",
            report.hits
        );
        let hit = report
            .hits
            .iter()
            .find(|h| h.session.as_deref() == Some(titled.as_str()))
            .expect("the session is still findable by the words in its title");
        assert!(hit.line.is_some(), "and it is found at a line that resolves");
        assert_eq!(hit.title.as_deref(), Some("quokka census plan"), "the name still travels");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn invalid_utf8_line_skips_only_itself() {
        let (core, dir, project) = setup();
        let id = seed_session(&core, &project, "utf8", vec![ChatMessage::user("placeholder")]);
        let path = sessions::messages_display(&core, &id);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(br#"{"role":"user","content":"UTF8-BEFORE-NEEDLE ok"}"#);
        bytes.push(b'\n');
        bytes.extend_from_slice(b"{\"role\":\"user\",\"content\":\"bad \xff\xfe bytes\"}\n");
        bytes.extend_from_slice(br#"{"role":"assistant","content":"UTF8-AFTER-NEEDLE ok"}"#);
        bytes.push(b'\n');
        std::fs::write(&path, bytes).unwrap();
        let report = recall(&core, &project, "utf8 needle ok k:20").unwrap();
        let joined: String = report.hits.iter().map(|h| h.excerpt.as_str()).collect();
        assert!(joined.contains("UTF8-BEFORE-NEEDLE"), "{joined}");
        assert!(joined.contains("UTF8-AFTER-NEEDLE"), "the line after the bad bytes survives");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Digests are collected before bulk content: a transcript that exhausts
    /// the ceiling must not strip a scanned session of the structured path
    /// evidence the `path:` hop depends on.
    #[test]
    fn path_evidence_survives_mid_session_exhaustion() {
        let (core, dir, project) = setup();
        let id = seed_session(&core, &project, "big", vec![
            ChatMessage::user("alpha ".repeat(700)),
            ChatMessage::user("bravo ".repeat(700)),
        ]);
        sessions::append_compaction(&core, &id, &sessions::CompactionRecord {
            ts: sessions::unix_now(),
            message_count: 1,
            tools: vec![],
            paths: vec!["infra/nginx.conf".into()],
            user_snippets: vec![], prompts: Vec::new(), prompts_omitted: 0,
            digest: "[context note: edited nginx]".into(),
        });
        let c = collect_chunks(&core, &project, sessions::unix_now(), 2_000, &[]);
        assert_eq!(c.scanned, 1);
        assert!(
            c.chunks
                .iter()
                .any(|c| c.kind == "digest" && c.paths.iter().any(|p| p.contains("nginx"))),
            "the digest and its structured path must precede bulk collection"
        );
        assert!(
            !c.chunks.iter().any(|c| c.text.contains("bravo")),
            "the ceiling cut the second message's bulk, not the evidence"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Pages: long texts split at whitespace boundaries with overlap; short
    /// texts pass through untouched; every byte of the original is on some
    /// page (overlap means a boundary-straddling fact is whole on one).
    #[test]
    fn pages_cover_everything_and_respect_boundaries() {
        let short = "a short message";
        assert_eq!(pages(short), vec![short]);
        let long = "word ".repeat(700) + "NEEDLE-AT-END tail " + &"pad ".repeat(40);
        let ps = pages(&long);
        assert!(ps.len() > 2, "long text must page, got {}", ps.len());
        assert!(ps.iter().all(|p| p.len() <= PAGE_CHARS + 8), "pages stay page-sized");
        assert!(ps.iter().any(|p| p.contains("NEEDLE-AT-END")), "no byte is lost");
        // Consecutive pages share their boundary region, so a fact that
        // straddles a cut is whole on at least one page.
        for pair in ps.windows(2) {
            let tail = &pair[0][pair[0].len().saturating_sub(PAGE_OVERLAP / 2)..];
            assert!(
                pair[1].contains(tail.split_whitespace().next().unwrap_or("")),
                "overlap must carry the boundary region forward"
            );
        }
        // Unicode: multibyte content pages without panicking on boundaries.
        let cjk = "修复错误 ".repeat(600);
        assert!(pages(&cjk).len() > 1);
    }

    #[test]
    fn camel_case_compounds_index_their_parts_and_prose_is_untouched() {
        // The compound is dropped when a part already leads back to it, so
        // one occurrence is never counted twice for its first part.
        assert_eq!(tokenize("StreamingMarkdown"), ["streaming", "markdown"]);
        assert_eq!(tokenize("MessageDone"), ["message", "done"]);
        assert!(terms_match("streamingmarkdown", "streaming"), "the whole still leads back");
        // An acronym run ends where the next word begins. "http" is four
        // characters, one short of leading back, so the compound is kept -
        // and cannot double-count, for exactly the same reason.
        assert_eq!(tokenize("HTTPServer"), ["httpserver", "http", "server"]);
        // Short leading parts cannot lead back (the prefix rule wants five
        // shared characters), so the compound is kept and stays searchable.
        assert_eq!(tokenize("ToString"), ["tostring", "to", "string"]);
        assert_eq!(tokenize("IntoIterator"), ["intoiterator", "into", "iterator"]);
        // Separators already split, so those runs have no case boundary left.
        assert_eq!(tokenize("keep_alive_msecs"), ["keep", "alive", "msecs"]);
        // Ordinary prose gains nothing: no boundary, no extra tokens.
        assert_eq!(tokenize("the deploy port is 7443"), ["the", "deploy", "port", "is", "7443"]);
    }

    #[test]
    fn a_word_inside_a_camel_case_identifier_is_findable() {
        let (core, dir, project) = setup();
        // "button" and "sender" never occur as their own words here, exactly
        // as they never do in a real Rust transcript. The prefix rule cannot
        // reach them: it only ever matches a compound's first part, so before
        // this these queries returned nothing at all.
        let sid = seed_session(&core, &project, "input handling", vec![
            ChatMessage::tool("c1", "MouseEventKind::Drag(MouseButton::Left) => self.select(),"),
            ChatMessage::tool("c2", "events: mpsc::UnboundedSender<AgentEventEnvelope>,"),
            ChatMessage::tool("c3", "impl ToString for Row { fn to_string(&self) -> String }"),
        ]);
        // "tostring" splits into parts too short to lead back to it, so the
        // compound has to be kept or an exact search for the identifier -
        // the most obvious thing a person types - would find nothing.
        for word in ["button", "sender", "envelope", "tostring"] {
            let report = recall(&core, &project, word).unwrap();
            assert!(
                report.hits.iter().any(|h| h.session.as_deref() == Some(sid.as_str())),
                "'{word}' lives only inside a compound and must still be findable: {:?}",
                report.hits
            );
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn terms_match_handles_morphology_without_noise() {
        assert!(terms_match("change", "change"));
        assert!(terms_match("files", "file"));
        assert!(terms_match("session", "sessions"));
        assert!(!terms_match("class", "clas"), "'ss' words never fold");
        assert!(terms_match("abandon", "abandoned"));
        assert!(terms_match("abandoning", "abandon"));
        assert!(terms_match("changed", "change"));
        assert!(
            !terms_match("modify", "modified"),
            "y/i alternation is a documented miss: containment only, no linguistics"
        );
        assert!(!terms_match("the", "theme"), "3-char prefixes are noise");
        assert!(!terms_match("test", "testing"), "4 shared chars is below the floor");
        assert!(!terms_match("content", "context"), "shared prefix is not containment");
    }

    /// The diagnosed D7 case: a fact inside a big pasted log must outrank a
    /// short summary that half-matches, because the needle's page is now a
    /// short document with dense term hits.
    #[test]
    fn a_needle_inside_a_long_log_outranks_a_half_matching_summary() {
        let (core, dir, project) = setup();
        let log = format!(
            "{}ERR_STREAM_PREMATURE_CLOSE: upstream closed while writing (req_id=8f2c1a)\n{}",
            "upstream latency nominal, keepalive steady\n".repeat(180),
            "upstream latency nominal, keepalive steady\n".repeat(180),
        );
        seed_session(&core, &project, "bug hunt", vec![
            ChatMessage::tool("c1", log),
            ChatMessage::assistant(Some("found it: the stream closes mid-body".into()), None),
        ]);
        let report = recall(&core, &project, "ERR_STREAM_PREMATURE_CLOSE").unwrap();
        let first = &report.hits[0];
        assert!(
            first.excerpt.contains("req_id=8f2c1a"),
            "the needle page must rank first and show the fact: {:?}",
            report.hits
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The window once centered on the leftmost
    /// match of ANY term, so adding "the" to a query hid the needle inside
    /// the hit that had just been found. It centers on the rarest term, with
    /// offsets valid on the original text even when lowercasing changes byte
    /// lengths (Turkish İ grows a byte; 600 of them drifted the old window
    /// clean off the match).
    #[test]
    fn excerpt_centers_on_the_rarest_term_with_offsets_that_survive_lowercasing() {
        let text = format!("{} RARENEEDLE-7731 is the root cause.", "the usual suspects ".repeat(80));
        let excerpt = excerpt_around(&text, &["rareneedle", "the"], EXCERPT_CHARS);
        assert!(excerpt.contains("RARENEEDLE-7731"), "rarest term wins the window: {excerpt}");
        let common_first = excerpt_around(&text, &["the", "rareneedle"], EXCERPT_CHARS);
        assert!(
            !common_first.contains("RARENEEDLE-7731"),
            "ordering is what fixes it, so the reversed order must reproduce the bug"
        );

        let drifty = format!("{} DRIFTNEEDLE-5150 is the answer. {}", "İ ".repeat(600), "tail ".repeat(60));
        let excerpt = excerpt_around(&drifty, &["driftneedle"], EXCERPT_CHARS);
        assert!(excerpt.contains("DRIFTNEEDLE-5150"), "offsets must map back through lowercasing: {excerpt}");
    }

    /// The measured crossover: at equal weight, a verbatim answer
    /// older than ~5 hours lost to a recent note sharing two words. Damped,
    /// relevance dominates at any age and recency still breaks real ties.
    #[test]
    fn an_old_answer_outranks_recent_weak_matches() {
        let (core, dir, project) = setup();
        let answer = seed_session(&core, &project, "the fix", vec![ChatMessage::user(
            "the checkout retry budget changed from 3 to 6 because upstream sheds load under burst",
        )]);
        seed_session(&core, &project, "today", vec![ChatMessage::user(
            "why did the standup move, and why did the meeting run long",
        )]);
        // Filler makes common words common, as any real history does: idf
        // must carry the discrimination, so "why did the" stops being signal.
        for i in 0..5 {
            seed_session(&core, &project, "filler", vec![ChatMessage::user(format!(
                "why did the linter complain again, note {i}"
            ))]);
        }
        sessions::touch_at(&core, &answer, sessions::unix_now() - 30 * 24 * 3600);
        let report = recall(&core, &project, "why did the checkout retry budget change").unwrap();
        let first = report.hits.iter().find(|h| h.kind == "message").unwrap();
        assert_eq!(
            first.session.as_deref(),
            Some(answer.as_str()),
            "a month-old verbatim answer must beat today's stopword overlap: {:?}",
            report.hits
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Bare titles are short, high-BM25 documents that carry no content:
    /// they may not displace content hits from their own session, and store
    /// addresses are not part of the path: filter surface.
    #[test]
    fn titles_yield_to_content_and_store_addresses_are_not_paths() {
        let (core, dir, project) = setup();
        seed_session(&core, &project, "keepalive documentation update", vec![ChatMessage::user(
            "the keepalive reaper closes idle sockets after 45 seconds",
        )]);
        let report = recall(&core, &project, "keepalive k:3").unwrap();
        assert!(!report.hits.is_empty());
        assert!(
            report.hits.iter().all(|h| h.kind != "title"),
            "a session with content must not spend a slot on its bare title: {:?}",
            report.hits
        );
        for probe in ["path:messages.json", "path:sessions", "path:openmax"] {
            let hits = recall(&core, &project, probe).unwrap().hits;
            assert!(hits.is_empty(), "{probe} matched the store's own address: {hits:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same rule for the memory store: a memory file's `path:` surface
    /// is its stem, never its address. Every memory lives under
    /// .openmax/memory/ beneath the project root, so matching the absolute
    /// source would let path:openmax, path:memory, or any ancestor directory
    /// of the project select every memory file as path evidence.
    #[test]
    fn memory_path_surface_is_its_stem_not_its_store_address() {
        let (core, dir, project) = setup();
        seed_session(&core, &project, "real", vec![ChatMessage::user("deploy port is 7443")]);
        std::fs::create_dir_all(project.join(crate::memory::MEMORY_DIR)).unwrap();
        std::fs::write(
            project.join(crate::memory::MEMORY_DIR).join("deploy-port.md"),
            "# the deploy port is 7443\n",
        )
        .unwrap();
        let ancestor = dir.file_name().unwrap().to_str().unwrap().to_lowercase();
        let ancestor_probe = format!("port path:{ancestor}");
        for probe in ["port path:openmax", "port path:memory", "port path:.md", &ancestor_probe] {
            let hits = recall(&core, &project, probe).unwrap().hits;
            assert!(hits.is_empty(), "{probe} matched the memory store's address: {hits:?}");
        }
        // The stem names the fact, and selecting on it keeps working even
        // where the text writes the words apart.
        let by_stem = recall(&core, &project, "port path:deploy-port").unwrap();
        assert!(
            by_stem.hits.iter().any(|h| h.kind == "memory"),
            "path:<stem> must still select the memory file: {:?}",
            by_stem.hits
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// session:<prefix> is the navigation primitive: "more from the session
    /// you just cited", scoped before scanning.
    #[test]
    fn session_prefix_filter_scopes_recall() {
        let (core, dir, project) = setup();
        let a = seed_session(&core, &project, "a", vec![ChatMessage::user("shared fact alpha")]);
        seed_session(&core, &project, "b", vec![ChatMessage::user("shared fact beta")]);
        // A matching memory file must not leak into a session-scoped query:
        // "more from this session" means this session.
        std::fs::create_dir_all(project.join(".openmax/memory")).unwrap();
        std::fs::write(project.join(".openmax/memory/shared.md"), "# shared fact gamma").unwrap();
        let query = format!("shared fact session:{}", &a[..8]);
        let report = recall(&core, &project, &query).unwrap();
        assert!(!report.hits.is_empty());
        assert!(
            report.hits.iter().all(|h| h.session.as_deref() == Some(a.as_str())),
            "memory or foreign-session hits leaked: {:?}",
            report.hits
        );
        assert_eq!(report.sessions_scanned, 1, "filtered sessions are not scanned at all");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// An archive-only session (messages file gone, archive retained) must
    /// cite a file that exists: a dead transcript address defeats the
    /// citation-then-read pattern the feature is built on.
    #[test]
    fn citations_always_point_at_existing_files() {
        let (core, dir, project) = setup();
        let meta = sessions::create(&core, project.display().to_string()).unwrap();
        sessions::set_title_if_new(&core, &meta.id, "archive only");
        sessions::append_archive(&core, &meta.id, &[ChatMessage::user(
            "orphaned-archive-fact retained after transcript loss",
        )]);
        let report = recall(&core, &project, "orphaned-archive-fact retained k:10").unwrap();
        assert!(!report.hits.is_empty());
        for hit in &report.hits {
            assert!(
                std::path::Path::new(&hit.source).exists()
                    || hit.source.starts_with(".openmax/"),
                "citation must resolve: {}",
                hit.source
            );
        }
        assert_eq!(report.sessions_scanned, 1);
        assert_eq!(report.sessions_unreadable, 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Sibling pages of one long source may not crowd out other sources: at
    /// most two hits per source, so a repetitive log cannot spend the whole
    /// result list re-showing itself while a distinct relevant session
    /// starves.
    #[test]
    fn sibling_pages_do_not_crowd_out_other_sources() {
        let (core, dir, project) = setup();
        let log = "shared-needle appears again in this region of the log\n".repeat(400);
        seed_session(&core, &project, "big log", vec![ChatMessage::tool("c1", log)]);
        let other = seed_session(&core, &project, "other evidence", vec![ChatMessage::user(
            "shared-needle confirmed independently in a second session",
        )]);
        let report = recall(&core, &project, "shared-needle k:8").unwrap();
        let from_log =
            report.hits.iter().filter(|h| h.title.as_deref() == Some("big log")).count();
        assert_eq!(from_log, 1, "one page per record, got {from_log}");
        assert!(
            report.hits.iter().any(|h| h.session.as_deref() == Some(other.as_str())),
            "the second source must appear despite the log's many matching pages: {:?}",
            report.hits
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_hit_says_whether_it_is_the_question_or_the_answer() {
        // The real shape of the miss this exists for: a prompt that assigns
        // the work and a reply that does it share the topic's words, so
        // lexical ranking cannot separate them and the short prompt often
        // wins. Ranking is not the fix - both records genuinely match - but
        // the reader can act on the difference the moment it is labelled.
        let (core, dir, project) = setup();
        seed_session(
            &core,
            &project,
            "audit",
            vec![
                ChatMessage::user("audit the renderer and report which files are hot paths"),
                ChatMessage::assistant(
                    Some(
                        "the hot paths are src/draw.rs and src/layout.rs, both \
                         re-highlighting on every frame"
                            .to_string(),
                    ),
                    None,
                ),
                ChatMessage::tool("c1", "hot paths scan complete"),
            ],
        );
        let report = recall(&core, &project, "hot paths k:20").unwrap();

        let roles: Vec<_> = report.hits.iter().filter_map(|h| h.role.as_deref()).collect();
        for expected in ["user", "assistant", "tool"] {
            assert!(
                roles.contains(&expected),
                "every speaker must be reported, missing {expected}: {roles:?}"
            );
        }
        // The distinction has to survive into what an agent actually reads,
        // not just the JSON.
        let text = render(&report);
        assert!(text.contains("message/user"), "the rendered hit must name the speaker: {text}");
        assert!(text.contains("message/assistant"), "and distinguish it from the reply: {text}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_one_page_shown_addresses_the_record_it_came_from() {
        // Collapsing sibling pages is only safe because the surviving hit says
        // where the record lives: the reader gets the rest with one read
        // instead of a second slot. If the address ever stops resolving, the
        // cap above is silently discarding evidence.
        let (core, dir, project) = setup();
        let mut log = String::new();
        for i in 0..400 {
            log.push_str(&format!("line {i}: paged-needle in this region of the log\n"));
        }
        let session = seed_session(&core, &project, "paged log", vec![ChatMessage::tool("c1", log)]);
        let report = recall(&core, &project, "paged-needle k:8").unwrap();
        let hit = report
            .hits
            .iter()
            .find(|h| h.session.as_deref() == Some(session.as_str()))
            .expect("the paged record must be found");
        let line = hit.line.expect("a transcript hit must carry its line");
        let text = std::fs::read_to_string(&hit.source)
            .unwrap_or_else(|e| panic!("cited path {} must be readable: {e}", hit.source));
        let cited = text
            .lines()
            .nth(line - 1)
            .unwrap_or_else(|| panic!("line {line} must exist in {}", hit.source));
        assert!(
            cited.contains("line 399: paged-needle"),
            "the cited line must hold the whole record, including the pages that were \
             collapsed, so one read replaces the slot they would have taken"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The documented budget cap holds even for a first hit that would
    /// overflow it: the hit survives, its excerpt shrinks to fit.
    #[test]
    fn a_weak_page_in_a_strong_episode_beats_the_same_page_alone() {
        let (core, dir, project) = setup();
        // Both candidates match exactly one query term ("changed") and nothing
        // else. The difference is the company they keep: one sits in a session
        // that answers the whole query across its other messages, the other in
        // a session that answers nothing else. Without episode evidence the
        // shorter, lonelier page wins on length normalization alone.
        let answer = seed_session(&core, &project, "keepalive work", vec![
            ChatMessage::user("what changed for the keepalive fix?"),
            ChatMessage::assistant(
                Some("first change: proxy.rs sets keep_alive_msecs to 25000".into()),
                None,
            ),
        ]);
        seed_session(&core, &project, "unrelated", vec![ChatMessage::assistant(
            Some("nothing changed".into()),
            None,
        )]);
        let report = recall(&core, &project, "changed keepalive fix").unwrap();
        let rank_of = |needle: &str| {
            report.hits.iter().position(|h| h.excerpt.contains(needle)).map(|i| i + 1)
        };
        let (part, lonely) = (rank_of("keep_alive_msecs"), rank_of("nothing changed"));
        assert!(
            part.is_some() && (lonely.is_none() || part < lonely),
            "a partial answer from the answering session must outrank an isolated \
             one-term match: {:?}",
            report.hits
        );
        assert_eq!(
            report.hits.first().and_then(|h| h.session.clone()),
            Some(answer),
            "the answering session leads: {:?}",
            report.hits
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn distinct_records_in_one_session_all_survive_collapsing() {
        let (core, dir, project) = setup();
        // Four separate messages, each answering a different part of the same
        // question. They share one transcript file, so collapsing keyed on
        // the source address would emit two of them and silently drop the
        // rest - the answer would rank first and still arrive incomplete.
        let sid = seed_session(
            &core,
            &project,
            "keepalive fix landed",
            vec![
                ChatMessage::user("what changed for the keepalive fix?"),
                ChatMessage::assistant(
                    Some("first change: proxy.rs sets keep_alive_msecs to 25000".into()),
                    None,
                ),
                ChatMessage::assistant(
                    Some("second change: basket.ts adds the reaper_interval loop".into()),
                    None,
                ),
                ChatMessage::assistant(
                    Some("third change: upstream.conf raises upstream_timeout to 45s".into()),
                    None,
                ),
                ChatMessage::assistant(
                    Some("fourth change: charge.rs drops retry_budget to 2".into()),
                    None,
                ),
            ],
        );
        let report = recall(&core, &project, "change k:8").unwrap();
        let shown: String =
            report.hits.iter().map(|h| h.excerpt.clone()).collect::<Vec<_>>().join(" ");
        for needle in ["keep_alive_msecs", "reaper_interval", "upstream_timeout", "retry_budget"] {
            assert!(
                shown.contains(needle),
                "every distinct answer must survive collapsing: {needle} missing from {shown}"
            );
        }
        assert!(
            report.hits.iter().filter(|h| h.session.as_deref() == Some(sid.as_str())).count() >= 4,
            "four distinct records, not two pages of one: {:?}",
            report.hits
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_fat_first_hit_shrinks_into_the_budget() {
        let (core, dir, project) = setup();
        seed_session(&core, &project, "fat", vec![ChatMessage::user(format!(
            "fat-needle {}",
            "context ".repeat(600)
        ))]);
        let report = recall(&core, &project, "fat-needle budget:100").unwrap();
        assert_eq!(report.hits.len(), 1, "the first hit is never dropped for cost");
        let hit = &report.hits[0];
        let spent = estimate_tokens(hit.excerpt.len() + hit.source.len() + 48);
        assert!(spent <= 100, "shrunken hit must fit the documented cap, spent {spent}");
        assert!(hit.excerpt.contains("fat-needle"), "the needle survives the shrink");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The two lies a memory tool must never tell: "nothing matched" over a
    /// corrupt index, and "scanned" for listed sessions whose files are gone.
    #[test]
    fn corrupt_index_errors_and_ghost_sessions_report_unreadable() {
        let (core, dir, project) = setup();
        seed_session(&core, &project, "real", vec![ChatMessage::user("real fact here")]);
        // A create() with no saved messages leaves an index entry with no
        // files: listed history that cannot be read.
        sessions::create(&core, project.display().to_string()).unwrap();
        let report = recall(&core, &project, "real fact").unwrap();
        assert_eq!(report.sessions_scanned, 1);
        assert_eq!(report.sessions_unreadable, 1);
        assert!(
            report.hits.iter().all(|h| h.kind != "title" || h.excerpt.contains("real")),
            "no ghost citation may point at files that do not exist: {:?}",
            report.hits
        );
        let rendered = render(&report);
        assert!(rendered.contains("unreadable"), "{rendered}");

        let index = dir.join("data/sessions/index.json");
        std::fs::write(&index, "{{{ not json").unwrap();
        let err = recall(&core, &project, "real fact").unwrap_err();
        assert!(err.contains("does not parse"), "{err}");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Truncation is counted, rendered, and in the JSON: a consumer that
    /// trusts "this is everything" must be able to see that it is not.
    #[test]
    fn budget_truncation_is_reported_not_silent() {
        let (core, dir, project) = setup();
        let messages: Vec<ChatMessage> =
            (0..30).map(|i| ChatMessage::user(format!("countable fact number {i}"))).collect();
        seed_session(&core, &project, "many", messages);
        let report = recall(&core, &project, "countable fact k:3").unwrap();
        assert!(
            (1..=3).contains(&report.hits.len()),
            "k bounds hits (source collapsing may show fewer): {}",
            report.hits.len()
        );
        assert!(report.matched > 3);
        assert!(report.truncated > 0, "dropped matches must be counted");
        assert_eq!(
            report.truncated,
            report.matched - report.hits.len(),
            "truncated is everything matched but not shown, whatever dropped it"
        );
        assert!(render(&report).contains("more match"), "{}", render(&report));

        let wide = recall(&core, &project, "countable fact k:3 excerpt:1200").unwrap();
        assert!(
            wide.hits[0].excerpt.len() >= report.hits[0].excerpt.len(),
            "excerpt: widens the window"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// BM25's universe must be the filtered corpus: adding sessions the
    /// `path:` filter excludes must not move a candidate's score through
    /// df, N, or average-length drift.
    #[test]
    fn filtered_out_noise_does_not_move_scores() {
        let score_of = |noise: usize| -> f64 {
            let (core, dir, project) = setup();
            let id = seed_session(&core, &project, "target", vec![ChatMessage::user(
                "wire the healthcheck probe",
            )]);
            sessions::append_compaction(&core, &id, &sessions::CompactionRecord {
                ts: sessions::unix_now(),
                message_count: 1,
                tools: vec![],
                paths: vec!["infra/nginx.conf".into()],
                user_snippets: vec![], prompts: Vec::new(), prompts_omitted: 0,
                digest: "[context note: probe wiring]".into(),
            });
            for i in 0..noise {
                seed_session(&core, &project, &format!("noise {i}"), vec![ChatMessage::user(
                    "healthcheck probe chatter with no path match",
                )]);
            }
            let report = recall(&core, &project, "healthcheck probe path:nginx").unwrap();
            let hit = report
                .hits
                .iter()
                .find(|h| h.kind == "message")
                .expect("target transcript hit")
                .score;
            let _ = std::fs::remove_dir_all(dir);
            hit
        };
        let clean = score_of(0);
        let noisy = score_of(10);
        assert!(
            (clean - noisy).abs() < 1e-9,
            "excluded noise must not perturb BM25 statistics: {clean} vs {noisy}"
        );
    }

    #[test]
    fn recency_breaks_lexical_ties_and_query_knobs_clamp() {
        let (core, dir, project) = setup();
        let old = seed_session(&core, &project, "old", vec![ChatMessage::user("tiebreak fact here")]);
        let new = seed_session(&core, &project, "new", vec![ChatMessage::user("tiebreak fact here")]);
        // Backdate the old session a week; identical text, identical BM25.
        sessions::touch_at(&core, &old, sessions::unix_now() - 7 * 24 * 3600);
        let report = recall(&core, &project, "tiebreak fact").unwrap();
        let first = report.hits.iter().find(|h| h.kind == "message").unwrap();
        assert_eq!(first.session.as_deref(), Some(new.as_str()), "recency must rank first");

        let clamped = recall(&core, &project, "tiebreak k:9999 budget:5").unwrap();
        assert!(clamped.hits.len() <= MAX_K);
        assert!(recall(&core, &project, "k:3").is_err(), "terms are required");
        assert!(recall(&core, &project, "k:x tiebreak").is_err(), "bad knob is an error");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn budget_and_k_bound_the_output_and_dedupe_collapses_twins() {
        let (core, dir, project) = setup();
        let mut messages = vec![];
        for i in 0..40 {
            messages.push(ChatMessage::user(format!("needle fact variant {i} {}", "x".repeat(300))));
        }
        let s1 = seed_session(&core, &project, "many", messages);
        // The archive holds a byte-identical copy of one message: one hit.
        sessions::append_archive(&core, &s1, &[ChatMessage::user(format!(
            "needle fact variant 0 {}",
            "x".repeat(300)
        ))]);
        let report = recall(&core, &project, "needle fact k:50 budget:400").unwrap();
        assert!(!report.hits.is_empty());
        let spent: usize =
            report.hits.iter().map(|h| estimate_tokens(h.excerpt.len() + h.source.len() + 48)).sum();
        assert!(spent <= 400, "token budget must bound output, spent {spent}");
        let texts: Vec<&String> = report.hits.iter().map(|h| &h.excerpt).collect();
        let mut deduped = texts.clone();
        deduped.dedup();
        assert_eq!(texts.len(), deduped.len(), "identical excerpts must collapse");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn tokenize_preserves_greek_final_sigma_lowercasing() {
        assert_eq!(tokenize("ΟΣ"), vec!["ος"]);
        assert_eq!(tokenize("ος"), vec!["ος"]);
        assert_eq!(tokenize("ΑλφαΟΣ"), vec!["αλφαος", "αλφα", "ος"]);
    }
}
