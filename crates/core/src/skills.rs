use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub const MAX_SKILLS: usize = 50;
pub const MAX_SKILL_DESC_CHARS: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillSpec {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

pub fn discover(data_dir: &Path, project_root: &Path) -> Vec<SkillSpec> {
    discover_in(&skill_dirs(data_dir, project_root))
}

pub(crate) fn skill_dirs(data_dir: &Path, project_root: &Path) -> [PathBuf; 2] {
    [
        data_dir.join("skills"),
        project_root.join(".agents").join("skills"),
    ]
}

pub(crate) fn discover_in(dirs: &[PathBuf]) -> Vec<SkillSpec> {
    let mut by_name = HashMap::new();
    for dir in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut skill_files: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("SKILL.md"))
            .filter(|p| p.is_file())
            .collect();
        skill_files.sort();
        for path in skill_files {
            if let Ok(spec) = parse_skill_md(&path) {
                by_name.insert(spec.name.clone(), spec);
            }
        }
    }
    let mut skills: Vec<SkillSpec> = by_name.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills.truncate(MAX_SKILLS);
    skills
}

pub(crate) fn parse_skill_md(path: &Path) -> Result<SkillSpec, String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("unreadable: {e}"))?;
    parse_skill_source(path, &text)
}

pub(crate) fn parse_skill_source(path: &Path, text: &str) -> Result<SkillSpec, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let body = text
        .strip_prefix("---")
        .ok_or("missing `---` frontmatter block at the top")?;
    let end = body.find("\n---").ok_or("frontmatter never closes with `---`")?;
    let block = &body[..end];
    let name = block
        .lines()
        .filter(|line| line.trim_start().len() == line.len())
        .filter_map(|line| line.strip_prefix("name:"))
        .map(|v| crate::text::one_line(&unquote(v.trim())))
        .next_back()
        .filter(|n| !n.is_empty())
        .ok_or("frontmatter has no non-empty `name:`")?;
    let mut description = frontmatter_descriptions(block).pop().unwrap_or_default();
    if description.chars().count() > MAX_SKILL_DESC_CHARS {
        description = description.chars().take(MAX_SKILL_DESC_CHARS).collect::<String>() + "…";
    }
    Ok(SkillSpec { name, description, path: path.to_path_buf() })
}

pub(crate) fn raw_description(text: &str) -> Option<String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let body = text.strip_prefix("---")?;
    let end = body.find("\n---")?;
    frontmatter_descriptions(&body[..end]).pop()
}

pub(crate) fn frontmatter_descriptions(block: &str) -> Vec<String> {
    let lines: Vec<&str> = block.lines().collect();
    let mut descriptions = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        if line.len() != line.trim_start().len() {
            continue;
        }
        let Some(value) = line.strip_prefix("description:").map(str::trim) else {
            continue;
        };
        let raw;
        let (mut parts, mut continuations) = if let Some(explicit) = block_scalar_indent(value) {
            (Vec::new(), Some(explicit))
        } else {
            raw = unquote(value);
            let literal = value.starts_with(['"', '\'', '>', '|']);
            (vec![raw.as_str()], (!literal).then_some(Some(1)))
        };
        if let Some(ref mut min_indent) = continuations {
            while i < lines.len() {
                let next = lines[i];
                if next.trim().is_empty() {
                    i += 1;
                    continue;
                }
                let next_indent = next.len() - next.trim_start().len();
                let floor = *min_indent.get_or_insert(next_indent);
                if next_indent == 0 || next_indent < floor {
                    break;
                }
                parts.push(next.trim());
                i += 1;
            }
        }
        descriptions.push(crate::text::one_line(&parts.join(" ")));
    }
    descriptions
}

fn unquote(value: &str) -> String {
    match value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        Some(inner) => inner.replace("''", "'"),
        None => value.trim_matches('"').to_string(),
    }
}

fn block_scalar_indent(value: &str) -> Option<Option<usize>> {
    let rest = value.strip_prefix('>').or_else(|| value.strip_prefix('|'))?;
    let (mut chomp, mut digit) = (false, None);
    for c in rest.chars() {
        match c {
            '-' | '+' if !chomp => chomp = true,
            '1'..='9' if digit.is_none() => digit = Some((c as u8 - b'0') as usize),
            _ => return None,
        }
    }
    Some(digit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-skill-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_skill(root: &Path, dir_name: &str, fm: &str) {
        let dir = root.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), format!("---\n{fm}\n---\nBody.\n")).unwrap();
    }

    fn parse(fm: &str) -> SkillSpec {
        parse_skill_source(Path::new("SKILL.md"), &format!("---\n{fm}\n---\nBody.\n")).unwrap()
    }

    #[test]
    fn frontmatter_flattening_nesting_quotes_and_block_scalars() {
        let ctrl = parse("name: real\rname: forged\ndescription: >\n  first\rsecond\n  third");
        assert_eq!(ctrl.name, "real name: forged");
        assert!(!ctrl.description.chars().any(|c| c.is_control()));

        let nested = parse("name: pdf\ndescription: top\nmetadata:\n  name: inner\n  description: inner");
        assert_eq!((nested.name.as_str(), nested.description.as_str()), ("pdf", "top"));

        let scalar_name = parse("name: audit\ndescription: >\n  Audits.\n  name: prose");
        assert_eq!((scalar_name.name.as_str(), scalar_name.description.as_str()), ("audit", "Audits. name: prose"));

        let quoted = parse("name: 'pdf'\ndescription: 'It''s a test'");
        assert_eq!((quoted.name.as_str(), quoted.description.as_str()), ("pdf", "It's a test"));
        assert_eq!(frontmatter_descriptions("description: 'It''s a test'"), vec!["It's a test"]);
        assert_eq!(parse("name: 'open").name, "'open");

        let wrapped = parse("name: n\ndescription: first\n  second\n\n  third\ntags: x");
        assert_eq!(wrapped.description, "first second third");

        for h in [">-", "|", "|+", ">2", "|-2", ">2+"] {
            assert_eq!(parse(&format!("name: n\ndescription: {h}\n    a\n    b\ntags: x")).description, "a b", "{h}");
        }
        assert_eq!(parse("name: n\ndescription: >4\n  shallow").description, "");
        assert_eq!(parse("name: n\ndescription: >4\n      deep").description, "deep");
        assert_eq!(parse("name: n\ndescription: >0\n  text").description, ">0");
        assert_eq!(parse("name: n\ndescription: >\n    four\n  two").description, "four");
        assert_eq!(parse("name: n\ndescription: >\n  two\n    four").description, "two four");
        assert_eq!(parse("name: n\ndescription: >\ntags: x").description, "");
        assert_eq!(parse("name: n\ndescription: use > redirects").description, "use > redirects");
        assert_eq!(parse("name: n\ndescription: first\ndescription: second").description, "second");
        assert_eq!(frontmatter_descriptions("description: a\ndescription: b"), vec!["a", "b"]);
    }

    #[test]
    fn discovery_precedence_sorting_and_caps() {
        let (global, project) = (temp_dir("g"), temp_dir("p"));
        write_skill(&global, "deploy", "name: deploy\ndescription: global");
        write_skill(&project, "deploy", "name: deploy\ndescription: project");
        std::fs::create_dir_all(project.join("broken")).unwrap();
        std::fs::write(project.join("broken/SKILL.md"), "no frontmatter").unwrap();
        let skills = discover_in(&[global.clone(), project.clone()]);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "project");

        let cap_root = temp_dir("cap");
        for i in 0..(MAX_SKILLS + 5) {
            write_skill(&cap_root, &format!("s{i:03}"), &format!("name: skill-{i:03}\ndescription: {}", "x".repeat(400)));
        }
        let capped = discover_in(std::slice::from_ref(&cap_root));
        assert_eq!(capped.len(), MAX_SKILLS);
        assert!(capped.windows(2).all(|w| w[0].name <= w[1].name));
        assert!(capped[0].description.chars().count() <= MAX_SKILL_DESC_CHARS + 1);
        for d in [global, project, cap_root] {
            let _ = std::fs::remove_dir_all(d);
        }
    }

    #[test]
    fn bom_prefixed_skill_frontmatter_parses_cleanly() {
        let raw = "\u{feff}---\nname: bom-skill\ndescription: Handles UTF-8 BOM\n---\nBody.\n";
        let spec = parse_skill_source(Path::new("SKILL.md"), raw).unwrap();
        assert_eq!(spec.name, "bom-skill");
        assert_eq!(spec.description, "Handles UTF-8 BOM");
        assert_eq!(raw_description(raw).as_deref(), Some("Handles UTF-8 BOM"));
    }
}
