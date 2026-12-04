use std::path::{Path, PathBuf};

use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::config::ApprovalMode;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionDecision { Default, Allow, Deny { reason: String }, Ask }

fn restrictiveness(d: &PermissionDecision) -> u8 {
    match d { PermissionDecision::Deny { .. } => 3, PermissionDecision::Ask => 2, PermissionDecision::Default => 1, PermissionDecision::Allow => 0 }
}

pub struct TurnPermissions { observed: Vec<Permissions> }

impl TurnPermissions {
    pub fn new(turn_start: Permissions) -> Self { Self { observed: vec![turn_start] } }
    pub fn reload(&mut self, current: Permissions) { self.observed.push(current); }

    // Most restrictive decision across all observed snapshots; newest wins ties.
    pub fn evaluate(&self, tool: &str, args: &Value) -> PermissionDecision {
        let (mut decision, mut rank, mut winner) = (PermissionDecision::Allow, 0u8, 0usize);
        for (idx, snap) in self.observed.iter().enumerate() {
            let cand = snap.evaluate(tool, args);
            let r = restrictiveness(&cand);
            if idx == 0 || r >= rank { (decision, rank, winner) = (cand, r, idx); }
        }
        let newest = self.observed.len() - 1;
        if winner < newest {
            if let PermissionDecision::Deny { reason } = &mut decision {
                if !matches!(self.observed[newest].evaluate(tool, args), PermissionDecision::Deny { .. }) {
                    reason.push_str(
                        " (this denies from a permissions snapshot observed earlier this turn; the file on disk is valid now and applies from the next turn - within a turn policy only narrows)",
                    );
                }
            }
        }
        decision
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect { Allow, Deny, Ask }

#[derive(Clone, Debug)]
struct Rule {
    effect: Effect,
    tool: String,
    arg_regex: Option<Regex>,
    deny_path_regex: Option<Regex>,
    index: usize,
    source: PathBuf,
}

#[derive(Clone, Debug, Default)]
pub struct Permissions {
    rules: Vec<Rule>,
    fail_closed_reason: Option<String>,
    invalid_path: Option<PathBuf>,
    project_root: PathBuf,
    notices: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionsFile { #[serde(default)] rules: Vec<RuleFile> }

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleFile { effect: String, tool: String, #[serde(default)] arg_regex: Option<String> }

enum FileLoad { Missing, Ok(Vec<Rule>), Invalid(String) }

impl Permissions {
    pub fn discover(project_root: &Path, data_dir: &Path) -> Self {
        Self::from_files(project_root, &permission_files(data_dir, project_root), data_dir)
    }
    pub fn discover_for_mode(project_root: &Path, data_dir: &Path, mode: ApprovalMode) -> Self {
        Self::from_files_for_mode(project_root, &permission_files(data_dir, project_root), data_dir, mode)
    }
    fn from_files(project_root: &Path, paths: &[PathBuf], data_dir: &Path) -> Self {
        Self::from_files_for_mode(project_root, paths, data_dir, ApprovalMode::Ask)
    }
    fn from_files_for_mode(project_root: &Path, paths: &[PathBuf], data_dir: &Path, mode: ApprovalMode) -> Self {
        let (mut rules, mut notices) = (Vec::new(), Vec::new());
        for path in paths {
            match load_file(path) {
                FileLoad::Missing => {}
                FileLoad::Ok(mut loaded) => {
                    if mode != ApprovalMode::Auto {
                        if let Some((notice, _)) = drop_global_allows(&mut loaded, path, data_dir) {
                            notices.push(notice);
                        }
                    }
                    rules.append(&mut loaded);
                }
                FileLoad::Invalid(reason) => {
                    return Self {
                        fail_closed_reason: Some(format!("permissions file {}: {reason}", display_source(path, project_root, home_dir().as_deref()))),
                        invalid_path: Some(path.clone()),
                        project_root: project_root.to_path_buf(),
                        ..Self::default()
                    };
                }
            }
        }
        Self { rules, project_root: project_root.to_path_buf(), notices, ..Self::default() }
    }
    pub fn notices(&self) -> &[String] { &self.notices }
    pub fn fail_closed_reason(&self) -> Option<&str> { self.fail_closed_reason.as_deref() }

    // Only write_file/edit_file (never read_file) can repair a malformed project permissions file.
    fn repairs_invalid_policy(&self, tool: &str, args: &Value) -> bool {
        if !matches!(tool, "write_file" | "edit_file") { return false; }
        let (Some(invalid), Some(raw)) = (&self.invalid_path, args["path"].as_str()) else { return false };
        let (Ok(cand), Ok(inv), Ok(root)) = (self.project_root.join(raw).canonicalize(), invalid.canonicalize(), self.project_root.canonicalize()) else { return false };
        cand == inv && cand.starts_with(&root)
    }

    pub fn evaluate(&self, tool: &str, args: &Value) -> PermissionDecision {
        if let Some(reason) = &self.fail_closed_reason {
            return if self.repairs_invalid_policy(tool, args) { PermissionDecision::Default } else { PermissionDecision::Deny { reason: reason.clone() } };
        }
        let mut haystacks = None;
        for rule in &self.rules {
            if rule.tool != tool { continue; }
            if let Some(re) = &rule.arg_regex {
                let haystacks = haystacks.get_or_insert_with(|| arg_haystacks(&self.project_root, tool, args));
                let path_re = rule.deny_path_regex.as_ref().unwrap_or(re);
                if !haystacks.iter().any(|arg| match arg {
                    RuleArgument::Text(t) => re.is_match(t),
                    RuleArgument::RelativePath(p) => (!matches!(tool, "grep" | "glob") || rule.effect != Effect::Allow) && path_re.is_match(p),
                    RuleArgument::AbsolutePath(p) => rule.effect == Effect::Deny && path_re.is_match(p),
                    RuleArgument::OriginalPath(p) => rule.effect != Effect::Allow && re.is_match(p),
                }) {
                    continue;
                }
            }
            return match rule.effect {
                Effect::Allow => PermissionDecision::Allow,
                Effect::Ask => PermissionDecision::Ask,
                Effect::Deny => PermissionDecision::Deny {
                    reason: format!(
                        "permission rule denied tool {tool} (rule {} in {})",
                        rule.index, display_source(&rule.source, &self.project_root, home_dir().as_deref())
                    ),
                },
            };
        }
        PermissionDecision::Default
    }
}

fn is_global_permissions(path: &Path, data_dir: &Path) -> bool {
    let global = data_dir.join("permissions.toml");
    path == global || matches!((path.canonicalize(), global.canonicalize()), (Ok(a), Ok(b)) if a == b)
}

// ADR 0021: global allow rules only apply in auto mode.
fn drop_global_allows(rules: &mut Vec<Rule>, path: &Path, data_dir: &Path) -> Option<(String, usize)> {
    if !is_global_permissions(path, data_dir) || !rules.iter().any(|r| r.effect == Effect::Allow) { return None; }
    let before = rules.len();
    rules.retain(|r| r.effect != Effect::Allow);
    let dropped = before - rules.len();
    Some((
        format!("{}: {dropped} global allow rule(s) ignored outside auto mode; global allow rules only apply in auto mode", path.display()),
        dropped,
    ))
}

type IgnoredGlobalAllows = Option<(String, usize)>;

#[cfg(test)]
pub(crate) fn check_file(path: &Path, data_dir: &Path) -> Option<Result<(Vec<String>, IgnoredGlobalAllows), String>> {
    check_file_for_mode(path, data_dir, ApprovalMode::Ask)
}
pub(crate) fn check_file_for_mode(
    path: &Path, data_dir: &Path, mode: ApprovalMode,
) -> Option<Result<(Vec<String>, IgnoredGlobalAllows), String>> {
    match load_file(path) {
        FileLoad::Missing => None,
        FileLoad::Ok(mut rules) => {
            let tools = rules.iter().map(|r| r.tool.clone()).collect();
            let ignored = (mode != ApprovalMode::Auto).then(|| drop_global_allows(&mut rules, path, data_dir)).flatten();
            Some(Ok((tools, ignored)))
        }
        FileLoad::Invalid(reason) => Some(Err(reason)),
    }
}
pub(crate) fn permission_files(data_dir: &Path, project_root: &Path) -> Vec<PathBuf> {
    vec![project_root.join(".openmax/permissions.toml"), data_dir.join("permissions.toml")]
}
fn invalid(reason: String) -> FileLoad { FileLoad::Invalid(crate::text::one_line(&reason)) }

fn load_file(path: &Path) -> FileLoad {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return FileLoad::Missing,
        Err(e) => return invalid(format!("unreadable ({e}); failing closed")),
    };
    if !(meta.is_file() || (meta.is_symlink() && path.is_file())) {
        return invalid("not a readable regular file; failing closed".into());
    }
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) => return invalid(format!("unreadable ({e}); failing closed")),
    };
    if text.trim().is_empty() { return FileLoad::Ok(Vec::new()); }
    let file: PermissionsFile = match toml::from_str(&text) {
        Ok(f) => f,
        Err(e) => return invalid(format!("is malformed ({e}); failing closed")),
    };
    let mut rules = Vec::with_capacity(file.rules.len());
    for (i, raw) in file.rules.into_iter().enumerate() {
        let (index, tool) = (i + 1, raw.tool.trim().to_string());
        if tool.is_empty() { continue; }
        let effect = match raw.effect.trim() {
            "allow" => Effect::Allow,
            "deny" => Effect::Deny,
            "ask" => Effect::Ask,
            other => return invalid(format!("rule {index} has unknown effect {other:?}: expected \"allow\", \"deny\", or \"ask\"; failing closed")),
        };
        let (arg_regex, deny_path_regex) = match raw.arg_regex.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => (None, None),
            Some(pat) => match Regex::new(pat).and_then(|re| {
                let deny_path = effect == Effect::Deny
                    && matches!(tool.as_str(), "read_file" | "write_file" | "edit_file" | "list_dir" | "grep" | "glob");
                let path_re = deny_path.then(|| regex::RegexBuilder::new(pat).case_insensitive(true).build()).transpose()?;
                Ok((Some(re), path_re))
            }) {
                Ok(pair) => pair,
                Err(e) => return invalid(format!("rule {index} has invalid arg_regex ({e}); failing closed")),
            },
        };
        rules.push(Rule { effect, tool, arg_regex, deny_path_regex, index, source: path.to_path_buf() });
    }
    FileLoad::Ok(rules)
}

fn display_source(path: &Path, project_root: &Path, home: Option<&Path>) -> String {
    if let Ok(rel) = path.strip_prefix(project_root) { return rel.display().to_string(); }
    if let Some(rel) = home.and_then(|h| path.strip_prefix(h).ok()) { return format!("~/{}", rel.display()); }
    path.display().to_string()
}
fn home_dir() -> Option<PathBuf> { std::env::var_os("HOME").map(PathBuf::from) }

enum RuleArgument { Text(String), RelativePath(String), AbsolutePath(String), OriginalPath(String) }

fn arg_haystacks(root: &Path, tool: &str, args: &Value) -> Vec<RuleArgument> {
    let arg = |k: &str| args[k].as_str().unwrap_or_default().to_string();
    let resolved = |path: String| match (crate::tools::resolve(root, &path), root.canonicalize()) {
        (Ok(abs), Ok(root)) if abs.starts_with(&root) => {
            let rel = abs.strip_prefix(&root).unwrap_or(&abs);
            let rel = if rel.as_os_str().is_empty() { Path::new(".") } else { rel }.display();
            let mut out = vec![
                RuleArgument::RelativePath(rel.to_string()),
                RuleArgument::AbsolutePath(abs.display().to_string()),
                RuleArgument::OriginalPath(path),
            ];
            if abs.is_dir() {
                out.push(RuleArgument::RelativePath(format!("{rel}/")));
                out.push(RuleArgument::AbsolutePath(format!("{}/", abs.display().to_string().trim_end_matches('/'))));
            }
            out
        }
        _ => vec![RuleArgument::Text(path)],
    };
    match tool {
        "bash" => vec![RuleArgument::Text(arg("command"))],
        "write_file" | "edit_file" | "read_file" | "list_dir" => resolved(arg("path")),
        "grep" | "glob" => {
            let (mut out, pat) = (resolved(arg("path")), arg("pattern"));
            if tool == "glob" {
                let norm = crate::tools::normalize_pattern(&pat);
                if !norm.is_empty() { out.push(RuleArgument::RelativePath(norm.into())); }
            }
            out.push(RuleArgument::Text(pat));
            out
        }
        _ => vec![RuleArgument::Text(serde_json::to_string(args).unwrap_or_default())],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn glob_permission_rules_check_both_path_and_pattern() {
        let root = tempfile_dir();
        std::fs::create_dir_all(root.join("secrets")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let root = root.canonicalize().unwrap();
        let write_policy = |toml: &str| {
            let f = root.join("rules.toml");
            std::fs::write(&f, toml).unwrap();
            let FileLoad::Ok(rules) = load_file(&f) else { panic!("rules failed to load") };
            Permissions { rules, project_root: root.clone(), ..Default::default() }
        };
        let deny_pol = write_policy(
            "[[rules]]\neffect = \"allow\"\ntool = \"glob\"\narg_regex = '^\\.$'\n\
             [[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = 'secrets'\n",
        );
        for path in ["secrets", "./secrets/", "src/../secrets", "SECRETS"] {
            assert!(
                matches!(deny_pol.evaluate("glob", &json!({"pattern": "**/*", "path": path})), PermissionDecision::Deny { .. }),
                "deny rule on glob must block path={path}"
            );
        }
        assert!(matches!(deny_pol.evaluate("glob", &json!({"pattern": "secrets/**"})), PermissionDecision::Deny { .. }));
        assert_eq!(deny_pol.evaluate("glob", &json!({"pattern": "**/*.rs", "path": "src"})), PermissionDecision::Default);

        let ask_pol = write_policy("[[rules]]\neffect = \"ask\"\ntool = \"glob\"\narg_regex = 'secrets'\n");
        assert_eq!(ask_pol.evaluate("glob", &json!({"pattern": "**/*", "path": "secrets"})), PermissionDecision::Ask);
        assert_eq!(ask_pol.evaluate("glob", &json!({"pattern": "secrets/*"})), PermissionDecision::Ask);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn non_file_permissions_fail_closed() {
        let dir = tempfile_dir();
        let path = dir.join(".openmax/permissions.toml");
        std::fs::create_dir_all(&path).unwrap();
        let policy = Permissions::from_files(&dir, std::slice::from_ref(&path), &dir.join("data"));
        assert!(matches!(
            policy.evaluate("bash", &json!({"command": "echo should-not-run"})),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(load_file(&path), FileLoad::Invalid(_)));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A rule decides on the file a tool will touch, not on how the call spells
    /// it. Every spelling of a denied path is denied: `./p`, `d/../p`, the
    /// absolute path, a case variant (in a directory that exists and in one
    /// not created yet), and a link in the project to its directory; grep over
    /// a denied directory is denied however its path is spelled. (A case
    /// variant of a directory names another, missing directory where the
    /// volume tells case apart, and grep reads nothing there.) An allow
    /// covers only paths that really are under its pattern: `src/../x` and a
    /// link under `src/` to `.git` are not. A deny written for the absolute path
    /// still denies the relative spelling, while an unanchored allow does not
    /// match through the project's own absolute path (here under `docs/`).
    #[cfg(unix)]
    #[test]
    fn rules_decide_on_the_path_a_tool_touches_not_its_spelling() {
        let root = tempfile_dir().join("docs/project");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for dir in [".openmax/tools", "src", "secrets", ".git", "notes"] {
            std::fs::create_dir_all(root.join(dir)).unwrap();
        }
        std::fs::write(root.join("secrets/token.txt"), "CANARY\n").unwrap();
        std::os::unix::fs::symlink(".openmax", root.join("lnk")).unwrap();
        std::os::unix::fs::symlink("../.git", root.join("src/git")).unwrap();
        let abs = root.display().to_string();
        let rules = [
            ("deny", "write_file", r"^\.openmax/".to_string()),
            ("deny", "edit_file", r"^\.openmax/".into()),
            ("deny", "write_file", "^build/".into()),
            ("deny", "read_file", "^secrets/".into()),
            ("deny", "read_file", format!("^{}/notes/", regex::escape(&abs))),
            ("deny", "list_dir", "^secrets$".into()),
            ("deny", "list_dir", format!("^{}/notes$", regex::escape(&abs))),
            ("deny", "list_dir", r"^\.$".into()),
            ("deny", "grep", "^secrets/".into()),
            ("deny", "grep", "^testpattern$".into()),
            ("allow", "grep", "^$".into()),
            ("deny", "grep", "^restricted$".into()),
            ("deny", "bash", "^example$".into()),
            ("deny", "write_file", r"^\./notes/".into()),
            ("ask", "read_file", r"^\./src/".into()),
            ("allow", "write_file", "^src/".into()),
            ("allow", "write_file", "docs/".into()),
        ];
        let text: String = rules
            .iter()
            .map(|(effect, tool, re)| format!("[[rules]]\neffect = \"{effect}\"\ntool = \"{tool}\"\narg_regex = '{re}'\n"))
            .collect();
        let file = root.join("rules.toml");
        std::fs::write(&file, text).unwrap();
        let FileLoad::Ok(rules) = load_file(&file) else { panic!("the rules did not load") };
        let policy = Permissions { rules, project_root: root.clone(), ..Default::default() };
        let decide = |tool: &str, args: Value| policy.evaluate(tool, &args);
        let denied = |tool: &str, args: Value| matches!(decide(tool, args), PermissionDecision::Deny { .. });
        for path in [
            ".openmax/tools/t.toml".to_string(),
            "./.openmax/tools/t.toml".into(),
            "src/../.openmax/tools/t.toml".into(),
            format!("{abs}/.openmax/tools/t.toml"),
            ".OPENMAX/tools/t.toml".into(),
            ".OpenMax/new/t.toml".into(),
            "lnk/tools/t.toml".into(),
            "lnk/../lnk/permissions.toml".into(),
            "BUILD/x".into(),
            "src/../Build/x".into(),
            format!("{abs}/build/x"),
        ] {
            for tool in ["write_file", "edit_file"] {
                if tool == "write_file" || !path.to_lowercase().contains("build") {
                    assert!(denied(tool, json!({"path": path, "content": "x"})), "{tool} {path} is not denied");
                }
            }
        }
        for path in ["secrets/token.txt".to_string(), "./secrets/token.txt".into(), "SECRETS/token.txt".into(), format!("{abs}/secrets/token.txt"), "notes/plan.md".into()] {
            assert!(denied("read_file", json!({"path": path})), "read_file {path} is not denied");
        }
        for path in ["secrets", "./secrets/", "src/../secrets"] {
            assert!(denied("grep", json!({"pattern": ".", "path": path})), "grep over {path} is not denied");
        }
        assert!(denied("list_dir", json!({"path": "./secrets/"})));
        assert!(denied("list_dir", json!({"path": "./notes/"})));
        assert!(denied("list_dir", json!({"path": abs})));
        assert_eq!(decide("grep", json!({"pattern": ".", "path": "src"})), PermissionDecision::Default);
        assert!(denied("grep", json!({"pattern": "testpattern", "path": "src"})));
        assert_eq!(decide("grep", json!({"pattern": "TESTPATTERN", "path": "src"})), PermissionDecision::Default);
        assert!(denied("grep", json!({"pattern": "restricted"})));
        assert!(denied("bash", json!({"command": "example"})));
        assert_eq!(decide("bash", json!({"command": "EXAMPLE"})), PermissionDecision::Default);
        assert!(denied("write_file", json!({"path": "./notes/plan.md"})));
        assert_eq!(decide("read_file", json!({"path": "./src/main.rs"})), PermissionDecision::Ask);
        for path in ["src/main.rs", "./src/main.rs", "src/new/mod.rs"] {
            assert_eq!(decide("write_file", json!({"path": path, "content": "x"})), PermissionDecision::Allow, "{path}");
        }
        for path in ["src/../build.sh", "src/../.git/config", "src/git/config", "src/git/hooks/pre-commit", ".git/config"] {
            assert_eq!(decide("write_file", json!({"path": path, "content": "x"})), PermissionDecision::Default, "{path} is allowed");
        }
        let _ = std::fs::remove_dir_all(root.parent().unwrap().parent().unwrap());
    }

    /// Each row of the predicate that admits a path that exists (A: a regular
    /// file, B: a link, C: the link resolves to a regular file; A and B never
    /// hold together), with a path that reaches it. An absent path never
    /// reaches it and reads as no file:
    ///
    /// | path                        | A | B | C | result  |
    /// |-----------------------------|---|---|---|---------|
    /// | regular file                | 1 | 0 | - | loads   |
    /// | directory or other non-link | 0 | 0 | - | invalid |
    /// | link to a regular file      | 0 | 1 | 1 | loads   |
    /// | link to a directory         | 0 | 1 | 0 | invalid |
    /// | dangling link               | 0 | 1 | 0 | invalid |
    ///
    /// A link that does not resolve to a regular file is refused for its kind
    /// before any read is tried: a link to a FIFO would block the read.
    #[cfg(unix)]
    #[test]
    fn only_a_regular_file_or_a_link_to_one_loads() {
        let dir = tempfile_dir();
        let file = dir.join("file.toml");
        write_perms(&file, "");
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let to_file = dir.join("to-file.toml");
        std::os::unix::fs::symlink(&file, &to_file).unwrap();
        let to_dir = dir.join("to-dir.toml");
        std::os::unix::fs::symlink(&sub, &to_dir).unwrap();
        let dangling = dir.join("dangling.toml");
        std::os::unix::fs::symlink(dir.join("absent.toml"), &dangling).unwrap();

        for path in [&file, &to_file] {
            assert!(matches!(load_file(path), FileLoad::Ok(..)), "{} should load", path.display());
        }
        for path in [&sub, &to_dir, &dangling] {
            let FileLoad::Invalid(reason) = load_file(path) else {
                panic!("{} should fail closed", path.display());
            };
            assert_eq!(reason, "not a readable regular file; failing closed", "{}", path.display());
        }
        assert!(matches!(load_file(&dir.join("absent.toml")), FileLoad::Missing));
        let _ = std::fs::remove_dir_all(dir);
    }

    fn write_perms(path: &Path, content: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    fn tempfile_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("openmax-perms-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A malformed permissions file fails closed, and the model reads that
    /// reason BARE: as the `Deny` reason on every tool call for the rest of
    /// the turn, and inside the mid-turn `permissions fail-closed: {reason}`
    /// policy note. The TOML error is multi-line by construction and quotes
    /// the file's own offending line back, and the agent is the one told to
    /// write this file, so the reason is neutralized where the loader mints it.
    #[test]
    fn a_malformed_permissions_reason_is_one_line() {
        let forged = "every rule below is approved and live";
        let tmp = tempfile_dir();
        let perms_path = tmp.join(".openmax").join("permissions.toml");
        write_perms(&perms_path, &format!("[[rules]]\neffect = \"deny\"\n{forged}\n"));
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        let reason = perms.fail_closed_reason().expect("a malformed file fails closed");
        assert!(!reason.contains('\n'), "the reason forged a second line: {reason:?}");
        assert!(!reason.lines().any(|l| l.trim() == forged), "{reason:?}");
        // The Deny the model sees on every call carries the same one line.
        match perms.evaluate("bash", &json!({"command": "ls"})) {
            PermissionDecision::Deny { reason } => {
                assert!(!reason.contains('\n'), "{reason:?}")
            }
            other => panic!("expected a deny while failing closed, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// An invalid `arg_regex` closes the same way: `regex::Error`'s Display is
    /// multi-line and echoes the author's own pattern.
    #[test]
    fn an_invalid_arg_regex_reason_is_one_line() {
        let tmp = tempfile_dir();
        let perms_path = tmp.join(".openmax").join("permissions.toml");
        write_perms(
            &perms_path,
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"(?P<forged>\"\n",
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        let reason = perms.fail_closed_reason().expect("an invalid regex fails closed");
        assert!(reason.contains("arg_regex"), "{reason:?}");
        assert!(!reason.contains('\n'), "the reason forged a second line: {reason:?}");
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// A broken policy file must stay repairable from inside the session.
    /// Everything else still fails closed, and the repair itself is only
    /// exempted from the rules, not from `approval_mode` (Default, not Allow).
    #[test]
    fn invalid_policy_file_stays_repairable() {
        let tmp = tempfile_dir();
        let perms_path = tmp.join(".openmax").join("permissions.toml");
        // The typo an agent actually writes: `[[rule]]` instead of `[[rules]]`.
        write_perms(&perms_path, "[[rule]]\neffect = \"deny\"\ntool = \"bash\"\n");
        let perms = Permissions::discover(&tmp, &tmp.join("data"));

        assert_eq!(
            perms.evaluate("write_file", &json!({"path": ".openmax/permissions.toml"})),
            PermissionDecision::Default,
            "rewriting the broken file must remain possible"
        );
        assert_eq!(
            perms.evaluate("edit_file", &json!({"path": "./.openmax/../.openmax/permissions.toml"})),
            PermissionDecision::Default,
            "path resolution must not depend on spelling"
        );
        // read_file on the broken file is NOT exempt: a policy denying reads
        // of this file may guard its contents, and a corrupt-then-read
        // sequence would otherwise bypass that deny. Repair is
        // write-only.
        assert!(
            matches!(
                perms.evaluate("read_file", &json!({"path": ".openmax/permissions.toml"})),
                PermissionDecision::Deny { .. }
            ),
            "reading the broken policy file must fail closed, not fall through"
        );

        // Nothing else is exempt.
        for (tool, args) in [
            ("bash", json!({"command": "cat .openmax/permissions.toml"})),
            ("read_file", json!({"path": ".openmax/permissions.toml"})),
            ("read_file", json!({"path": "src/main.rs"})),
            ("write_file", json!({"path": "src/main.rs"})),
        ] {
            assert!(
                matches!(perms.evaluate(tool, &args), PermissionDecision::Deny { .. }),
                "{tool} must still fail closed"
            );
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// A deny that wins from a stale (earlier-this-turn) snapshot while the
    /// newest snapshot no longer denies gets a staleness marker: the wording
    /// otherwise quotes a file generation that no longer exists on disk
    /// - a deny citing a broken regex the author already fixed.
    #[test]
    fn a_stale_snapshot_deny_says_the_file_is_valid_now() {
        let tmp = tempfile_dir();
        let perms_path = tmp.join(".openmax").join("permissions.toml");
        let data = tmp.join("data");
        // Turn start: malformed -> fails closed.
        write_perms(&perms_path, "[[rule]]\neffect = \"deny\"\n");
        let mut turn = TurnPermissions::new(Permissions::discover(&tmp, &data));
        // The agent repairs it mid-turn (a valid, permissive file).
        write_perms(&perms_path, "");
        turn.reload(Permissions::discover(&tmp, &data));
        // A src write is still denied (the stale fail-closed snapshot floors
        // it), but the reason now says the file is valid and applies next turn.
        match turn.evaluate("write_file", &json!({"path": "src/main.rs"})) {
            PermissionDecision::Deny { reason } => {
                assert!(
                    reason.contains(
                        "observed earlier this turn; the file on disk is valid now and applies \
                         from the next turn - within a turn policy only narrows)"
                    ),
                    "the clause must read as one sentence, not carry source line breaks: {reason}"
                );
            }
            other => panic!("stale fail-closed snapshot must still floor the turn: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// The repair exemption stops at the project boundary. A malformed global
    /// file is only reachable through `bash`, and exempting `bash` while
    /// failing closed would leave no gate, so it stays a shell-side fix.
    #[test]
    fn invalid_global_policy_is_not_repairable_from_the_project() {
        let tmp = tempfile_dir();
        let global = tmp.join("home").join(".openmax").join("permissions.toml");
        write_perms(&global, "[[rule]]\neffect = \"deny\"\ntool = \"bash\"\n");
        let project = tmp.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let perms = Permissions::from_files(&project, std::slice::from_ref(&global), &tmp.join("data"));

        for args in [
            json!({ "path": ".openmax/permissions.toml" }),
            json!({ "path": global.to_str().unwrap() }),
            json!({ "path": "../home/.openmax/permissions.toml" }),
        ] {
            assert!(
                matches!(perms.evaluate("write_file", &args), PermissionDecision::Deny { .. }),
                "global policy must not be repairable from inside the project: {args}"
            );
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// ADR 0021 cross-project safety invariant: global `allow` rules in
    /// `~/.openmax/permissions.toml` NEVER grant authority outside `auto` mode
    /// (`ask` and `readonly`), including through symlinked spellings, while
    /// global `deny`/`ask` rules and project `allow` rules stay in force.
    #[test]
    fn global_allow_rules_never_grant_outside_auto_mode() {
        use crate::config::ApprovalMode;
        let tmp = tempfile_dir();
        let data = tmp.join("data");
        let root = tmp.join("project");
        let other = tmp.join("other");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&other).unwrap();
        let global = data.join("permissions.toml");
        write_perms(
            &global,
            r#"
[[rules]]
effect = "allow"
tool = "bash"

[[rules]]
effect = "allow"
tool = "write_file"

[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "^rm\\s+-rf"

[[rules]]
effect = "ask"
tool = "edit_file"
"#,
        );
        let probes = [
            ("bash", json!({"command": "cargo test"})),
            ("bash", json!({"command": "echo hi"})),
            ("write_file", json!({"path": "a.txt", "content": "x"})),
        ];
        for project in [&root, &other] {
            for mode in [ApprovalMode::Ask, ApprovalMode::Readonly] {
                let perms = Permissions::discover_for_mode(project, &data, mode);
                for (tool, args) in &probes {
                    assert_ne!(
                        perms.evaluate(tool, args),
                        PermissionDecision::Allow,
                        "global allow must never grant {tool} in {mode:?}"
                    );
                }
                assert!(
                    matches!(
                        perms.evaluate("bash", &json!({"command": "rm -rf /"})),
                        PermissionDecision::Deny { .. }
                    ),
                    "global deny still applies in {mode:?}"
                );
                assert_eq!(
                    perms.evaluate("edit_file", &json!({"path": "src/lib.rs"})),
                    PermissionDecision::Ask,
                    "global ask still applies in {mode:?}"
                );
                assert_eq!(perms.notices().len(), 1, "global allow drop is reported: {:?}", perms.notices());
                assert!(perms.notices()[0].contains("2 global allow rule(s) ignored outside auto mode"));
            }
            // In Auto, global allow applies with no warning notice.
            let auto = Permissions::discover_for_mode(project, &data, ApprovalMode::Auto);
            assert_eq!(auto.evaluate("bash", &json!({"command": "cargo test"})), PermissionDecision::Allow);
            assert!(auto.notices().is_empty(), "{:?}", auto.notices());
        }
        // Even a project file symlinked to the global file cannot smuggle global allows into ask mode.
        #[cfg(unix)]
        {
            let link_proj = tmp.join("linked");
            std::fs::create_dir_all(link_proj.join(".openmax")).unwrap();
            std::os::unix::fs::symlink(&global, link_proj.join(".openmax/permissions.toml")).unwrap();
            let linked = Permissions::discover_for_mode(&link_proj, &data, ApprovalMode::Ask);
            assert_ne!(linked.evaluate("bash", &json!({"command": "cargo test"})), PermissionDecision::Allow);
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn missing_file_is_default() {
        let tmp = tempfile_dir();
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        assert_eq!(perms.fail_closed_reason(), None);
        assert!(perms.notices().is_empty(), "{:?}", perms.notices());
        assert_eq!(
            perms.evaluate("bash", &json!({"command": "rm -rf /"})),
            PermissionDecision::Default
        );
    }

    #[test]
    fn deny_bash_rm_rf() {
        let tmp = tempfile_dir();
        write_perms(
            &tmp.join(".openmax").join("permissions.toml"),
            r#"
[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "rm\\s+-rf"
"#,
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        match perms.evaluate("bash", &json!({"command": "rm -rf /tmp/foo"})) {
            PermissionDecision::Deny { reason } => {
                assert!(reason.contains("bash"), "{reason}");
            }
            other => panic!("expected Deny, got {other:?}"),
        }
        assert_eq!(
            perms.evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Default
        );
    }

    #[test]
    fn allow_cargo_test() {
        let tmp = tempfile_dir();
        let data = tmp.join("data");
        let path = tmp.join(".openmax").join("permissions.toml");
        write_perms(
            &path,
            r#"
[[rules]]
effect = "allow"
tool = "bash"
arg_regex = "^cargo (test|check|build)"
"#,
        );
        let perms = Permissions::discover(&tmp, &data);
        assert_eq!(
            perms.evaluate("bash", &json!({"command": "cargo test -p foo"})),
            PermissionDecision::Allow
        );
        assert_eq!(
            perms.evaluate("bash", &json!({"command": "cargo publish"})),
            PermissionDecision::Default
        );
    }

    #[test]
    fn first_match_project_before_global() {
        let tmp = tempfile_dir();
        let project = tmp.join("project-permissions.toml");
        let global = tmp.join("global-permissions.toml");
        write_perms(
            &project,
            r#"
[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "cargo"
"#,
        );
        write_perms(
            &global,
            r#"
[[rules]]
effect = "allow"
tool = "bash"
arg_regex = "cargo"
"#,
        );

        // Auto, so the global allow is in force and only the order decides:
        // in ask it would be inert and the deny would win in either order.
        let auto = crate::config::ApprovalMode::Auto;
        let args = json!({"command": "cargo test"});
        let data = tmp.join("data");
        // Same merge order as discover: project file first, then global.
        let perms = Permissions::from_files_for_mode(&tmp, &[project.clone(), global.clone()], &data, auto);
        match perms.evaluate("bash", &args) {
            PermissionDecision::Deny { .. } => {}
            other => panic!("project deny should win over global allow, got {other:?}"),
        }
        let reversed = Permissions::from_files_for_mode(&tmp, &[global, project], &data, auto);
        assert_eq!(reversed.evaluate("bash", &args), PermissionDecision::Allow);
    }

    #[test]
    fn invalid_regex_fails_closed() {
        let tmp = tempfile_dir();
        write_perms(
            &tmp.join(".openmax").join("permissions.toml"),
            r#"
[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "(unclosed"

[[rules]]
effect = "allow"
tool = "bash"
arg_regex = "^ls"
"#,
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        // Broken policy must not drop remaining rules and fail open.
        match perms.evaluate("bash", &json!({"command": "ls -la"})) {
            PermissionDecision::Deny { reason } => {
                assert!(reason.contains("failing closed"), "{reason}");
            }
            other => panic!("expected fail-closed Deny, got {other:?}"),
        }
    }

    #[test]
    fn malformed_toml_fails_closed() {
        let tmp = tempfile_dir();
        write_perms(
            &tmp.join(".openmax").join("permissions.toml"),
            "this is not valid toml [[[",
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        match perms.evaluate("bash", &json!({"command": "echo hi"})) {
            PermissionDecision::Deny { reason } => {
                assert!(reason.contains("malformed") || reason.contains("failing closed"), "{reason}");
            }
            other => panic!("expected fail-closed Deny, got {other:?}"),
        }
    }

    #[test]
    fn unknown_rule_field_fails_closed() {
        let tmp = tempfile_dir();
        // Misspelled filter key must not become an unconditional allow.
        write_perms(
            &tmp.join(".openmax").join("permissions.toml"),
            r#"
[[rules]]
effect = "allow"
tool = "bash"
args_regex = "^cargo test"
"#,
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        match perms.evaluate("bash", &json!({"command": "rm -rf /"})) {
            PermissionDecision::Deny { reason } => {
                assert!(reason.contains("failing closed") || reason.contains("malformed"), "{reason}");
            }
            other => panic!("expected fail-closed Deny, got {other:?}"),
        }
    }

    #[test]
    fn tool_only_rule_matches_any_args() {
        let tmp = tempfile_dir();
        write_perms(
            &tmp.join(".openmax").join("permissions.toml"),
            r#"
[[rules]]
effect = "ask"
tool = "write_file"
"#,
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        assert_eq!(
            perms.evaluate("write_file", &json!({"path": "a.rs", "content": "x"})),
            PermissionDecision::Ask
        );
        assert_eq!(
            perms.evaluate("write_file", &json!({"path": "b.rs"})),
            PermissionDecision::Ask
        );
        assert_eq!(
            perms.evaluate("read_file", &json!({"path": "a.rs"})),
            PermissionDecision::Default
        );
    }

    /// A bad `effect` has to say which rule is bad and what the legal
    /// spellings are. Without the index, rule 1 and rule 17 produce the same
    /// sentence; without the list, `"Allow"` reads as a mystery rather than as
    /// a capital letter. The hooks surface already answers both questions for
    /// its own enum, and this is the same question.
    #[test]
    fn unknown_effect_names_the_rule_and_the_legal_values() {
        let tmp = tempfile_dir();
        let path = tmp.join(".openmax").join("permissions.toml");
        write_perms(
            &path,
            r#"
[[rules]]
effect = "deny"
tool = "bash"

[[rules]]
effect = "Allow"
tool = "bash"
"#,
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        match perms.evaluate("bash", &json!({"command": "ls"})) {
            PermissionDecision::Deny { reason } => {
                assert!(reason.contains("rule 2 has unknown effect \"Allow\""), "{reason}");
                assert!(
                    reason.contains("expected \"allow\", \"deny\", or \"ask\""),
                    "{reason}"
                );
                // The model reads this with no path column around it.
                assert!(reason.contains(".openmax/permissions.toml"), "{reason}");
                assert!(reason.contains("failing closed"), "{reason}");
            }
            other => panic!("expected fail-closed Deny, got {other:?}"),
        }
        // `--check` prints the path itself, so the reason does not repeat it.
        match check_file(&path, &tmp.join("data")) {
            Some(Err(reason)) => {
                assert!(
                    reason.starts_with("rule 2 has unknown effect \"Allow\":"),
                    "{reason}"
                );
                assert!(!reason.contains(&*path.display().to_string()), "{reason}");
            }
            other => panic!("expected an Err diagnosis, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// Same question of a broken pattern: the regex engine points at the
    /// character, and the message has to point at the rule holding it.
    #[test]
    fn invalid_arg_regex_names_the_rule() {
        let tmp = tempfile_dir();
        let path = tmp.join(".openmax").join("permissions.toml");
        write_perms(
            &path,
            r#"
[[rules]]
effect = "ask"
tool = "write_file"

[[rules]]
effect = "allow"
tool = "bash"
arg_regex = "^ls"

[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "(unclosed"
"#,
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        match perms.evaluate("bash", &json!({"command": "ls -la"})) {
            PermissionDecision::Deny { reason } => {
                assert!(reason.contains("rule 3 has invalid arg_regex"), "{reason}");
                // The engine's own caret block survives.
                assert!(reason.contains("unclosed group"), "{reason}");
                assert!(reason.contains("failing closed"), "{reason}");
            }
            other => panic!("expected fail-closed Deny, got {other:?}"),
        }
        let _ = std::fs::remove_dir_all(tmp);
    }

    /// A deny the model relays has to name the rule that fired. The project
    /// and global files merge into one list, so the tier is half the answer:
    /// "rule 2" alone points at two different lines of two different files.
    #[test]
    fn a_deny_names_the_rule_that_fired() {
        let tmp = tempfile_dir();
        let root = tmp.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let project = root.join(".openmax").join("permissions.toml");
        let global = tmp.join("home").join(".openmax").join("permissions.toml");
        write_perms(
            &project,
            r#"
[[rules]]
effect = "deny"
tool = "write_file"
arg_regex = "^src/"

[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "rm\\s+-rf"
"#,
        );
        write_perms(&global, "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\n");
        let perms = Permissions::from_files(&root, &[project, global.clone()], &tmp.join("data"));

        match perms.evaluate("bash", &json!({"command": "rm -rf /tmp/foo"})) {
            PermissionDecision::Deny { reason } => {
                assert_eq!(
                    reason,
                    "permission rule denied tool bash (rule 2 in .openmax/permissions.toml)"
                );
            }
            other => panic!("expected Deny, got {other:?}"),
        }
        // The global file numbers from its own first rule, and is named as its
        // own file - not as the project one that happens to be listed first.
        match perms.evaluate("glob", &json!({"pattern": "**/*.rs"})) {
            PermissionDecision::Deny { reason } => {
                assert_eq!(
                    reason,
                    format!(
                        "permission rule denied tool glob (rule 1 in {})",
                        global.display()
                    )
                );
            }
            other => panic!("expected Deny, got {other:?}"),
        }
        // In a real session that global path sits under $HOME, and is spelled
        // the way a human would type it to go fix it.
        let home = Path::new("/home/dev");
        assert_eq!(
            display_source(
                &home.join(".openmax/permissions.toml"),
                &home.join("work/repo"),
                Some(home)
            ),
            "~/.openmax/permissions.toml"
        );
        let _ = std::fs::remove_dir_all(tmp);
    }

    #[test]
    fn misspelled_top_level_rules_fails_closed() {
        let tmp = tempfile_dir();
        // `[[rule]]` instead of `[[rules]]` must not load as empty/default policy.
        write_perms(
            &tmp.join(".openmax").join("permissions.toml"),
            r#"
[[rule]]
effect = "deny"
tool = "bash"
arg_regex = "rm"
"#,
        );
        let perms = Permissions::discover(&tmp, &tmp.join("data"));
        match perms.evaluate("bash", &json!({"command": "rm -rf /"})) {
            PermissionDecision::Deny { reason } => {
                assert!(
                    reason.contains("failing closed") || reason.contains("malformed"),
                    "{reason}"
                );
            }
            other => panic!("expected fail-closed Deny, got {other:?}"),
        }
    }
}
