use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::io::Read as _;
use std::path::Path;
use std::rc::Rc;
use crate::sessions;
use crate::state::Core;
use crate::text::{ceil_char_boundary, floor_char_boundary};
use crate::types::estimate_tokens;
use crate::util::{plural, truncate_bytes};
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
const STOPWORDS: &str = "a an and are as at be but by did do does for from had has have how i if in is it of on or our so that the then this to was we were what when where which who why will with you";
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
#[derive(Clone)]
struct Chunk {
    kind: &'static str,
    role: Option<Cow<'static, str>>,
    session: Option<Rc<str>>,
    title: Option<Rc<str>>,
    age_hours: u64,
    source: Rc<str>,
    line: Option<usize>,
    text: String,
    paths: Vec<String>,
}
impl Chunk {
    fn new(kind: &'static str, age_hours: u64, source: Rc<str>) -> Self {
        Self { kind, role: None, session: None, title: None, age_hours, source, line: None, text: String::new(), paths: Vec::new() }
    }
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
        if let Some((v, dst)) = [("path:", &mut path_filters), ("session:", &mut session_filters)]
            .into_iter().find_map(|(p, d)| word.strip_prefix(p).map(|v| (v, d)))
        {
            if !v.is_empty() { dst.push(v.to_lowercase()); }
        } else if let Some((tag, n, dst)) = [("k:", &mut k), ("budget:", &mut budget), ("excerpt:", &mut excerpt)]
            .into_iter().find_map(|(tag, dst)| word.strip_prefix(tag).map(|n| (tag, n, dst)))
        {
            *dst = n.parse().map_err(|_| format!("{tag} wants a number, got '{n}'"))?;
        } else {
            for_each_token(word, |tok| if !terms.iter().any(|t| t == tok) { terms.push(tok.to_owned()); });
        }
    }
    if terms.iter().any(|t| !STOPWORDS.split(' ').any(|s| s == t)) {
        terms.retain(|t| !STOPWORDS.split(' ').any(|s| s == t));
    }
    if terms.is_empty() && path_filters.is_empty() && session_filters.is_empty() {
        return Err("recall wants search terms, e.g. openmax --recall \"deploy port path:infra/\"".into());
    }
    let mut clamp = |knob, requested: usize, low, high| {
        let applied = requested.clamp(low, high);
        if applied != requested { clamped.push(Clamp { knob, requested, applied }); }
        applied
    };
    Ok(Query {
        terms, path_filters, session_filters,
        k: clamp("k", k, 1, MAX_K), budget_tokens: clamp("budget", budget, 100, MAX_BUDGET_TOKENS),
        excerpt_chars: clamp("excerpt", excerpt, 120, PAGE_CHARS), clamped,
    })
}
const ASCII_CLASS: [u8; 256] = {
    let (mut t, mut b) = ([0u8; 256], 0usize);
    while b < 256 {
        t[b] = if b >= 0x80 {
            4
        } else if (b as u8).is_ascii_uppercase() {
            2
        } else if (b as u8).is_ascii_lowercase() || (b as u8).is_ascii_digit() {
            1
        } else {
            0
        };
        b += 1;
    }
    t
};
// Higher rank = rarer in English/code logs => fewer SIMD false hits in `find_ci`.
const BYTE_RARITY: [u8; 256] = {
    let mut t = [15u8; 256];
    let groups: &[(&[u8], u8)] = &[
        (b" ", 1), (b"e", 2), (b"taoinshr", 3), (b"/", 4), (b"ldcum", 5), (b".,:;", 6),
        (b"pfgwyb", 7), (b"-", 9), (b"_", 10), (b"vk", 11), (b"0123456789", 12), (b"xjqz", 14),
    ];
    let mut g = 0;
    while g < groups.len() {
        let (bs, rank) = groups[g];
        let mut i = 0;
        while i < bs.len() {
            let c = bs[i];
            t[c as usize] = rank;
            if c.is_ascii_lowercase() {
                t[(c - 32) as usize] = rank;
            }
            i += 1;
        }
        g += 1;
    }
    t
};
#[cold]
fn scan_unicode_tail(text: &str, mut i: usize) -> usize {
    let bytes = text.as_bytes();
    while i < bytes.len() {
        match ASCII_CLASS[bytes[i] as usize] {
            0 => break,
            4 => {
                let next = text[i..].chars().next().unwrap();
                if !next.is_alphanumeric() { break; }
                i += next.len_utf8();
            }
            _ => i += 1,
        }
    }
    i
}
#[cold]
fn emit_unicode_segment(seg: &str, emit: &mut impl FnMut(&str)) {
    if seg.len() < 2 { return; }
    let (mut run, mut run_len, mut end_byte) = ([('\0', 0usize); 64], 0usize, seg.len());
    for (idx, ch) in seg.char_indices() {
        if run_len == 64 { end_byte = idx; break; }
        run[run_len] = (ch, idx);
        run_len += 1;
    }
    if run_len < 2 { return; }
    let run = &run[..run_len];
    let whole = seg[..end_byte].to_lowercase();
    let (mut parts, mut start) = (Vec::<String>::new(), 0usize);
    for i in 1..run_len {
        let (prev, cur) = (run[i - 1].0, run[i].0);
        let boundary = (cur.is_uppercase() && (prev.is_lowercase() || prev.is_numeric()))
            || (prev.is_uppercase() && cur.is_uppercase() && run.get(i + 1).is_some_and(|&(n, _)| n.is_lowercase()));
        if boundary {
            if i - start >= 2 { parts.push(seg[run[start].1..run[i].1].to_lowercase()); }
            start = i;
        }
    }
    if start > 0 && run_len - start >= 2 {
        parts.push(seg[run[start].1..end_byte].to_lowercase());
    }
    if !parts.iter().any(|p| p.chars().count() >= 5 && whole.starts_with(p.as_str())) {
        emit(&whole);
    }
    for p in &parts { emit(p); }
}
fn for_each_token(text: &str, mut emit: impl FnMut(&str)) {
    let (bytes, len, mut i, mut lower_buf) = (text.as_bytes(), text.len(), 0usize, [0u8; 64]);
    'outer: while i < len {
        while i < len && ASCII_CLASS[bytes[i] as usize] == 0 { i += 1; }
        if i >= len { break; }
        let c0 = ASCII_CLASS[bytes[i] as usize];
        let seg_start = i;
        if c0 == 4 {
            let ch = text[i..].chars().next().unwrap();
            i += ch.len_utf8();
            if ch.is_alphanumeric() {
                i = scan_unicode_tail(text, i);
                emit_unicode_segment(&text[seg_start..i], &mut emit);
            }
            continue;
        }
        let (first_upper, mut cls_after) = (c0 == 2, 0u8);
        i += 1;
        while i < len {
            let cls = ASCII_CLASS[bytes[i] as usize];
            if cls == 0 { break; }
            if cls == 4 {
                let next = text[i..].chars().next().unwrap();
                if next.is_alphanumeric() {
                    i = scan_unicode_tail(text, i + next.len_utf8());
                    emit_unicode_segment(&text[seg_start..i], &mut emit);
                    continue 'outer;
                }
                break;
            }
            cls_after |= cls;
            i += 1;
        }
        let seg_len = i - seg_start;
        if seg_len < 2 { continue; }
        let (tok_len, has_upper_after) = (seg_len.min(64), (cls_after & 2) != 0);
        if !first_upper && !has_upper_after {
            emit(&text[seg_start..seg_start + tok_len]);
            continue;
        }
        let run = &bytes[seg_start..seg_start + tok_len];
        if !has_upper_after {
            lower_buf[..tok_len].copy_from_slice(run);
            lower_buf[0] |= 0x20;
            emit(std::str::from_utf8(&lower_buf[..tok_len]).unwrap());
            continue;
        }
        for (dst, &b) in lower_buf[..tok_len].iter_mut().zip(run) {
            *dst = b.to_ascii_lowercase();
        }
        let whole = std::str::from_utf8(&lower_buf[..tok_len]).unwrap();
        let (mut part_ranges, mut n_parts, mut start) = ([(0u8, 0u8); 32], 0usize, 0usize);
        for j in 1..tok_len {
            let (prev, cur) = (run[j - 1], run[j]);
            let boundary = (cur.is_ascii_uppercase() && (prev.is_ascii_lowercase() || prev.is_ascii_digit()))
                || (prev.is_ascii_uppercase() && cur.is_ascii_uppercase() && run.get(j + 1).is_some_and(u8::is_ascii_lowercase));
            if boundary {
                if j - start >= 2 {
                    part_ranges[n_parts] = (start as u8, j as u8);
                    n_parts += 1;
                }
                start = j;
            }
        }
        if start > 0 && tok_len - start >= 2 {
            part_ranges[n_parts] = (start as u8, tok_len as u8);
            n_parts += 1;
        }
        let suppress = part_ranges[..n_parts].iter().any(|&(a, b)| {
            let (a, b) = (a as usize, b as usize);
            (b - a) >= 5 && lower_buf[..tok_len].starts_with(&lower_buf[a..b])
        });
        if !suppress { emit(whole); }
        for &(a, b) in &part_ranges[..n_parts] { emit(&whole[a as usize..b as usize]); }
    }
}
#[cfg(test)]
fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for_each_token(text, |tok| out.push(tok.to_owned()));
    out
}
fn fold_plural(t: &str) -> &str {
    if t.len() > 3 && t.ends_with('s') && !t.ends_with("ss") && !t.ends_with("us") && !t.ends_with("is") {
        &t[..t.len() - 1]
    } else { t }
}
#[cfg(test)]
fn terms_match(query_term: &str, token: &str) -> bool {
    if query_term == token { return true; }
    let (q, t) = (fold_plural(query_term), fold_plural(token));
    if q == t { return true; }
    let (short, long) = if q.len() <= t.len() { (q, t) } else { (t, q) };
    short.len() >= 5 && long.starts_with(short)
}
struct PreTerm<'a> {
    raw: &'a str,
    folded: &'a str,
    b0: u8,
    b1: u8,
}
struct QueryMatcher<'a> {
    terms: Vec<PreTerm<'a>>,
    first_mask: [u64; 4],
}
impl<'a> QueryMatcher<'a> {
    fn new(terms: &'a [String]) -> Self {
        let mut first_mask = [0u64; 4];
        let mut pre = Vec::with_capacity(terms.len());
        for t in terms {
            let folded = fold_plural(t.as_str());
            let bs = folded.as_bytes();
            let (b0, b1) = (bs[0], bs[1]);
            first_mask[(b0 >> 6) as usize] |= 1u64 << (b0 & 63);
            pre.push(PreTerm { raw: t.as_str(), folded, b0, b1 });
        }
        Self { terms: pre, first_mask }
    }
    #[inline(always)]
    fn find_match(&self, tok: &str) -> Option<usize> {
        let bs = tok.as_bytes();
        if bs.len() < 2 { return None; }
        let b0 = bs[0];
        if (self.first_mask[(b0 >> 6) as usize] & (1u64 << (b0 & 63))) == 0 { return None; }
        let b1 = bs[1];
        let mut t_folded: Option<&str> = None;
        for (i, q) in self.terms.iter().enumerate() {
            if q.b0 != b0 || q.b1 != b1 { continue; }
            if q.raw == tok { return Some(i); }
            let tf = *t_folded.get_or_insert_with(|| fold_plural(tok));
            if q.folded == tf { return Some(i); }
            let (short, long) = if q.folded.len() <= tf.len() { (q.folded, tf) } else { (tf, q.folded) };
            if short.len() >= 5 && long.starts_with(short) { return Some(i); }
        }
        None
    }
}
fn find_ci(text: &str, needle_lower: &str) -> Option<usize> {
    if needle_lower.is_empty() { return Some(0); }
    let nb = needle_lower.as_bytes();
    if needle_lower.is_ascii()
        && ((!nb.last().is_some_and(|&b| b.eq_ignore_ascii_case(&b'i'))
            && !nb.iter().any(|&b| b.eq_ignore_ascii_case(&b'k')))
            || text.is_ascii())
    {
        let tb = text.as_bytes();
        let nlen = nb.len();
        if tb.len() < nlen { return None; }
        let mut anchor = 0usize;
        let mut best_rank = BYTE_RARITY[nb[0] as usize];
        for (idx, &b) in nb.iter().enumerate().skip(1) {
            let r = BYTE_RARITY[b as usize];
            if r > best_rank {
                best_rank = r;
                anchor = idx;
            }
        }
        let (lo, hi) = (nb[anchor].to_ascii_lowercase(), nb[anchor].to_ascii_uppercase());
        let limit = tb.len() - nlen + 1;
        let mut pos = 0usize;
        while pos < limit {
            let rel = if lo == hi {
                memchr::memchr(lo, &tb[pos + anchor..limit + anchor])
            } else {
                memchr::memchr2(lo, hi, &tb[pos + anchor..limit + anchor])
            }?;
            let hit = pos + rel;
            if nlen == 1 || tb[hit..hit + nlen].eq_ignore_ascii_case(nb) {
                return Some(hit);
            }
            pos = hit + 1;
        }
        return None;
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
fn for_each_page<'a>(text: &'a str, mut emit: impl FnMut(&'a str)) {
    if text.len() <= PAGE_CHARS + PAGE_CHARS / 2 { emit(text); return; }
    let mut start = 0usize;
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
        emit(&text[start..end]);
        if end >= text.len() { break; }
        start = end.saturating_sub(PAGE_OVERLAP);
    }
}
#[cfg(test)]
fn pages(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    for_each_page(text, |p| out.push(p));
    out
}
#[derive(serde::Deserialize)]
struct RecallToolFn<'a> {
    #[serde(borrow)]
    name: Cow<'a, str>,
    #[serde(borrow)]
    arguments: Cow<'a, str>,
}
#[derive(serde::Deserialize)]
struct RecallToolCall<'a> {
    #[serde(borrow)]
    function: RecallToolFn<'a>,
}
#[derive(serde::Deserialize)]
struct RecallMsg<'a> {
    #[serde(borrow)]
    role: Cow<'a, str>,
    #[serde(borrow, default)]
    content: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    tool_calls: Option<Vec<RecallToolCall<'a>>>,
    #[serde(borrow, default)]
    reasoning_content: Option<Cow<'a, str>>,
    #[serde(borrow, default)]
    reasoning: Option<Cow<'a, str>>,
}
fn role_cow(role: &str) -> Cow<'static, str> {
    ["user", "assistant", "tool", "system"]
        .into_iter()
        .find(|&r| r == role)
        .map_or_else(|| Cow::Owned(role.to_owned()), Cow::Borrowed)
}
fn scan_jsonl(
    source: &str, io_budget: usize, buf: &mut Vec<u8>,
    any_file: &mut bool, cut: &mut bool, mut on_line: impl FnMut(usize, &[u8], &Rc<str>) -> bool,
) {
    buf.clear();
    let Ok(file) = sessions::open_regular_nofollow(Path::new(source)) else { return };
    if file.take(io_budget as u64 + 1).read_to_end(buf).is_err() {
        return;
    }
    *any_file = true;
    if buf.len() > io_budget {
        buf.truncate(io_budget);
        *cut = true;
    }
    let src: Rc<str> = Rc::from(source);
    let (mut start, mut line_no) = (0usize, 0usize);
    let mut step = |raw: &[u8]| {
        line_no += 1;
        let line = raw.strip_suffix(b"\r").unwrap_or(raw);
        line.trim_ascii().is_empty() || on_line(line_no, line, &src)
    };
    for nl in memchr::memchr_iter(b'\n', buf) {
        let ok = step(&buf[start..nl]);
        start = nl + 1;
        if !ok { return; }
    }
    if start < buf.len() { let _ = step(&buf[start..]); }
}
fn push_pages(chunks: &mut Vec<Chunk>, text: &str, base: Chunk) {
    for_each_page(text, |page| chunks.push(Chunk { text: page.into(), ..base.clone() }));
}
fn message_recall_text<'a>(m: &'a RecallMsg<'a>) -> Option<Cow<'a, str>> {
    let content = m.content.as_deref().filter(|s| !s.trim().is_empty());
    let calls = m.tool_calls.as_deref().unwrap_or(&[]);
    let thought = m.reasoning_content.as_deref().or(m.reasoning.as_deref()).map(str::trim).filter(|s| !s.is_empty());
    if calls.is_empty() && thought.is_none() { return content.map(Cow::Borrowed); }
    let mut out = String::with_capacity(
        content.map_or(0, |s| s.len() + 1)
            + calls.iter().map(|c| c.function.name.len() + c.function.arguments.len() + 10).sum::<usize>()
            + thought.map_or(0, |t| t.len() + 12),
    );
    if let Some(s) = content { out.push_str(s); }
    for c in calls {
        if !out.is_empty() { out.push('\n'); }
        let _ = write!(out, "[call {}] {}", c.function.name, c.function.arguments);
    }
    if let Some(t) = thought {
        if !out.is_empty() { out.push('\n'); }
        let _ = write!(out, "[thought] {t}");
    }
    (!out.is_empty()).then_some(Cow::Owned(out))
}
#[derive(Default)]
struct Collected { chunks: Vec<Chunk>, scanned: usize, skipped: usize, partial: usize, unreadable: usize, bytes: usize }
fn collect_chunks(core: &Core, project_root: &Path, now: u64, scan_ceiling: usize, session_filters: &[String]) -> Collected {
    let hours = |ts: u64| now.saturating_sub(ts) / 3600;
    let (mut col, mut read_buf) = (Collected::default(), Vec::new());
    let mem_cap = if session_filters.is_empty() { scan_ceiling.min(MEMORY_SCAN_BYTES) } else { 0 };
    let mem_dir = project_root.join(crate::memory::MEMORY_DIR);
    if let Some((mem_root, rd)) = crate::memory::project_memory_dir(project_root)
        .and_then(|(r, d)| std::fs::read_dir(d).ok().map(|rd| (r, rd)))
    {
        for entry in rd.flatten() {
            if col.bytes >= mem_cap { break; }
            let path = entry.path();
            let hidden = path.file_name().and_then(|s| s.to_str()).unwrap_or_default().starts_with('.');
            if path.extension().and_then(|e| e.to_str()) != Some("md") || hidden { continue; }
            let Some((file, meta)) = crate::memory::local_path(&mem_root, &path).and_then(|t| crate::tools::open_regular(&t).ok()) else { continue };
            read_buf.clear();
            if file.take(MAX_CHUNK_BYTES as u64).read_to_end(&mut read_buf).is_err() { continue; }
            let text = String::from_utf8_lossy(&read_buf);
            let ts = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(now, |d| d.as_secs());
            col.bytes += text.len();
            let src = Rc::from(mem_dir.join(entry.file_name()).display().to_string());
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or_default().to_string();
            let base = Chunk { paths: vec![stem], ..Chunk::new("memory", hours(ts), src) };
            push_pages(&mut col.chunks, &text, base);
        }
    }
    let mut seen_ids = HashSet::new();
    for meta in sessions::list(core, &project_root.display().to_string()).unwrap_or_default() {
        if !sessions::valid_session_id(&meta.id) { continue; }
        let filtered = !session_filters.is_empty() && !session_filters.iter().any(|f| meta.id.to_lowercase().starts_with(f.as_str()));
        if !seen_ids.insert(meta.id.clone()) || filtered { continue; }
        if col.bytes >= scan_ceiling { col.skipped += 1; continue; }
        let stores = [
            ("digest", sessions::compaction_display(core, &meta.id)),
            ("message", sessions::messages_display(core, &meta.id)),
            ("archive", sessions::archive_display(core, &meta.id)),
        ];
        let (mut any_file, mut cut, mut line_cut, age) = (false, false, false, hours(meta.updated_at));
        let (sid, title): (Rc<str>, Rc<str>) = (Rc::from(meta.id.as_str()), Rc::from(meta.title.as_str()));
        let mk = |kind, age_h, src: &Rc<str>, line| Chunk {
            session: Some(Rc::clone(&sid)), title: Some(Rc::clone(&title)), line: Some(line),
            ..Chunk::new(kind, age_h, Rc::clone(src))
        };
        for (kind, source) in &stores {
            let budget = scan_ceiling.saturating_sub(col.bytes).saturating_add(MAX_CHUNK_BYTES);
            scan_jsonl(source, budget, &mut read_buf, &mut any_file, &mut cut, |line, raw, src| {
                if *kind == "digest" {
                    let Ok(r) = serde_json::from_slice::<sessions::CompactionRecord>(raw) else { return true };
                    if col.bytes >= scan_ceiling { line_cut = true; return false; }
                    let joined = format!("{} {}", r.digest, r.paths.join(" "));
                    let text = truncate_bytes(&joined, MAX_CHUNK_BYTES).to_owned();
                    col.bytes += text.len();
                    col.chunks.push(Chunk { text, paths: r.paths, ..mk("digest", hours(r.ts), src, line) });
                } else {
                    let Ok(msg) = serde_json::from_slice::<RecallMsg<'_>>(raw) else { return true };
                    if col.bytes >= scan_ceiling { line_cut = true; return false; }
                    if *kind == "message" && msg.role == "system" { return true; }
                    let Some(content) = message_recall_text(&msg) else { return true };
                    let content = truncate_bytes(&content, MAX_CHUNK_BYTES);
                    col.bytes += content.len();
                    let base = Chunk { role: Some(role_cow(&msg.role)), ..mk(kind, age, src, line) };
                    push_pages(&mut col.chunks, content, base);
                }
                true
            });
        }
        if !any_file && !stores.iter().any(|(_, p)| Path::new(p).exists()) { col.unreadable += 1; continue; }
        col.scanned += 1;
        if cut || line_cut { col.partial += 1; }
    }
    col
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
    let path_pass: Option<Vec<bool>> = (!query.path_filters.is_empty()).then(|| {
        let hit = |c: &Chunk, f: &str| c.paths.iter().any(|p| find_ci(p, f).is_some()) || find_ci(&c.text, f).is_some();
        let matched = query.path_filters.iter().fold(None::<HashSet<&str>>, |acc, f| {
            let set: HashSet<&str> = chunks.iter().filter(|c| hit(c, f)).filter_map(|c| c.session.as_deref()).collect();
            Some(acc.map_or(set.clone(), |prev| prev.intersection(&set).copied().collect()))
        }).unwrap_or_default();
        chunks.iter().map(|c| match c.session.as_deref() {
            Some(id) => matched.contains(id),
            None => query.path_filters.iter().all(|f| hit(c, f)),
        }).collect()
    });
    let (n_terms, matcher) = (query.terms.len(), QueryMatcher::new(&query.terms));
    let (mut df, mut tf_buf, mut doc_tfs) = (vec![0usize; n_terms], vec![0usize; n_terms], Vec::with_capacity(chunks.len()));
    let (mut total_len, mut candidates, mut episode_terms) = (0usize, 0usize, HashMap::<&str, HashSet<usize>>::new());
    fn ep_key(c: &Chunk) -> &str { c.session.as_deref().unwrap_or(c.source.as_ref()) }
    for (idx, chunk) in chunks.iter().enumerate() {
        if path_pass.as_ref().is_some_and(|p| !p[idx]) { doc_tfs.push(None); continue; }
        candidates += 1;
        let (mut tok_count, mut any_hit) = (0usize, false);
        for_each_token(&chunk.text, |tok| {
            tok_count += 1;
            if n_terms > 0 {
                if let Some(i) = matcher.find_match(tok) {
                    tf_buf[i] += 1;
                    any_hit = true;
                }
            }
        });
        total_len += tok_count;
        if any_hit {
            let mut tf = Vec::new();
            let ep = episode_terms.entry(ep_key(chunk)).or_default();
            for (i, c) in tf_buf.iter_mut().enumerate() {
                if *c > 0 {
                    df[i] += 1;
                    ep.insert(i);
                    tf.push((i, std::mem::take(c)));
                }
            }
            doc_tfs.push(Some((tf, tok_count)));
        } else {
            doc_tfs.push((n_terms == 0).then_some((Vec::new(), tok_count)));
        }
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
    let (mut scored, mut max_lex) = (Vec::new(), 0.0f64);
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
        b.0.total_cmp(&a.0)
            .then_with(|| chunks[a.1].source.as_ref().cmp(chunks[b.1].source.as_ref()))
            .then_with(|| a.1.cmp(&b.1))
    });
    let mut order: Vec<usize> = (0..n_terms).collect();
    order.sort_by_key(|&i| if df[i] == 0 { usize::MAX } else { df[i] });
    let terms_by_rarity: Vec<&str> = order.into_iter().map(|i| query.terms[i].as_str()).collect();
    let matched = scored.len();
    let (mut hits, mut seen_excerpts, mut per_doc, mut spent) = (Vec::new(), HashSet::<String>::new(), HashSet::<(&str, Option<usize>)>::new(), 0usize);
    for (score, i) in scored {
        if hits.len() >= query.k { break; }
        let chunk = &chunks[i];
        let doc_key = (chunk.source.as_ref(), chunk.line);
        if per_doc.contains(&doc_key) { continue; }
        let mut excerpt = excerpt_around(&chunk.text, &terms_by_rarity, query.excerpt_chars);
        if seen_excerpts.contains(&excerpt) { continue; }
        let mut cost = estimate_tokens(excerpt.len() + chunk.source.len() + 48);
        if spent + cost > query.budget_tokens {
            if !hits.is_empty() { break; }
            let width = (query.budget_tokens * 4).saturating_sub(chunk.source.len() + 192).max(40);
            excerpt = excerpt_around(&chunk.text, &terms_by_rarity, width);
            excerpt.truncate(floor_char_boundary(&excerpt, width));
            cost = estimate_tokens(excerpt.len() + chunk.source.len() + 48);
        }
        spent += cost;
        seen_excerpts.insert(excerpt.clone());
        per_doc.insert(doc_key);
        hits.push(RecallHit {
            score, kind: chunk.kind, role: chunk.role.as_deref().map(str::to_owned), line: chunk.line,
            session: chunk.session.as_deref().map(str::to_owned), title: chunk.title.as_deref().map(str::to_owned),
            age_hours: chunk.age_hours, source: chunk.source.as_ref().to_owned(), excerpt,
        });
    }
    Ok(RecallReport {
        query: raw_query.into(), matched, truncated: matched.saturating_sub(hits.len()), hits,
        sessions_scanned: scanned, sessions_skipped: skipped, sessions_unreadable: unreadable,
        sessions_partial: partial, clamped: query.clamped, candidates, bytes_scanned: bytes,
        elapsed_ms: started.elapsed().as_millis(),
    })
}
pub fn render(report: &RecallReport) -> String {
    let mut notes = String::new();
    for c in &report.clamped {
        let _ = write!(notes, ", {}:{} answered as {}", c.knob, c.requested, c.applied);
        if c.knob == "excerpt" && c.applied < c.requested {
            notes.push_str(" (one page is the largest excerpt; read a hit's address for the whole record)");
        }
    }
    if report.truncated > 0 {
        let _ = write!(
            notes,
            ", {} more {} not shown (raise k:/budget: for more matches; read a hit's address for one whole record)",
            report.truncated, plural(report.truncated, "match", "matches")
        );
    }
    for (n, label) in [
        (report.sessions_skipped, "older skipped past the scan cap"),
        (report.sessions_partial, "partly scanned (scan cap)"),
        (report.sessions_unreadable, "listed but unreadable (files missing)"),
    ] {
        if n > 0 { let _ = write!(notes, ", {n} {label}"); }
    }
    let mut out = format!(
        "recall: {} {} for \"{}\" ({} {} scanned{}, {} KB in {} ms)\n",
        report.hits.len(), plural(report.hits.len(), "result", "results"),
        crate::text::one_line(&report.query), report.sessions_scanned,
        plural(report.sessions_scanned, "session", "sessions"), notes,
        report.bytes_scanned / 1024, report.elapsed_ms,
    );
    for (i, hit) in report.hits.iter().enumerate() {
        let age = if hit.age_hours < 48 { format!("{}h", hit.age_hours) } else { format!("{}d", hit.age_hours / 24) };
        let who = match (&hit.session, &hit.title) {
            (Some(id), Some(title)) => format!("session {} \"{title}\"", truncate_bytes(id, 8)),
            _ => "project memory".into(),
        };
        let address = hit.line.map_or_else(|| hit.source.clone(), |l| format!("{}:{l}", hit.source));
        let what = hit.role.as_deref().map_or_else(|| hit.kind.into(), |r| format!("{}/{r}", hit.kind));
        let hdr = crate::text::one_line(&format!("[{}] {what} {who} ({age} ago) - {address}", i + 1));
        let _ = write!(out, "\n{hdr}\n    {}\n", crate::text::one_line(&hit.excerpt));
    }
    if report.hits.is_empty() {
        let filtered: Vec<_> = report.query.split_whitespace().filter(|w| w.starts_with("path:") || w.starts_with("session:")).collect();
        if report.candidates == 0 && !filtered.is_empty() {
            let _ = write!(
                out,
                "nothing matched: {} selected none of what was searched. path: keeps history that touched a matching file path; session: takes an id prefix. Without it the search widens to everything scanned.",
                filtered.join(" ")
            );
        } else {
            out.push_str("nothing matched; try fewer or different terms, or read the addresses under ~/.openmax/sessions");
        }
        let omitted: Vec<_> = [
            (report.sessions_unreadable, "listed but unreadable"),
            (report.sessions_skipped, "past the scan cap"),
            (report.sessions_partial, "partly scanned"),
        ].into_iter().filter(|&(n, _)| n > 0).map(|(n, l)| format!("{n} {l}")).collect();
        if !omitted.is_empty() { let _ = write!(out, " Not searched: {}.", omitted.join(", ")); }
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

    #[test]
    fn streaming_tokenizer_matcher_and_find_ci_exact_parity() {
        fn ref_tokenize(text: &str) -> Vec<String> {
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
        let long_ascii = "a".repeat(80);
        let long_upper = format!("{}B", "a".repeat(70));
        let long_uni = format!("{}é", "a".repeat(70));
        let cases: &[&str] = &[
            "", "a", "é", "α", "ab", "Ab", "AB", "HTTPServer", "PrefixHasher", "getHTTP2Response",
            "XMLParser2V3", "a1B2C3", "ERR_STREAM_PREMATURE_CLOSE", "ΑλφαΟΣ", "ΣΟΣ ΛΟΓΟΣ Όρος",
            "Café_Engine hello…world✓test❯ok", "İfooBar İSTANBUL", "修复错误 12345",
            &long_ascii, &long_upper, &long_uni, "aé", "Übergang", "prefixPrefix", "aPrefixPrefix",
        ];
        for &c in cases {
            assert_eq!(tokenize(c), ref_tokenize(c), "tokenize parity failed for {c:?}");
        }

        // QueryMatcher exact parity with terms_match (including overlapping terms & plurals).
        let q_terms = vec!["deploy".into(), "deployed".into(), "status".into(), "class".into(), "ports".into(), "αλφαος".into()];
        let matcher = QueryMatcher::new(&q_terms);
        for tok in ["deploy", "deploys", "deployed", "deploying", "status", "statuses", "class", "port", "ports", "αλφαος", "other", "xy"] {
            let expected = q_terms.iter().position(|t| terms_match(t, tok));
            assert_eq!(matcher.find_match(tok), expected, "matcher mismatch on {tok:?}");
        }

        // Exhaustive Unicode proof: ONLY U+0130 (İ) and U+212A (K) map non-ASCII -> ASCII under char::to_lowercase().
        let mut ascii_producing = Vec::new();
        for ch in '\u{0080}'..=char::MAX {
            if ch.to_lowercase().any(|lc| lc.is_ascii()) {
                ascii_producing.push(ch);
            }
        }
        assert_eq!(ascii_producing, vec!['\u{0130}', '\u{212A}']);

        // find_ci parity against reference lowercasing across ASCII, UTF-8, Turkish İ, and Kelvin K.
        fn ref_find_ci(text: &str, needle_lower: &str) -> Option<usize> {
            if needle_lower.is_empty() { return Some(0); }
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
        let hays = [
            "plain ASCII PrefixHasher 7443",
            "UTF-8 … ✓ ❯ café PrefixHasher end",
            "Turkish APİ gateway DRIFTNEEDLE-5150",
            "Kelvin 100K threshold",
            "short",
        ];
        let needles = ["", "p", "prefixhasher", "7443", "api", "driftneedle", "100k", "café", "missing", "much_longer_than_hay"];
        for h in hays {
            for n in needles {
                assert_eq!(find_ci(h, n), ref_find_ci(h, n), "find_ci({h:?}, {n:?})");
            }
        }
    }

    #[test]
    fn borrowed_recall_skips_heavy_fields_and_meets_latency_budget() {
        let env = Env::new();
        let rd = serde_json::value::RawValue::from_string(format!(r#"[{{"type":"reasoning","encrypted_content":"{}"}}]"#, "E".repeat(8_192))).unwrap();
        let img = crate::types::Image { mime: "image/png".into(), data: "I".repeat(8_192), width: 800, height: 600, label: None };
        let mut target_sid = String::new();
        for s in 0..4 {
            let mut msgs = Vec::with_capacity(20);
            for m in 0..20 {
                let text = if s == 2 && m == 11 {
                    "Root cause in HTTPServer PrefixHasher: upstream_timeout exceeded 25000ms … ✓".to_string()
                } else {
                    format!("session {s} turn {m}: {}", "upstream latency 14 ms keepalive window steady ".repeat(10))
                };
                let mut cm = if m % 2 == 0 {
                    ChatMessage::user(text)
                } else {
                    let mut a = ChatMessage::assistant(Some(text), None);
                    a.reasoning_details = Some(rd.clone());
                    if m % 5 == 1 { a.images = Some(vec![img.clone()]); }
                    a
                };
                if s == 2 && m == 11 {
                    cm.reasoning = Some("fallback reasoning field sentinel_theta_9".into());
                }
                msgs.push(cm);
            }
            let sid = env.seed(&format!("sess-{s}"), msgs);
            if s == 2 { target_sid = sid; }
        }
        // Verify CRLF line endings & borrowed RecallMsg skipping reasoning_details / images still find exact hits.
        let crlf_sid = env.seed("crlf", vec![ChatMessage::user("placeholder")]);
        std::fs::write(
            sessions::messages_display(&env.core, &crlf_sid),
            b"{\"role\":\"user\",\"content\":\"first\"}\r\n{\"role\":\"assistant\",\"content\":\"crlf_marker_77\",\"images\":[{\"mime\":\"image/png\",\"data\":\"AAAA\"}]}\r\n",
        ).unwrap();

        let t0 = std::time::Instant::now();
        let rep = recall(&env.core, &env.project, "HTTPServer PrefixHasher upstream_timeout").unwrap();
        let elapsed = t0.elapsed();
        assert_eq!(rep.hits[0].session.as_deref(), Some(target_sid.as_str()));
        assert!(rep.hits[0].excerpt.contains("PrefixHasher"));
        assert_eq!(recall(&env.core, &env.project, "sentinel_theta_9").unwrap().hits[0].session.as_deref(), Some(target_sid.as_str()));
        let crlf_rep = recall(&env.core, &env.project, "crlf_marker_77").unwrap();
        assert_eq!(crlf_rep.hits[0].line, Some(2));
        // Generous sanity bound (well above the ~1-2ms steady state, catches accidental O(N^2) regressions).
        assert!(elapsed < std::time::Duration::from_secs(2), "recall took {elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn scan_jsonl_ignores_symlinks_and_non_regular_files() {
        let env = Env::new();
        let sid = env.seed("sym-test", vec![ChatMessage::user("hello")]);
        let secret = env.dir.join("outside-secret.jsonl");
        std::fs::write(&secret, "{\"role\":\"user\",\"content\":\"TOP_SECRET_OUTSIDE_TOKEN_999\"}\n").unwrap();
        let msg_path = sessions::messages_display(&env.core, &sid);
        std::fs::remove_file(&msg_path).unwrap();
        std::os::unix::fs::symlink(&secret, &msg_path).unwrap();

        let rep = recall(&env.core, &env.project, "TOP_SECRET_OUTSIDE_TOKEN_999").unwrap();
        assert!(rep.hits.is_empty(), "recall must not follow symlinked session transcript: {:?}", rep.hits);

        // FIFO in session file slot must not block scan_jsonl.
        let fifo = env.dir.join("fifo.jsonl");
        let c_fifo = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o600) }, 0);
        let (mut buf, mut any, mut cut) = (Vec::new(), false, false);
        scan_jsonl(fifo.to_str().unwrap(), 4096, &mut buf, &mut any, &mut cut, |_, _, _| true);
        assert!(!any, "FIFO must not be scanned as a regular JSONL file");
    }
}
