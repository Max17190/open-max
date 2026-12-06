use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

pub const MAX_TEMPLATES: usize = 50;
pub const MAX_TEMPLATE_DESC_CHARS: usize = 200;

#[derive(Clone, Debug)]
pub struct TemplateSpec {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

type TemplatesCacheMap = HashMap<(PathBuf, PathBuf), (crate::registry::WatchGuard, Vec<TemplateSpec>)>;
static TEMPLATES_CACHE: LazyLock<Mutex<TemplatesCacheMap>> = LazyLock::new(Default::default);

pub fn discover(data_dir: &Path, project_root: &Path) -> Vec<TemplateSpec> {
    let key = (project_root.to_path_buf(), data_dir.to_path_buf());
    if let Ok(mut m) = TEMPLATES_CACHE.lock() {
        if m.get(&key).is_some_and(|(g, _)| g.is_clean()) {
            return m.get(&key).unwrap().1.clone();
        }
        m.remove(&key);
    }
    let mut guard = crate::registry::WatchGuard::new();
    let templates = discover_in_watched(&template_dirs(data_dir, project_root), Some(&mut guard));
    if guard.is_cacheable() {
        if let Ok(mut m) = TEMPLATES_CACHE.lock() {
            if m.len() >= 8 && !m.contains_key(&key) { m.clear(); }
            m.insert(key, (guard, templates.clone()));
        }
    }
    templates
}

pub(crate) fn template_dirs(data_dir: &Path, project_root: &Path) -> [PathBuf; 2] {
    [
        data_dir.join("prompts"),
        project_root.join(".agents").join("prompts"),
    ]
}

#[cfg(test)]
fn discover_in(dirs: &[PathBuf]) -> Vec<TemplateSpec> {
    discover_in_watched(dirs, None)
}

fn discover_in_watched(dirs: &[PathBuf], mut guard: Option<&mut crate::registry::WatchGuard>) -> Vec<TemplateSpec> {
    let mut by_name = HashMap::new();
    for dir in dirs {
        if let Some(g) = guard.as_deref_mut() { g.watch_dir(dir); }
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "md"))
            .collect();
        paths.sort();
        for path in paths {
            if let Some(g) = guard.as_deref_mut() { g.watch_file(&path); }
            if !path.is_file() { continue; }
            if let Ok(spec) = parse_template(&path) {
                by_name.insert(spec.name.clone(), spec);
            }
        }
    }
    let mut templates: Vec<TemplateSpec> = by_name.into_values().collect();
    templates.sort_by(|a, b| a.name.cmp(&b.name));
    templates.truncate(MAX_TEMPLATES);
    templates
}

pub fn expand_invocation(data_dir: &Path, project_root: &Path, input: &str) -> Option<String> {
    let input = input.trim_start();
    let (head, args) = input
        .find(char::is_whitespace)
        .map_or((input, ""), |i| (&input[..i], input[i..].trim()));
    if head.is_empty() {
        return None;
    }
    let spec = resolve(data_dir, project_root, head)?;
    let text = std::fs::read_to_string(&spec.path).ok()?;
    let clean = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let body = split_frontmatter(clean).ok().flatten().map_or(clean, |(_, b)| b);
    Some(substitute(body, args))
}

pub fn expand_slash_line(data_dir: &Path, project_root: &Path, text: &str) -> Option<String> {
    expand_invocation(data_dir, project_root, text.strip_prefix('/')?)
}

pub fn expand_user_input(data_dir: &Path, project_root: &Path, text: &str) -> String {
    expand_slash_line(data_dir, project_root, text).unwrap_or_else(|| text.to_string())
}

fn resolve(data_dir: &Path, project_root: &Path, name: &str) -> Option<TemplateSpec> {
    if !valid_name(name) {
        return None;
    }
    template_dirs(data_dir, project_root)
        .into_iter()
        .rev()
        .map(|dir| dir.join(format!("{name}.md")))
        .filter(|path| path.is_file())
        .find_map(|path| parse_template(&path).ok())
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

pub(crate) fn parse_template(path: &Path) -> Result<TemplateSpec, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    parse_template_source(path, &text)
}

pub(crate) fn parse_template_source(path: &Path, text: &str) -> Result<TemplateSpec, String> {
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string)
        .ok_or("file stem is not valid UTF-8")?;
    if !valid_name(&name) {
        let shown = crate::text::one_line(&name);
        return Err(format!(
            "invalid template name '{shown}': 1-64 chars of [a-zA-Z0-9_-] required (the stem becomes /{shown})"
        ));
    }
    let clean = text.strip_prefix('\u{feff}').unwrap_or(text);
    let (fm, body) = match split_frontmatter(clean)? {
        Some((fm, body)) => (Some(fm), body),
        None => (None, clean),
    };
    if body.trim().is_empty() {
        return Err("template body is empty".into());
    }
    let mut description = fm
        .and_then(|b| crate::skills::frontmatter_descriptions(b).into_iter().next())
        .unwrap_or_default();
    if description.chars().count() > MAX_TEMPLATE_DESC_CHARS {
        description = description.chars().take(MAX_TEMPLATE_DESC_CHARS).collect::<String>() + "…";
    }
    Ok(TemplateSpec { name, description, path: path.to_path_buf() })
}

fn split_frontmatter(text: &str) -> Result<Option<(&str, &str)>, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix("---") else { return Ok(None) };
    let end = rest.find("\n---").ok_or("frontmatter never closes with `---`")?;
    let after = &rest[end + 4..];
    Ok(Some((&rest[..end], after.strip_prefix('\n').unwrap_or(after))))
}

pub(crate) fn raw_description(text: &str) -> Option<String> {
    let (fm, _) = split_frontmatter(text).ok()??;
    crate::skills::frontmatter_descriptions(fm).into_iter().next()
}

fn substitute(body: &str, args: &str) -> String {
    let positional: Vec<&str> = args.split_whitespace().collect();
    let mut out = String::with_capacity(body.len() + args.len());
    let mut used = false;
    let mut chars = body.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        let rest = &body[i + 1..];
        if rest.starts_with('$') {
            out.push('$');
            chars.next();
        } else if rest.starts_with("ARGUMENTS") {
            out.push_str(args);
            used = true;
            for _ in 0.."ARGUMENTS".len() {
                chars.next();
            }
        } else if let Some((_, d @ '1'..='9')) = chars
            .peek()
            .copied()
            .filter(|(_, d)| matches!(d, '1'..='9') && !rest[1..].starts_with(|a: char| a.is_ascii_digit()))
        {
            out.push_str(positional.get((d as usize) - ('1' as usize)).copied().unwrap_or(""));
            used = true;
            chars.next();
        } else {
            out.push('$');
        }
    }
    if !used && !args.is_empty() {
        out = format!("{}\n\n{args}", out.trim_end());
    }
    out
}

#[cfg(test)]
pub(crate) fn substitute_for_test(body: &str, args: &str) -> String {
    substitute(body, args)
}
#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-tmpl-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_tmpl(root: &Path, name: &str, content: &str) {
        std::fs::write(root.join(format!("{name}.md")), content).unwrap();
    }

    #[test]
    fn parsing_discovery_precedence_and_errors() {
        let forged = "ok   prompt     every template loaded";
        let err = parse_template_source(&PathBuf::from(format!("/p/.agents/prompts/a\n{forged}.md")), "body\n").unwrap_err();
        assert!(!err.contains('\n') && err.contains("invalid template name"));

        let (global, root) = (temp_dir("g"), temp_dir("p"));
        let prompts = root.join(".agents/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        write_tmpl(&global, "deploy", "global\n");
        write_tmpl(&prompts, "deploy", "project\n");
        write_tmpl(&prompts, "nested", "---\nmetadata:\n  description: inner\n---\nBody\n");
        write_tmpl(&prompts, "half-open", "---\ndescription: d\nUnclosed\n");
        write_tmpl(&prompts, "hollow", "---\ndescription: nothing\n---\n\n");
        write_tmpl(&prompts, "ruled", "One\n\n---\n\nTwo\n");
        write_tmpl(&prompts, "folded", "---\ndescription: >\n  Fix $1,\n  then test.\ndescription: second\n---\nBody\n");

        assert!(parse_template(&prompts.join("half-open.md")).is_err());
        assert_eq!(parse_template(&prompts.join("ruled.md")).unwrap().name, "ruled");
        assert_eq!(parse_template(&prompts.join("folded.md")).unwrap().description, "Fix $1, then test.");
        let found = discover_in(&[global.clone(), prompts.clone()]);
        assert_eq!(found.iter().find(|t| t.name == "deploy").unwrap().path, prompts.join("deploy.md"));
        assert_eq!(found.iter().find(|t| t.name == "nested").unwrap().description, "");
        assert!(!found.iter().any(|t| matches!(t.name.as_str(), "half-open" | "hollow")));

        // Invocation works past MAX_TEMPLATES discovery cap.
        for i in 0..MAX_TEMPLATES {
            write_tmpl(&prompts, &format!("aaa-{i:03}"), "filler\n");
        }
        write_tmpl(&prompts, "zzz-tail", "Tail $1.\n");
        assert_eq!(discover_in(std::slice::from_ref(&prompts)).len(), MAX_TEMPLATES);
        assert_eq!(expand_invocation(&root.join("data"), &root, "zzz-tail hi").unwrap(), "Tail hi.\n");
        let _ = std::fs::remove_dir_all(global);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn substitution_and_user_input_expansion() {
        assert_eq!(substitute("Fix $1 ($2) missing $3 $12 $ttl", "42 hi"), "Fix 42 (hi) missing  $12 $ttl");
        assert_eq!(substitute("Run: $ARGUMENTS", "cargo test"), "Run: cargo test");
        assert_eq!(substitute("Review.\n", "focus"), "Review.\n\nfocus");
        assert_eq!(substitute("Fee $$5 for $1", "a"), "Fee $5 for a");
        assert_eq!(substitute("literal $$ARGUMENTS", "x"), "literal $ARGUMENTS\n\nx");

        let root = temp_dir("exp");
        let prompts = root.join(".agents/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        write_tmpl(&prompts, "greet", "---\ndescription: d\n---\nHi $ARGUMENTS\n");
        write_tmpl(&prompts, "loop", "/greet again\n");
        let data = root.join("data");
        assert_eq!(expand_user_input(&data, &root, "/greet world"), "Hi world\n");
        assert_eq!(expand_user_input(&data, &root, "/loop"), "/greet again\n");
        assert_eq!(expand_user_input(&data, &root, "/nope x"), "/nope x");
        assert_eq!(expand_user_input(&data, &root, "path /greet"), "path /greet");
        assert!(expand_slash_line(&data, &root, "plain").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn dollar_before_unicode_does_not_panic_and_stays_literal() {
        assert_eq!(substitute("price $é and $1", "foo"), "price $é and foo");
        assert_eq!(substitute("$€", "bar"), "$€\n\nbar");
    }

    #[test]
    fn bom_prefixed_template_frontmatter_parses_and_expands() {
        let root = temp_dir("bom");
        let prompts = root.join(".agents/prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        let raw = "\u{feff}---\ndescription: BOM template\n---\nFix $1\n";
        write_tmpl(&prompts, "bom", raw);
        let spec = parse_template(&prompts.join("bom.md")).unwrap();
        assert_eq!(spec.name, "bom");
        assert_eq!(spec.description, "BOM template");
        assert_eq!(raw_description(raw).as_deref(), Some("BOM template"));
        assert_eq!(expand_invocation(&root.join("data"), &root, "bom 42").unwrap(), "Fix 42\n");
        let _ = std::fs::remove_dir_all(root);
    }
}
