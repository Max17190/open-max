use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use crate::config::ApprovalMode;
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionDecision { Default, Allow, Deny { reason: String }, Ask }
fn restrictiveness(d: &PermissionDecision) -> u8 {
    match d { PermissionDecision::Deny { .. } => 3, PermissionDecision::Ask => 2, PermissionDecision::Default => 1, PermissionDecision::Allow => 0 }
}
#[derive(Clone)]
pub struct TurnPermissions { observed: Vec<Permissions> }
impl TurnPermissions {
    pub fn new(turn_start: Permissions) -> Self { Self { observed: vec![turn_start] } }
    pub fn reload(&mut self, current: Permissions) { self.observed.push(current); }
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
    tools: Vec<String>,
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
struct RuleFile {
    effect: String,
    #[serde(default)]
    tool: Option<String>,
    #[serde(default)]
    tools: Option<Vec<String>>,
    #[serde(default)]
    arg_regex: Option<String>,
}
enum FileLoad { Missing, Ok(Vec<Rule>), Invalid(String) }
type PermsKey = (PathBuf, PathBuf, u8, Vec<(PathBuf, Option<[u8; 32]>)>);
static PERMS_CACHE: LazyLock<Mutex<HashMap<PermsKey, Permissions>>> = LazyLock::new(Default::default);
static PERMS_STAMP_CACHE: crate::registry::WatchCache<(PathBuf, PathBuf, u8), Permissions> = crate::registry::WatchCache::new(12);
#[cfg(test)]
thread_local! { static STAT_CACHE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
fn read_perm_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("unreadable ({e}); failing closed")),
    };
    if !(m.is_file() || (m.is_symlink() && path.is_file())) { return Err("not a readable regular file; failing closed".into()); }
    std::fs::read(path).map(Some).map_err(|e| format!("unreadable ({e}); failing closed"))
}
fn active_perm_in(dir: &Path) -> PathBuf {
    let (t, j) = (dir.join("permissions.toml"), dir.join("permissions.json"));
    let nf = |p: &Path| matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if nf(&t) && !nf(&j) { j } else { t }
}
impl Permissions {
    pub fn discover(project_root: &Path, data_dir: &Path) -> Self { Self::discover_for_mode(project_root, data_dir, ApprovalMode::Ask) }
    pub fn discover_for_mode(root: &Path, data: &Path, mode: ApprovalMode) -> Self {
        let skey = (root.to_path_buf(), data.to_path_buf(), mode as u8);
        if let Some(hit) = PERMS_STAMP_CACHE.get(&skey) {
            #[cfg(test)]
            STAT_CACHE_HITS.with(|c| c.set(c.get() + 1));
            return hit;
        }
        let mut guard = crate::registry::WatchGuard::new();
        for p in [root.join(".openmax/permissions.toml"), root.join(".openmax/permissions.json"), data.join("permissions.toml"), data.join("permissions.json")] {
            guard.watch_file(&p);
        }
        let paths = permission_files(data, root);
        let (mut raw, mut hashes) = (Vec::new(), Vec::new());
        for path in &paths {
            let bytes = match read_perm_bytes(path) { Ok(b) => b, Err(r) => return Self::fail_closed(root, path, &r) };
            hashes.push((path.clone(), bytes.as_deref().map(crate::tools::sha256_bytes)));
            raw.push(bytes);
        }
        let key = (root.to_path_buf(), data.to_path_buf(), mode as u8, hashes);
        if let Some(p) = PERMS_CACHE.lock().ok().and_then(|m| m.get(&key).cloned()) {
            #[cfg(test)]
            STAT_CACHE_HITS.with(|c| c.set(c.get() + 1));
            PERMS_STAMP_CACHE.insert(skey, guard, p.clone());
            return p;
        }
        let (mut rules, mut notices) = (Vec::new(), Vec::new());
        for (path, bytes) in paths.iter().zip(raw) {
            let Some(bytes) = bytes else { continue };
            let mut loaded = match load_bytes(path, &bytes) { Ok(r) => r, Err(r) => return Self::fail_closed(root, path, &r) };
            if mode != ApprovalMode::Auto { notices.extend(drop_global_allows(&mut loaded, path, data).map(|x| x.0)); }
            rules.append(&mut loaded);
        }
        let perms = Self { rules, project_root: root.to_path_buf(), notices, ..Self::default() };
        if let Ok(mut m) = PERMS_CACHE.lock() {
            if m.len() >= 64 && !m.contains_key(&key) { m.clear(); }
            m.insert(key, perms.clone());
        }
        PERMS_STAMP_CACHE.insert(skey, guard, perms.clone());
        perms
    }
    fn fail_closed(root: &Path, path: &Path, reason: &str) -> Self {
        let r = crate::text::one_line(reason);
        Self {
            fail_closed_reason: Some(format!("permissions file {}: {r}", display_source(path, root, home_dir().as_deref()))),
            invalid_path: Some(path.to_path_buf()),
            project_root: root.to_path_buf(),
            ..Self::default()
        }
    }
    #[cfg(test)]
    fn from_files(project_root: &Path, paths: &[PathBuf], data_dir: &Path) -> Self {
        Self::from_files_for_mode(project_root, paths, data_dir, ApprovalMode::Ask)
    }
    #[cfg(test)]
    fn from_files_for_mode(root: &Path, paths: &[PathBuf], data: &Path, mode: ApprovalMode) -> Self {
        let (mut rules, mut notices) = (Vec::new(), Vec::new());
        for path in paths {
            match load_file(path) {
                FileLoad::Missing => {}
                FileLoad::Ok(mut loaded) => {
                    if mode != ApprovalMode::Auto {
                        if let Some((notice, _)) = drop_global_allows(&mut loaded, path, data) { notices.push(notice); }
                    }
                    rules.append(&mut loaded);
                }
                FileLoad::Invalid(reason) => return Self::fail_closed(root, path, &reason),
            }
        }
        Self { rules, project_root: root.to_path_buf(), notices, ..Self::default() }
    }
    pub fn notices(&self) -> &[String] { &self.notices }
    pub fn fail_closed_reason(&self) -> Option<&str> { self.fail_closed_reason.as_deref() }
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
        let deny_of = |r: &Rule, via: &str| PermissionDecision::Deny {
            reason: format!("permission rule denied tool {tool}{via} (rule {} in {})", r.index, display_source(&r.source, &self.project_root, home_dir().as_deref())),
        };
        let (mut haystacks, mut bash_deny) = (None, None);
        for rule in &self.rules {
            if tool == "py" && bash_deny.is_none() && rule.effect == Effect::Deny && rule.arg_regex.is_none() && rule.tools.iter().any(|t| t == "bash") {
                bash_deny = Some(rule);
            }
            if !rule.tools.iter().any(|t| t == "*" || t == tool) { continue; }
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
            if let Some(bd) = bash_deny.filter(|_| !(rule.effect == Effect::Deny || (rule.effect == Effect::Allow && rule.tools.iter().any(|t| t == "py")))) {
                return deny_of(bd, " via bash deny");
            }
            return match rule.effect {
                Effect::Allow => PermissionDecision::Allow,
                Effect::Ask => PermissionDecision::Ask,
                Effect::Deny => deny_of(rule, ""),
            };
        }
        bash_deny.map_or(PermissionDecision::Default, |bd| deny_of(bd, " via bash deny"))
    }
}
fn is_global_permissions(path: &Path, data_dir: &Path) -> bool {
    [data_dir.join("permissions.toml"), data_dir.join("permissions.json")].iter().any(|global| {
        path == global || matches!((path.canonicalize(), global.canonicalize()), (Ok(a), Ok(b)) if a == b)
    })
}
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
pub(crate) type CheckResult = Result<(Vec<Vec<String>>, IgnoredGlobalAllows), String>;
#[cfg(test)]
pub(crate) fn check_file(path: &Path, data_dir: &Path) -> Option<CheckResult> {
    check_file_for_mode(path, data_dir, ApprovalMode::Ask)
}
pub(crate) fn check_file_for_mode(path: &Path, data_dir: &Path, mode: ApprovalMode) -> Option<CheckResult> {
    match load_file(path) {
        FileLoad::Missing => None,
        FileLoad::Ok(mut rules) => {
            let tools = rules.iter().map(|r| r.tools.clone()).collect();
            let ignored = (mode != ApprovalMode::Auto).then(|| drop_global_allows(&mut rules, path, data_dir)).flatten();
            Some(Ok((tools, ignored)))
        }
        FileLoad::Invalid(reason) => Some(Err(reason)),
    }
}
pub(crate) fn permission_files(data_dir: &Path, project_root: &Path) -> Vec<PathBuf> {
    vec![active_perm_in(&project_root.join(".openmax")), active_perm_in(data_dir)]
}
fn invalid(reason: String) -> Result<Vec<Rule>, String> { Err(crate::text::one_line(&reason)) }
fn load_file(path: &Path) -> FileLoad {
    match read_perm_bytes(path) {
        Ok(None) => FileLoad::Missing,
        Ok(Some(bytes)) => match load_bytes(path, &bytes) { Ok(r) => FileLoad::Ok(r), Err(e) => FileLoad::Invalid(e) },
        Err(reason) => FileLoad::Invalid(crate::text::one_line(&reason)),
    }
}
fn load_bytes(path: &Path, bytes: &[u8]) -> Result<Vec<Rule>, String> {
    let text = std::str::from_utf8(bytes).map_err(|e| crate::text::one_line(&format!("unreadable ({e}); failing closed")))?;
    if text.trim().is_empty() { return Ok(Vec::new()); }
    let file: PermissionsFile = if path.extension().is_some_and(|e| e == "json") {
        serde_json::from_str(text).map_err(|e| crate::spec::manifest_json_error(&e, "permissions"))
    } else {
        toml::from_str(text).map_err(|e| crate::spec::manifest_toml_error(&e, "permissions"))
    }.map_err(|e| crate::text::one_line(&format!("is malformed ({e}); failing closed")))?;
    let mut rules = Vec::with_capacity(file.rules.len());
    for (i, raw) in file.rules.into_iter().enumerate() {
        let idx = i + 1;
        let tools = match (raw.tool, raw.tools) {
            (Some(_), Some(_)) => return invalid(format!("rule {idx} specifies both tool and tools; failing closed")),
            (None, None) => return invalid(format!("rule {idx} is missing tool or tools; failing closed")),
            (Some(t), None) => { let t = t.trim().to_string(); if t.is_empty() { continue; } vec![t] }
            (None, Some(ts)) => {
                let l: Vec<_> = ts.into_iter().map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect();
                if l.is_empty() { return invalid(format!("rule {idx} has an empty tools list; failing closed")); }
                l
            }
        };
        let effect = match raw.effect.trim() {
            "allow" => Effect::Allow, "deny" => Effect::Deny, "ask" => Effect::Ask,
            o => return invalid(format!("rule {idx} has unknown effect {o:?}: expected \"allow\", \"deny\", or \"ask\"; failing closed")),
        };
        let (arg_regex, deny_path_regex) = match raw.arg_regex.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => (None, None),
            Some(pat) => Regex::new(pat).and_then(|re| {
                let dp = effect == Effect::Deny && tools.iter().any(|t| matches!(t.as_str(), "*" | "read_file" | "write_file" | "edit_file" | "list_dir" | "grep" | "glob"));
                Ok((Some(re), dp.then(|| regex::RegexBuilder::new(pat).case_insensitive(true).build()).transpose()?))
            }).map_err(|e| crate::text::one_line(&format!("rule {idx} has invalid arg_regex ({e}); failing closed")))?,
        };
        rules.push(Rule { effect, tools, arg_regex, deny_path_regex, index: idx, source: path.to_path_buf() });
    }
    Ok(rules)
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
        (Ok(abs), Ok(r)) if abs.starts_with(&r) => {
            let rel = abs.strip_prefix(&r).unwrap_or(&abs);
            let rel = if rel.as_os_str().is_empty() { Path::new(".") } else { rel }.display();
            let mut out = vec![RuleArgument::RelativePath(rel.to_string()), RuleArgument::AbsolutePath(abs.display().to_string()), RuleArgument::OriginalPath(path)];
            if abs.is_dir() {
                out.extend([RuleArgument::RelativePath(format!("{rel}/")), RuleArgument::AbsolutePath(format!("{}/", abs.display().to_string().trim_end_matches('/')))]);
            }
            out
        }
        _ => vec![RuleArgument::Text(path)],
    };
    match tool {
        "bash" => vec![RuleArgument::Text(arg("command"))],
        "py" => vec![RuleArgument::Text(arg("code"))],
        "write_file" | "edit_file" | "read_file" | "list_dir" => resolved(arg("path")),
        "grep" | "glob" => {
            let (mut out, pat) = (resolved(arg("path")), arg("pattern"));
            if tool == "glob" {
                let n = crate::tools::normalize_pattern(&pat);
                if !n.is_empty() { out.push(RuleArgument::RelativePath(n.into())); }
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

    struct TempDir(PathBuf);
    impl TempDir {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("omx-perms-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf { self.0.join(p) }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn write_perms(path: &Path, content: &str) {
        if let Some(p) = path.parent() { std::fs::create_dir_all(p).unwrap(); }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn global_allow_rules_never_grant_outside_auto_mode() {
        let tmp = TempDir::new();
        let (data, root) = (tmp.join("data"), tmp.join("project"));
        std::fs::create_dir_all(&root).unwrap();
        let global = data.join("permissions.toml");
        write_perms(&global, concat!(
            "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"^rm\\\\s+-rf\"\n",
            "[[rules]]\neffect = \"ask\"\ntool = \"edit_file\"\n",
        ));
        for mode in [ApprovalMode::Ask, ApprovalMode::Readonly] {
            let perms = Permissions::discover_for_mode(&root, &data, mode);
            assert_ne!(perms.evaluate("bash", &json!({"command": "cargo test"})), PermissionDecision::Allow);
            assert!(matches!(perms.evaluate("bash", &json!({"command": "rm -rf /"})), PermissionDecision::Deny { .. }));
            assert_eq!(perms.evaluate("edit_file", &json!({"path": "src/lib.rs"})), PermissionDecision::Ask);
            assert_eq!(perms.notices().len(), 1);
        }
        let auto = Permissions::discover_for_mode(&root, &data, ApprovalMode::Auto);
        assert_eq!(auto.evaluate("bash", &json!({"command": "cargo test"})), PermissionDecision::Allow);
        assert!(auto.notices().is_empty());
        #[cfg(unix)]
        {
            let link_proj = tmp.join("linked");
            std::fs::create_dir_all(link_proj.join(".openmax")).unwrap();
            std::os::unix::fs::symlink(&global, link_proj.join(".openmax/permissions.toml")).unwrap();
            assert_ne!(Permissions::discover_for_mode(&link_proj, &data, ApprovalMode::Ask).evaluate("bash", &json!({"command": "cargo test"})), PermissionDecision::Allow);
        }
    }

    #[cfg(unix)]
    #[test]
    fn rules_decide_on_the_path_a_tool_touches_not_its_spelling() {
        let base = TempDir::new();
        let root = base.join("docs/project");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for d in [".openmax/tools", "src", "secrets", ".git", "notes"] { std::fs::create_dir_all(root.join(d)).unwrap(); }
        std::fs::write(root.join("secrets/token.txt"), "CANARY\n").unwrap();
        std::os::unix::fs::symlink(".openmax", root.join("lnk")).unwrap();
        std::os::unix::fs::symlink("../.git", root.join("src/git")).unwrap();
        let abs = root.display().to_string();
        let rules = [
            ("deny", "write_file", r"^\.openmax/".to_string()), ("deny", "write_file", "^build/".into()),
            ("deny", "read_file", "^secrets/".into()), ("deny", "read_file", format!("^{}/notes/", regex::escape(&abs))),
            ("deny", "list_dir", "^secrets$".into()), ("deny", "grep", "^secrets/".into()),
            ("deny", "glob", "secrets".into()), ("deny", "bash", "^example$".into()), ("allow", "write_file", "^src/".into()),
        ];
        let text: String = rules.iter().map(|(e, t, r)| format!("[[rules]]\neffect = \"{e}\"\ntool = \"{t}\"\narg_regex = '{r}'\n")).collect();
        let file = root.join("rules.toml");
        std::fs::write(&file, text).unwrap();
        let FileLoad::Ok(rules) = load_file(&file) else { panic!() };
        let pol = Permissions { rules, project_root: root.clone(), ..Default::default() };
        let denied = |t: &str, a: Value| matches!(pol.evaluate(t, &a), PermissionDecision::Deny { .. });

        for p in [".openmax/tools/t.toml", "./.openmax/tools/t.toml", "src/../.openmax/tools/t.toml", ".OPENMAX/tools/t.toml", "lnk/tools/t.toml", "BUILD/x", &format!("{abs}/.openmax/tools/t.toml")] {
            assert!(denied("write_file", json!({"path": p, "content": "x"})), "{p}");
        }
        for p in ["secrets/token.txt", "SECRETS/token.txt", &format!("{abs}/secrets/token.txt"), "notes/plan.md"] {
            assert!(denied("read_file", json!({"path": p})), "{p}");
        }
        assert!(denied("glob", json!({"pattern": "**/*", "path": "src/../secrets"})) && denied("grep", json!({"pattern": ".", "path": "./secrets/"})));
        assert!(denied("list_dir", json!({"path": "./secrets/"})) && denied("bash", json!({"command": "example"})));
        assert_eq!(pol.evaluate("bash", &json!({"command": "EXAMPLE"})), PermissionDecision::Default);
        assert_eq!(pol.evaluate("write_file", &json!({"path": "./src/main.rs"})), PermissionDecision::Allow);
        assert_eq!(pol.evaluate("write_file", &json!({"path": "src/git/config"})), PermissionDecision::Default);
    }

    #[test]
    fn fail_closed_file_kinds_repair_carve_out_and_precedence() {
        let tmp = TempDir::new();
        let data = tmp.join("data");
        #[cfg(unix)]
        {
            let (file, sub) = (tmp.join("file.toml"), tmp.join("sub"));
            write_perms(&file, "");
            std::fs::create_dir_all(&sub).unwrap();
            std::os::unix::fs::symlink(tmp.join("absent.toml"), tmp.join("da.toml")).unwrap();
            assert!(matches!(load_file(&file), FileLoad::Ok(..)) && matches!(load_file(&tmp.join("absent.toml")), FileLoad::Missing));
            assert!(matches!(load_file(&sub), FileLoad::Invalid(_)) && matches!(load_file(&tmp.join("da.toml")), FileLoad::Invalid(_)));
        }

        let ppath = tmp.join(".openmax/permissions.toml");
        for body in [
            "[[rules]]\neffect = \"deny\"\nforged second line\n",
            "[[rule]]\neffect = \"deny\"\ntool = \"bash\"\n",
            "[[rules]]\neffect = \"Allow\"\ntool = \"bash\"\n",
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"(?P<forged>\"\n",
        ] {
            write_perms(&ppath, body);
            let perms = Permissions::discover(tmp.path(), &data);
            assert!(!perms.fail_closed_reason().unwrap().contains('\n'));
            assert!(matches!(perms.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { ref reason } if !reason.contains('\n')));
        }

        // Repair carve-out allows write/edit on project permissions.toml only; stale TurnPermissions keeps flooring.
        let perms = Permissions::discover(tmp.path(), &data);
        assert_eq!(perms.evaluate("write_file", &json!({"path": ".openmax/permissions.toml"})), PermissionDecision::Default);
        assert_eq!(perms.evaluate("edit_file", &json!({"path": "./.openmax/../.openmax/permissions.toml"})), PermissionDecision::Default);
        assert!(matches!(perms.evaluate("read_file", &json!({"path": ".openmax/permissions.toml"})), PermissionDecision::Deny { .. }));
        assert!(matches!(perms.evaluate("write_file", &json!({"path": "src/main.rs"})), PermissionDecision::Deny { .. }));
        let mut turn = TurnPermissions::new(perms);
        write_perms(&ppath, "");
        turn.reload(Permissions::discover(tmp.path(), &data));
        assert!(matches!(turn.evaluate("write_file", &json!({"path": "src/main.rs"})), PermissionDecision::Deny { ref reason } if reason.contains("next turn")));

        // Broken global policy is not repairable from inside project; project rules precede global.
        let (global, proj) = (tmp.join("home/.openmax/permissions.toml"), tmp.join("proj"));
        std::fs::create_dir_all(&proj).unwrap();
        write_perms(&global, "[[rule]]\neffect = \"deny\"\n");
        let gp = Permissions::from_files(&proj, std::slice::from_ref(&global), &data);
        assert!(matches!(gp.evaluate("write_file", &json!({"path": global.to_str().unwrap()})), PermissionDecision::Deny { .. }));

        let pp = proj.join(".openmax/permissions.toml");
        write_perms(&pp, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm\\\\s+-rf\"\n");
        write_perms(&global, "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_regex = \"rm\"\n");
        let merged = Permissions::from_files_for_mode(&proj, &[pp, global], &data, ApprovalMode::Auto);
        assert!(matches!(merged.evaluate("bash", &json!({"command": "rm -rf /tmp"})), PermissionDecision::Deny { .. }));
        assert!(check_file(&ppath, &data).unwrap().is_ok());
    }

    #[test]
    fn apex_v10_permissions_tools_list_wildcard_and_stat_cache() {
        let tmp = TempDir::new();
        let data = tmp.join("data");
        let ppath = tmp.join(".openmax/permissions.toml");

        // 1. tools = [...] list and "*" wildcard work alongside singular tool = "...".
        write_perms(&ppath, "\
[[rules]]
effect = \"deny\"
tools = [\"read_file\", \"write_file\"]
arg_regex = \"secret\"

[[rules]]
effect = \"allow\"
tool = \"*\"
");
        let p1 = Permissions::discover(tmp.path(), &data);
        assert!(p1.fail_closed_reason().is_none());
        assert!(matches!(p1.evaluate("read_file", &json!({"path": "secret.env"})), PermissionDecision::Deny { .. }));
        assert!(matches!(p1.evaluate("write_file", &json!({"path": "SECRET.env"})), PermissionDecision::Deny { .. }));
        assert_eq!(p1.evaluate("edit_file", &json!({"path": "ok.rs"})), PermissionDecision::Allow);
        assert_eq!(p1.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Allow);

        // 2. Stat-cache hits on unchanged files, invalidates on edit/delete, and never caches fail-closed!
        let hits = || STAT_CACHE_HITS.with(|c| c.get());
        let hits_before = hits();
        let p2 = Permissions::discover(tmp.path(), &data);
        assert_eq!(hits(), hits_before + 1, "expected stat cache hit");
        assert_eq!(p2.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Allow);

        // Modifying permissions.toml invalidates cache immediately (different len/mtime).
        write_perms(&ppath, "[[rules]]\neffect = \"ask\"\ntools = [\"*\"]\n");
        let p3 = Permissions::discover(tmp.path(), &data);
        assert_eq!(p3.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Ask);

        // Fail-closed on both tool & tools, neither, or empty tools = [], and never cached.
        for bad in [
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\ntools = [\"bash\"]\n",
            "[[rules]]\neffect = \"deny\"\n",
            "[[rules]]\neffect = \"deny\"\ntools = []\n",
        ] {
            write_perms(&ppath, bad);
            let h0 = hits();
            let pf1 = Permissions::discover(tmp.path(), &data);
            let pf2 = Permissions::discover(tmp.path(), &data);
            assert!(pf1.fail_closed_reason().is_some() && pf2.fail_closed_reason().is_some(), "bad={bad}");
            assert_eq!(hits(), h0, "fail-closed must not cache");
        }

        // Removing permissions.toml invalidates cache back to Default.
        std::fs::remove_file(&ppath).unwrap();
        let p_clean = Permissions::discover(tmp.path(), &data);
        assert_eq!(p_clean.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Default);

        // Critical #1a: same-millisecond, exact same-byte-length in-place overwrite ("allow" -> "deny" ).
        let allow_rule = "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n";
        let deny_rule  = "[[rules]]\neffect = \"deny \"\ntool = \"bash\"\n";
        assert_eq!(allow_rule.len(), deny_rule.len());
        write_perms(&ppath, allow_rule);
        assert_eq!(Permissions::discover(tmp.path(), &data).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Allow);
        // Overwrite in place without changing length or waiting for mtime tick.
        write_perms(&ppath, deny_rule);
        assert!(matches!(Permissions::discover(tmp.path(), &data).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { .. }));

        // Critical #1b: chmod 000 on cached permissions.toml immediately fails closed (unless running as root).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write_perms(&ppath, allow_rule);
            assert_eq!(Permissions::discover(tmp.path(), &data).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Allow);
            std::fs::set_permissions(&ppath, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable = std::fs::read(&ppath).is_err();
            let p_locked = Permissions::discover(tmp.path(), &data);
            std::fs::set_permissions(&ppath, std::fs::Permissions::from_mode(0o644)).unwrap();
            if unreadable {
                assert!(p_locked.fail_closed_reason().is_some(), "chmod 000 must immediately fail closed");
                assert!(matches!(p_locked.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { .. }));
            }
        }
    }

    #[test]
    fn apex_v14b_py_arg_regex_and_blanket_bash_deny_inheritance() {
        let tmp = TempDir::new();
        let data = tmp.join("data");
        std::fs::create_dir_all(tmp.join(".openmax")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let ppath = tmp.join(".openmax/permissions.toml");

        // 1. py arg_regex matches code.
        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"py\"\narg_regex = \"subprocess\"\n").unwrap();
        let p = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert!(matches!(p.evaluate("py", &json!({"code": "import subprocess"})), PermissionDecision::Deny { .. }));
        assert_eq!(p.evaluate("py", &json!({"code": "1 + 1"})), PermissionDecision::Default);

        // 2. Blanket un-scoped `deny bash` blocks `py`, even when followed by `allow *` or `ask py`.
        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"allow\"\ntool = \"*\"\n").unwrap();
        let p2 = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert!(matches!(p2.evaluate("py", &json!({"code": "1 + 1"})), PermissionDecision::Deny { .. }));

        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"ask\"\ntool = \"py\"\n").unwrap();
        let p2b = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert!(matches!(p2b.evaluate("py", &json!({"code": "1 + 1"})), PermissionDecision::Deny { .. }));

        // 3. Explicit `allow py` overrides blanket `deny bash`.
        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"allow\"\ntool = \"py\"\n").unwrap();
        let p3 = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert_eq!(p3.evaluate("py", &json!({"code": "1 + 1"})), PermissionDecision::Allow);

        // 4. Scoped `deny bash arg_regex` does NOT block `py`.
        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm -rf\"\n").unwrap();
        let p4 = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert_eq!(p4.evaluate("py", &json!({"code": "1 + 1"})), PermissionDecision::Default);
    }
}
