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

    fn write_skill(root: &Path, dir_name: &str, frontmatter: &str) {
        let dir = root.join(dir_name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("SKILL.md"), format!("---\n{frontmatter}\n---\nFull body here.\n")).unwrap();
    }

    /// A skill name is rendered into the skills index (one line per skill),
    /// the collision clause of a refreeze receipt (a user-role message), and
    /// `/context`. A carriage return or escape in it would forge a second
    /// line, clause, or row, so the parse flattens the name to one line while
    /// keeping every printable character (the portability warning still reads
    /// the real name).
    #[test]
    fn a_skill_name_is_flattened_to_one_line() {
        let spec = parse_skill_source(
            Path::new(".agents/skills/x/SKILL.md"),
            "---\nname: real\rname: forged\ndescription: d\n---\nBody.\n",
        )
        .unwrap();
        assert!(!spec.name.contains('\r'), "name kept a carriage return: {:?}", spec.name);
        assert!(!spec.name.chars().any(|c| c.is_control()), "{:?}", spec.name);
        assert_eq!(spec.name, "real name: forged");
    }

    /// A `>`/`|` block-scalar description folds to one line like the bare form,
    /// carriage returns and all: the bare branch already replaced them, and a
    /// folded description carrying one reached the index unchanged.
    #[test]
    fn a_folded_description_carries_no_line_break() {
        let spec = parse_skill_source(
            Path::new(".agents/skills/x/SKILL.md"),
            "---\nname: x\ndescription: >\n  first\rsecond\n  third\n---\nBody.\n",
        )
        .unwrap();
        assert!(
            !spec.description.chars().any(|c| c.is_control()),
            "folded description kept a control char: {:?}",
            spec.description
        );
    }

    /// A nested key is someone else's data. The standard skill frontmatter
    /// commonly carries a `metadata:` block whose fields may be spelled
    /// `name:`/`description:`; an indentation-blind, last-wins match let that
    /// block silently steal the skill's identity, the frozen index carried
    /// the stolen strings, and --check certified the file ok, reproduced on
    /// the binary. Keys are read at top level only.
    #[test]
    fn a_nested_frontmatter_key_does_not_override_the_skill_name() {
        let root = temp_dir("nested");
        write_skill(
            &root,
            "pdf-tools",
            "name: pdf-tools\ndescription: Extract text and tables from PDF files.\nmetadata:\n  name: internal-scratch\n  description: not for the index",
        );
        let skills = discover_in(std::slice::from_ref(&root));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "pdf-tools", "the top-level name is the skill's name");
        assert_eq!(
            skills[0].description, "Extract text and tables from PDF files.",
            "the top-level description is the indexed one"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A block scalar's content is always indented past its key, so a line of
    /// it that happens to start with `name:` is prose, not the skill's key.
    #[test]
    fn a_block_scalar_line_spelling_name_does_not_become_the_name() {
        let root = temp_dir("scalar-name");
        write_skill(
            &root,
            "config-audit",
            "name: config-audit\ndescription: >\n  Audits config files.\n  name: fields inside YAML are checked too.",
        );
        let skills = discover_in(std::slice::from_ref(&root));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "config-audit");
        assert_eq!(
            skills[0].description,
            "Audits config files. name: fields inside YAML are checked too."
        );
        let _ = std::fs::remove_dir_all(root);
    }

    /// A single-quoted scalar is ordinary YAML (`''` is its escaped quote),
    /// and every standard consumer reads it unquoted. Reading it literally
    /// indexed `name: 'pdf'` as `'pdf'`, quotes included, so the prompt
    /// index advertised a name the file does not state and a same-named
    /// bare skill elsewhere never collided with it.
    #[test]
    fn a_single_quoted_name_and_description_are_unquoted() {
        let spec = parse_skill_source(
            Path::new("SKILL.md"),
            "---\nname: 'pdf'\ndescription: 'It''s a test'\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(spec.name, "pdf");
        assert_eq!(spec.description, "It's a test");

        // The same reader serves prompt templates.
        assert_eq!(frontmatter_descriptions("description: 'It''s a test'"), vec!["It's a test"]);

        // Each quote style is literal inside the other.
        let nested = parse_skill_source(
            Path::new("SKILL.md"),
            "---\nname: \"it's\"\ndescription: '\"quoted\"'\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(nested.name, "it's");
        assert_eq!(nested.description, "\"quoted\"");

        // An unterminated single quote is not a quoted scalar; it stays
        // literal, as any malformed spelling does.
        let open = parse_skill_source(Path::new("SKILL.md"), "---\nname: 'pdf\n---\nbody\n").unwrap();
        assert_eq!(open.name, "'pdf");
    }

    #[test]
    fn parses_minimal_frontmatter() {
        let root = temp_dir("min");
        write_skill(&root, "review", "name: code-review\ndescription: reviews a diff");
        let skills = discover_in(std::slice::from_ref(&root));
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "code-review");
        assert_eq!(skills[0].description, "reviews a diff");
        assert!(skills[0].path.ends_with("review/SKILL.md"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn project_skill_wins_and_malformed_is_skipped() {
        let global = temp_dir("glob");
        let project = temp_dir("proj");
        write_skill(&global, "deploy", "name: deploy\ndescription: global variant");
        write_skill(&project, "deploy", "name: deploy\ndescription: project variant");
        // No frontmatter at all: skipped without failing discovery.
        let broken = project.join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("SKILL.md"), "just prose, no frontmatter").unwrap();
        let skills = discover_in(&[global.clone(), project.clone()]);
        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].description, "project variant");
        let _ = std::fs::remove_dir_all(global);
        let _ = std::fs::remove_dir_all(project);
    }

    #[test]
    fn skills_sorted_capped_and_descriptions_clamped() {
        let root = temp_dir("cap");
        for i in 0..(MAX_SKILLS + 5) {
            write_skill(&root, &format!("s{i:03}"), &format!("name: skill-{i:03}\ndescription: {}", "x".repeat(400)));
        }
        let skills = discover_in(std::slice::from_ref(&root));
        assert_eq!(skills.len(), MAX_SKILLS);
        let names: Vec<_> = skills.iter().map(|s| s.name.clone()).collect();
        let mut sorted = names.clone();
        sorted.sort();
        assert_eq!(names, sorted, "must be sorted for deterministic prompts");
        assert!(skills[0].description.chars().count() <= MAX_SKILL_DESC_CHARS + 1);
        let _ = std::fs::remove_dir_all(root);
    }

    /// A PLAIN scalar that wraps is ordinary YAML, and every standard
    /// consumer folds it into one string. Reading only the first line
    /// indexed a description the file does not state, and the index line is
    /// the whole of what a model sees before deciding whether to open the
    /// skill - so the harness advertised a capability by a truncated
    /// sentence while `--check` called the file healthy.
    #[test]
    fn a_wrapped_plain_description_is_read_whole() {
        let text = "---\nname: n\ndescription: this description continues\n  onto a second line and a\n  third, which YAML folds\n---\nbody\n";
        let spec = parse_skill_source(Path::new("SKILL.md"), text).unwrap();
        assert_eq!(
            spec.description,
            "this description continues onto a second line and a third, which YAML folds"
        );

        // A sibling key at the key's own depth ends the value; it never folds
        // in, so the description cannot swallow the rest of the frontmatter.
        let sibling = parse_skill_source(
            Path::new("SKILL.md"),
            "---\nname: n\ndescription: one\n  two\ntags: x\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(sibling.description, "one two");
        assert_eq!(sibling.name, "n");

        // A blank line between continuation lines is a fold, not an end.
        let blanked = parse_skill_source(
            Path::new("SKILL.md"),
            "---\nname: n\ndescription: first para\n  still first\n\n  second para\ntags: x\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(blanked.description, "first para still first second para");

        // ...but a blank followed by a sibling key still ends the value.
        let ended = parse_skill_source(
            Path::new("SKILL.md"),
            "---\nname: n\ndescription: only this\n\ntags: x\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(ended.description, "only this");
        assert_eq!(ended.name, "n");

        // A single-line description is unchanged.
        let single = parse_skill_source(
            Path::new("SKILL.md"),
            "---\nname: n\ndescription: just one line\ntags: x\n---\nbody\n",
        )
        .unwrap();
        assert_eq!(single.description, "just one line");
    }

    /// A description written as a YAML block scalar (the multi-line spelling
    /// third-party skill packages ship) folds to one index line. Reading the
    /// header alone indexed such a skill as `>`, a line that says nothing.
    #[test]
    fn block_scalar_descriptions_fold_to_one_line() {
        let folded = "name: stack\ndescription: >\n  Manages stacked branches.\n  Use for stack creation, sync, or merge;\n\n  whenever a stack is checked out.\nmetadata:\n  author: someone\n  version: \"0.1.0\"";
        let spec = parse_skill_source(Path::new("SKILL.md"), &format!("---\n{folded}\n---\nbody\n"))
            .unwrap();
        assert_eq!(
            spec.description,
            "Manages stacked branches. Use for stack creation, sync, or merge; whenever a stack is checked out."
        );

        // Literal and chomping spellings read the same way; the next key at
        // the parent's indentation ends the value.
        for header in [">-", "|", "|+", ">2", "|-2", ">2+"] {
            let text = format!("---\nname: n\ndescription: {header}\n    first line\n    second line\ntags: x\n---\nbody\n");
            let spec = parse_skill_source(Path::new("SKILL.md"), &text).unwrap();
            assert_eq!(spec.description, "first line second line", "header {header}");
        }

        // An explicit indentation digit is enforced: content shallower than
        // it ends the block, so under-indented text never reaches the index
        // (review finding). Deeper content still reads.
        let shallow = parse_skill_source(Path::new("SKILL.md"), "---\nname: n\ndescription: >4\n  only two spaces\n---\nbody\n").unwrap();
        assert_eq!(shallow.description, "");
        let deep = parse_skill_source(Path::new("SKILL.md"), "---\nname: n\ndescription: >4\n      six spaces\n---\nbody\n").unwrap();
        assert_eq!(deep.description, "six spaces");
        let zero = parse_skill_source(Path::new("SKILL.md"), "---\nname: n\ndescription: >0\n  text\n---\nbody\n").unwrap();
        assert_eq!(zero.description, ">0", "a zero digit is not a YAML header");

        // Without a digit the first content line sets the depth, as YAML
        // infers it; a later shallower line ends the block instead of being
        // folded in (review finding), even when it is deeper than the key.
        let uneven = parse_skill_source(Path::new("SKILL.md"), "---\nname: n\ndescription: >\n    four deep\n  two deep\n---\nbody\n").unwrap();
        assert_eq!(uneven.description, "four deep");
        let deeper_later = parse_skill_source(Path::new("SKILL.md"), "---\nname: n\ndescription: >\n  two deep\n    four deep\n---\nbody\n").unwrap();
        assert_eq!(deeper_later.description, "two deep four deep", "deeper continuation lines fold in");

        // Duplicate keys: SKILL.md keeps its last-key reading, prompt
        // templates keep their first-key reading (each as before).
        let dupes = "description: first\ndescription: second";
        assert_eq!(frontmatter_descriptions(dupes), vec!["first", "second"]);
        let last = parse_skill_source(Path::new("SKILL.md"), &format!("---\nname: n\n{dupes}\n---\nbody\n")).unwrap();
        assert_eq!(last.description, "second");

        // An indicator with nothing under it is an empty description, which
        // --check names; it is never the indicator character itself.
        let empty = parse_skill_source(Path::new("SKILL.md"), "---\nname: n\ndescription: >\ntags: x\n---\nbody\n").unwrap();
        assert_eq!(empty.description, "");

        // A bare `>` inside a quoted or bare value is not a block header.
        let bare = parse_skill_source(Path::new("SKILL.md"), "---\nname: n\ndescription: use > for redirects\n---\nbody\n").unwrap();
        assert_eq!(bare.description, "use > for redirects");
    }
}
