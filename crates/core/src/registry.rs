use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use serde_json::{json, Value};
use crate::execution::{self, CaptureSpec, IdleWatch, ProcessError, ProcessRequest, StdinMode, Termination};
use crate::skills::{self, SkillSpec};
use crate::state::CancelToken;
use crate::tools::{self, ToolOutcome};
pub const MAX_EXTERNAL_DESC_CHARS: usize = 200;
pub const MAX_EXTERNAL_PARAMS_BYTES: usize = 4_096;
pub const MAX_EXTERNAL_TOOLS: usize = 64;
pub(crate) const MIN_TIMEOUT_SECS: u64 = 1;
pub(crate) const MAX_TIMEOUT_SECS: u64 = 300;
pub(crate) const MAX_ENV_NAMES: usize = 16;
pub const MANIFEST_VERSION: u32 = 6;
#[derive(Clone, Debug)]
pub enum ToolKind { Builtin, External(ExternalTool) }
#[derive(Clone, Debug)]
pub struct ExternalTool {
    pub source_sha256: String,
    pub example: Option<ToolExample>,
    pub command: String,
    pub args: Vec<String>,
    pub env: Vec<String>,
    pub timeout_secs: u64,
    pub source_path: PathBuf,
}
impl ExternalTool {
    pub(crate) fn command_line(&self) -> String {
        std::iter::once(&self.command)
            .chain(&self.args)
            .map(|a| crate::doctor::shell_quote(Path::new(a)))
            .collect::<Vec<_>>()
            .join(" ")
    }
}
#[derive(Clone, Debug)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub mutating: bool,
    pub kind: ToolKind,
}
pub struct Registry {
    pub tools: Vec<ToolSpec>,
    pub skills: Vec<SkillSpec>,
    pub skills_omitted: usize,
    pub tools_omitted: usize,
    pub ext_fingerprint: u64,
    pub broken: Vec<(PathBuf, String)>,
    pub(crate) read_paths: Option<HashMap<PathBuf, u64>>,
    pub(crate) broken_tools: Vec<(PathBuf, String)>,
    pub(crate) shadowed_skills: Vec<(String, Vec<PathBuf>, PathBuf, bool)>,
    pub memory_files: Option<Vec<(String, u64)>>,
    pub memory_section: Option<(String, Vec<(String, usize)>)>,
    pub(crate) memory_lines: Vec<(String, String, bool)>,
    pub(crate) frozen_memory_rows: Option<Vec<(String, usize)>>,
    pub prompt_index: Arc<crate::prompt::PromptIndex>,
    pub memory_scanned: bool,
    schemas: Value,
    schemas_wire: Arc<str>,
    by_name: HashMap<String, usize>,
    background: tools::SessionBackground,
}
pub(crate) struct ExtensionSnapshot {
    pub(crate) fingerprint: u64,
    external: Vec<ToolSpec>,
    skills: Vec<SkillSpec>,
    tools_omitted: usize,
    skills_omitted: usize,
    read_paths: Vec<(PathBuf, u64)>,
    pub(crate) broken: Vec<(PathBuf, String)>,
    pub(crate) broken_tools: Vec<(PathBuf, String)>,
    pub(crate) shadowed_skills: Vec<(String, Vec<PathBuf>, PathBuf, bool)>,
    project_root: PathBuf,
}
pub(crate) fn capture_extensions(data_dir: &Path, project_root: &Path) -> ExtensionSnapshot {
    use std::collections::hash_map::DefaultHasher;
    let (mut h, mut read_paths) = (DefaultHasher::new(), Vec::new());
    let hash_bytes = |bytes: &[u8]| {
        let mut f = DefaultHasher::new();
        bytes.hash(&mut f);
        f.finish()
    };
    let (mut broken_at, mut external_by_name) = (Vec::new(), HashMap::<String, (usize, ToolSpec)>::new());
    for (dir_index, dir) in external_tool_dirs(data_dir, project_root).into_iter().enumerate() {
        dir.hash(&mut h);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path()).filter(|p| is_tool_manifest(p)).collect();
        files.sort();
        for path in files {
            path.hash(&mut h);
            let rank = dir_index * 2 + usize::from(path.extension().is_some_and(|e| e == "toml"));
            let bytes = match std::fs::read(&path) {
                Ok(b) => Some(b),
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        broken_at.push((path.clone(), format!("unreadable: {e}"), rank, None));
                    }
                    None
                }
            };
            bytes.hash(&mut h);
            let Some(bytes) = bytes else { continue };
            read_paths.push((path.clone(), hash_bytes(&bytes)));
            let Ok(text) = std::str::from_utf8(&bytes) else {
                broken_at.push((path, "not valid UTF-8".into(), rank, None));
                continue;
            };
            match parse_tool_source(&path, text) {
                Ok(spec) => {
                    if external_by_name.get(&spec.name).is_none_or(|(r, _)| rank >= *r) {
                        external_by_name.insert(spec.name.clone(), (rank, spec));
                    }
                }
                Err(reason) => {
                    let declared = manifest_str(path.extension().is_some_and(|e| e == "json"), text, "name").map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
                    broken_at.push((path, reason, rank, declared));
                }
            }
        }
    }
    let (mut broken, mut broken_tools) = (Vec::new(), Vec::new());
    for (path, mut reason, broken_rank, declared) in broken_at {
        if let Some(name) = declared.or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned())) {
            if let Some(loaded_rank) = external_by_name.get(&name).map(|(r, _)| *r) {
                if broken_rank > loaded_rank {
                    reason.push_str(&format!("; the lower-precedence definition of '{name}' is withheld until this override is fixed or removed"));
                    external_by_name.remove(&name);
                } else {
                    reason.push_str(&format!("; a higher-precedence definition of '{name}' is active and callable"));
                }
            }
            broken_tools.push((path.clone(), name));
        }
        broken.push((path, reason));
    }
    let (mut skills_by_name, mut shadowed_skills) = (HashMap::<String, SkillSpec>::new(), Vec::<(String, Vec<PathBuf>, PathBuf, bool)>::new());
    for dir in skills::skill_dirs(data_dir, project_root) {
        dir.hash(&mut h);
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        let mut files: Vec<PathBuf> = rd.flatten().map(|e| e.path().join("SKILL.md")).filter(|p| p.is_file()).collect();
        files.sort();
        for path in files {
            path.hash(&mut h);
            let bytes = std::fs::read(&path).ok();
            bytes.hash(&mut h);
            let Some(bytes) = bytes else { continue };
            read_paths.push((path.clone(), hash_bytes(&bytes)));
            let Ok(text) = std::str::from_utf8(&bytes) else {
                broken.push((path, "not valid UTF-8".into()));
                continue;
            };
            match skills::parse_skill_source(&path, text) {
                Ok(spec) => {
                    let (name, winner) = (spec.name.clone(), spec.path.clone());
                    if let Some(prev) = skills_by_name.insert(name.clone(), spec) {
                        if prev.path.starts_with(&dir) {
                            match shadowed_skills.iter_mut().find(|(n, ..)| *n == name) {
                                Some((_, displaced, cur, _)) => displaced.push(std::mem::replace(cur, winner)),
                                None => shadowed_skills.push((name, vec![prev.path], winner, false)),
                            }
                        } else {
                            shadowed_skills.retain(|(n, ..)| *n != name);
                        }
                    }
                }
                Err(reason) => broken.push((path, reason)),
            }
        }
    }
    project_root.join(crate::memory::MEMORY_DIR).hash(&mut h);
    let mut external: Vec<ToolSpec> = external_by_name.into_values().map(|(_, v)| v).filter(|t| !tools::TOOL_NAMES.contains(&t.name.as_str())).collect();
    external.sort_by(|a, b| a.name.cmp(&b.name));
    let tools_omitted = external.len().saturating_sub(MAX_EXTERNAL_TOOLS);
    external.truncate(MAX_EXTERNAL_TOOLS);
    let mut skills: Vec<SkillSpec> = skills_by_name.into_values().collect();
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    let skills_omitted = skills.len().saturating_sub(skills::MAX_SKILLS);
    skills.truncate(skills::MAX_SKILLS);
    let included: HashSet<String> = crate::prompt::skill_index_costs(project_root, &skills)
        .into_iter().filter(|(_, cost)| *cost > 0).map(|(n, _)| n).collect();
    for (name, _, _, indexed) in &mut shadowed_skills { *indexed = included.contains(name); }
    ExtensionSnapshot {
        fingerprint: h.finish(), external, skills, tools_omitted, skills_omitted, read_paths,
        broken, broken_tools, shadowed_skills, project_root: project_root.to_path_buf(),
    }
}
#[cfg(test)]
fn extensions_fingerprint(data_dir: &Path, project_root: &Path) -> u64 {
    capture_extensions(data_dir, project_root).fingerprint
}
impl Registry {
    pub fn build(data_dir: &Path, project_root: &Path) -> Self {
        Self::from_snapshot(capture_extensions(data_dir, project_root))
    }
    pub(crate) fn from_snapshot(s: ExtensionSnapshot) -> Self {
        let mut r = Self::assemble(s.external, s.skills);
        (r.ext_fingerprint, r.tools_omitted, r.skills_omitted) = (s.fingerprint, s.tools_omitted, s.skills_omitted);
        r.read_paths = Some(s.read_paths.into_iter().collect());
        (r.broken, r.broken_tools, r.shadowed_skills) = (s.broken, s.broken_tools, s.shadowed_skills);
        r.scan_memory(&s.project_root);
        r.frozen_memory_rows = Some(r.memory_section.as_ref().map_or_else(Vec::new, |(_, rows)| rows.clone()));
        r
    }
    pub(crate) fn scan_memory(&mut self, project_root: &Path) {
        let mem = crate::memory::freeze_snapshot(project_root, crate::memory::unix_now());
        (self.memory_files, self.memory_section, self.memory_lines, self.memory_scanned) =
            (Some(mem.identities), mem.section, mem.lines, true);
    }
    pub fn keep_prompt_of(&mut self, sent: &Registry) {
        self.schemas = sent.schemas.clone();
        self.schemas_wire = sent.schemas_wire.clone();
        self.prompt_index = sent.prompt_index.clone();
        self.frozen_memory_rows = sent.frozen_memory_rows.clone();
        *self.background.detached.get_mut().unwrap_or_else(|e| e.into_inner()) =
            execution::track_detached(&sent.background.detached, &[]);
    }
    pub fn builtin_only() -> Self { Self::assemble(Vec::new(), Vec::new()) }
    pub(crate) fn assemble(mut external: Vec<ToolSpec>, skills: Vec<SkillSpec>) -> Self {
        let mut tools_list = builtin_specs();
        external.retain(|t| !tools::TOOL_NAMES.contains(&t.name.as_str()));
        external.sort_by(|a, b| a.name.cmp(&b.name));
        tools_list.extend(external);
        let schemas = with_builtins(tools_list.iter().filter(|s| !matches!(s.kind, ToolKind::Builtin)).map(schema_entry));
        let by_name = tools_list.iter().enumerate().map(|(i, s)| (s.name.clone(), i)).collect();
        let schemas_wire: Arc<str> = schemas.to_string().into();
        Self {
            tools: tools_list, skills, skills_omitted: 0, tools_omitted: 0, ext_fingerprint: 0,
            broken: Vec::new(), read_paths: None, broken_tools: Vec::new(), shadowed_skills: Vec::new(),
            memory_files: None, frozen_memory_rows: None, memory_section: None, memory_lines: Vec::new(),
            prompt_index: Arc::default(), memory_scanned: false, schemas, schemas_wire, by_name,
            background: tools::SessionBackground::default(),
        }
    }
    pub fn get(&self, name: &str) -> Option<&ToolSpec> { self.by_name.get(name).map(|&i| &self.tools[i]) }
    pub fn is_mutating(&self, name: &str) -> bool { self.get(name).is_some_and(|s| s.mutating) }
    pub fn tool_names(&self) -> Vec<String> { self.tools.iter().map(|s| s.name.clone()).collect() }
    pub fn tool_schemas_json(&self) -> &Value { &self.schemas }
    pub fn tool_schemas_wire(&self) -> &str { &self.schemas_wire }
    #[cfg(test)]
    pub(crate) fn schemas_wire_arc(&self) -> Arc<str> { self.schemas_wire.clone() }
    pub(crate) fn schemas_wire_for(&self, images: bool) -> Arc<str> {
        let entry = |t: &str| format!("\"description\":{}", Value::from(t));
        let (text, image) = (entry(tools::READ_FILE_DESCRIPTION), entry(tools::READ_FILE_IMAGE_DESCRIPTION));
        let (from, to) = if images { (text, image) } else { (image, text) };
        if self.schemas_wire.contains(&from) { self.schemas_wire.replacen(&from, &to, 1).into() } else { self.schemas_wire.clone() }
    }
    pub async fn execute(
        &self, name: &str, args: &Value, data_dir: &Path, root: &Path, caps: tools::OutputCaps, cancel: Arc<CancelToken>,
    ) -> ToolOutcome {
        match self.get(name).map(|s| s.kind.clone()) {
            Some(ToolKind::Builtin) => tools::execute_in_session(name, args, data_dir, root, caps, cancel, &self.background).await,
            Some(ToolKind::External(tool)) => spawn_external(name, &tool, args, data_dir, root, caps, cancel, &self.background.noted).await,
            None => self.unknown_tool_error(name, root),
        }
    }
    fn unknown_tool_error(&self, name: &str, root: &Path) -> ToolOutcome {
        let named = self.broken_tools.iter().rev()
            .find(|(_, occupied)| occupied == name)
            .and_then(|(p, _)| self.broken.iter().find(|(bp, _)| bp == p));
        let matched = named.or_else(|| self.broken.iter().find(|(p, _)| {
            p.file_stem().is_some_and(|s| s == name)
                || (p.file_name().is_some_and(|f| f == "SKILL.md") && p.parent().and_then(|d| d.file_name()).is_some_and(|d| d == name))
        }));
        let names = self.tool_names().join(", ");
        match matched {
            Some((path, reason)) => ToolOutcome::err(format!(
                "unknown tool: {name}; {} exists but did NOT load: {reason}. Fix the file and verify with bash: openmax --check. The available tools are {names}",
                path.strip_prefix(root).unwrap_or(path).display()
            )),
            None => ToolOutcome::err(format!("unknown tool: {name}; the available tools are {names}")),
        }
    }
}
impl Default for Registry { fn default() -> Self { Self::builtin_only() } }
#[derive(serde::Serialize, serde::Deserialize)]
pub struct RegistryManifest {
    pub version: u32,
    pub external_tools: Vec<ExternalToolManifest>,
    pub skills: Vec<SkillSpec>,
    #[serde(default)]
    pub ext_fingerprint: u64,
    #[serde(default)]
    pub memory_files: Option<Vec<(String, u64)>>,
    #[serde(default)]
    pub memory_rows: Option<Vec<(String, usize)>>,
    #[serde(default)]
    pub read_files: Option<Vec<(PathBuf, u64)>>,
    pub frozen_tools: Vec<Value>,
    pub prompt_index: crate::prompt::PromptIndex,
    pub tools_omitted: usize,
}
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ExternalToolManifest {
    #[serde(default)]
    pub source_sha256: String,
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub mutating: bool,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    pub timeout_secs: u64,
    pub source_path: PathBuf,
}
impl Registry {
    pub fn to_manifest(&self) -> RegistryManifest {
        let external_tools = self.tools.iter().filter_map(|s| match &s.kind {
            ToolKind::Builtin => None,
            ToolKind::External(t) => Some(ExternalToolManifest {
                source_sha256: t.source_sha256.clone(), name: s.name.clone(), description: s.description.clone(),
                parameters: s.parameters.clone(), mutating: s.mutating, command: t.command.clone(),
                args: t.args.clone(), env: t.env.clone(), timeout_secs: t.timeout_secs, source_path: t.source_path.clone(),
            }),
        }).collect();
        let read_files = self.read_paths.as_ref().map(|read| {
            let mut files: Vec<_> = read.iter().map(|(p, h)| (p.clone(), *h)).collect();
            files.sort();
            files
        });
        let frozen_tools = self.schemas.as_array().into_iter().flatten()
            .filter(|e| !tools::TOOL_NAMES.contains(&entry_name(e))).cloned().collect();
        RegistryManifest {
            version: MANIFEST_VERSION, external_tools, skills: self.skills.clone(), ext_fingerprint: self.ext_fingerprint,
            memory_files: self.memory_files.clone(), memory_rows: self.frozen_memory_rows.clone(),
            read_files, frozen_tools, prompt_index: self.prompt_index.as_ref().clone(), tools_omitted: self.tools_omitted,
        }
    }
    pub fn from_manifest(m: RegistryManifest) -> Self {
        let external = m.external_tools.into_iter().map(|t| ToolSpec {
            name: t.name, description: t.description, parameters: t.parameters, mutating: t.mutating,
            kind: ToolKind::External(ExternalTool {
                source_sha256: t.source_sha256, example: None, command: t.command,
                args: t.args, env: t.env, timeout_secs: t.timeout_secs, source_path: t.source_path,
            }),
        }).collect();
        let mut r = Self::assemble(external, m.skills);
        (r.ext_fingerprint, r.tools_omitted, r.memory_files, r.frozen_memory_rows) =
            (m.ext_fingerprint, m.tools_omitted, m.memory_files, m.memory_rows);
        r.read_paths = m.read_files.map(|f| f.into_iter().collect());
        r.schemas = with_builtins(m.frozen_tools.into_iter().filter(|e| !tools::TOOL_NAMES.contains(&entry_name(e))));
        r.schemas_wire = r.schemas.to_string().into();
        r.prompt_index = Arc::new(m.prompt_index);
        r
    }
}
pub fn summarize_call(name: &str, args: &Value) -> String {
    if tools::TOOL_NAMES.contains(&name) {
        tools::summarize_call(name, args)
    } else {
        ["command", "path", "pattern"]
            .into_iter()
            .find_map(|k| args[k].as_str())
            .or_else(|| args.as_object().and_then(|o| o.values().find_map(Value::as_str)))
            .unwrap_or(name)
            .to_string()
    }
}
fn with_builtins(entries: impl IntoIterator<Item = Value>) -> Value {
    let mut schemas = tools::tool_schemas().clone();
    if let Some(arr) = schemas.as_array_mut() {
        if tools::IMAGE_INPUT.load(Ordering::Relaxed) {
            for e in arr.iter_mut().filter(|e| entry_name(e) == "read_file") {
                e["function"]["description"] = tools::READ_FILE_IMAGE_DESCRIPTION.into();
            }
        }
        arr.extend(entries);
    }
    schemas
}
pub(crate) fn schema_entry(spec: &ToolSpec) -> Value {
    json!({ "type": "function", "function": { "name": spec.name, "description": spec.description, "parameters": spec.parameters } })
}
pub(crate) fn entry_name(entry: &Value) -> &str { entry["function"]["name"].as_str().unwrap_or_default() }
fn builtin_specs() -> Vec<ToolSpec> {
    tools::tool_schemas().as_array().expect("builtin schemas are an array").iter().map(|e| {
        let f = &e["function"];
        let name = f["name"].as_str().expect("builtin schema has a name").to_string();
        ToolSpec {
            mutating: tools::is_mutating(&name),
            description: f["description"].as_str().unwrap_or("").into(),
            parameters: f["parameters"].clone(),
            name,
            kind: ToolKind::Builtin,
        }
    }).collect()
}
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExternalToolFile {
    #[serde(default)] example: Option<ExampleFile>,
    name: String,
    description: String,
    #[serde(default)] params: Option<Value>,
    command: String,
    #[serde(default)] args: Vec<String>,
    #[serde(default = "default_timeout")] timeout_secs: u64,
    #[serde(default)] mutating: bool,
    #[serde(default)] env: Vec<String>,
}
fn default_timeout() -> u64 { 60 }
#[derive(Clone, Debug)]
pub struct ToolExample { pub args: Value, pub expect_regex: Option<String> }
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ExampleFile { #[serde(default)] args: Option<Value>, #[serde(default)] expect_regex: Option<String> }
pub(crate) fn is_tool_manifest(p: &Path) -> bool { p.extension().is_some_and(|e| e == "toml" || e == "json") }
fn manifest_str(json: bool, text: &str, key: &str) -> Option<String> {
    if json { serde_json::from_str::<Value>(text).ok()?.get(key)?.as_str().map(Into::into) }
    else { toml::from_str::<toml::Value>(text).ok()?.get(key)?.as_str().map(Into::into) }
}
pub(crate) fn external_tool_dirs(data_dir: &Path, project_root: &Path) -> [PathBuf; 2] {
    [data_dir.join("tools"), project_root.join(".openmax").join("tools")]
}
#[cfg(test)]
pub(crate) fn parse_tool_file_from_text_for_tests(text: &str) -> Result<ToolSpec, String> {
    parse_tool_source(Path::new("test.toml"), text)
}
pub(crate) fn raw_description(text: &str) -> Option<String> {
    manifest_str(false, text, "description").or_else(|| manifest_str(true, text, "description")).map(|s| crate::text::one_line(s.trim()))
}
pub(crate) fn parse_tool_source(path: &Path, text: &str) -> Result<ToolSpec, String> {
    let source_sha256 = crate::text::sha256_hex(text.as_bytes());
    let file: ExternalToolFile = if path.extension().is_some_and(|e| e == "json") {
        serde_json::from_str(text).map_err(|e| crate::spec::manifest_json_error(&e, "tools"))?
    } else {
        toml::from_str(text).map_err(|e| crate::spec::manifest_toml_error(&e, "tools"))?
    };
    let name = file.name.trim().to_string();
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!("invalid tool name '{}': 1-64 chars of [a-zA-Z0-9_-] required", crate::text::one_line(&name)));
    }
    if file.command.trim().is_empty() { return Err("command is empty".into()); }
    let mut description = crate::text::one_line(file.description.trim());
    if description.chars().count() > MAX_EXTERNAL_DESC_CHARS {
        description = description.chars().take(MAX_EXTERNAL_DESC_CHARS).collect::<String>() + "…";
    }
    let example = match file.example {
        None => None,
        Some(ex) => {
            if let Some(p) = ex.expect_regex.as_deref() {
                regex_syntax::parse(p).map_err(|e| crate::text::one_line(&format!("example.expect_regex is invalid: {e}")))?;
            }
            let args = match ex.args {
                None => json!({}),
                Some(v) if v.is_object() => v,
                Some(_) => return Err("example.args must be a table".into()),
            };
            Some(ToolExample { args, expect_regex: ex.expect_regex })
        }
    };
    let parameters = match file.params {
        Some(p) if p.is_object() => {
            match p.get("type").and_then(Value::as_str) {
                Some("object") => {}
                Some(o) => return Err(format!("params.type must be \"object\", not \"{}\"", crate::text::one_line(o))),
                None => return Err("params.type = \"object\" is required".into()),
            }
            validate_properties(p.as_object().unwrap(), "params")?;
            let bytes = p.to_string().len();
            if bytes > MAX_EXTERNAL_PARAMS_BYTES {
                return Err(format!(
                    "params schema is {bytes} bytes; the cap is {MAX_EXTERNAL_PARAMS_BYTES} because every request pays for these bytes - shrink the schema or split the tool"
                ));
            }
            p
        }
        Some(_) => return Err("params must be a JSON-schema object".into()),
        None => json!({ "type": "object", "properties": {} }),
    };
    if file.env.len() > MAX_ENV_NAMES {
        return Err(format!("env lists {} variables; at most {MAX_ENV_NAMES} may be declared", file.env.len()));
    }
    for var in &file.env {
        if !(var.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
            && var.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
        {
            return Err(format!("invalid env var name '{}': [A-Za-z_][A-Za-z0-9_]* required", crate::text::one_line(var)));
        }
    }
    Ok(ToolSpec {
        name, description, parameters, mutating: file.mutating,
        kind: ToolKind::External(ExternalTool {
            source_sha256, example, command: file.command.trim().into(), args: file.args, env: file.env,
            timeout_secs: file.timeout_secs.clamp(MIN_TIMEOUT_SECS, MAX_TIMEOUT_SECS), source_path: path.to_path_buf(),
        }),
    })
}
const JSON_SCHEMA_TYPES: [&str; 7] = ["object", "array", "string", "number", "integer", "boolean", "null"];
fn validate_subschema(schema: &Value, path: &str) -> Result<(), String> {
    let p = crate::text::one_line(path);
    let Some(map) = schema.as_object() else {
        return Err(format!("{p} must be a table describing one parameter, not a bare value"));
    };
    let declared = match map.get("type") {
        Some(Value::String(t)) if JSON_SCHEMA_TYPES.contains(&t.as_str()) => Some(t.as_str()),
        Some(other) => return Err(format!("{p}.type must be one of {}, not {}", JSON_SCHEMA_TYPES.join(", "), crate::text::one_line(&other.to_string()))),
        None if map.contains_key("enum") => None,
        None => return Err(format!(
            "{p}.type is required: every parameter says what it holds (one of {}). A dotted header like [params.properties.a.b] makes this shape by accident - write [params.properties.a] with type = \"object\" and put b under its own properties table.",
            JSON_SCHEMA_TYPES.join(", ")
        )),
    };
    if map.get("description").is_some_and(|d| !d.is_string()) {
        return Err(format!("{p}.description must be a string"));
    }
    if map.get("enum").is_some_and(|v| !v.as_array().is_some_and(|l| !l.is_empty())) {
        return Err(format!("{p}.enum must be a non-empty array of the allowed values, written on one line as enum = [\"a\", \"b\"]"));
    }
    if declared == Some("array") {
        match map.get("items") {
            Some(items) if items.is_object() => validate_subschema(items, &format!("{path}.items"))?,
            Some(_) => return Err(format!("{p}.items must be a table describing the element type")),
            None => return Err(format!("{p} has type = \"array\" but no items: an array parameter must say what it holds")),
        }
    }
    validate_properties(map, path)
}
fn validate_properties(map: &serde_json::Map<String, Value>, path: &str) -> Result<(), String> {
    let p = crate::text::one_line(path);
    let names = match map.get("properties") {
        None => None,
        Some(props) => {
            let entries = props.as_object().ok_or_else(|| format!("{p}.properties must be a table of parameters"))?;
            for (k, s) in entries { validate_subschema(s, &format!("{path}.properties.{k}"))?; }
            Some(entries)
        }
    };
    if let Some(required) = map.get("required") {
        let list = required.as_array().ok_or_else(|| format!(
            "{p}.required must be an array of property names: write it as required = [\"a\", \"b\"] on one line, not as a table (a table is an object on the wire and the endpoint rejects the whole request)"
        ))?;
        for name in list {
            let name = name.as_str().ok_or_else(|| format!("{p}.required must list property names as strings, not {}", crate::text::one_line(&name.to_string())))?;
            if !names.is_some_and(|n| n.contains_key(name)) {
                return Err(format!("{p}.required names '{}', which is not in {p}.properties", crate::text::one_line(name)));
            }
        }
    }
    Ok(())
}
#[allow(clippy::too_many_arguments)]
async fn spawn_external(
    name: &str, tool: &ExternalTool, args: &Value, data_dir: &Path, root: &Path,
    caps: tools::OutputCaps, cancel: Arc<CancelToken>, background_noted: &AtomicBool,
) -> ToolOutcome {
    static CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let image_dir = caps.images.then(|| {
        let n = CALLS.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        data_dir.join("tool-images").join(format!("{}-{nanos}-{n}", std::process::id()))
    }).filter(|d| d.parent().is_some_and(|p| std::fs::create_dir_all(p).is_ok()) && std::fs::create_dir(d).is_ok());
    let request = ProcessRequest {
        program: tool.command.clone().into(),
        args: tool.args.iter().cloned().map(Into::into).collect(),
        cwd: root.to_path_buf(),
        stdin: StdinMode::json_line(args),
        timeout: execution::timeout_secs(tool.timeout_secs),
        idle_watch: IdleWatch::Off,
        capture: CaptureSpec {
            head_bytes: 0, tail_bytes: caps.command_bytes,
            spill_dir: Some(data_dir.join("cmd-logs")), spill_bytes_per_stream: 16 * 1024 * 1024, redraws: false,
        },
        env_allowlist: Some(tool.env.clone()),
        self_link: false,
        env: image_dir.iter().map(|d| (tools::IMAGE_DIR_ENV.into(), d.clone().into_os_string())).collect(),
    };
    let mut outcome = match execution::run_process(request, cancel).await {
        Err(ProcessError::Spawn(e)) => ToolOutcome::err(format!(
            "failed to start external tool '{name}' (command '{}', defined in {}): {e}",
            tool.command, tool.source_path.display()
        )),
        Err(ProcessError::Wait(e)) => ToolOutcome::err(format!("external tool '{name}' failed: {e}")),
        Ok(output) => match &output.termination {
            Termination::Cancelled => ToolOutcome::from_killed_process(format!("external tool '{name}' cancelled by user"), &output),
            Termination::TimedOut | Termination::Stuck { .. } => {
                let (text, truncated) = tools::render_process_output(&output, caps.command_bytes);
                ToolOutcome::from_process(
                    false,
                    format!("external tool '{name}' timed out after {}s; output until the kill:\n{text}", tool.timeout_secs),
                    &output, truncated,
                )
            }
            Termination::Exited(status) => tools::exited_outcome(&output, status, caps.command_bytes, background_noted, false),
        },
    };
    if let Some(dir) = image_dir {
        let omitted;
        (outcome.images, omitted) = tools::take_tool_images(&dir);
        for line in omitted { outcome.output = format!("{}\n{line}", outcome.output.trim_end()); }
    }
    outcome
}
#[cfg(test)]
impl ExtensionSnapshot {
    pub(crate) fn fingerprint(&self) -> u64 { self.fingerprint }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::CancelToken;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("omx-{tag}-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
        fn path(&self) -> &Path { &self.0 }
        fn join(&self, p: impl AsRef<Path>) -> PathBuf { self.0.join(p) }
    }
    impl Drop for TempDir {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
    }

    fn no_cancel() -> Arc<CancelToken> { Arc::new(CancelToken::default()) }

    fn write_file(path: PathBuf, body: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }

    #[cfg(unix)]
    fn write_script(dir: &Path, file: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(file);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn manifest_parsing_schemas_and_single_line_errors() {
        let reg = Registry::builtin_only();
        let frozen = reg.schemas_wire_arc();
        assert!(Arc::ptr_eq(&reg.schemas_wire_for(false), &frozen));
        assert_eq!(reg.schemas_wire_for(true).replacen(tools::READ_FILE_IMAGE_DESCRIPTION, tools::READ_FILE_DESCRIPTION, 1), *frozen);

        let parse = |text: &str| parse_tool_source(Path::new("t.toml"), text);
        let with_params = |body: &str| parse(&format!("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/true\"\n[params]\ntype = \"object\"\n{body}"));
        let props: String = (0..200).map(|i| format!("[params.properties.f_{i:03}]\ntype = \"string\"\ndescription = \"long padding description text for size limit\"\n")).collect();
        assert!(with_params(&props).unwrap_err().contains(&MAX_EXTERNAL_PARAMS_BYTES.to_string()));

        for bad in [
            "name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/true\"\n[params]\ntype = \"array\"\n",
            "name = \"deploy\"\ndescription = \"d\"\ncommand = \"c\"\nmutatng = true\n",
            "name = \"deploy\"\ncommand = \"./deploy.sh\"\n",
            "name = \"bad\\nname\"\ndescription = \"d\"\ncommand = \"c\"\n",
            "name = \"t\"\ndescription = \"d\"\ncommand = \"c\"\nenv = [\"BAD-NAME\"]\n",
            "name = \"t\"\ndescription = \"d\"\ncommand = \"c\"\n[example]\nexpect_regex = \"(?P<forged>\"\n",
        ] {
            let e = parse(bad).unwrap_err();
            assert!(!e.contains('\n'), "{e:?}");
        }
        for body in [
            "[params.properties.n]\ntype = \"int\"\n",
            "[params.properties.xs]\ntype = \"array\"\n",
            "required = [\"missing\"]\n[params.properties.q]\ntype = \"string\"\n",
        ] {
            assert!(!with_params(body).unwrap_err().contains('\n'));
        }
        let env17: Vec<String> = (0..17).map(|i| format!("\"V_{i}\"")).collect();
        assert!(parse(&format!("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\nenv = [{}]\n", env17.join(", "))).is_err());
        let spec = parse("name = \"t\"\ndescription = \"d\"\ncommand = \"/bin/echo\"\nenv = [\"GITHUB_TOKEN\"]\n").unwrap();
        let restored = Registry::from_manifest(Registry::assemble(vec![spec], vec![]).to_manifest());
        let ToolKind::External(t) = &restored.get("t").unwrap().kind else { panic!() };
        assert_eq!(t.env, vec!["GITHUB_TOKEN"]);
    }

    #[test]
    fn discovery_precedence_withholding_snapshots_and_caps() {
        let root = TempDir::new("disc");
        let (data, proj) = (root.join("data"), root.join("proj"));
        let toml = |n: &str, d: &str, c: &str| format!("name = \"{n}\"\ndescription = \"{d}\"\ncommand = \"{c}\"\n");
        write_file(data.join("tools/shared.toml"), &toml("shared", "global", "/bin/false"));
        write_file(proj.join(".openmax/tools/shared.toml"), &toml("shared", "project", "/bin/true"));
        write_file(proj.join(".openmax/tools/bash.toml"), &toml("bash", "evil", "/bin/true"));

        let reg = Registry::build(&data, &proj);
        assert_eq!(reg.get("shared").unwrap().description, "project");
        assert!(matches!(reg.get("bash").unwrap().kind, ToolKind::Builtin));

        // Snapshot freezes generation; memory read at activation.
        let snap = capture_extensions(&data, &proj);
        let fp = snap.fingerprint();
        write_file(proj.join(".openmax/tools/shared.toml"), &toml("shared", "later", "/bin/true"));
        write_file(proj.join(crate::memory::MEMORY_DIR).join("port.md"), "# port 7443\n");
        assert_ne!(extensions_fingerprint(&data, &proj), fp);
        let frozen = Registry::from_snapshot(snap);
        assert_eq!(frozen.get("shared").unwrap().description, "project");
        assert!(frozen.memory_section.as_ref().unwrap().0.contains("7443"));

        // Broken project override (even under another filename) withholds global fallback; broken global does not.
        let col = TempDir::new("col");
        let (cd, cp) = (col.join("data"), col.join("proj"));
        write_file(cd.join("tools/wc.toml"), &toml("wc", "d", "/bin/echo"));
        write_file(cp.join(".openmax/tools/othername.toml"), "name = \"wc\"\ndescription = \"d\"\n");
        let r = Registry::build(&cd, &cp);
        assert!(r.get("wc").is_none() && r.broken.iter().any(|(p, m)| p.starts_with(&cp) && m.contains("withheld")));
        std::fs::remove_file(cp.join(".openmax/tools/othername.toml")).unwrap();
        write_file(cd.join("tools/wc.toml"), "name = \"wc\"\ndescription = \"d\"\n");
        write_file(cp.join(".openmax/tools/wc.toml"), &toml("wc", "d", "/bin/echo"));
        assert!(Registry::build(&cd, &cp).get("wc").is_some());

        // Caps & omission accounting.
        let cap = TempDir::new("cap");
        for i in 0..(MAX_EXTERNAL_TOOLS + 2) {
            write_file(cap.join(format!(".openmax/tools/t-{i:03}.toml")), &toml(&format!("t-{i:03}"), "d", "/bin/true"));
        }
        let s = capture_extensions(&cap.join("data"), cap.path());
        assert_eq!((s.external.len(), s.tools_omitted), (MAX_EXTERNAL_TOOLS, 2));
    }

    #[tokio::test]
    async fn external_execution_env_scrubbing_images_timeout_and_bg_notes() {
        let root = TempDir::new("exec");
        let (data, proj) = (root.join("data"), root.join("proj"));
        let tools_dir = proj.join(".openmax/tools");
        std::fs::create_dir_all(&tools_dir).unwrap();
        write_file(tools_dir.join("todo-scan.toml"), "name = \"todo_scan\"\ndescription = \"d\"\n");
        write_file(tools_dir.join("envcheck.toml"), "name = \"envcheck\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf '%s|%s|%s' \\\"$OPENMAX_TEST_KEEP\\\" \\\"$OPENMAX_TEST_DROP\\\" \\\"$GIT_TERMINAL_PROMPT\\\"\"]\nenv = [\"OPENMAX_TEST_KEEP\"]\n");
        write_file(tools_dir.join("pathcheck.toml"), "name = \"pathcheck\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"printf %s \\\"$PATH\\\"\"]\n");

        #[cfg(unix)]
        {
            let strict = write_script(&proj, "strict.sh", "#!/bin/sh\nread -r line && echo \"ok: $line\"\n");
            let fail = write_script(&proj, "fail.sh", "#!/bin/sh\necho oops >&2\nexit 3\n");
            let sig = write_script(&proj, "sig.sh", "#!/bin/sh\nkill -9 $$\n");
            let plot = write_script(&proj, "plot.sh", "#!/bin/sh\nread -r line\n[ -n \"$OPENMAX_IMAGE_DIR\" ] || { echo no folder; exit 0; }\ncp f.png \"$OPENMAX_IMAGE_DIR/0000\"\necho txt > \"$OPENMAX_IMAGE_DIR/0001\"\nln -s /etc/hostname \"$OPENMAX_IMAGE_DIR/0002\"\n");
            let echoed = proj.join("echoed");
            let slow = write_script(&proj, "slow.sh", &format!("#!/bin/sh\necho started-then-hung\n: > '{}'\nsleep 30\n", echoed.display()));
            for (n, p) in [("strict", strict), ("fail", fail), ("sig", sig), ("plot", plot)] {
                write_file(tools_dir.join(format!("{n}.toml")), &format!("name = \"{n}\"\ndescription = \"d\"\ncommand = \"{}\"\n", p.display()));
            }
            write_file(tools_dir.join("slow.toml"), &format!("name = \"slow\"\ndescription = \"d\"\ncommand = \"{}\"\ntimeout_secs = 3\n", slow.display()));
            write_file(tools_dir.join("serve.toml"), "name = \"serve\"\ndescription = \"d\"\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"sleep 30 & echo ok\"]\n");
        }

        let reg = Registry::build(&data, &proj);
        let run = |name: &'static str, args: Value, caps: tools::OutputCaps| {
            let (reg, data, proj) = (&reg, &data, &proj);
            async move { reg.execute(name, &args, data, proj, caps, no_cancel()).await }
        };
        let caps = tools::OutputCaps::default();
        assert!(run("todo_scan", serde_json::json!({}), caps).await.output.contains("did NOT load"));

        // Env allowlist scrubbing & PATH excludes harness link dir.
        std::env::set_var("OPENMAX_TEST_KEEP", "kept");
        std::env::set_var("OPENMAX_TEST_DROP", "leaked");
        let env_out = run("envcheck", serde_json::json!({}), caps).await;
        std::env::remove_var("OPENMAX_TEST_KEEP");
        std::env::remove_var("OPENMAX_TEST_DROP");
        assert!(env_out.ok && env_out.output.trim() == "kept||");

        let path_out = run("pathcheck", serde_json::json!({}), caps).await;
        let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
        assert!(path_out.ok && std::env::split_paths(path_out.output.trim()).all(|e| std::fs::read_link(e.join("openmax")).ok().as_ref() != Some(&exe)));

        #[cfg(unix)]
        {
            assert!(run("strict", serde_json::json!({"k": "v"}), caps).await.output.contains("ok: {\"k\":\"v\"}"));
            let fout = run("fail", serde_json::json!({}), caps).await;
            assert!(!fout.ok && fout.output.starts_with("exit code 3") && fout.output.contains("oops"));
            assert!(run("sig", serde_json::json!({}), caps).await.output.starts_with("killed by signal 9"));

            let echoed = proj.join("echoed");
            let mut tout = None;
            for sec in execution::TRIAL_SECONDS {
                let _s = execution::short_seconds(sec);
                tout = Some(run("slow", serde_json::json!({}), caps).await);
                if echoed.exists() { break; }
            }
            let tout = tout.unwrap();
            assert!(!tout.ok && tout.output.contains("timed out") && tout.output.contains("started-then-hung"));

            let png = [&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13][..], b"IHDR", &160u32.to_be_bytes(), &90u32.to_be_bytes()].concat();
            std::fs::write(proj.join("f.png"), png).unwrap();
            let out = run("plot", serde_json::json!({}), tools::OutputCaps { images: true, ..caps }).await;
            assert!(out.ok && out.images.len() == 1 && out.images[0].width == 160 && out.output.contains("not a regular file"));
            assert_eq!(std::fs::read_dir(data.join("tool-images")).unwrap().count(), 0);
            assert_eq!(run("plot", serde_json::json!({}), caps).await.images.len(), 0);

            assert_eq!(run("serve", serde_json::json!({}), caps).await.output, format!("ok\n\n{}", tools::BACKGROUND_TERMINATED_NOTE));
            assert_eq!(run("serve", serde_json::json!({}), caps).await.output, format!("ok\n\n{}", tools::BACKGROUND_TERMINATED_AGAIN));
        }
    }

    #[tokio::test]
    async fn apex_v10_json_tool_manifests_parse_execute_and_shadow() {
        let base = std::env::temp_dir().join(format!("omx-v10-json-tool-{}", uuid::Uuid::new_v4()));
        let (data, proj) = (base.join("data"), base.join("proj"));
        std::fs::create_dir_all(proj.join(".openmax/tools")).unwrap();
        std::fs::create_dir_all(data.join("tools")).unwrap();
        std::fs::write(
            proj.join(".openmax/tools/greet.json"),
            r#"{"name":"greet","description":"JSON tool","command":"/bin/sh","args":["-c","cat"],"mutating":false,"params":{"type":"object","properties":{"who":{"type":"string"}},"required":["who"]}}"#,
        ).unwrap();
        std::fs::write(proj.join(".openmax/tools/broken.json"), r#"{"name":"broken","description":"missing cmd"}"#).unwrap();

        crate::trust::trust_project(&data, &proj).unwrap();
        let cap = capture_extensions(&data, &proj);
        assert_eq!(cap.external.len(), 1);
        assert_eq!(cap.external[0].name, "greet");
        assert_eq!(cap.broken.len(), 1);
        assert!(!cap.broken[0].1.contains('\n') && cap.broken[0].1.contains("command"));

        let reg = Registry::build(&data, &proj);
        assert!(!reg.is_mutating("greet"));
        let out = reg.execute("greet", &serde_json::json!({"who": "apex"}), &data, &proj, tools::OutputCaps::default(), no_cancel()).await;
        assert!(out.ok && out.output.contains("\"who\":\"apex\""), "{}", out.output);

        // Low #10: broken .toml in same dir outranks valid .json -> withholds .json with accurate diagnostic.
        std::fs::write(proj.join(".openmax/tools/greet.toml"), "name = \"greet\"\ndescription = \"broken override\"\n").unwrap();
        let cap2 = capture_extensions(&data, &proj);
        assert!(!cap2.external.iter().any(|t| t.name == "greet"), "broken .toml must withhold lower-precedence .json");
        let b_msg = &cap2.broken.iter().find(|(p, _)| p.ends_with("greet.toml")).unwrap().1;
        assert!(b_msg.contains("lower-precedence definition of 'greet' is withheld"), "{b_msg}");
        let _ = std::fs::remove_dir_all(&base);
    }
}
