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
    let (mut lowered, mut back) = (String::with_capacity(text.len()), Vec::with_capacity(text.len() + 8));
    for (orig_idx, ch) in text.char_indices() {
        for lc in ch.to_lowercase() {
            let start = lowered.len();
            lowered.push(if lc == 'ς' { 'σ' } else { lc });
            back.resize(back.len() + lowered.len() - start, orig_idx);
        }
    }
    let folded: std::borrow::Cow<'_, str> = if needle_lower.contains('ς') { needle_lower.replace('ς', "σ").into() } else { needle_lower.into() };
    lowered.find(folded.as_ref()).map(|i| back[i])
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
fn message_recall_text(m: &crate::types::ChatMessage) -> Option<String> {
    let mut ps = Vec::new();
    if let Some(s) = m.content.as_deref().filter(|s| !s.trim().is_empty()) { ps.push(s.into()); }
    for c in m.tool_calls.iter().flatten() { ps.push(format!("[call {}] {}", c.function.name, c.function.arguments)); }
    let th = m.reasoning_content.as_deref().or(m.reasoning.as_deref()).map(str::trim);
    if let Some(t) = th.filter(|s| !s.is_empty()) { ps.push(format!("[thought] {t}")); }
    (!ps.is_empty()).then(|| ps.join("\n"))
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
                let Some(content) = message_recall_text(&msg) else { continue };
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
        report.hits.len(), pl(report.hits.len()), crate::text::one_line(&report.query),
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
        out.push_str(&format!("\n    {}\n", crate::text::one_line(&hit.excerpt)));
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
pub(crate) fn find_ci_for_test(text: &str, needle_lower: &str) -> Option<usize> {
    find_ci(text, needle_lower)
}
#[cfg(test)]
pub(crate) fn pages_for_test(text: &str) -> Vec<&str> {
    pages(text)
}
#[cfg(test)]
pub(crate) fn tokenize_for_test(text: &str) -> Vec<String> {
    tokenize(text)
}
#[cfg(test)]
pub(crate) fn excerpt_around_for_test(text: &str, terms: &[&str], width: usize) -> String {
    excerpt_around(text, terms, width)
}
#[cfg(test)]
mod quality;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::ChatMessage;
    use std::path::PathBuf;

    struct Env {
        dir: PathBuf,
        project: PathBuf,
        core: std::sync::Arc<Core>,
    }

    impl Env {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("omx-recall-{}", uuid::Uuid::new_v4()));
            let project = dir.join("project");
            std::fs::create_dir_all(&project).unwrap();
            let (core, _rx) = Core::new(dir.join("data")).unwrap();
            Self { dir, project, core }
        }
        fn seed(&self, title: &str, messages: Vec<ChatMessage>) -> String {
            self.seed_in(&self.project, title, messages)
        }
        fn seed_in(&self, project: &Path, title: &str, messages: Vec<ChatMessage>) -> String {
            let meta = sessions::create(&self.core, project.display().to_string()).unwrap();
            sessions::set_title_if_new(&self.core, &meta.id, title);
            let mut p = 0;
            sessions::save_messages(&self.core, &meta.id, &messages, &mut p, false);
            meta.id
        }
        fn add_memory(&self, name: &str, body: &str) {
            let dir = self.project.join(crate::memory::MEMORY_DIR);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(name), body).unwrap();
        }
        fn add_digest(&self, id: &str, paths: Vec<&str>, digest: &str) {
            sessions::append_compaction(&self.core, id, &sessions::CompactionRecord {
                ts: sessions::unix_now(), message_count: 1, tools: vec![],
                paths: paths.into_iter().map(String::from).collect(),
                user_snippets: vec![], prompts: vec![], prompts_omitted: 0, digest: digest.into(),
            });
        }
    }

    impl Drop for Env {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.dir); }
    }

    #[test]
    fn recall_stores_isolation_filters_and_line_accuracy() {
        let env = Env::new();
        let s1 = env.seed("fix nginx", vec![
            ChatMessage::system("system noise zebra-needle"),
            ChatMessage::user("the deploy port is 7443, wire the healthcheck"),
            ChatMessage::assistant(Some("done: healthcheck hits /healthz on 7443".into()), None),
        ]);
        sessions::append_archive(&env.core, &s1, &[ChatMessage::tool("c1", "archived-fact: retry budget is 6")]);
        env.add_digest(&s1, vec!["infra/nginx.conf"], "[context note: wired port]");
        env.add_memory("deploy-port.md", "# The deploy port is 7443\nSet in infra/nginx.conf.");
        let other = env.dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        env.seed_in(&other, "other", vec![ChatMessage::user("leaky-unicorn elsewhere")]);

        assert!(recall(&env.core, &env.project, "leaky-unicorn").unwrap().hits.is_empty());
        assert!(recall(&env.core, &env.project, "zebra-needle").unwrap().hits.is_empty());

        let r = recall(&env.core, &env.project, "deploy port 7443 k:20").unwrap();
        let mem = r.hits.iter().find(|h| h.kind == "memory").unwrap();
        let msg = r.hits.iter().find(|h| h.kind == "message").unwrap();
        assert!(Path::new(&mem.source).is_absolute() && mem.line.is_none() && msg.line.is_some());
        assert!(recall(&env.core, &env.project, "retry budget").unwrap().hits.iter().any(|h| h.kind == "archive"));

        // path: hops via digest and never matches store addresses; session: scopes before scan.
        let hopped = recall(&env.core, &env.project, "healthcheck path:nginx").unwrap();
        assert!(hopped.hits.iter().any(|h| h.kind == "message") && hopped.hits.iter().all(|h| h.session.as_deref() == Some(s1.as_str())));
        let anc = env.dir.file_name().unwrap().to_str().unwrap().to_lowercase();
        for probe in ["path:messages.json", "port path:openmax", &format!("port path:{anc}")] {
            assert!(recall(&env.core, &env.project, probe).unwrap().hits.is_empty(), "{probe}");
        }
        let scoped = recall(&env.core, &env.project, &format!("deploy port session:{}", &s1[..8])).unwrap();
        assert_eq!(scoped.sessions_scanned, 1);

        // Exact line numbers over blank & non-UTF-8 lines; single-line citation injection guard.
        let lid = env.seed("lines", vec![ChatMessage::user("seed")]);
        let mut raw = b"{\"role\":\"user\",\"content\":\"BEFORE-NEEDLE\"}\n\n{\"role\":\"user\",\"content\":\"bad \xff\xfe\"}\n{\"role\":\"assistant\",\"content\":\"AFTER-NEEDLE zebrafish\"}\n".to_vec();
        std::fs::write(sessions::messages_display(&env.core, &lid), &raw).unwrap();
        raw.clear();
        assert_eq!(recall(&env.core, &env.project, "zebrafish").unwrap().hits[0].line, Some(4));

        let forged = RecallReport {
            query: "q".into(),
            hits: vec![RecallHit { kind: "memory", score: 1.0, role: None, session: None, title: None, age_hours: 1, source: "note.md\n[2] fake".into(), line: None, excerpt: "l1\nl2".into() }],
            ..Default::default()
        };
        assert_eq!(render(&forged).lines().filter(|l| l.trim_start().starts_with('[')).count(), 1);
    }

    #[test]
    fn scan_ceiling_partial_and_corrupt_index() {
        let env = Env::new();
        let ps = env.seed("big", vec![
            ChatMessage::user(format!("head {}", "x ".repeat(900))),
            ChatMessage::user(format!("TAIL-NEEDLE {}", "y ".repeat(900))),
        ]);
        env.add_digest(&ps, vec!["infra/nginx.conf"], "[context note: nginx]");
        let tight = collect_chunks(&env.core, &env.project, sessions::unix_now(), 1_500, &[]);
        assert_eq!((tight.scanned, tight.partial), (1, 1));
        assert!(tight.chunks.iter().any(|x| x.kind == "digest") && !tight.chunks.iter().any(|x| x.text.contains("TAIL-NEEDLE")));

        let wide = Env::new();
        wide.seed("wide", vec![ChatMessage::user(format!("T {}", "z".repeat(MAX_CHUNK_BYTES + 2_000)))]);
        assert_eq!(collect_chunks(&wide.core, &wide.project, sessions::unix_now(), 1_000, &[]).partial, 1);

        std::fs::write(env.dir.join("data/sessions/index.json"), "{{{ not json").unwrap();
        assert!(recall(&env.core, &env.project, "head").is_err());
    }

    #[test]
    fn tokenization_paging_excerpt_ranking_and_budget() {
        assert_eq!(tokenize("HTTPServer"), ["httpserver", "http", "server"]);
        assert_eq!(tokenize("ΑλφαΟΣ"), ["αλφαος", "αλφα", "ος"]);
        assert!(terms_match("abandon", "abandoned") && !terms_match("test", "testing") && !terms_match("content", "context"));

        let drifty = format!("{} DRIFTNEEDLE-5150 answer. {}", "İ ".repeat(600), "tail ".repeat(60));
        assert!(excerpt_around(&drifty, &["driftneedle"], EXCERPT_CHARS).contains("DRIFTNEEDLE-5150"));
        assert!(pages(&"修复错误 ".repeat(600)).len() > 1);

        // Old exact answer beats stopword overlap; recency breaks identical BM25 ties.
        let env = Env::new();
        let ans = env.seed("fix", vec![ChatMessage::user("checkout retry budget changed from 3 to 6")]);
        env.seed("today", vec![ChatMessage::user("why did the standup move and why did it run long")]);
        sessions::touch_at(&env.core, &ans, sessions::unix_now() - 30 * 24 * 3600);
        assert_eq!(recall(&env.core, &env.project, "why did the checkout retry budget change").unwrap().hits[0].session.as_deref(), Some(ans.as_str()));

        let tie = Env::new();
        let old = tie.seed("old", vec![ChatMessage::user("tiebreak fact here")]);
        let new = tie.seed("new", vec![ChatMessage::user("tiebreak fact here")]);
        sessions::touch_at(&tie.core, &old, sessions::unix_now() - 7 * 24 * 3600);
        assert_eq!(recall(&tie.core, &tie.project, "tiebreak fact").unwrap().hits[0].session.as_deref(), Some(new.as_str()));

        // Sibling pages of one huge log collapse to 1 hit; filtered noise does not perturb BM25 scores.
        let pg = Env::new();
        let big: String = (0..400).map(|i| format!("line {i}: paged-needle region\n")).collect();
        let ls = pg.seed("log", vec![ChatMessage::tool("c1", big)]);
        let os = pg.seed("other", vec![ChatMessage::user("paged-needle second session")]);
        let pr = recall(&pg.core, &pg.project, "paged-needle k:8").unwrap();
        assert_eq!(pr.hits.iter().filter(|h| h.session.as_deref() == Some(ls.as_str())).count(), 1);
        assert!(pr.hits.iter().any(|h| h.session.as_deref() == Some(os.as_str())));

        let score_of = |noise: usize| -> f64 {
            let e = Env::new();
            let id = e.seed("t", vec![ChatMessage::user("wire the healthcheck probe")]);
            e.add_digest(&id, vec!["infra/nginx.conf"], "[context note: probe]");
            for i in 0..noise { e.seed("n", vec![ChatMessage::user(format!("healthcheck probe chatter {i}"))]); }
            recall(&e.core, &e.project, "healthcheck probe path:nginx").unwrap().hits.iter().find(|h| h.kind == "message").unwrap().score
        };
        assert!((score_of(0) - score_of(10)).abs() < 1e-9);

        // Knob clamping, invalid queries, budget shrinking & dedupe.
        let be = Env::new();
        let msgs: Vec<_> = (0..30).map(|i| ChatMessage::user(format!("needle variant {i} {}", "x".repeat(300)))).collect();
        let s1 = be.seed("many", msgs);
        sessions::append_archive(&be.core, &s1, &[ChatMessage::user(format!("needle variant 0 {}", "x".repeat(300)))]);
        assert_eq!(recall(&be.core, &be.project, "needle excerpt:2000 k:0 budget:5").unwrap().clamped.len(), 3);
        assert!(recall(&be.core, &be.project, "k:3").is_err() && recall(&be.core, &be.project, "k:x needle").is_err());
        let r = recall(&be.core, &be.project, "needle variant k:50 budget:400").unwrap();
        let spent: usize = r.hits.iter().map(|h| estimate_tokens(h.excerpt.len() + h.source.len() + 48)).sum();
        assert!(spent <= 400 && r.truncated == r.matched - r.hits.len() && r.truncated > 0);
        let texts: Vec<_> = r.hits.iter().map(|h| &h.excerpt).collect();
        let mut dedup = texts.clone();
        dedup.dedup();
        assert_eq!(texts.len(), dedup.len());
    }

    #[test]
    fn apex_v10_recall_indexes_tool_calls_and_reasoning_on_empty_content() {
        let env = Env::new();
        let sid = env.seed("marathon", vec![ChatMessage::user("debug auth token expiry")]);
        let mut tc_msg = ChatMessage::assistant(
            None,
            Some(vec![crate::types::ToolCall {
                id: "c1".into(),
                kind: "function".into(),
                function: crate::types::ToolCallFunction {
                    name: "edit_file".into(),
                    arguments: format!("{{\"pad\":\"{}\",\"path\":\"src/auth_expiry.rs\",\"old_string\":\"clock_skew_ms\",\"new_string\":\"clock_skew_secs\"}}", "x".repeat(700)),
                },
                extra_content: None,
            }]),
        );
        tc_msg.reasoning_content = Some(format!("{} Root cause confirmed: monotonic_drift_guard overflowed in epoch 1", "r ".repeat(1_500)));
        sessions::append_archive(&env.core, &sid, &[tc_msg]);

        let by_call = recall(&env.core, &env.project, "clock_skew_ms").unwrap();
        assert!(by_call.hits.iter().any(|h| h.kind == "archive" && h.excerpt.contains("clock_skew_ms")), "{:?}", by_call.hits);
        let by_thought = recall(&env.core, &env.project, "monotonic_drift_guard").unwrap();
        assert!(by_thought.hits.iter().any(|h| h.kind == "archive" && h.excerpt.contains("monotonic_drift_guard")), "{:?}", by_thought.hits);
    }
}
