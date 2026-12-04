use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const MAX_TEMPLATES: usize = 50;
pub const MAX_TEMPLATE_DESC_CHARS: usize = 200;

#[derive(Clone, Debug)]
pub struct TemplateSpec {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

pub fn discover(data_dir: &Path, project_root: &Path) -> Vec<TemplateSpec> {
    discover_in(&template_dirs(data_dir, project_root))
}

pub(crate) fn template_dirs(data_dir: &Path, project_root: &Path) -> [PathBuf; 2] {
    [
        data_dir.join("prompts"),
        project_root.join(".agents").join("prompts"),
    ]
}

pub(crate) fn discover_in(dirs: &[PathBuf]) -> Vec<TemplateSpec> {
    let mut by_name = HashMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "md") && p.is_file())
            .collect();
        paths.sort();
        for path in paths {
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
    let body = split_frontmatter(&text).ok().flatten().map_or(text.as_str(), |(_, b)| b);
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
    let (fm, body) = match split_frontmatter(text)? {
        Some((fm, body)) => (Some(fm), body),
        None => (None, text),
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
mod tests {
    use super::*;

    /// The direct analogue of a rejected tool name, which the sweep flattened:
    /// the rejected value here is the file STEM, and this reason fires exactly
    /// when the stem failed the charset check - which is precisely when it may
    /// carry a control character. It is printed as one `openmax --check` row.
    #[test]
    fn a_rejected_template_name_reason_is_one_line() {
        let forged = "ok   prompt     every template loaded";
        let path = std::path::PathBuf::from(format!("/p/.agents/prompts/a\n{forged}.md"));
        let err = parse_template_source(&path, "body\n").unwrap_err();
        assert!(err.contains("invalid template name"), "{err:?}");
        assert!(!err.contains('\n'), "the reason forged a second row: {err:?}");
        assert!(!err.lines().any(|l| l.trim() == forged), "{err:?}");
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-tmpl-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_template(root: &Path, name: &str, content: &str) {
        std::fs::write(root.join(format!("{name}.md")), content).unwrap();
    }

    /// The shared frontmatter reader matches keys at top level only: a
    /// `description:` nested inside a `metadata:` map is that map's field,
    /// never the template's popup line (same fix as SKILL.md's stolen
    /// identity; the reader is one function).
    #[test]
    fn a_nested_description_is_not_the_template_description() {
        let root = temp_dir("nested");
        write_template(
            &root,
            "standup",
            "---\nmetadata:\n  description: internal notes\n---\nStandup for $1.\n",
        );
        let templates = discover_in(std::slice::from_ref(&root));
        assert_eq!(templates.len(), 1);
        assert_eq!(
            templates[0].description, "",
            "a nested-only description leaves the popup line empty"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn discovers_and_reads_frontmatter_description() {
        let root = temp_dir("disc");
        write_template(&root, "fix-issue", "---\ndescription: fix a GitHub issue\n---\nFix issue $1.\n");
        write_template(&root, "plain", "Just review the diff.\n");
        write_template(&root, "bad name!", "never valid\n");
        let templates = discover_in(std::slice::from_ref(&root));
        assert_eq!(templates.len(), 2);
        assert_eq!(templates[0].name, "fix-issue");
        assert_eq!(templates[0].description, "fix a GitHub issue");
        assert_eq!(templates[1].name, "plain");
        assert_eq!(templates[1].description, "");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn project_template_wins_over_global() {
        let global = temp_dir("glob");
        let project = temp_dir("proj");
        write_template(&global, "deploy", "global body\n");
        write_template(&project, "deploy", "project body\n");
        let templates = discover_in(&[global.clone(), project.clone()]);
        assert_eq!(templates.len(), 1);
        assert!(templates[0].path.starts_with(&project));
        let _ = std::fs::remove_dir_all(global);
        let _ = std::fs::remove_dir_all(project);
    }

    #[test]
    fn substitutes_arguments_and_positionals() {
        assert_eq!(
            substitute("Fix issue $1 with priority $2.", "42 high"),
            "Fix issue 42 with priority high."
        );
        assert_eq!(substitute("Run: $ARGUMENTS", "cargo test --all"), "Run: cargo test --all");
        // Missing positionals become empty; $12 and bare $ stay literal.
        assert_eq!(substitute("a $3 b", "x"), "a  b");
        assert_eq!(substitute("cost $12 and $ttl for $1", "x"), "cost $12 and $ttl for x");
    }

    #[test]
    fn appends_args_when_no_placeholder() {
        assert_eq!(substitute("Review this diff.\n", "focus on unsafe"), "Review this diff.\n\nfocus on unsafe");
        assert_eq!(substitute("Review this diff.\n", ""), "Review this diff.\n");
    }

    #[test]
    fn expand_invocation_matches_head_and_strips_frontmatter() {
        let root = temp_dir("exp");
        let data = root.join("data");
        let prompts = root.join(".agents").join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        write_template(&prompts, "omx-test-issue", "---\ndescription: d\n---\nFix issue $1 now.\n");
        let expanded = expand_invocation(&data, &root, "omx-test-issue 42").unwrap();
        assert_eq!(expanded, "Fix issue 42 now.\n");
        assert!(expand_invocation(&data, &root, "omx-test-nosuch 42").is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The front-end-agnostic entry point: same expansion in the composer, in
    /// `--print`, and in a stdio `user` command.
    #[test]
    fn expand_user_input_handles_slash_lines_only_and_expands_once() {
        let root = temp_dir("user-input");
        let data = root.join("data");
        let prompts = root.join(".agents").join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        write_template(&prompts, "omx-test-greet", "MARKER: greet $ARGUMENTS\n");
        // A body that looks like another invocation stays message content.
        write_template(&prompts, "omx-test-loop", "/omx-test-greet again\n");

        assert_eq!(
            expand_user_input(&data, &root, "/omx-test-greet world"),
            "MARKER: greet world\n"
        );
        assert_eq!(expand_user_input(&data, &root, "/omx-test-loop"), "/omx-test-greet again\n");
        // Not a template, not a slash line: unchanged either way.
        assert_eq!(expand_user_input(&data, &root, "/omx-test-nosuch x"), "/omx-test-nosuch x");
        assert_eq!(expand_user_input(&data, &root, "plain prompt"), "plain prompt");
        assert_eq!(expand_user_input(&data, &root, "path /omx-test-greet"), "path /omx-test-greet");
        assert!(expand_slash_line(&data, &root, "plain prompt").is_none());

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn double_dollar_escapes_a_literal() {
        assert_eq!(substitute("The fee is $$5 for $1.", "alice"), "The fee is $5 for alice.");
        assert_eq!(substitute("literal $$ARGUMENTS", "x"), "literal $ARGUMENTS\n\nx");
    }

    /// MAX_TEMPLATES bounds the popup index only; a template sorted past the
    /// cap must still be invocable by name.
    #[test]
    fn invocation_is_independent_of_the_discovery_cap() {
        let root = temp_dir("cap-inv");
        let data = root.join("data");
        let prompts = root.join(".agents").join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        for i in 0..MAX_TEMPLATES {
            write_template(&prompts, &format!("aaa-{i:03}"), "filler body\n");
        }
        write_template(&prompts, "zzz-omx-tail", "Tail says $1.\n");
        let discovered = discover_in(std::slice::from_ref(&prompts));
        assert_eq!(discovered.len(), MAX_TEMPLATES);
        assert!(!discovered.iter().any(|t| t.name == "zzz-omx-tail"), "sorted past the cap");
        assert_eq!(expand_invocation(&data, &root, "zzz-omx-tail hello").unwrap(), "Tail says hello.\n");
        let _ = std::fs::remove_dir_all(root);
    }

    /// An opening `---` with no closing one is the same authoring mistake
    /// SKILL.md names, and it is worse here: the fence and the `description:`
    /// line would be sent to the model as part of the user's message. Refuse
    /// the file instead, so discovery drops it and `--check` can say why.
    #[test]
    fn unclosed_frontmatter_is_rejected() {
        let root = temp_dir("unclosed");
        write_template(&root, "half-open", "---\ndescription: d\nDo the thing.\n");
        write_template(&root, "closed", "---\ndescription: d\n---\nDo the thing.\n");
        match parse_template(&root.join("half-open.md")) {
            Err(reason) => assert_eq!(reason, "frontmatter never closes with `---`"),
            Ok(spec) => panic!("frontmatter that never closes must not parse: {spec:?}"),
        }
        let discovered = discover_in(std::slice::from_ref(&root));
        assert_eq!(discovered.len(), 1, "only the closed one is a template");
        assert_eq!(discovered[0].name, "closed");
        // A body that merely contains `---` later is not frontmatter at all.
        write_template(&root, "ruled", "Section one.\n\n---\n\nSection two.\n");
        assert_eq!(parse_template(&root.join("ruled.md")).unwrap().name, "ruled");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn empty_body_is_skipped() {
        let root = temp_dir("empty");
        write_template(&root, "hollow", "---\ndescription: nothing\n---\n\n");
        assert!(discover_in(std::slice::from_ref(&root)).is_empty());
        let _ = std::fs::remove_dir_all(root);
    }

    /// The template reader shares SKILL.md's description parser (block
    /// scalars fold to one line) but keeps its own first-key rule for
    /// duplicate `description:` keys, so an existing template's popup line
    /// does not change under it (review finding).
    #[test]
    fn descriptions_fold_block_scalars_and_keep_the_first_key() {
        let root = temp_dir("desc");
        write_template(
            &root,
            "folded",
            "---\ndescription: >\n  Fix the bug in $1,\n  then run the tests.\n---\nFind the bug in $1 and fix it.\n",
        );
        write_template(
            &root,
            "twice",
            "---\ndescription: first description\ndescription: second description\n---\nDo the thing.\n",
        );
        let folded = parse_template(&root.join("folded.md")).unwrap();
        assert_eq!(folded.description, "Fix the bug in $1, then run the tests.");
        let twice = parse_template(&root.join("twice.md")).unwrap();
        assert_eq!(twice.description, "first description");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn dollar_before_unicode_does_not_panic_and_stays_literal() {
        assert_eq!(substitute("price $é and $1", "foo"), "price $é and foo");
        assert_eq!(substitute("$€", "bar"), "$€\n\nbar");
    }
}
