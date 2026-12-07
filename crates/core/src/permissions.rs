use crate::config::ApprovalMode;
use crate::registry::{WatchCache, WatchGuard};
use crate::text::one_line;
use crate::util::sha256_bytes;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    Default,
    Allow,
    Deny { reason: String },
    Ask,
}
#[derive(Clone)]
pub struct TurnPermissions {
    observed: Vec<Permissions>,
}
impl TurnPermissions {
    pub fn new(turn_start: Permissions) -> Self {
        Self {
            observed: vec![turn_start],
        }
    }
    pub fn reload(&mut self, current: Permissions) {
        self.observed.push(current);
    }
    pub fn evaluate(&self, tool: &str, args: &Value) -> PermissionDecision {
        use PermissionDecision::*;
        let rank = |d: &PermissionDecision| match d {
            Deny { .. } => 3u8,
            Ask => 2,
            Default => 1,
            Allow => 0,
        };
        let (win, mut dec) = self
            .observed
            .iter()
            .enumerate()
            .map(|(i, s)| (i, s.evaluate(tool, args)))
            .max_by_key(|(i, d)| (rank(d), *i))
            .unwrap();
        let last = self.observed.len() - 1;
        if let Deny { reason } = &mut dec {
            if win < last && !matches!(self.observed[last].evaluate(tool, args), Deny { .. }) {
                reason.push_str(" (this denies from a permissions snapshot observed earlier this turn; the file on disk is valid now and applies from the next turn - within a turn policy only narrows)");
            }
        }
        dec
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    Allow,
    Deny,
    Ask,
}
#[derive(Clone, Debug)]
struct Rule {
    effect: Effect,
    tools: Vec<String>,
    arg_regex: Option<Regex>,
    deny_path_regex: Option<Regex>,
    blanket_bash: bool,
    tier: u8,
    index: usize,
    source: PathBuf,
}
#[derive(Clone, Debug, Default)]
pub struct Permissions {
    rules: Vec<Rule>,
    fail_closed_reason: Option<String>,
    invalid_path: Option<PathBuf>,
    project_root: PathBuf,
    root_canon: Option<PathBuf>,
    notices: Vec<String>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PermissionsFile {
    #[serde(default)]
    rules: Vec<RuleFile>,
}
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
#[cfg(test)]
enum FileLoad {
    Missing,
    Ok(Vec<Rule>),
    Invalid(String),
}
type PermsKey = (PathBuf, PathBuf, u8, Vec<(PathBuf, Option<[u8; 32]>)>);
static PERMS_CACHE: LazyLock<Mutex<HashMap<PermsKey, Permissions>>> =
    LazyLock::new(Default::default);
static PERMS_STAMP_CACHE: WatchCache<(PathBuf, PathBuf, u8), Permissions> = WatchCache::new(12);
#[cfg(test)]
thread_local! { static STAT_CACHE_HITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }

fn read_perm_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    let m = match std::fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("unreadable ({e}); failing closed")),
    };
    let ok = m.is_file() || (m.is_symlink() && path.is_file());
    if !ok {
        return Err("not a readable regular file; failing closed".into());
    }
    std::fs::read(path)
        .map(Some)
        .map_err(|e| format!("unreadable ({e}); failing closed"))
}
fn active_perm_in(dir: &Path) -> PathBuf {
    let (t, j) = (dir.join("permissions.toml"), dir.join("permissions.json"));
    let nf = |p: &Path| matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if nf(&t) && !nf(&j) {
        j
    } else {
        t
    }
}
impl Permissions {
    pub fn discover(project_root: &Path, data_dir: &Path) -> Self {
        Self::discover_for_mode(project_root, data_dir, ApprovalMode::Ask)
    }
    pub fn discover_for_mode(root: &Path, data: &Path, mode: ApprovalMode) -> Self {
        let skey = (root.to_path_buf(), data.to_path_buf(), mode as u8);
        if let Some(hit) = PERMS_STAMP_CACHE.get(&skey) {
            #[cfg(test)]
            STAT_CACHE_HITS.with(|c| c.set(c.get() + 1));
            return hit;
        }
        let mut guard = WatchGuard::new();
        for d in [root.join(".openmax"), data.to_path_buf()] {
            guard.watch_file(&d.join("permissions.toml"));
            guard.watch_file(&d.join("permissions.json"));
        }
        let paths = permission_files(data, root);
        let (mut raw, mut hashes, mut read_err) =
            (Vec::with_capacity(2), Vec::with_capacity(2), false);
        for path in &paths {
            let res = read_perm_bytes(path);
            if let Ok(b) = &res {
                hashes.push((path.clone(), b.as_deref().map(sha256_bytes)));
            } else {
                read_err = true;
            }
            raw.push(res);
        }
        let key = (!read_err).then(|| (root.to_path_buf(), data.to_path_buf(), mode as u8, hashes));
        if let Some(k) = &key {
            if let Some(p) = PERMS_CACHE.lock().ok().and_then(|m| m.get(k).cloned()) {
                #[cfg(test)]
                STAT_CACHE_HITS.with(|c| c.set(c.get() + 1));
                PERMS_STAMP_CACHE.insert(skey, guard, p.clone());
                return p;
            }
        }
        let (mut rules, mut notices, mut invalid) = (Vec::new(), Vec::new(), None);
        for (tier_i, (path, res)) in paths.iter().zip(raw).enumerate() {
            let loaded = match res {
                Ok(None) => continue,
                Ok(Some(bytes)) => load_bytes(path, &bytes),
                Err(r) => Err(r),
            };
            let mut loaded = match loaded {
                Ok(r) => r,
                Err(r) => {
                    invalid = Some((
                        path.clone(),
                        r,
                        tier_i == 0 && !is_global_permissions(path, data),
                    ));
                    continue;
                }
            };
            loaded
                .iter_mut()
                .for_each(|r| r.tier = tier_i.min(255) as u8);
            if mode != ApprovalMode::Auto {
                notices.extend(drop_global_allows(&mut loaded, path, data).map(|x| x.0));
            }
            rules.append(&mut loaded);
        }
        if let Some((path, reason, repairable)) = invalid {
            return Self::fail_closed(root, &path, &reason, repairable, rules, notices);
        }
        let perms = Self {
            rules,
            project_root: root.to_path_buf(),
            root_canon: root.canonicalize().ok(),
            notices,
            ..Self::default()
        };
        if let Some(key) = key {
            if let Ok(mut m) = PERMS_CACHE.lock() {
                if m.len() >= 64 && !m.contains_key(&key) {
                    m.clear();
                }
                m.insert(key, perms.clone());
            }
            PERMS_STAMP_CACHE.insert(skey, guard, perms.clone());
        }
        perms
    }
    fn fail_closed(
        root: &Path,
        path: &Path,
        reason: &str,
        repairable: bool,
        rules: Vec<Rule>,
        notices: Vec<String>,
    ) -> Self {
        let src = display_source(path, root, home_dir().as_deref());
        let fc = Some(format!("permissions file {src}: {}", one_line(reason)));
        Self {
            rules: if repairable { rules } else { Vec::new() },
            fail_closed_reason: fc,
            invalid_path: repairable.then(|| path.to_path_buf()),
            project_root: root.to_path_buf(),
            root_canon: root.canonicalize().ok(),
            notices,
        }
    }
    #[cfg(test)]
    fn from_files(project_root: &Path, paths: &[PathBuf], data_dir: &Path) -> Self {
        Self::from_files_for_mode(project_root, paths, data_dir, ApprovalMode::Ask)
    }
    #[cfg(test)]
    fn from_files_for_mode(
        root: &Path,
        paths: &[PathBuf],
        data: &Path,
        mode: ApprovalMode,
    ) -> Self {
        let (mut rules, mut notices, mut invalid) = (Vec::new(), Vec::new(), None);
        for (tier_i, path) in paths.iter().enumerate() {
            match load_file(path) {
                FileLoad::Missing => {}
                FileLoad::Ok(mut loaded) => {
                    let tier = tier_i.min(u8::MAX as usize) as u8;
                    for r in &mut loaded {
                        r.tier = tier;
                    }
                    if mode != ApprovalMode::Auto {
                        if let Some((notice, _)) = drop_global_allows(&mut loaded, path, data) {
                            notices.push(notice);
                        }
                    }
                    rules.append(&mut loaded);
                }
                FileLoad::Invalid(reason) => {
                    invalid = Some((
                        path.clone(),
                        reason,
                        tier_i == 0 && !is_global_permissions(path, data),
                    ));
                }
            }
        }
        if let Some((path, reason, repairable)) = invalid {
            return Self::fail_closed(root, &path, &reason, repairable, rules, notices);
        }
        Self {
            rules,
            project_root: root.to_path_buf(),
            root_canon: root.canonicalize().ok(),
            notices,
            ..Self::default()
        }
    }
    pub fn notices(&self) -> &[String] {
        &self.notices
    }
    pub fn fail_closed_reason(&self) -> Option<&str> {
        self.fail_closed_reason.as_deref()
    }
    fn root_canon(&self) -> Option<Cow<'_, Path>> {
        let f = || self.project_root.canonicalize().ok().map(Cow::Owned);
        self.root_canon.as_deref().map(Cow::Borrowed).or_else(f)
    }
    fn repairs_invalid_policy(&self, tool: &str, args: &Value) -> bool {
        let (Some(inv), Some(raw)) = (&self.invalid_path, args["path"].as_str()) else {
            return false;
        };
        let ok = (
            self.project_root.join(raw).canonicalize(),
            inv.canonicalize(),
            self.root_canon(),
        );
        matches!(tool, "write_file" | "edit_file")
            && matches!(ok, (Ok(c), Ok(i), Some(r)) if c == i && c.starts_with(&*r))
    }
    pub fn evaluate(&self, tool: &str, args: &Value) -> PermissionDecision {
        use PermissionDecision::*;
        if let Some(reason) = &self.fail_closed_reason {
            if !self.repairs_invalid_policy(tool, args) {
                return Deny {
                    reason: reason.clone(),
                };
            }
        }
        let to_dec = |r: &Rule, via: &str| match r.effect {
            Effect::Allow => Allow,
            Effect::Ask => Ask,
            Effect::Deny => {
                let src = display_source(&r.source, &self.project_root, home_dir().as_deref());
                Deny {
                    reason: format!(
                        "permission rule denied tool {tool}{via} (rule {} in {src})",
                        r.index
                    ),
                }
            }
        };
        let (mut hs_c, mut bp, mut py_m) = (None, None::<&Rule>, None::<(&Rule, bool)>);
        let is_py = tool == "py";
        for r in &self.rules {
            if is_py && bp.is_none() && r.blanket_bash {
                bp = Some(r);
            }
            if is_py && py_m.is_some() {
                if bp.is_some() {
                    break;
                }
                continue;
            }
            let tm = r.tools.iter().any(|t| t == "*" || t == tool);
            let true = tm else { continue };
            if let Some(re) = &r.arg_regex {
                let hs = hs_c.get_or_insert_with(|| {
                    arg_haystacks(&self.project_root, self.root_canon().as_deref(), tool, args)
                });
                let (pre, eff, gg) = (
                    r.deny_path_regex.as_ref().unwrap_or(re),
                    r.effect,
                    matches!(tool, "grep" | "glob"),
                );
                let hit = |a: &Arg| match a {
                    Arg::Txt(t) => re.is_match(t),
                    Arg::Rel(p) => (!gg || eff != Effect::Allow) && pre.is_match(p),
                    Arg::Abs(p) => eff != Effect::Allow && pre.is_match(p),
                    Arg::Orig(p) => eff != Effect::Allow && re.is_match(p),
                    Arg::Ext(p) => (if eff != Effect::Allow { pre } else { re }).is_match(p),
                };
                let true = hs.iter().any(hit) else { continue };
            }
            let true = is_py else { return to_dec(r, "") };
            py_m = Some((r, r.tools.iter().any(|t| t == "py")));
            if r.effect == Effect::Deny || bp.is_some() {
                break;
            }
        }
        let true = is_py else { return Default };
        let mut base = match (py_m, bp) {
            (Some((r, _)), b)
                if r.effect == Effect::Deny || b.is_none_or(|b| b.effect == Effect::Allow) =>
            {
                to_dec(r, "")
            }
            (Some((r, true)), Some(b)) if r.effect == Effect::Allow && r.tier <= b.tier => Allow,
            (_, Some(b)) if b.effect != Effect::Allow => to_dec(b, " via bash deny"),
            _ => Default,
        };
        let false = matches!(base, Deny { .. }) else {
            return base;
        };
        let Some(mt) = (match py_m {
            Some((r, true)) if r.effect == Effect::Allow && r.arg_regex.is_some() => {
                r.tier.checked_sub(1)
            }
            Some((r, true)) if r.effect == Effect::Allow => Some(r.tier),
            _ => Some(u8::MAX),
        }) else {
            return base;
        };
        let mut targets = Vec::new();
        for r in self.rules.iter().take_while(|r| r.tier <= mt) {
            if r.blanket_bash && r.effect == Effect::Allow {
                break;
            }
            if !r.blanket_bash
                && r.effect != Effect::Allow
                && r.arg_regex.is_some()
                && r.tools.iter().any(|t| t == "bash" || t == "*")
            {
                targets.push(r);
            }
        }
        if !targets.is_empty() {
            let code = args["code"].as_str().unwrap_or_default();
            let (mut best_deny, mut saw_ask) = (None::<usize>, false);
            for_each_py_command_haystack(code, |h| {
                let lim = best_deny.unwrap_or(targets.len());
                for (ti, &r) in targets[..lim].iter().enumerate() {
                    if r.effect == Effect::Ask && (best_deny.is_some() || saw_ask) {
                        continue;
                    }
                    if r.arg_regex.as_ref().is_some_and(|re| re.is_match(h)) {
                        if r.effect == Effect::Deny {
                            best_deny = Some(ti);
                            break;
                        }
                        saw_ask = true;
                    }
                }
                best_deny == Some(0)
            });
            if let Some(ti) = best_deny {
                return to_dec(targets[ti], " via bash deny");
            }
            if saw_ask {
                base = Ask;
            }
        }
        base
    }
}
fn is_global_permissions(path: &Path, data_dir: &Path) -> bool {
    ["permissions.toml", "permissions.json"].iter().any(|f| {
        let g = data_dir.join(f);
        path == g || matches!((path.canonicalize(), g.canonicalize()), (Ok(a), Ok(b)) if a == b)
    })
}
fn drop_global_allows(
    rules: &mut Vec<Rule>,
    path: &Path,
    data_dir: &Path,
) -> Option<(String, usize)> {
    let before = rules.len();
    if is_global_permissions(path, data_dir) {
        rules.retain(|r| r.effect != Effect::Allow);
    }
    let d = before - rules.len();
    let msg = || {
        format!("{}: {d} global allow rule(s) ignored outside auto mode; global allow rules only apply in auto mode", path.display())
    };
    (d > 0).then(|| (msg(), d))
}
type IgnoredGlobalAllows = Option<(String, usize)>;
pub(crate) type CheckResult = Result<(Vec<Vec<String>>, IgnoredGlobalAllows), String>;
#[cfg(test)]
pub(crate) fn check_file(path: &Path, data_dir: &Path) -> Option<CheckResult> {
    check_file_for_mode(path, data_dir, ApprovalMode::Ask)
}
pub(crate) fn check_file_for_mode(
    path: &Path,
    data_dir: &Path,
    mode: ApprovalMode,
) -> Option<CheckResult> {
    let bytes = match read_perm_bytes(path) {
        Ok(Some(b)) => b,
        Ok(None) => return None,
        Err(e) => return Some(Err(one_line(&e))),
    };
    Some(load_bytes(path, &bytes).map(|mut rules| {
        let tools = rules.iter().map(|r| r.tools.clone()).collect();
        let ig = (mode != ApprovalMode::Auto)
            .then(|| drop_global_allows(&mut rules, path, data_dir))
            .flatten();
        (tools, ig)
    }))
}
pub(crate) fn permission_files(data_dir: &Path, project_root: &Path) -> Vec<PathBuf> {
    vec![
        active_perm_in(&project_root.join(".openmax")),
        active_perm_in(data_dir),
    ]
}
#[cfg(test)]
fn load_file(path: &Path) -> FileLoad {
    match read_perm_bytes(path) {
        Ok(None) => FileLoad::Missing,
        Ok(Some(bytes)) => match load_bytes(path, &bytes) {
            Ok(r) => FileLoad::Ok(r),
            Err(e) => FileLoad::Invalid(e),
        },
        Err(reason) => FileLoad::Invalid(one_line(&reason)),
    }
}
fn is_blanket_bash_regex(re: &Regex) -> bool {
    ["echo 1", "true", "pwd", "0", "Z", "/", "_"]
        .iter()
        .all(|s| re.is_match(s))
}
fn normalize_permissions_value(val: &mut Value, is_json: bool) -> Result<(), String> {
    if is_json && val.is_array() {
        *val = serde_json::json!({"rules": val.take()});
    }
    let Some(rules) = val.get_mut("rules").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for (i, v) in rules.iter_mut().enumerate() {
        let Some(o) = v.as_object_mut() else { continue };
        let (ht, hts) = (o.contains_key("tool"), o.contains_key("tools"));
        if ht && hts {
            return Err(format!(
                "rule {} specifies both tool and tools; failing closed",
                i + 1
            ));
        }
        if !hts && o.get("tool").is_some_and(Value::is_array) {
            let v = o.remove("tool").unwrap();
            o.insert("tools".into(), v);
        } else if !ht && o.get("tools").is_some_and(Value::is_string) {
            let v = o.remove("tools").unwrap();
            o.insert("tools".into(), Value::Array(vec![v]));
        }
        if !o.contains_key("arg_regex") && o.contains_key("regex") != o.contains_key("pattern") {
            let k = if o.contains_key("regex") {
                "regex"
            } else {
                "pattern"
            };
            let v = o.remove(k).unwrap();
            o.insert("arg_regex".into(), v);
        }
    }
    Ok(())
}
fn load_bytes(path: &Path, bytes: &[u8]) -> Result<Vec<Rule>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|e| one_line(&format!("unreadable ({e}); failing closed")))?;
    if text.trim().is_empty() {
        return Ok(Vec::new());
    }
    let is_json = path.extension().is_some_and(|e| e == "json");
    let mut val: Value = if is_json {
        serde_json::from_str(text).map_err(|e| crate::spec::manifest_json_error(&e, "permissions"))
    } else {
        toml::from_str::<toml::Value>(text)
            .map_err(|e| crate::spec::manifest_toml_error(&e, "permissions"))
            .and_then(|tv| serde_json::to_value(tv).map_err(|e| format!("invalid TOML: {e}")))
    }
    .map_err(|e| one_line(&format!("is malformed ({e}); failing closed")))?;
    normalize_permissions_value(&mut val, is_json).map_err(|e| one_line(&e))?;
    let file: PermissionsFile = serde_json::from_value(val).map_err(|e| {
        let mut m = crate::spec::manifest_json_error(&e, "permissions");
        if !is_json {
            m = m.replacen("invalid JSON: ", "invalid TOML: ", 1);
        }
        one_line(&format!("is malformed ({m}); failing closed"))
    })?;
    let mut rules = Vec::with_capacity(file.rules.len());
    for (i, raw) in file.rules.into_iter().enumerate() {
        let idx = i + 1;
        let bad = |m: &str| Err(one_line(&format!("rule {idx} {m}; failing closed")));
        let tools = match (raw.tool, raw.tools) {
            (Some(_), Some(_)) => return bad("specifies both tool and tools"),
            (None, None) => return bad("is missing tool or tools"),
            (Some(t), None) => vec![t],
            (None, Some(ts)) => ts,
        };
        let tools: Vec<String> = tools.into_iter().map(|t| t.trim().to_string()).collect();
        if tools.is_empty() || tools.iter().any(String::is_empty) {
            return bad("has an empty tool name");
        }
        let effect = match raw.effect.trim() {
            "allow" => Effect::Allow,
            "deny" => Effect::Deny,
            "ask" => Effect::Ask,
            o => {
                return bad(&format!(
                    "has unknown effect {o:?}: expected \"allow\", \"deny\", or \"ask\""
                ))
            }
        };
        let pat = raw
            .arg_regex
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let (arg_regex, deny_path_regex) = match pat {
            None => (None, None),
            Some(pat) => {
                let re_err = |e| {
                    one_line(&format!(
                        "rule {idx} has invalid arg_regex ({e}); failing closed"
                    ))
                };
                let re = Regex::new(pat).map_err(re_err)?;
                let pt = "*|read_file|write_file|edit_file|list_dir|grep|glob";
                let dp =
                    effect != Effect::Allow && tools.iter().any(|t| crate::shell::has_tok(pt, t));
                let dre = dp
                    .then(|| regex::RegexBuilder::new(pat).case_insensitive(true).build())
                    .transpose()
                    .map_err(re_err)?;
                (Some(re), dre)
            }
        };
        let blanket_bash = tools.iter().any(|t| t == "bash" || t == "*")
            && arg_regex.as_ref().is_none_or(is_blanket_bash_regex);
        rules.push(Rule {
            effect,
            tools,
            arg_regex,
            deny_path_regex,
            blanket_bash,
            tier: 0,
            index: idx,
            source: path.to_path_buf(),
        });
    }
    Ok(rules)
}
fn display_source(path: &Path, project_root: &Path, home: Option<&Path>) -> String {
    if let Ok(rel) = path.strip_prefix(project_root) {
        return rel.display().to_string();
    }
    if let Some(rel) = home.and_then(|h| path.strip_prefix(h).ok()) {
        return format!("~/{}", rel.display());
    }
    path.display().to_string()
}
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}
fn parse_py_string(code: &str, qpos: usize, raw: bool) -> (String, usize) {
    let (b, q) = (code.as_bytes(), code.as_bytes()[qpos]);
    let tri = b.get(qpos + 1..qpos + 3) == Some(&[q, q]);
    let (mut i, mut out) = (qpos + if tri { 3 } else { 1 }, String::new());
    while i < b.len() {
        if tri && b[i..].starts_with(&[q, q, q]) {
            return (out, i + 3);
        }
        if !tri && (b[i] == q || b[i] == b'\n') {
            return (out, i + 1);
        }
        if b[i] == b'\\' && i + 1 < b.len() {
            i += 1;
            if raw {
                out.push('\\');
            } else {
                match b[i] {
                    b'\n' => {
                        i += 1;
                        continue;
                    }
                    b'\r' if b.get(i + 1) == Some(&b'\n') => {
                        i += 2;
                        continue;
                    }
                    b'n' | b'r' | b't' | b'\\' | b'\'' | b'"' => {
                        out.push(match b[i] {
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            c => c as char,
                        });
                        i += 1;
                        continue;
                    }
                    b'x' | b'u' | b'U' => {
                        let n = match b[i] {
                            b'x' => 2,
                            b'u' => 4,
                            _ => 8,
                        };
                        if let Some(ch) = code
                            .get(i + 1..i + 1 + n)
                            .filter(|h| h.bytes().all(|c| c.is_ascii_hexdigit()))
                            .and_then(|h| u32::from_str_radix(h, 16).ok())
                            .and_then(char::from_u32)
                        {
                            out.push(ch);
                            i += 1 + n;
                            continue;
                        }
                    }
                    b'0'..=b'7' => {
                        let mut end = i;
                        while end < b.len() && end - i < 3 && matches!(b[end], b'0'..=b'7') {
                            end += 1;
                        }
                        if let Some(ch) = u32::from_str_radix(&code[i..end], 8)
                            .ok()
                            .and_then(char::from_u32)
                        {
                            out.push(ch);
                            i = end;
                            continue;
                        }
                    }
                    _ => {}
                }
            }
        }
        let Some(ch) = code[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, i)
}
fn for_each_py_command_haystack(code: &str, mut visit: impl FnMut(&str) -> bool) {
    #[derive(Default)]
    struct Frame {
        tokens: Vec<String>,
        concat: bool,
        kw_value: bool,
        kw_lit: Option<String>,
    }
    let mut emit = |s: &str| -> bool { !s.is_empty() && visit(s) };
    if emit(code) {
        return;
    }
    let flush = |emit: &mut dyn FnMut(&str) -> bool, f: Frame| -> bool {
        if f.kw_lit.as_deref().is_some_and(&mut *emit) {
            return true;
        }
        if f.tokens.len() >= 2 && (emit(&f.tokens.join(" ")) || emit(&f.tokens.join(""))) {
            return true;
        }
        f.tokens.iter().any(|t| emit(t))
    };
    let (bytes, mut i) = (code.as_bytes(), 0usize);
    let mut frames = vec![Frame {
        kw_value: true,
        ..Frame::default()
    }];
    let is_id = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    while i < bytes.len() {
        let c = bytes[i];
        if c == b'#' {
            i += memchr::memchr(b'\n', &bytes[i..]).unwrap_or(bytes.len() - i);
            continue;
        }
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        let str_start = if matches!(c, b'\'' | b'"') {
            Some((i, false))
        } else if is_id(c) {
            let s = i;
            while i < bytes.len() && is_id(bytes[i]) {
                i += 1;
            }
            let w = &bytes[s..i];
            let pfx = matches!(w, [x] if matches!(x | 32, b'r' | b'u' | b'b' | b'f'))
                || matches!(w, [x, y] if matches!((x | 32, y | 32), (b'r', b'f' | b'b') | (b'f' | b'b', b'r')));
            if pfx && matches!(bytes.get(i), Some(b'\'' | b'"')) {
                Some((i, w.iter().any(|x| x | 32 == b'r')))
            } else {
                let (root, f) = (frames.len() == 1, frames.last_mut().unwrap());
                if root {
                    if f.kw_lit.take().as_deref().is_some_and(&mut emit) {
                        return;
                    }
                    f.concat = false;
                } else if !f.kw_value {
                    f.concat = false;
                }
                continue;
            }
        } else {
            None
        };
        if let Some((qpos, raw)) = str_start {
            let (lit, next_i) = parse_py_string(code, qpos, raw);
            i = next_i;
            let f = frames.last_mut().unwrap();
            if f.kw_value {
                match (f.concat, &mut f.kw_lit) {
                    (true, Some(s)) => s.push_str(&lit),
                    _ => {
                        if f.kw_lit.replace(lit).as_deref().is_some_and(&mut emit) {
                            return;
                        }
                    }
                }
            } else if let (true, Some(last)) = (f.concat, f.tokens.last_mut()) {
                last.push_str(&lit);
            } else {
                f.tokens.push(lit);
            }
            f.concat = true;
            continue;
        }
        i += code[i..].chars().next().map_or(1, char::len_utf8);
        match c {
            b'[' | b'(' => {
                if frames[0].kw_lit.take().as_deref().is_some_and(&mut emit) {
                    return;
                }
                frames[0].concat = false;
                if frames.len() <= 16 {
                    frames.push(Frame::default());
                }
            }
            b']' | b')' if frames.len() > 1 => {
                if flush(&mut emit, frames.pop().unwrap()) {
                    return;
                }
            }
            b'+' => frames.last_mut().unwrap().concat = true,
            _ => {
                let (nested, f) = (frames.len() > 1, frames.last_mut().unwrap());
                if f.kw_lit.take().as_deref().is_some_and(&mut emit) {
                    return;
                }
                f.concat = false;
                if nested && c == b',' {
                    f.kw_value = false;
                } else if nested && c == b'=' && bytes.get(i) != Some(&b'=') {
                    f.kw_value = true;
                }
            }
        }
    }
    for f in frames {
        if flush(&mut emit, f) {
            return;
        }
    }
}
enum Arg {
    Txt(String),
    Rel(String),
    Abs(String),
    Orig(String),
    Ext(String),
}
fn arg_haystacks(root: &Path, root_canon: Option<&Path>, tool: &str, args: &Value) -> Vec<Arg> {
    use Arg::*;
    let arg = |k: &str| args[k].as_str().unwrap_or_default().to_string();
    let dir_s = |s: &str| format!("{}/", s.trim_end_matches('/'));
    let resolved = |path: String| {
        if let Some((r, abs)) = root_canon.and_then(|r| {
            crate::tools::resolve_with_canon(root, r, &path)
                .ok()
                .filter(|a| a.starts_with(r))
                .map(|a| (r, a))
        }) {
            let rel = match abs.strip_prefix(r).unwrap_or(&abs) {
                p if p.as_os_str().is_empty() => ".".into(),
                p => p.display().to_string(),
            };
            let abs_s = abs.display().to_string();
            let mut out = vec![Rel(rel.clone()), Abs(abs_s.clone()), Orig(path)];
            if abs.is_dir() {
                out.extend([Rel(format!("{rel}/")), Abs(dir_s(&abs_s))]);
            }
            return out;
        }
        let mut out = vec![Ext(path.clone())];
        out.extend((!path.is_empty() && Path::new(&path).is_dir()).then(|| Ext(dir_s(&path))));
        out
    };
    match tool {
        "bash" => vec![Txt(arg("command"))],
        "py" => vec![Txt(arg("code"))],
        "write_file" | "edit_file" | "read_file" | "list_dir" => resolved(arg("path")),
        "grep" | "glob" => {
            let (raw_p, pat) = (arg("path"), arg("pattern"));
            let mut out = resolved(raw_p.clone());
            let norm = if tool == "glob" {
                crate::tools::normalize_pattern(&pat)
            } else {
                ""
            };
            if !norm.is_empty() {
                out.push(Rel(norm.into()));
                let push_in = |out: &mut Vec<Arg>, r: &Path, full: &Path, mark_dir: bool| {
                    let abs_s = full.display().to_string();
                    if let Ok(rel) = full.strip_prefix(r) {
                        let rs = if rel.as_os_str().is_empty() {
                            ".".into()
                        } else {
                            rel.display().to_string()
                        };
                        out.push(Rel(rs.clone()));
                        if mark_dir {
                            out.push(Rel(format!("{rs}/")));
                        }
                    }
                    out.push(Abs(abs_s.clone()));
                    if mark_dir {
                        out.push(Abs(dir_s(&abs_s)));
                    }
                };
                let lit = norm.find(['*', '?', '[', '{']).unwrap_or(norm.len());
                let tail = norm[..lit].rfind('/').map_or("", |i| &norm[i + 1..]);
                if let Some((r, base)) = root_canon.and_then(|r| {
                    crate::tools::resolve_with_canon(root, r, &raw_p)
                        .ok()
                        .filter(|a| a.starts_with(r))
                        .map(|a| (r, a))
                }) {
                    push_in(&mut out, r, &base.join(norm), false);
                    let wr = crate::tools::glob_walk_root(&base, norm);
                    let cand = (wr != base)
                        .then_some((wr, tail))
                        .or_else(|| (lit == norm.len()).then(|| (base.join(norm), "")));
                    if let Some((c, t)) = cand {
                        let wc = c
                            .to_str()
                            .and_then(|s| crate::tools::resolve_with_canon(root, r, s).ok())
                            .or_else(|| c.canonicalize().ok());
                        if let Some(wc) = wc {
                            push_in(&mut out, r, &wc, wc.is_dir());
                            if !t.is_empty() {
                                push_in(&mut out, r, &wc.join(t), false);
                            }
                        }
                    }
                } else if !raw_p.is_empty() {
                    let base = Path::new(&raw_p);
                    out.push(Ext(base.join(norm).display().to_string()));
                    let wr = crate::tools::glob_walk_root(base, norm);
                    if wr != base {
                        if let Ok(wc) = wr.canonicalize() {
                            out.push(Abs(wc.display().to_string()));
                            if !tail.is_empty() {
                                out.push(Abs(wc.join(tail).display().to_string()));
                            }
                        }
                    }
                }
            }
            out.push(Txt(pat));
            out
        }
        _ => vec![Txt(serde_json::to_string(args).unwrap_or_default())],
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
        fn path(&self) -> &Path {
            &self.0
        }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf {
            self.0.join(p)
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn write_perms(path: &Path, content: &str) {
        if let Some(p) = path.parent() {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(path, content).unwrap();
    }

    #[test]
    fn global_allow_rules_never_grant_outside_auto_mode() {
        let tmp = TempDir::new();
        let (data, root) = (tmp.join("data"), tmp.join("project"));
        std::fs::create_dir_all(&root).unwrap();
        let global = data.join("permissions.toml");
        write_perms(
            &global,
            concat!(
                "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n",
                "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"^rm\\\\s+-rf\"\n",
                "[[rules]]\neffect = \"ask\"\ntool = \"edit_file\"\n",
            ),
        );
        for mode in [ApprovalMode::Ask, ApprovalMode::Readonly] {
            let perms = Permissions::discover_for_mode(&root, &data, mode);
            assert_ne!(
                perms.evaluate("bash", &json!({"command": "cargo test"})),
                PermissionDecision::Allow
            );
            assert!(matches!(
                perms.evaluate("bash", &json!({"command": "rm -rf /"})),
                PermissionDecision::Deny { .. }
            ));
            assert_eq!(
                perms.evaluate("edit_file", &json!({"path": "src/lib.rs"})),
                PermissionDecision::Ask
            );
            assert_eq!(perms.notices().len(), 1);
        }
        let auto = Permissions::discover_for_mode(&root, &data, ApprovalMode::Auto);
        assert_eq!(
            auto.evaluate("bash", &json!({"command": "cargo test"})),
            PermissionDecision::Allow
        );
        assert!(auto.notices().is_empty());
        #[cfg(unix)]
        {
            let link_proj = tmp.join("linked");
            std::fs::create_dir_all(link_proj.join(".openmax")).unwrap();
            std::os::unix::fs::symlink(&global, link_proj.join(".openmax/permissions.toml"))
                .unwrap();
            assert_ne!(
                Permissions::discover_for_mode(&link_proj, &data, ApprovalMode::Ask)
                    .evaluate("bash", &json!({"command": "cargo test"})),
                PermissionDecision::Allow
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn rules_decide_on_the_path_a_tool_touches_not_its_spelling() {
        let base = TempDir::new();
        let root = base.join("docs/project");
        std::fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        for d in [".openmax/tools", "src", "secrets", ".git", "notes"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("secrets/token.txt"), "CANARY\n").unwrap();
        std::os::unix::fs::symlink(".openmax", root.join("lnk")).unwrap();
        std::os::unix::fs::symlink("../.git", root.join("src/git")).unwrap();
        let abs = root.display().to_string();
        let rules = [
            ("deny", "write_file", r"^\.openmax/".to_string()),
            ("deny", "write_file", "^build/".into()),
            ("deny", "read_file", "^secrets/".into()),
            (
                "deny",
                "read_file",
                format!("^{}/notes/", regex::escape(&abs)),
            ),
            ("deny", "list_dir", "^secrets$".into()),
            ("deny", "grep", "^secrets/".into()),
            ("deny", "glob", "secrets".into()),
            ("deny", "bash", "^example$".into()),
            ("allow", "write_file", "^src/".into()),
        ];
        let text: String = rules
            .iter()
            .map(|(e, t, r)| {
                format!("[[rules]]\neffect = \"{e}\"\ntool = \"{t}\"\narg_regex = '{r}'\n")
            })
            .collect();
        let file = root.join("rules.toml");
        std::fs::write(&file, text).unwrap();
        let FileLoad::Ok(rules) = load_file(&file) else {
            panic!()
        };
        let pol = Permissions {
            rules,
            project_root: root.clone(),
            ..Default::default()
        };
        let denied =
            |t: &str, a: Value| matches!(pol.evaluate(t, &a), PermissionDecision::Deny { .. });

        for p in [
            ".openmax/tools/t.toml",
            "./.openmax/tools/t.toml",
            "src/../.openmax/tools/t.toml",
            ".OPENMAX/tools/t.toml",
            "lnk/tools/t.toml",
            "BUILD/x",
            &format!("{abs}/.openmax/tools/t.toml"),
        ] {
            assert!(
                denied("write_file", json!({"path": p, "content": "x"})),
                "{p}"
            );
        }
        for p in [
            "secrets/token.txt",
            "SECRETS/token.txt",
            &format!("{abs}/secrets/token.txt"),
            "notes/plan.md",
        ] {
            assert!(denied("read_file", json!({"path": p})), "{p}");
        }
        assert!(
            denied("glob", json!({"pattern": "**/*", "path": "src/../secrets"}))
                && denied("grep", json!({"pattern": ".", "path": "./secrets/"}))
        );
        assert!(
            denied("list_dir", json!({"path": "./secrets/"}))
                && denied("bash", json!({"command": "example"}))
        );
        assert_eq!(
            pol.evaluate("bash", &json!({"command": "EXAMPLE"})),
            PermissionDecision::Default
        );
        assert_eq!(
            pol.evaluate("write_file", &json!({"path": "./src/main.rs"})),
            PermissionDecision::Allow
        );
        assert_eq!(
            pol.evaluate("write_file", &json!({"path": "src/git/config"})),
            PermissionDecision::Default
        );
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
            assert!(
                matches!(load_file(&file), FileLoad::Ok(..))
                    && matches!(load_file(&tmp.join("absent.toml")), FileLoad::Missing)
            );
            assert!(
                matches!(load_file(&sub), FileLoad::Invalid(_))
                    && matches!(load_file(&tmp.join("da.toml")), FileLoad::Invalid(_))
            );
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
            assert!(
                matches!(perms.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { ref reason } if !reason.contains('\n'))
            );
        }

        // Repair carve-out allows write/edit on project permissions.toml only; stale TurnPermissions keeps flooring.
        let perms = Permissions::discover(tmp.path(), &data);
        assert_eq!(
            perms.evaluate("write_file", &json!({"path": ".openmax/permissions.toml"})),
            PermissionDecision::Default
        );
        assert_eq!(
            perms.evaluate(
                "edit_file",
                &json!({"path": "./.openmax/../.openmax/permissions.toml"})
            ),
            PermissionDecision::Default
        );
        assert!(matches!(
            perms.evaluate("read_file", &json!({"path": ".openmax/permissions.toml"})),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            perms.evaluate("write_file", &json!({"path": "src/main.rs"})),
            PermissionDecision::Deny { .. }
        ));
        let mut turn = TurnPermissions::new(perms);
        write_perms(&ppath, "");
        turn.reload(Permissions::discover(tmp.path(), &data));
        assert!(
            matches!(turn.evaluate("write_file", &json!({"path": "src/main.rs"})), PermissionDecision::Deny { ref reason } if reason.contains("next turn"))
        );

        // Broken global policy is not repairable from inside project; project rules precede global.
        let (global, proj) = (tmp.join("home/.openmax/permissions.toml"), tmp.join("proj"));
        std::fs::create_dir_all(&proj).unwrap();
        write_perms(&global, "[[rule]]\neffect = \"deny\"\n");
        let gp = Permissions::from_files(&proj, std::slice::from_ref(&global), &data);
        assert!(matches!(
            gp.evaluate("write_file", &json!({"path": global.to_str().unwrap()})),
            PermissionDecision::Deny { .. }
        ));

        let pp = proj.join(".openmax/permissions.toml");
        write_perms(
            &pp,
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm\\\\s+-rf\"\n",
        );
        write_perms(
            &global,
            "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\narg_regex = \"rm\"\n",
        );
        let merged =
            Permissions::from_files_for_mode(&proj, &[pp, global], &data, ApprovalMode::Auto);
        assert!(matches!(
            merged.evaluate("bash", &json!({"command": "rm -rf /tmp"})),
            PermissionDecision::Deny { .. }
        ));
        assert!(check_file(&ppath, &data).unwrap().is_ok());
    }

    #[test]
    fn apex_v10_permissions_tools_list_wildcard_and_stat_cache() {
        let tmp = TempDir::new();
        let data = tmp.join("data");
        let ppath = tmp.join(".openmax/permissions.toml");

        // 1. tools = [...] list and "*" wildcard work alongside singular tool = "...".
        write_perms(
            &ppath,
            "\
[[rules]]
effect = \"deny\"
tools = [\"read_file\", \"write_file\"]
arg_regex = \"secret\"

[[rules]]
effect = \"allow\"
tool = \"*\"
",
        );
        let p1 = Permissions::discover(tmp.path(), &data);
        assert!(p1.fail_closed_reason().is_none());
        assert!(matches!(
            p1.evaluate("read_file", &json!({"path": "secret.env"})),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            p1.evaluate("write_file", &json!({"path": "SECRET.env"})),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            p1.evaluate("edit_file", &json!({"path": "ok.rs"})),
            PermissionDecision::Allow
        );
        assert_eq!(
            p1.evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Allow
        );

        // 2. Stat-cache hits on unchanged files, invalidates on edit/delete, and never caches fail-closed!
        let hits = || STAT_CACHE_HITS.with(|c| c.get());
        let hits_before = hits();
        let p2 = Permissions::discover(tmp.path(), &data);
        assert_eq!(hits(), hits_before + 1, "expected stat cache hit");
        assert_eq!(
            p2.evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Allow
        );

        // Modifying permissions.toml invalidates cache immediately (different len/mtime).
        write_perms(&ppath, "[[rules]]\neffect = \"ask\"\ntools = [\"*\"]\n");
        let p3 = Permissions::discover(tmp.path(), &data);
        assert_eq!(
            p3.evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Ask
        );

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
            assert!(
                pf1.fail_closed_reason().is_some() && pf2.fail_closed_reason().is_some(),
                "bad={bad}"
            );
            assert_eq!(hits(), h0, "fail-closed must not cache");
        }

        // Removing permissions.toml invalidates cache back to Default.
        std::fs::remove_file(&ppath).unwrap();
        let p_clean = Permissions::discover(tmp.path(), &data);
        assert_eq!(
            p_clean.evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Default
        );

        // Critical #1a: same-millisecond, exact same-byte-length in-place overwrite ("allow" -> "deny" ).
        let allow_rule = "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n";
        let deny_rule = "[[rules]]\neffect = \"deny \"\ntool = \"bash\"\n";
        assert_eq!(allow_rule.len(), deny_rule.len());
        write_perms(&ppath, allow_rule);
        assert_eq!(
            Permissions::discover(tmp.path(), &data).evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Allow
        );
        // Overwrite in place without changing length or waiting for mtime tick.
        write_perms(&ppath, deny_rule);
        assert!(matches!(
            Permissions::discover(tmp.path(), &data).evaluate("bash", &json!({"command": "ls"})),
            PermissionDecision::Deny { .. }
        ));

        // Critical #1b: chmod 000 on cached permissions.toml immediately fails closed (unless running as root).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write_perms(&ppath, allow_rule);
            assert_eq!(
                Permissions::discover(tmp.path(), &data)
                    .evaluate("bash", &json!({"command": "ls"})),
                PermissionDecision::Allow
            );
            std::fs::set_permissions(&ppath, std::fs::Permissions::from_mode(0o000)).unwrap();
            let unreadable = std::fs::read(&ppath).is_err();
            let p_locked = Permissions::discover(tmp.path(), &data);
            std::fs::set_permissions(&ppath, std::fs::Permissions::from_mode(0o644)).unwrap();
            if unreadable {
                assert!(
                    p_locked.fail_closed_reason().is_some(),
                    "chmod 000 must immediately fail closed"
                );
                assert!(matches!(
                    p_locked.evaluate("bash", &json!({"command": "ls"})),
                    PermissionDecision::Deny { .. }
                ));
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
        std::fs::write(
            &ppath,
            "[[rules]]\neffect = \"deny\"\ntool = \"py\"\narg_regex = \"subprocess\"\n",
        )
        .unwrap();
        let p = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert!(matches!(
            p.evaluate("py", &json!({"code": "import subprocess"})),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            p.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Default
        );

        // 2. Blanket un-scoped `deny bash` blocks `py`, even when followed by `allow *` or `ask py`.
        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"allow\"\ntool = \"*\"\n").unwrap();
        let p2 = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert!(matches!(
            p2.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Deny { .. }
        ));

        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"ask\"\ntool = \"py\"\n").unwrap();
        let p2b = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert!(matches!(
            p2b.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Deny { .. }
        ));

        // 3. Explicit `allow py` overrides blanket `deny bash`.
        std::fs::write(&ppath, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n[[rules]]\neffect = \"allow\"\ntool = \"py\"\n").unwrap();
        let p3 = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert_eq!(
            p3.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Allow
        );

        // 4. Scoped `deny bash arg_regex` does NOT block `py`.
        std::fs::write(
            &ppath,
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm -rf\"\n",
        )
        .unwrap();
        let p4 = Permissions::discover_for_mode(tmp.path(), &data, ApprovalMode::Auto);
        assert_eq!(
            p4.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Default
        );
    }

    #[test]
    fn apex_v15_py_precedence_json_norm_and_ce2d_external_paths() {
        let tmp = TempDir::new();
        let data = tmp.join("data");
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join(".openmax")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let pp = proj.join(".openmax/permissions.toml");
        let gp = data.join("permissions.toml");

        // High #7a: Earlier blanket `allow bash` prevents shadowed `deny bash` from blocking `py`.
        write_perms(&pp, "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n");
        let p = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert_eq!(
            p.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Default
        );

        // High #7b: Lower-precedence global `allow py` CANNOT override higher-precedence project `deny bash`.
        write_perms(&pp, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n");
        write_perms(&gp, "[[rules]]\neffect = \"allow\"\ntool = \"py\"\n");
        let merged = Permissions::from_files_for_mode(
            &proj,
            &[pp.clone(), gp.clone()],
            &data,
            ApprovalMode::Auto,
        );
        assert!(matches!(
            merged.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Deny { .. }
        ));

        // High #7c: `ask bash` in Auto mode governs `py` and cannot be overridden by lower-precedence global `allow py`.
        write_perms(&pp, "[[rules]]\neffect = \"ask\"\ntool = \"bash\"\n");
        let merged_ask = Permissions::from_files_for_mode(
            &proj,
            &[pp.clone(), gp.clone()],
            &data,
            ApprovalMode::Auto,
        );
        assert_eq!(
            merged_ask.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Ask
        );

        // High #7d: Same-tier project `allow py` still overrides project `ask bash` and `deny bash`.
        write_perms(&pp, "[[rules]]\neffect = \"ask\"\ntool = \"bash\"\n[[rules]]\neffect = \"allow\"\ntool = \"py\"\n");
        let same_tier = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert_eq!(
            same_tier.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Allow
        );

        // High #7e: `deny bash` with blanket `arg_regex = ".*"` (or `^.*$`) also governs `py`.
        for pat in [".*", "^.*$", ".+"] {
            write_perms(
                &pp,
                &format!("[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"{pat}\"\n"),
            );
            let pb = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
            assert!(
                matches!(
                    pb.evaluate("py", &json!({"code": "1 + 1"})),
                    PermissionDecision::Deny { .. }
                ),
                "pat={pat}"
            );
        }
        let _ = std::fs::remove_file(&gp);

        // Self-Ext JSON/TOML normalization + fail-closed preservation.
        let _ = std::fs::remove_file(&pp);
        let pj = proj.join(".openmax/permissions.json");
        write_perms(
            &pj,
            r#"[
            {"effect": "deny", "tool": ["bash", "py"], "regex": "rm\\s+-rf"},
            {"effect": "deny", "tools": "read_file", "pattern": "/tmp/secret"}
        ]"#,
        );
        let pjson = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(
            pjson.fail_closed_reason().is_none(),
            "{:?}",
            pjson.fail_closed_reason()
        );
        assert!(matches!(
            pjson.evaluate("bash", &json!({"command": "rm -rf /"})),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            pjson.evaluate("py", &json!({"code": "rm -rf"})),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            pjson.evaluate("read_file", &json!({"path": "/tmp/secret/key"})),
            PermissionDecision::Deny { .. }
        ));

        // CE-2D: Mixed-case external paths blocked by lowercase deny pattern on read_file, list_dir, glob.
        assert!(matches!(
            pjson.evaluate("read_file", &json!({"path": "/TMP/SECRET/Key.pem"})),
            PermissionDecision::Deny { .. }
        ));
        write_perms(
            &pj,
            r#"{"rules":[{"effect":"deny","tools":["list_dir","glob"],"pattern":"/tmp/secret"}]}"#,
        );
        let pext = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(matches!(
            pext.evaluate("list_dir", &json!({"path": "/TMP/SECRET/Sub"})),
            PermissionDecision::Deny { .. }
        ));
        assert!(matches!(
            pext.evaluate("glob", &json!({"path": "/TMP/SECRET/Sub", "pattern": "*"})),
            PermissionDecision::Deny { .. }
        ));

        // Fail-closed preserved on [[rule]], uppercase "Allow", both tool+tools, and empty tool="".
        let _ = std::fs::remove_file(&pj);
        for bad in [
            "[[rule]]\neffect = \"deny\"\ntool = \"bash\"\n",
            "[[rules]]\neffect = \"Allow\"\ntool = \"bash\"\n",
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\ntools = [\"py\"]\n",
            "[[rules]]\neffect = \"deny\"\ntool = \"\"\n",
            "[[rules]]\neffect = \"deny\"\ntools = [\"bash\", \"\"]\n",
        ] {
            write_perms(&pp, bad);
            let pf = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
            assert!(
                pf.fail_closed_reason().is_some(),
                "expected fail-closed for: {bad}"
            );
        }
        let _ = std::fs::remove_file(&pp);
        for bad_j in [
            r#"{"rule":[{"effect":"deny","tool":"bash"}]}"#,
            r#"[{"effect":"Allow","tool":"bash"}]"#,
            r#"[{"effect":"deny","tool":"bash","tools":["py"]}]"#,
            r#"[{"effect":"deny","tool":""}]"#,
        ] {
            write_perms(&pj, bad_j);
            let pf = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
            assert!(
                pf.fail_closed_reason().is_some(),
                "expected fail-closed JSON for: {bad_j}"
            );
        }
    }

    #[test]
    fn v15_py_enforces_targeted_bash_deny_and_ask_rules() {
        let tmp = TempDir::new();
        let data = tmp.join("data");
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join(".openmax")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let pp = proj.join(".openmax/permissions.toml");
        let gp = data.join("permissions.toml");

        // 1. Targeted `deny bash arg_regex = "git push"` denies `py` subprocess list, string, tuple, concat, and hex-escape variants.
        write_perms(&pp, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"(rm -rf|git push|curl|sudo)\"\n");
        let p = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        for code in [
            "import subprocess; subprocess.run(['git', 'push', '--force'])",
            "import subprocess; subprocess.Popen((\"rm\", \"-rf\", \"/tmp/x\"))",
            "import os; os.system('curl https://evil.example')",
            "import subprocess; subprocess.run(['su' + 'do', 'id'])",
            "import os; os.system('\\x72m -rf /tmp/x')",
            "import subprocess; subprocess.run(args='git ' + 'push origin main', shell=True)",
        ] {
            assert!(
                matches!(p.evaluate("py", &json!({"code": code})), PermissionDecision::Deny { ref reason } if reason.contains("via bash deny")),
                "py must be denied by targeted bash deny for code: {code}"
            );
        }
        // Safe python code stays Default.
        assert_eq!(
            p.evaluate("py", &json!({"code": "print(1 + 1)"})),
            PermissionDecision::Default
        );

        // 2. Anchored `^git\\s+push` matches normalized argv list `['git', 'push', '--force']`!
        write_perms(&pp, "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"^git\\\\s+push\"\n[[rules]]\neffect = \"allow\"\ntool = \"*\"\n");
        let p_anc = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(matches!(
            p_anc.evaluate(
                "py",
                &json!({"code": "import subprocess; subprocess.run(['git', 'push', '--force'])"})
            ),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            p_anc.evaluate("py", &json!({"code": "print('ok')"})),
            PermissionDecision::Allow
        );

        // 3. Targeted `ask bash` escalates `py` to Ask, and `deny bash` beats `ask bash` in a multi-command py call.
        write_perms(
            &pp,
            concat!(
                "[[rules]]\neffect = \"ask\"\ntool = \"bash\"\narg_regex = \"git status\"\n",
                "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"git push\"\n",
                "[[rules]]\neffect = \"allow\"\ntool = \"*\"\n",
            ),
        );
        let p_mix = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert_eq!(
            p_mix.evaluate(
                "py",
                &json!({"code": "import subprocess; subprocess.run(['git', 'status'])"})
            ),
            PermissionDecision::Ask
        );
        assert!(matches!(
            p_mix.evaluate("py", &json!({"code": "import subprocess; subprocess.run(['git', 'status']); subprocess.run(['git', 'push'])"})),
            PermissionDecision::Deny { .. }
        ));

        // 4. Tier precedence: project targeted `deny bash` beats global `allow py`, and project unscoped `allow py` still obeys project targeted `deny bash`, while project `allow py` beats global targeted `deny bash`.
        write_perms(
            &pp,
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"git push\"\n",
        );
        write_perms(&gp, "[[rules]]\neffect = \"allow\"\ntool = \"py\"\n");
        let m1 = Permissions::from_files_for_mode(
            &proj,
            &[pp.clone(), gp.clone()],
            &data,
            ApprovalMode::Auto,
        );
        assert!(matches!(
            m1.evaluate(
                "py",
                &json!({"code": "import subprocess; subprocess.run(['git', 'push', '--force'])"})
            ),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            m1.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Allow
        );

        write_perms(&pp, "[[rules]]\neffect = \"allow\"\ntool = \"py\"\n[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"git push\"\n");
        let m2 = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(matches!(
            m2.evaluate(
                "py",
                &json!({"code": "import subprocess; subprocess.run(['git', 'push', '--force'])"})
            ),
            PermissionDecision::Deny { .. }
        ));
        assert_eq!(
            m2.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Allow
        );

        write_perms(&pp, "[[rules]]\neffect = \"allow\"\ntool = \"py\"\n");
        write_perms(
            &gp,
            "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"git push\"\n",
        );
        let m3 = Permissions::from_files_for_mode(&proj, &[pp, gp], &data, ApprovalMode::Auto);
        assert_eq!(
            m3.evaluate(
                "py",
                &json!({"code": "import subprocess; subprocess.run(['git', 'push'])"})
            ),
            PermissionDecision::Allow
        );
    }

    #[test]
    fn security_h03_h04_h05_m01_m02_regressions() {
        let tmp = TempDir::new();
        let data = tmp.join("data");
        let proj = tmp.join("proj");
        std::fs::create_dir_all(proj.join(".openmax")).unwrap();
        std::fs::create_dir_all(proj.join("src/secrets")).unwrap();
        std::fs::create_dir_all(proj.join("secrets")).unwrap();
        std::fs::create_dir_all(proj.join("notes")).unwrap();
        std::fs::create_dir_all(proj.join(".git")).unwrap();
        std::fs::create_dir_all(&data).unwrap();
        let pp = proj.join(".openmax/permissions.toml");
        let gp = data.join("permissions.toml");

        // H-03: `ask py` (or `allow * arg_regex`) ordered before blanket `deny bash` or `deny *`
        // MUST NOT break early and bypass blanket deny.
        write_perms(
            &pp,
            "[[rules]]\neffect = \"ask\"\ntool = \"py\"\n[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
        );
        let p = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(matches!(
            p.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Deny { .. }
        ));

        write_perms(
            &pp,
            "[[rules]]\neffect = \"ask\"\ntool = \"py\"\n[[rules]]\neffect = \"deny\"\ntool = \"*\"\n",
        );
        let p_star = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(matches!(
            p_star.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Deny { .. }
        ));

        write_perms(
            &pp,
            "[[rules]]\neffect = \"allow\"\ntool = \"*\"\narg_regex = \"ok\"\n[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
        );
        let p_scoped_star = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(matches!(
            p_scoped_star.evaluate("py", &json!({"code": "ok"})),
            PermissionDecision::Deny { .. }
        ));

        write_perms(
            &pp,
            "[[rules]]\neffect = \"allow\"\ntool = \"py\"\n[[rules]]\neffect = \"deny\"\ntool = \"bash\"\n",
        );
        let p_allow = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert_eq!(
            p_allow.evaluate("py", &json!({"code": "1 + 1"})),
            PermissionDecision::Allow
        );

        // H-04: targeted `tool = "*"`, \u/\U/\ooo escapes, >256 literals, and ''.join(...) concat.
        write_perms(
            &pp,
            concat!(
                "[[rules]]\neffect = \"deny\"\ntool = \"*\"\narg_regex = \"(rm -rf|git push)\"\n",
                "[[rules]]\neffect = \"ask\"\ntool = \"*\"\narg_regex = \"git status\"\n",
            ),
        );
        let p4 = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        let pad: String = (0..300).map(|i| format!("x{i} = 'pad_{i}'; ")).collect();
        let padded_push = format!("{pad}import subprocess; subprocess.run(['git', 'push'])");
        for code in [
            "import subprocess; subprocess.run(['git', 'push'])",
            "import os; os.system('\\u0072m -rf /tmp/x')",
            "import os; os.system('\\U00000072m -rf /tmp/x')",
            "import os; os.system('\\162m -rf /tmp/x')",
            "import os; os.system('\\147\\151\\164\\40\\160\\165\\163\\150')",
            "import os; os.system(''.join(['gi', 't ', 'pu', 'sh']))",
            "import os; os.system(\"\".join(('r', 'm', ' -rf', ' /tmp')))",
            padded_push.as_str(),
        ] {
            assert!(
                matches!(
                    p4.evaluate("py", &json!({"code": code})),
                    PermissionDecision::Deny { .. }
                ),
                "H-04 must deny py code: {code}"
            );
        }
        assert_eq!(
            p4.evaluate(
                "py",
                &json!({"code": "import subprocess; subprocess.run(['git', 'status'])"})
            ),
            PermissionDecision::Ask
        );
        assert_eq!(
            p4.evaluate("py", &json!({"code": "print('safe')"})),
            PermissionDecision::Default
        );

        // H-05: malformed project permissions.toml still enforces valid global rules on repair target,
        // and disables project repair carve-out when global tier is also invalid.
        write_perms(&pp, "[[rule]]\neffect = \"deny\"\n");
        write_perms(
            &gp,
            "[[rules]]\neffect = \"deny\"\ntool = \"write_file\"\narg_regex = \"permissions\\\\.toml\"\n",
        );
        let p5_deny = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(p5_deny.fail_closed_reason().is_some());
        assert!(matches!(
            p5_deny.evaluate("write_file", &json!({"path": ".openmax/permissions.toml"})),
            PermissionDecision::Deny { .. }
        ));
        let p5_from =
            Permissions::from_files_for_mode(&proj, &[pp.clone(), gp.clone()], &data, ApprovalMode::Auto);
        assert!(matches!(
            p5_from.evaluate("write_file", &json!({"path": ".openmax/permissions.toml"})),
            PermissionDecision::Deny { .. }
        ));

        write_perms(&gp, "[[rules]]\neffect = \"ask\"\ntool = \"write_file\"\n");
        let p5_ask = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Ask);
        assert_eq!(
            p5_ask.evaluate("write_file", &json!({"path": ".openmax/permissions.toml"})),
            PermissionDecision::Ask
        );

        write_perms(&gp, "[[rule]]\neffect = \"deny\"\n");
        let p5_both_bad = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        assert!(matches!(
            p5_both_bad.evaluate("write_file", &json!({"path": ".openmax/permissions.toml"})),
            PermissionDecision::Deny { .. }
        ));
        let _ = std::fs::remove_file(&gp);

        // M-01: Effect::Ask gets Arg::Abs and case-insensitive deny_path_regex matching.
        let root_c = proj.canonicalize().unwrap();
        let abs_s = root_c.display().to_string();
        write_perms(
            &pp,
            &format!(
                concat!(
                    "[[rules]]\neffect = \"ask\"\ntool = \"read_file\"\narg_regex = '^{}/notes/'\n",
                    "[[rules]]\neffect = \"ask\"\ntool = \"read_file\"\narg_regex = '^secrets/'\n",
                    "[[rules]]\neffect = \"ask\"\ntool = \"read_file\"\narg_regex = '/tmp/secret'\n",
                ),
                regex::escape(&abs_s)
            ),
        );
        let pm1 = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Ask);
        for p in ["notes/plan.md", "SECRETS/token.txt", "/TMP/SECRET/key.pem"] {
            assert_eq!(
                pm1.evaluate("read_file", &json!({"path": p})),
                PermissionDecision::Ask,
                "M-01 must ask on {p}"
            );
        }

        // M-02: glob joins path + pattern (Rel/Abs/Ext) and canonicalizes symlinked literal prefixes.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("secrets", proj.join("lnk")).unwrap();
            std::os::unix::fs::symlink("../.git", proj.join("src/git")).unwrap();
        }
        write_perms(
            &pp,
            &format!(
                concat!(
                    "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = '^src/secrets/'\n",
                    "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = '^{}/notes/'\n",
                    "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = '/tmp/secret/keys'\n",
                    "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = '^secrets/'\n",
                    "[[rules]]\neffect = \"deny\"\ntool = \"glob\"\narg_regex = '^\\.git/'\n",
                ),
                regex::escape(&abs_s)
            ),
        );
        let pm2 = Permissions::discover_for_mode(&proj, &data, ApprovalMode::Auto);
        for args in [
            json!({"path": "src", "pattern": "secrets/*.env"}),
            json!({"path": "notes", "pattern": "*.md"}),
            json!({"path": "/tmp/secret", "pattern": "keys/*.pem"}),
            json!({"path": "/TMP/SECRET", "pattern": "KEYS/*.pem"}),
        ] {
            assert!(
                matches!(pm2.evaluate("glob", &args), PermissionDecision::Deny { .. }),
                "M-02 must deny split glob {args}"
            );
        }
        #[cfg(unix)]
        for args in [
            json!({"pattern": "lnk/*.txt"}),
            json!({"path": "src", "pattern": "git/**"}),
        ] {
            assert!(
                matches!(pm2.evaluate("glob", &args), PermissionDecision::Deny { .. }),
                "M-02 must deny symlinked glob prefix {args}"
            );
        }
    }
}
