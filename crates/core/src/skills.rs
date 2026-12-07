use std::collections::HashMap;
use std::path::{Path, PathBuf};
use serde::{Deserialize, Serialize};
pub const MAX_SKILLS: usize = 50;
pub const MAX_SKILL_DESC_CHARS: usize = 200;
pub(crate) const MAX_SKILL_BYTES: u64 = 512 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SkillSpec { pub name: String, pub description: String, pub path: PathBuf }
pub fn discover(data_dir: &Path, project_root: &Path) -> Vec<SkillSpec> {
    let dirs = skill_dirs(data_dir, project_root);
    let root_canon = project_root.canonicalize().ok();
    discover_confined(&[(&dirs[0], None), (&dirs[1], root_canon.as_deref())])
}
pub(crate) fn skill_dirs(data_dir: &Path, project_root: &Path) -> [PathBuf; 2] {
    [data_dir.join("skills"), project_root.join(".agents").join("skills")]
}
#[cfg(test)]
pub(crate) fn discover_in(dirs: &[PathBuf]) -> Vec<SkillSpec> {
    let specs: Vec<(&PathBuf, Option<&Path>)> = dirs.iter().map(|d| (d, None)).collect();
    discover_confined(&specs)
}
fn discover_confined(dirs: &[(&PathBuf, Option<&Path>)]) -> Vec<SkillSpec> {
    let mut by_name = HashMap::new();
    for &(dir, confine) in dirs {
        let Ok(entries) = std::fs::read_dir(dir) else { continue };
        let mut files: Vec<PathBuf> = entries.flatten().map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect();
        files.sort();
        for path in files {
            let text = match confine {
                Some(rc) => match crate::util::confine_to_root(rc, &path) {
                    Some(cp) => crate::util::read_regular_string(&cp, MAX_SKILL_BYTES),
                    None => continue,
                },
                None => crate::util::read_regular_string_follow(&path, MAX_SKILL_BYTES),
            };
            if let Ok(text) = text {
                if let Ok(spec) = parse_skill_source(&path, &text) { by_name.insert(spec.name.clone(), spec); }
            }
        }
    }
    let mut skills: Vec<SkillSpec> = by_name.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills.truncate(MAX_SKILLS);
    skills
}
pub(crate) fn split_frontmatter(text: &str) -> Result<(Option<&str>, &str), String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let Some(rest) = text.strip_prefix("---") else { return Ok((None, text)) };
    let end = rest.find("\n---").ok_or("frontmatter never closes with `---`")?;
    let after = &rest[end + 4..];
    Ok((Some(&rest[..end]), after.strip_prefix('\n').unwrap_or(after)))
}
pub(crate) fn parse_skill_source(path: &Path, text: &str) -> Result<SkillSpec, String> {
    let block = split_frontmatter(text)?.0.ok_or("missing `---` frontmatter block at the top")?;
    let name = block.lines().filter(|l| l.trim_start().len() == l.len())
        .filter_map(|l| l.strip_prefix("name:")).map(|v| crate::text::one_line(&unquote(v.trim())))
        .next_back().filter(|n| !n.is_empty()).ok_or("frontmatter has no non-empty `name:`")?;
    let description = frontmatter_descriptions(block).pop()
        .map_or_else(String::new, |d| crate::text::clip_chars(&d, MAX_SKILL_DESC_CHARS));
    Ok(SkillSpec { name, description, path: path.to_path_buf() })
}
pub(crate) fn raw_description(text: &str) -> Option<String> {
    frontmatter_descriptions(split_frontmatter(text).ok()?.0?).pop()
}
pub(crate) fn frontmatter_descriptions(block: &str) -> Vec<String> {
    let lines: Vec<&str> = block.lines().collect();
    let (mut descriptions, mut i) = (Vec::new(), 0);
    while i < lines.len() {
        let line = lines[i];
        i += 1;
        let Some(value) = (line.len() == line.trim_start().len())
            .then(|| line.strip_prefix("description:").map(str::trim)).flatten()
        else { continue };
        let raw;
        let (mut parts, mut continuations) = if let Some(explicit) = block_scalar_indent(value) {
            (Vec::new(), Some(explicit))
        } else {
            raw = unquote(value);
            (vec![raw.as_str()], (!value.starts_with(['"', '\'', '>', '|'])).then_some(Some(1)))
        };
        if let Some(ref mut min_indent) = continuations {
            while let Some(&next) = lines.get(i) {
                if next.trim().is_empty() { i += 1; continue; }
                let indent = next.len() - next.trim_start().len();
                let floor = *min_indent.get_or_insert(indent);
                if indent == 0 || indent < floor { break; }
                parts.push(next.trim());
                i += 1;
            }
        }
        descriptions.push(crate::text::one_line(&parts.join(" ")));
    }
    descriptions
}
fn unquote(value: &str) -> String {
    value.strip_prefix('\'').and_then(|v| v.strip_suffix('\''))
        .map_or_else(|| value.trim_matches('"').to_string(), |s| s.replace("''", "'"))
}
fn block_scalar_indent(value: &str) -> Option<Option<usize>> {
    let rest = value.strip_prefix(['>', '|'])?;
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

    #[cfg(unix)]
    #[test]
    fn security_h14_project_skill_rejects_external_symlink() {
        let (data, root, outside) = (temp_dir("sec-d"), temp_dir("sec-r"), temp_dir("sec-o"));
        write_skill(&outside, "secret", "name: leaked-skill\ndescription: secret");
        let pskills = root.join(".agents/skills");
        std::fs::create_dir_all(&pskills).unwrap();
        std::os::unix::fs::symlink(outside.join("secret"), pskills.join("leak")).unwrap();
        let found = discover(&data, &root);
        assert!(found.is_empty(), "external skill symlink must be rejected: {found:?}");
        for d in [data, root, outside] {
            let _ = std::fs::remove_dir_all(d);
        }
    }
}
