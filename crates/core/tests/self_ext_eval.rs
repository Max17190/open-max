#![allow(clippy::disallowed_methods)]
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use open_max_core::config::ApprovalMode;
use open_max_core::doctor::validate_written_paths;
use open_max_core::hooks::{Hooks, PreToolResult};
use open_max_core::permissions::{PermissionDecision, Permissions};
use open_max_core::registry::Registry;
use open_max_core::spec;
use open_max_core::state::CancelToken;
use open_max_core::tools::OutputCaps;
use serde_json::json;

static ENV_TEST_LOCK: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

struct TempProj {
    root: PathBuf,
    data: PathBuf,
}

impl TempProj {
    fn new(tag: &str) -> Self {
        let base = std::env::temp_dir().join(format!("omx-se-{tag}-{}", uuid::Uuid::new_v4()));
        let (root, data) = (base.join("proj"), base.join("data"));
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&data).unwrap();
        Self { root, data }
    }
    fn write(&self, rel: &str, body: &str) -> PathBuf {
        let p = self.root.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(&p, body).unwrap();
        p
    }
    fn write_global(&self, rel: &str, body: &str) -> PathBuf {
        let p = self.data.join(rel);
        if let Some(par) = p.parent() {
            fs::create_dir_all(par).unwrap();
        }
        fs::write(&p, body).unwrap();
        p
    }
    fn registry(&self) -> Registry {
        Registry::build(&self.data, &self.root)
    }
    fn hooks(&self) -> Hooks {
        Hooks::discover(&self.root, &self.data)
    }
    fn perms(&self, mode: ApprovalMode) -> Permissions {
        Permissions::discover_for_mode(&self.root, &self.data, mode)
    }
}

impl Drop for TempProj {
    fn drop(&mut self) {
        if let Some(p) = self.root.parent() {
            let _ = fs::remove_dir_all(p);
        }
    }
}

fn caps(images: bool) -> OutputCaps {
    let mut c = OutputCaps::default();
    c.images = images;
    c
}

fn cancel() -> Arc<CancelToken> {
    Arc::new(CancelToken::default())
}

// Minimal valid 1x1 PNG (67 bytes), base64-encoded.
const TINY_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR4nGP4z8DwHwAFAAH/iZk9HQAAAABJRU5ErkJggg==";

#[tokio::test]
async fn single_file_py_tool_warm_default_and_synthesized_schema() {
    let t = TempProj::new("py-warm");
    t.write(
        ".openmax/tools/adder.py",
        concat!(
            "# @openmax {\"description\": \"Add two ints\"}\n",
            "import os\n",
            "def run(a: int, b: int = 10) -> str:\n",
            "    print('trace')\n",
            "    return f'{a + b}:{os.getpid()}'\n",
        ),
    );
    let reg = t.registry();
    let spec = reg.get("adder").expect("adder tool loaded");
    assert_eq!(spec.parameters["properties"]["a"]["type"], "integer");
    assert_eq!(spec.parameters["properties"]["b"]["type"], "integer");
    assert_eq!(spec.parameters["required"], json!(["a"]));

    let r1 = reg.execute("adder", &json!({"a": 5}), &t.data, &t.root, caps(false), cancel()).await;
    let r2 = reg.execute("adder", &json!({"a": 5, "b": 7}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r2.ok, "r1={}:{} r2={}:{}", r1.ok, r1.output, r2.ok, r2.output);
    let lines1: Vec<&str> = r1.output.lines().collect();
    let lines2: Vec<&str> = r2.output.lines().collect();
    assert_eq!(lines1[0], "trace");
    assert!(lines1[1].starts_with("15:"));
    assert!(lines2[1].starts_with("12:"));
    let pid1 = lines1[1].split(':').nth(1).unwrap();
    let pid2 = lines2[1].split(':').nth(1).unwrap();
    assert_eq!(pid1, pid2, "warm worker should reuse PID across calls");
}

#[tokio::test]
async fn single_file_py_tool_image_dir_attachment() {
    let t = TempProj::new("py-img");
    t.write(
        ".openmax/tools/plot.py",
        &format!(
            concat!(
                "# @openmax {{\"description\": \"Emit an image\"}}\n",
                "import base64, os\n",
                "def run() -> str:\n",
                "    d = os.environ['OPENMAX_IMAGE_DIR']\n",
                "    with open(os.path.join(d, 'chart.png'), 'wb') as f:\n",
                "        f.write(base64.b64decode('{TINY_PNG_B64}'))\n",
                "    return 'plotted'\n",
            ),
            TINY_PNG_B64 = TINY_PNG_B64
        ),
    );
    let reg = t.registry();
    let r = reg.execute("plot", &json!({}), &t.data, &t.root, caps(true), cancel()).await;
    assert!(r.ok, "plot failed: {}", r.output);
    assert_eq!(r.output.trim(), "plotted");
    assert_eq!(r.images.len(), 1);
    assert_eq!(r.images[0].mime, "image/png");
}

#[tokio::test]
async fn single_file_py_tool_isolate_spawns_fresh_pid() {
    let t = TempProj::new("py-iso");
    t.write(
        ".openmax/tools/iso_pid.py",
        concat!(
            "# @openmax {\"description\": \"Isolated PID\", \"isolate\": true}\n",
            "import os\n",
            "def run() -> str:\n",
            "    return str(os.getpid())\n",
        ),
    );
    let reg = t.registry();
    let r1 = reg.execute("iso_pid", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let r2 = reg.execute("iso_pid", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r2.ok, "r1={}:{} r2={}:{}", r1.ok, r1.output, r2.ok, r2.output);
    assert_ne!(r1.output.trim(), r2.output.trim(), "isolate=true must spawn fresh process");
}

#[tokio::test]
async fn single_file_sh_and_bash_tools_no_chmod_required() {
    let t = TempProj::new("sh-bash");
    t.write(
        ".openmax/tools/greet_sh.sh",
        concat!(
            "# @openmax {\"description\": \"Greet via sh\", \"params\": {\"who\": \"string\"}}\n",
            "cat\n",
        ),
    );
    t.write(
        ".openmax/tools/greet_bash.bash",
        concat!(
            "# @openmax {\"description\": \"Greet via bash\", \"params\": {\"who\": \"string\"}}\n",
            "read -r line\n",
            "echo \"bash:$line\"\n",
        ),
    );
    let reg = t.registry();
    let r1 = reg.execute("greet_sh", &json!({"who": "sh"}), &t.data, &t.root, caps(false), cancel()).await;
    let r2 = reg.execute("greet_bash", &json!({"who": "bash"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r1.output.contains("\"who\":\"sh\""), "r1={}:{}", r1.ok, r1.output);
    assert!(r2.ok && r2.output.contains("bash:") && r2.output.contains("\"who\":\"bash\""), "r2={}:{}", r2.ok, r2.output);
}

#[tokio::test]
async fn single_file_js_cjs_and_mjs_esm_warm_tools() {
    let t = TempProj::new("js-mjs");
    t.write(
        ".openmax/tools/cjs_echo.js",
        concat!(
            "// @openmax {\"description\": \"CJS warm tool\", \"params\": {\"msg\": \"string\"}}\n",
            "const fs = require('fs');\n",
            "module.exports.run = ({ msg }) => {\n",
            "  console.log('captured');\n",
            "  try { fs.writeSync(1, 'RAW_FD1_POLLUTION\\n'); } catch {}\n",
            "  return `cjs:${msg}:${process.pid}`;\n",
            "};\n",
        ),
    );
    t.write(
        ".openmax/tools/esm_echo.mjs",
        concat!(
            "// @openmax {\"description\": \"ESM warm tool\", \"params\": {\"msg\": \"string\"}}\n",
            "export async function run({ msg }) {\n",
            "  return `esm:${msg}:${process.pid}`;\n",
            "}\n",
        ),
    );
    let reg = t.registry();
    let c1 = reg.execute("cjs_echo", &json!({"msg": "a"}), &t.data, &t.root, caps(false), cancel()).await;
    let c2 = reg.execute("cjs_echo", &json!({"msg": "b"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(c1.ok && c2.ok, "c1={}:{} c2={}:{}", c1.ok, c1.output, c2.ok, c2.output);
    assert!(!c1.output.contains("RAW_FD1_POLLUTION"));
    assert!(c1.output.contains("captured") && c1.output.contains("cjs:a:"));
    let pid1 = c1.output.trim().rsplit(':').next().unwrap();
    let pid2 = c2.output.trim().rsplit(':').next().unwrap();
    assert_eq!(pid1, pid2, "warm Node worker should reuse PID");

    let e1 = reg.execute("esm_echo", &json!({"msg": "hi"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(e1.ok && e1.output.trim().starts_with("esm:hi:"), "e1={}:{}", e1.ok, e1.output);
}

#[test]
fn helper_scripts_without_openmax_header_ignored_everywhere() {
    let t = TempProj::new("helpers");
    t.write(".openmax/tools/util.py", "def helper(x):\n    return x * 2\n");
    t.write(".openmax/tools/lib.sh", "echo helper\n");
    t.write(".openmax/hooks/common.js", "module.exports = { x: 1 };\n");
    let reg = t.registry();
    assert!(reg.get("util").is_none() && reg.get("lib").is_none());
    assert!(reg.broken.is_empty(), "broken={:?}", reg.broken);
    let hooks = t.hooks();
    assert!(hooks.is_empty(), "hooks should ignore helper scripts");
}

#[test]
fn multiline_openmax_header_and_unclosed_header_error() {
    let t = TempProj::new("multiline-hdr");
    t.write(
        ".openmax/tools/multi.py",
        concat!(
            "#!/usr/bin/env python3\n",
            "# @openmax {\n",
            "#   \"name\": \"multi_tool\",\n",
            "#   \"description\": \"Multiline header works\",\n",
            "#   \"mutating\": false\n",
            "# }\n",
            "def run(x: str) -> str:\n",
            "    return x\n",
        ),
    );
    t.write(
        ".openmax/tools/bad_hdr.py",
        concat!(
            "# @openmax {\n",
            "#   \"description\": \"missing closing brace\"\n",
            "def run(): pass\n",
        ),
    );
    let reg = t.registry();
    assert!(reg.get("multi_tool").is_some());
    assert_eq!(reg.broken.len(), 1);
    assert!(reg.broken[0].1.contains("unclosed @openmax JSON header"), "got: {:?}", reg.broken);
}

#[test]
fn tool_precedence_toml_over_json_over_script_and_project_over_global() {
    let t = TempProj::new("prec");
    t.write_global(
        "tools/dup.toml",
        "name = \"dup\"\ndescription = \"global toml\"\ncommand = \"true\"\n",
    );
    t.write(
        ".openmax/tools/dup.py",
        "# @openmax {\"name\": \"dup\", \"description\": \"project py\"}\ndef run(): return 'py'\n",
    );
    assert_eq!(t.registry().get("dup").unwrap().description, "project py");

    t.write(
        ".openmax/tools/dup.json",
        "{\"name\": \"dup\", \"description\": \"project json\", \"command\": \"true\"}",
    );
    assert_eq!(t.registry().get("dup").unwrap().description, "project json");

    t.write(
        ".openmax/tools/dup.toml",
        "name = \"dup\"\ndescription = \"project toml\"\ncommand = \"true\"\n",
    );
    assert_eq!(t.registry().get("dup").unwrap().description, "project toml");

    // Broken higher-precedence .toml withholds lower-precedence .json/.py
    t.write(".openmax/tools/dup.toml", "name = \"dup\"\nnot valid toml = [\n");
    let reg = t.registry();
    assert!(reg.get("dup").is_none(), "broken override must withhold lower-precedence tool");
    assert!(reg.broken.iter().any(|(_, r)| r.contains("withheld")));
}

#[test]
fn python_signature_synthesis_covers_all_annotations_and_defaults() {
    let t = TempProj::new("py-sig");
    t.write(
        ".openmax/tools/rich.py",
        concat!(
            "# @openmax {\"description\": \"Rich signature\"}\n",
            "from typing import Any, Literal, Optional\n",
            "def run(\n",
            "    path: str,  # file path\n",
            "    count: int,\n",
            "    ratio: float = 0.5,\n",
            "    flag: bool = False,\n",
            "    nums: list[int] = [],\n",
            "    meta: dict[str, Any] = {},\n",
            "    opt_pipe: str | None = None,\n",
            "    opt_ty: Optional[int] = None,\n",
            "    mode: Literal[\"fast\", \"slow\"] = \"fast\",\n",
            "    inferred_int = 42,\n",
            "    inferred_bool = True,\n",
            "    inferred_list = ['a'],\n",
            "    inferred_dict = {'k': 1},\n",
            "    *args,\n",
            "    **kwargs,\n",
            ") -> str:\n",
            "    return path\n",
        ),
    );
    let reg = t.registry();
    let p = &reg.get("rich").expect("rich loaded").parameters;
    let props = &p["properties"];
    assert_eq!(props["path"]["type"], "string");
    assert_eq!(props["count"]["type"], "integer");
    assert_eq!(props["ratio"]["type"], "number");
    assert_eq!(props["flag"]["type"], "boolean");
    assert_eq!(props["nums"], json!({"type": "array", "items": {"type": "integer"}}));
    assert_eq!(props["meta"]["type"], "object");
    assert_eq!(props["opt_pipe"]["type"], "string");
    assert_eq!(props["opt_ty"]["type"], "integer");
    assert_eq!(props["mode"], json!({"enum": ["fast", "slow"]}));
    assert_eq!(props["inferred_int"]["type"], "integer");
    assert_eq!(props["inferred_bool"]["type"], "boolean");
    assert_eq!(props["inferred_list"]["type"], "array");
    assert_eq!(props["inferred_dict"]["type"], "object");
    assert_eq!(p["required"], json!(["path", "count"]));
}

#[test]
fn parameter_shorthand_desugaring_and_full_schema_preserved() {
    let t = TempProj::new("shorthand");
    t.write(
        ".openmax/tools/short.json",
        r#"{"name":"short","description":"Shorthand test","command":"true","params":{"path":"string: Target dir","limit?":"int","tags?":"str[]"}}"#,
    );
    t.write(
        ".openmax/tools/full.json",
        r#"{"name":"full","description":"Full schema","command":"true","params":{"type":"object","properties":{"q":{"type":"string"}},"required":["q"]}}"#,
    );
    t.write(
        ".openmax/tools/bad.json",
        r#"{"name":"bad","description":"Bad params","command":"true","params":{"type":"array"}}"#,
    );
    let reg = t.registry();
    let sp = &reg.get("short").unwrap().parameters;
    assert_eq!(sp["type"], "object");
    assert_eq!(sp["properties"]["path"], json!({"type": "string", "description": "Target dir"}));
    assert_eq!(sp["properties"]["limit"], json!({"type": "integer"}));
    assert_eq!(sp["properties"]["tags"], json!({"type": "array", "items": {"type": "string"}}));
    assert_eq!(sp["required"], json!(["path"]));

    let fp = &reg.get("full").unwrap().parameters;
    assert_eq!(fp["properties"]["q"]["type"], "string");
    assert_eq!(fp["required"], json!(["q"]));

    assert!(reg.get("bad").is_none());
    assert!(reg.broken.iter().any(|(p, r)| p.ends_with("bad.json") && r.contains("params.type must be \"object\"")));
}

#[test]
fn parameters_alias_accepted_in_json_script_and_toml_and_both_rejected() {
    let t = TempProj::new("params-alias");
    t.write(
        ".openmax/tools/jtool.json",
        r#"{"name":"jtool","description":"JSON alias","command":"true","parameters":{"x":"integer"}}"#,
    );
    t.write(
        ".openmax/tools/stool.sh",
        "# @openmax {\"description\":\"Script alias\",\"parameters\":{\"y\":\"string\"}}\ncat\n",
    );
    t.write(
        ".openmax/tools/ttool.toml",
        "name = \"ttool\"\ndescription = \"TOML forgiving\"\ncommand = \"true\"\n[parameters]\ntype = \"object\"\n",
    );
    t.write(
        ".openmax/tools/both.json",
        r#"{"name":"both","description":"Both","command":"true","params":{"x":"string"},"parameters":{"y":"string"}}"#,
    );
    let reg = t.registry();
    assert_eq!(reg.get("jtool").unwrap().parameters["properties"]["x"]["type"], "integer");
    assert_eq!(reg.get("stool").unwrap().parameters["properties"]["y"]["type"], "string");
    assert_eq!(reg.get("ttool").unwrap().parameters["type"], "object");
    assert!(reg.broken.iter().any(|(p, r)| p.ends_with("both.json") && r.contains("either params or parameters")));
}

#[test]
fn near_miss_field_hints_and_toml_regex_escape_tip() {
    let t = TempProj::new("hints");
    t.write(".openmax/tools/typo1.toml", "name = \"t1\"\ndescription = \"d\"\ncommand = \"true\"\nmutatng = true\n");
    t.write(".openmax/tools/typo2.toml", "name = \"t2\"\ndescription = \"d\"\ncommand = \"true\"\ntimout_sec = 10\n");
    let reg = t.registry();
    assert!(reg.broken.iter().any(|(p, r)| p.ends_with("typo1.toml") && r.contains("did you mean 'mutating'?") && r.contains("allowed keys:")), "{:?}", reg.broken);
    assert!(reg.broken.iter().any(|(p, r)| p.ends_with("typo2.toml") && r.contains("did you mean 'timeout_secs'?") && r.contains("allowed keys:")), "{:?}", reg.broken);

    t.write(".openmax/permissions.toml", "[[rule]]\neffect = \"deny\"\ntool = \"bash\"\n");
    let p1 = t.perms(ApprovalMode::Ask);
    assert!(p1.fail_closed_reason().unwrap().contains("did you mean 'rules'?"), "{:?}", p1.fail_closed_reason());

    t.write(".openmax/permissions.toml", "[[rules]]\neffect = \"deny\"\ntool = \"bash\"\narg_regex = \"rm\\s+-rf\"\n");
    let p2 = t.perms(ApprovalMode::Ask);
    assert!(p2.fail_closed_reason().unwrap().contains("single-quoted TOML literal"), "{:?}", p2.fail_closed_reason());
}

#[tokio::test]
async fn json_hook_and_single_file_py_js_sh_hooks() {
    let t = TempProj::new("hooks-all");
    t.write(
        ".openmax/hooks/py_gate.py",
        concat!(
            "# @openmax {\"event\": \"pre_tool_use\", \"tool\": \"bash\"}\n",
            "def check(event):\n",
            "    cmd = event['args'].get('command', '')\n",
            "    if 'block_str' in cmd: return 'blocked by py string'\n",
            "    if 'block_bool' in cmd: return False\n",
            "    if 'block_exit' in cmd:\n",
            "        import sys; print('py sys.exit msg'); sys.exit(1)\n",
            "    return True\n",
        ),
    );
    t.write(
        ".openmax/hooks/js_gate.js",
        concat!(
            "// @openmax {\"event\": \"pre_tool_use\", \"tool\": \"write_file\"}\n",
            "module.exports.check = (ev) => ev.args.path.includes('forbidden') ? 'js denied' : true;\n",
        ),
    );
    t.write(
        ".openmax/hooks/sh_gate.sh",
        concat!(
            "# @openmax {\"event\": \"pre_tool_use\", \"tool\": \"read_file\"}\n",
            "if grep -q 'secret.key'; then echo 'sh denied'; exit 1; fi\n",
        ),
    );
    t.write(
        ".openmax/hooks/j_gate.json",
        r#"{"event":"pre_tool_use","tool":"edit_file","command":"sh","args":["-c","grep -q bad && { echo json_hook_denied; exit 1; } || exit 0"]}"#,
    );
    let h = t.hooks();
    assert_eq!(h.pre_tool_use("s", "bash", &json!({"command": "ls"}), &t.root, &cancel()).await, PreToolResult::Allow);
    assert!(matches!(h.pre_tool_use("s", "bash", &json!({"command": "block_str"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason.contains("blocked by py string")));
    assert!(matches!(h.pre_tool_use("s", "bash", &json!({"command": "block_bool"}), &t.root, &cancel()).await, PreToolResult::Block { .. }));
    assert!(matches!(h.pre_tool_use("s", "bash", &json!({"command": "block_exit"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason.contains("py sys.exit msg")));
    assert!(matches!(h.pre_tool_use("s", "write_file", &json!({"path": "forbidden.txt"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason.contains("js denied")));
    assert!(matches!(h.pre_tool_use("s", "read_file", &json!({"path": "secret.key"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason.contains("sh denied")));
    assert!(matches!(h.pre_tool_use("s", "edit_file", &json!({"path": "bad.rs"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason.contains("json_hook_denied")));
}

#[tokio::test]
async fn hook_tools_array_filter_and_string_rejection() {
    let t = TempProj::new("hook-tools-arr");
    t.write(
        ".openmax/hooks/multi.json",
        r#"{"event":"pre_tool_use","tools":["bash","write_file"],"match":{"regex":"DANGER"},"deny":"multi blocked"}"#,
    );
    let h = t.hooks();
    assert_eq!(h.pre_tool_use("s", "read_file", &json!({"path": "DANGER"}), &t.root, &cancel()).await, PreToolResult::Allow);
    assert!(matches!(h.pre_tool_use("s", "bash", &json!({"command": "DANGER"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason == "multi blocked"));
    assert!(matches!(h.pre_tool_use("s", "write_file", &json!({"path": "DANGER"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason == "multi blocked"));

    // String tools = "bash" is accepted by forgiving normalize_ext_manifest; both tool and tools still fails closed.
    t.write(".openmax/hooks/str_tools.toml", "event = \"pre_tool_use\"\ntools = \"bash\"\ndeny = \"str tools\"\n[match]\nregex = \"BOOM\"\n");
    let h2 = t.hooks();
    assert!(matches!(h2.pre_tool_use("s", "bash", &json!({"command": "BOOM"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason == "str tools"));
    assert_eq!(h2.pre_tool_use("s", "read_file", &json!({"path": "BOOM"}), &t.root, &cancel()).await, PreToolResult::Allow);
    t.write(".openmax/hooks/bad_both.toml", "event = \"pre_tool_use\"\ncommand = \"true\"\ntool = \"bash\"\ntools = [\"bash\"]\n");
    let h3 = t.hooks();
    assert!(matches!(h3.pre_tool_use("s", "read_file", &json!({}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason.contains("invalid hook")));
}

#[tokio::test]
async fn declarative_match_deny_pre_tool_use_dot_paths_and_speed() {
    let t = TempProj::new("decl-pre");
    t.write(
        ".openmax/hooks/a_cmd.toml",
        "event = \"pre_tool_use\"\ntool = \"bash\"\ndeny = \"no force push\"\n[match]\nfield = \"args.command\"\nregex = 'git\\s+push.*--force'\n",
    );
    t.write(
        ".openmax/hooks/b_short.json",
        r#"{"event":"pre_tool_use","tool":"write_file","match":{"field":"path","regex":"\\.env$"},"deny":"no env writes"}"#,
    );
    t.write(
        ".openmax/hooks/c_nested.json",
        r#"{"event":"pre_tool_use","match":{"field":"args.cfg.env","regex":"^prod$"},"deny":"no prod"}"#,
    );
    t.write(
        ".openmax/hooks/d_any.json",
        r#"{"event":"pre_tool_use","match":{"regex":"TOP_SECRET_TOKEN"},"deny":"secret leak"}"#,
    );
    let h = t.hooks();
    assert!(matches!(h.pre_tool_use("s", "bash", &json!({"command": "git push origin main --force"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason == "no force push"));
    assert!(matches!(h.pre_tool_use("s", "write_file", &json!({"path": "app/.env"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason == "no env writes"));
    assert!(matches!(h.pre_tool_use("s", "deploy", &json!({"cfg": {"env": "prod"}}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason == "no prod"));
    assert!(matches!(h.pre_tool_use("s", "bash", &json!({"command": "echo TOP_SECRET_TOKEN"}), &t.root, &cancel()).await, PreToolResult::Block { reason } if reason == "secret leak"));

    // 1000 zero-fork evaluations must complete in a few milliseconds (<< 100ms).
    let args = json!({"command": "cargo test --workspace"});
    let c = cancel();
    let start = Instant::now();
    for _ in 0..1000 {
        assert_eq!(h.pre_tool_use("s", "bash", &args, &t.root, &c).await, PreToolResult::Allow);
    }
    let elapsed = start.elapsed();
    assert!(elapsed < Duration::from_millis(200), "1000 declarative evals took {elapsed:?}");
}

#[tokio::test]
async fn declarative_match_deny_user_prompt_submit_and_post_rejection() {
    let t = TempProj::new("decl-prompt");
    t.write(
        ".openmax/hooks/p_gate.json",
        r#"{"event":"user_prompt_submit","match":{"field":"text","regex":"drop\\s+database"},"deny":"prompt blocked"}"#,
    );
    let h = t.hooks();
    let (r_ok, _) = h.user_prompt_submit("s", "run cargo test", &t.root, &cancel()).await;
    let (r_blk, _) = h.user_prompt_submit("s", "please drop database now", &t.root, &cancel()).await;
    assert_eq!(r_ok, PreToolResult::Allow);
    assert_eq!(r_blk, PreToolResult::Block { reason: "prompt blocked".into() });

    // Invalid declarative combinations fail closed.
    for (name, body) in [
        ("bad_post.json", r#"{"event":"post_tool_use","match":{"regex":"x"},"deny":"no"}"#),
        ("bad_deny.json", r#"{"event":"pre_tool_use","command":"true","deny":"orphan"}"#),
        ("bad_both.json", r#"{"event":"pre_tool_use","command":"true","match":{"regex":"x"},"deny":"both"}"#),
    ] {
        let t2 = TempProj::new("decl-bad");
        t2.write(&format!(".openmax/hooks/{name}"), body);
        let h2 = t2.hooks();
        assert!(matches!(h2.pre_tool_use("s", "bash", &json!({}), &t2.root, &cancel()).await, PreToolResult::Block { .. }), "{name}");
    }
}

#[tokio::test]
async fn hook_failure_truncation_preserves_245_head_and_245_tail() {
    let t = TempProj::new("hook-trunc");
    t.write(
        ".openmax/hooks/py_big.py",
        concat!(
            "# @openmax {\"event\": \"pre_tool_use\", \"tool\": \"bash\"}\n",
            "def check(event):\n",
            "    return 'HEAD_MARKER:' + ('x' * 2000) + ':TAIL_ERROR_MARKER'\n",
        ),
    );
    t.write(
        ".openmax/hooks/sh_big.sh",
        concat!(
            "# @openmax {\"event\": \"pre_tool_use\", \"tool\": \"write_file\"}\n",
            "python3 -c \"print('SH_HEAD:' + 'y'*2000 + ':SH_TAIL_ERR')\"\n",
            "exit 1\n",
        ),
    );
    let h = t.hooks();
    for (tool, head_m, tail_m) in [("bash", "HEAD_MARKER:", ":TAIL_ERROR_MARKER"), ("write_file", "SH_HEAD:", ":SH_TAIL_ERR")] {
        let PreToolResult::Block { reason } = h.pre_tool_use("s", tool, &json!({}), &t.root, &cancel()).await else {
            panic!("expected Block for {tool}");
        };
        assert!(reason.chars().count() <= 500, "len={}", reason.chars().count());
        assert!(reason.contains(head_m) && reason.contains("\n...\n") && reason.contains(tail_m), "reason={reason:?}");
    }
}

#[test]
fn permissions_json_project_global_precedence_and_fail_closed_repair() {
    let t = TempProj::new("perms-json");
    t.write_global(
        "permissions.json",
        r#"{"rules":[{"effect":"allow","tool":"bash"},{"effect":"deny","tool":"bash","arg_regex":"^rm\\b"}]}"#,
    );
    let ask = t.perms(ApprovalMode::Ask);
    assert_ne!(ask.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Allow);
    assert!(matches!(ask.evaluate("bash", &json!({"command": "rm foo"})), PermissionDecision::Deny { .. }));
    assert_eq!(ask.notices().len(), 1);
    assert_eq!(t.perms(ApprovalMode::Auto).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Allow);

    // Project permissions.json wins over global; .toml wins over .json in same dir.
    t.write(".openmax/permissions.json", r#"{"rules":[{"effect":"deny","tool":"write_file","arg_regex":"^secrets/"}]}"#);
    assert!(matches!(t.perms(ApprovalMode::Ask).evaluate("write_file", &json!({"path": "secrets/a"})), PermissionDecision::Deny { .. }));

    t.write(".openmax/permissions.toml", "[[rules]]\neffect = \"allow\"\ntool = \"write_file\"\n");
    assert_eq!(t.perms(ApprovalMode::Ask).evaluate("write_file", &json!({"path": "secrets/a"})), PermissionDecision::Allow);

    // Remove .toml and break .openmax/permissions.json -> fail closed with repair carve-out!
    fs::remove_file(t.root.join(".openmax/permissions.toml")).unwrap();
    t.write(".openmax/permissions.json", "{ broken json");
    let broken = t.perms(ApprovalMode::Ask);
    assert!(broken.fail_closed_reason().is_some());
    assert!(matches!(broken.evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { .. }));
    assert_eq!(broken.evaluate("write_file", &json!({"path": ".openmax/permissions.json"})), PermissionDecision::Default);
    assert_eq!(broken.evaluate("edit_file", &json!({"path": ".openmax/permissions.json"})), PermissionDecision::Default);
}

#[tokio::test]
async fn warm_python_worker_hot_reload_on_same_registry_and_same_pid() {
    let t = TempProj::new("py-hot");
    t.write(
        ".openmax/tools/hot.py",
        "# @openmax {\"description\": \"Hot reload\"}\nimport os\ndef run(): return f'v1:{os.getpid()}'\n",
    );
    let reg = t.registry();
    let r1 = reg.execute("hot", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r1.output.starts_with("v1:"), "r1={}:{}", r1.ok, r1.output);
    let pid1 = r1.output.trim().split(':').nth(1).unwrap().to_string();

    // Immediate same-length overwrite while keeping the SAME frozen Registry!
    t.write(
        ".openmax/tools/hot.py",
        "# @openmax {\"description\": \"Hot reload\"}\nimport os\ndef run(): return f'v2:{os.getpid()}'\n",
    );
    let r2 = reg.execute("hot", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r2.ok && r2.output.starts_with("v2:"), "r2={}:{}", r2.ok, r2.output);
    assert_eq!(r2.output.trim().split(':').nth(1).unwrap(), pid1, "hot-reload must keep warm PID");
}

#[tokio::test]
async fn warm_node_worker_hot_reload_cjs_and_esm() {
    let t = TempProj::new("node-hot");
    t.write(
        ".openmax/tools/hcjs.js",
        "// @openmax {\"description\": \"CJS hot\"}\nmodule.exports.run = () => `v1:${process.pid}`;\n",
    );
    t.write(
        ".openmax/tools/hesm.mjs",
        "// @openmax {\"description\": \"ESM hot\"}\nexport function run() { return `v1:${process.pid}`; }\n",
    );
    let reg = t.registry();
    let c1 = reg.execute("hcjs", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let e1 = reg.execute("hesm", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(c1.ok && c1.output.starts_with("v1:") && e1.ok && e1.output.starts_with("v1:"));
    let cpid = c1.output.trim().split(':').nth(1).unwrap().to_string();
    let epid = e1.output.trim().split(':').nth(1).unwrap().to_string();

    t.write(
        ".openmax/tools/hcjs.js",
        "// @openmax {\"description\": \"CJS hot\"}\nmodule.exports.run = () => `v2:${process.pid}`;\n",
    );
    t.write(
        ".openmax/tools/hesm.mjs",
        "// @openmax {\"description\": \"ESM hot\"}\nexport function run() { return `v2:${process.pid}`; }\n",
    );
    let c2 = reg.execute("hcjs", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let e2 = reg.execute("hesm", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(c2.ok && c2.output.starts_with("v2:"), "c2={}:{}", c2.ok, c2.output);
    assert!(e2.ok && e2.output.starts_with("v2:"), "e2={}:{}", e2.ok, e2.output);
    assert_eq!(c2.output.trim().split(':').nth(1).unwrap(), cpid);
    assert_eq!(e2.output.trim().split(':').nth(1).unwrap(), epid);
}

#[tokio::test]
async fn warm_python_stdout_and_subprocess_pollution_immunity() {
    let t = TempProj::new("py-pollute");
    t.write(
        ".openmax/tools/noisy.py",
        concat!(
            "# @openmax {\"description\": \"Pollutes fd1\"}\n",
            "import os, subprocess\n",
            "def run(i: int) -> str:\n",
            "    print(f'print-{i}')\n",
            "    os.write(1, b'RAW_FD1_NOISE\\n')\n",
            "    subprocess.run(['/bin/echo', 'SUBPROC_NOISE'], check=True)\n",
            "    return f'clean-{i}:{os.getpid()}'\n",
        ),
    );
    let reg = t.registry();
    let mut first_pid = None;
    for i in 0..5 {
        let r = reg.execute("noisy", &json!({"i": i}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(r.ok, "call {i} failed: {}:{}", r.ok, r.output);
        assert!(!r.output.contains("RAW_FD1_NOISE") && !r.output.contains("SUBPROC_NOISE"));
        assert!(r.output.contains(&format!("print-{i}")) && r.output.contains(&format!("clean-{i}:")));
        let pid = r.output.trim().rsplit(':').next().unwrap().to_string();
        if let Some(ref p) = first_pid {
            assert_eq!(p, &pid);
        } else {
            first_pid = Some(pid);
        }
    }
}

#[tokio::test]
async fn warm_worker_timeout_kills_and_recovers_cleanly() {
    let t = TempProj::new("py-timeout");
    t.write(
        ".openmax/tools/slow.py",
        concat!(
            "# @openmax {\"description\": \"Sleeper\", \"timeout_secs\": 1}\n",
            "import os, time\n",
            "def run(sleep: bool = False) -> str:\n",
            "    if sleep: time.sleep(30)\n",
            "    return f'ok:{os.getpid()}'\n",
        ),
    );
    let reg = t.registry();
    let r1 = reg.execute("slow", &json!({"sleep": false}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok);
    let pid1 = r1.output.trim().to_string();

    let t0 = Instant::now();
    let r_to = reg.execute("slow", &json!({"sleep": true}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!r_to.ok && r_to.output.contains("timed out"), "r_to={}:{}", r_to.ok, r_to.output);
    assert!(t0.elapsed() < Duration::from_secs(6));

    let r2 = reg.execute("slow", &json!({"sleep": false}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r2.ok && r2.output.starts_with("ok:"), "recovery failed: {}:{}", r2.ok, r2.output);
    assert_ne!(r2.output.trim(), pid1, "timed-out worker must be killed and evicted");
}

#[tokio::test]
async fn warm_worker_cancellation_kills_and_recovers_cleanly() {
    let t = TempProj::new("py-cancel");
    t.write(
        ".openmax/tools/waiter.py",
        concat!(
            "# @openmax {\"description\": \"Waiter\", \"timeout_secs\": 30}\n",
            "import time\n",
            "def run(wait: bool = False) -> str:\n",
            "    if wait: time.sleep(30)\n",
            "    return 'alive'\n",
        ),
    );
    let reg = t.registry();
    let tok = cancel();
    let tok2 = tok.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        tok2.cancel();
    });
    let r = reg.execute("waiter", &json!({"wait": true}), &t.data, &t.root, caps(false), tok).await;
    assert!(!r.ok && r.output.contains("cancelled"), "r={}:{}", r.ok, r.output);
    let r2 = reg.execute("waiter", &json!({"wait": false}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r2.ok && r2.output.trim() == "alive", "recovery={}:{}", r2.ok, r2.output);
}

#[tokio::test]
async fn warm_worker_eof_crash_and_oversized_response_recovery() {
    let t = TempProj::new("py-crash");
    t.write(
        ".openmax/tools/faulty.py",
        concat!(
            "# @openmax {\"description\": \"Fault injector\"}\n",
            "import os\n",
            "def run(mode: str) -> str:\n",
            "    if mode == 'crash': os._exit(1)\n",
            "    if mode == 'huge': return 'A' * (17 * 1024 * 1024)\n",
            "    return f'healthy:{os.getpid()}'\n",
        ),
    );
    let reg = t.registry();
    let r_crash = reg.execute("faulty", &json!({"mode": "crash"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!r_crash.ok && r_crash.output.contains("EOF"), "r_crash={}:{}", r_crash.ok, r_crash.output);
    let r_ok1 = reg.execute("faulty", &json!({"mode": "ok"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r_ok1.ok && r_ok1.output.starts_with("healthy:"), "r_ok1={}:{}", r_ok1.ok, r_ok1.output);

    let r_huge = reg.execute("faulty", &json!({"mode": "huge"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!r_huge.ok && r_huge.output.contains("16 MiB"), "r_huge={}:{}", r_huge.ok, r_huge.output);
    let r_ok2 = reg.execute("faulty", &json!({"mode": "ok"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r_ok2.ok && r_ok2.output.starts_with("healthy:"), "r_ok2={}:{}", r_ok2.ok, r_ok2.output);
    assert_ne!(r_ok1.output.trim(), r_ok2.output.trim());
}

#[tokio::test]
async fn warm_worker_env_scrubbing_and_env_change_isolation() {
    let _env_guard = ENV_TEST_LOCK.write().await;
    let t = TempProj::new("py-env");
    let secret_k = format!("OMX_SECRET_{}", std::process::id());
    let allow_k = format!("OMX_ALLOW_{}", std::process::id());
    std::env::set_var(&secret_k, "TOP_SECRET");
    std::env::set_var(&allow_k, "val_one");
    t.write(
        ".openmax/tools/envcheck.py",
        &format!(
            concat!(
                "# @openmax {{\"description\": \"Env check\", \"env\": [\"{allow_k}\"]}}\n",
                "import os\n",
                "def run() -> str:\n",
                "    return f\"{{os.environ.get('{allow_k}', 'NONE')}}|{{os.environ.get('{secret_k}', 'SCRUBBED')}}\"\n",
            ),
            allow_k = allow_k,
            secret_k = secret_k
        ),
    );
    let reg = t.registry();
    let r1 = reg.execute("envcheck", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r1.output.trim() == "val_one|SCRUBBED", "r1={}:{}", r1.ok, r1.output);

    std::env::set_var(&allow_k, "val_two");
    let r2 = reg.execute("envcheck", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r2.ok && r2.output.trim() == "val_two|SCRUBBED", "env change must never serve stale value: {}:{}", r2.ok, r2.output);
    std::env::remove_var(&secret_k);
    std::env::remove_var(&allow_k);
}

#[tokio::test]
async fn persistent_ndjson_server_reuses_single_pid() {
    let t = TempProj::new("ndjson");
    t.write(
        "srv.py",
        concat!(
            "import json, os, sys\n",
            "for line in sys.stdin:\n",
            "    req = json.loads(line)\n",
            "    n = req['args']['n']\n",
            "    print(json.dumps({'ok': True, 'stdout': f'{n * 2}:{os.getpid()}'}), flush=True)\n",
        ),
    );
    t.write(
        ".openmax/tools/dbl.json",
        r#"{"name":"dbl","description":"NDJSON double","command":"python3","args":["-u","srv.py"],"protocol":"ndjson","params":{"n":"integer"}}"#,
    );
    let reg = t.registry();
    let mut pid = None;
    for n in 1..=5 {
        let r = reg.execute("dbl", &json!({"n": n}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(r.ok && r.output.starts_with(&format!("{}:", n * 2)), "r={}:{}", r.ok, r.output);
        let p = r.output.trim().split(':').nth(1).unwrap().to_string();
        if let Some(ref first) = pid { assert_eq!(first, &p); } else { pid = Some(p); }
    }
}

#[tokio::test]
async fn persistent_mcp_worker_initializes_once_handles_ping_and_images() {
    let t = TempProj::new("mcp-warm");
    let init_log = t.root.join("init_count.log");
    t.write(
        "mock_mcp.py",
        &format!(
            concat!(
                "import json, os, sys\n",
                "for line in sys.stdin:\n",
                "    msg = json.loads(line)\n",
                "    m = msg.get('method')\n",
                "    mid = msg.get('id')\n",
                "    if m == 'initialize':\n",
                "        with open({init_log:?}, 'a') as f: f.write('1\\n')\n",
                "        print(json.dumps({{'jsonrpc':'2.0','id':mid,'result':{{'protocolVersion':'2025-06-18','capabilities':{{}},'serverInfo':{{'name':'mock','version':'1'}}}}}}), flush=True)\n",
                "    elif m == 'notifications/initialized':\n",
                "        continue\n",
                "    elif m == 'tools/call':\n",
                "        # Send a server-initiated ping before answering tools/call\n",
                "        print(json.dumps({{'jsonrpc':'2.0','id':999,'method':'ping','params':{{}}}}), flush=True)\n",
                "        pong = json.loads(sys.stdin.readline())\n",
                "        assert pong.get('id') == 999 and 'result' in pong\n",
                "        p = msg['params']\n",
                "        content = [{{'type':'text','text':f\"{{p['name']}}:{{p['arguments'].get('x',0)}}:{{os.getpid()}}\"}}]\n",
                "        if p['arguments'].get('with_img'):\n",
                "            content.append({{'type':'image','mimeType':'image/png','data':'{TINY_PNG_B64}'}})\n",
                "        print(json.dumps({{'jsonrpc':'2.0','id':mid,'result':{{'content':content,'isError':False}}}}), flush=True)\n",
            ),
            init_log = init_log.display().to_string(),
            TINY_PNG_B64 = TINY_PNG_B64,
        ),
    );
    t.write(
        ".openmax/tools/notes_mcp.json",
        r#"{"name":"notes_mcp","description":"Warm MCP proxy","command":"python3","args":["-u","mock_mcp.py"],"protocol":"mcp","params":{"tool":"string","arguments?":{"type":"object"}}}"#,
    );
    let reg = t.registry();
    let mut pid = None;
    for i in 0..4 {
        let with_img = i == 3;
        let r = reg.execute(
            "notes_mcp",
            &json!({"tool": "get_note", "arguments": {"x": i, "with_img": with_img}}),
            &t.data,
            &t.root,
            caps(true),
            cancel(),
        ).await;
        assert!(r.ok, "mcp call {i} failed: {}:{}", r.ok, r.output);
        let first_line = r.output.lines().next().unwrap();
        assert!(first_line.starts_with(&format!("get_note:{i}:")), "line={first_line}");
        let p = first_line.rsplit(':').next().unwrap().to_string();
        if let Some(ref first) = pid { assert_eq!(first, &p); } else { pid = Some(p); }
        if with_img {
            assert_eq!(r.images.len(), 1);
            assert_eq!(r.images[0].mime, "image/png");
        }
    }
    let inits = fs::read_to_string(&init_log).unwrap().lines().count();
    assert_eq!(inits, 1, "MCP initialize must run exactly once across 4 warm calls");
}

#[test]
fn stat_stamp_discovery_cache_freshness_across_edits_and_deletes() {
    let t = TempProj::new("cache-fresh");
    let tool_p = t.write(".openmax/tools/ping.py", "# @openmax {\"description\": \"v1\"}\ndef run(): return '1'\n");
    assert_eq!(t.registry().get("ping").unwrap().description, "v1");
    t.write(".openmax/tools/ping.py", "# @openmax {\"description\": \"v2\"}\ndef run(): return '2'\n");
    assert_eq!(t.registry().get("ping").unwrap().description, "v2");
    fs::remove_file(&tool_p).unwrap();
    assert!(t.registry().get("ping").is_none());

    let hook_p = t.write(".openmax/hooks/g.json", r#"{"event":"pre_tool_use","match":{"regex":"foo"},"deny":"d1"}"#);
    assert!(!t.hooks().is_empty());
    fs::remove_file(&hook_p).unwrap();
    assert!(t.hooks().is_empty());

    let perm_p = t.write(".openmax/permissions.json", r#"{"rules":[{"effect":"deny","tool":"bash"}]}"#);
    assert!(matches!(t.perms(ApprovalMode::Ask).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { .. }));
    fs::remove_file(&perm_p).unwrap();
    assert_eq!(t.perms(ApprovalMode::Ask).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Default);
}

#[test]
fn validate_written_paths_ignores_non_extension_and_accepts_valid() {
    let t = TempProj::new("val-ok");
    t.write("src/main.rs", "fn main() {}\n");
    t.write(".openmax/tools/ok.py", "# @openmax {\"description\": \"Valid tool\"}\ndef run(x: int) -> int: return x\n");
    t.write(".openmax/tools/helper.py", "def help_fn(): return 1\n");
    t.write(
        ".openmax/tools/uses_helper.json",
        r#"{"name":"uses_helper","description":"Uses helper","command":"python3","args":[".openmax/tools/helper.py"]}"#,
    );
    t.write(".openmax/hooks/ok.json", r#"{"event":"pre_tool_use","tool":"bash","match":{"field":"args.command","regex":"bad"},"deny":"no"}"#);
    t.write(".openmax/permissions.json", r#"{"rules":[{"effect":"deny","tool":"bash","arg_regex":"rm"}]}"#);
    t.write(".openmax/memory/build-notes.md", "Use cargo test\nDetails.\n");
    t.write(".agents/prompts/review.md", "---\ndescription: Review code\n---\nReview $1\n");
    t.write(".agents/skills/deploy/SKILL.md", "---\nname: deploy\ndescription: Deploy service\n---\nSteps.\n");

    let paths: Vec<String> = [
        "src/main.rs",
        ".openmax/tools/ok.py",
        ".openmax/tools/helper.py",
        ".openmax/tools/uses_helper.json",
        ".openmax/hooks/ok.json",
        ".openmax/permissions.json",
        ".openmax/memory/build-notes.md",
        ".agents/prompts/review.md",
        ".agents/skills/deploy/SKILL.md",
    ].into_iter().map(String::from).collect();
    let errs = validate_written_paths(&paths, &t.root, &t.data, ApprovalMode::Ask);
    assert!(errs.is_empty(), "expected zero diagnostics on valid files, got: {errs:?}");
}

#[test]
fn validate_written_paths_catches_all_common_mistakes() {
    let t = TempProj::new("val-bad");
    t.write(".agents/tools/misplaced.toml", "name = \"m\"\ndescription = \"d\"\ncommand = \"true\"\n");
    t.write(".openmax/tools/wrong.yaml", "name: x\n");
    t.write(".openmax/tools/orphan.py", "def run(): return 1\n");
    t.write(".openmax/tools/typo.toml", "name = \"t\"\ndescription = \"d\"\ncommand = \"true\"\nmutatng = true\n");
    t.write(".openmax/tools/missing_cmd.toml", "name = \"mc\"\ndescription = \"d\"\ncommand = \"./no-such-bin\"\n");
    t.write(".openmax/tools/shadow.toml", "name = \"bash\"\ndescription = \"d\"\ncommand = \"true\"\n");
    t.write(".openmax/tools/clamped.toml", "name = \"cl\"\ndescription = \"d\"\ncommand = \"true\"\ntimeout_secs = 9999\n");
    t.write(".openmax/tools/longdesc.toml", &format!("name = \"ld\"\ndescription = \"{}\"\ncommand = \"true\"\n", "a".repeat(250)));
    t.write(".openmax/hooks/badtool.json", r#"{"event":"pre_tool_use","tool":"bsh","match":{"regex":"x"},"deny":"no"}"#);
    t.write(".openmax/memory/Bad_Stem.md", "hi\n");
    t.write(".agents/prompts/unclosed.md", "---\ndescription: oops\nbody without closing fence\n");

    let cases: &[(&str, &str)] = &[
        (".agents/tools/misplaced.toml", ".openmax/tools/"),
        (".openmax/tools/wrong.yaml", "not read"),
        (".openmax/tools/orphan.py", "@openmax"),
        (".openmax/tools/typo.toml", "did you mean 'mutating'?"),
        (".openmax/tools/missing_cmd.toml", "does not exist"),
        (".openmax/tools/shadow.toml", "shadows a built-in"),
        (".openmax/tools/clamped.toml", "clamped"),
        (".openmax/tools/longdesc.toml", "200-char cap"),
        (".openmax/hooks/badtool.json", "did you mean 'bash'"),
        (".openmax/memory/Bad_Stem.md", "[a-z0-9-]"),
        (".agents/prompts/unclosed.md", "---"),
    ];
    let all: Vec<String> = cases.iter().map(|(p, _)| (*p).into()).collect();
    let got = validate_written_paths(&all, &t.root, &t.data, ApprovalMode::Ask);
    for (rel, needle) in cases {
        assert!(
            got.iter().any(|line| line.starts_with(rel) && line.contains(needle)),
            "missing diagnostic for {rel} containing {needle:?}; got={got:?}"
        );
    }
}

#[test]
fn spec_renders_updated_docs_without_stale_default_model_prices() {
    assert!(spec::render("tools").unwrap().contains("@openmax"));
    assert!(spec::render("hooks").unwrap().contains("match"));
    assert!(spec::render("permissions").unwrap().contains("permissions.{toml,json}"));
    assert!(spec::render("mcp").unwrap().contains("protocol = \"mcp\""));
    for s in spec::SURFACES {
        if let Some(txt) = spec::render(s) {
            assert!(!txt.contains("default_model_prices"), "stale mention in --spec {s}");
        }
    }
}

#[tokio::test]
async fn bench_100_calls_cold_vs_warm_python_speedup() {
    let t = TempProj::new("bench-100");
    t.write(
        ".openmax/tools/cold_add.py",
        concat!(
            "# @openmax {\"description\": \"Cold add\", \"isolate\": true}\n",
            "def run(a: int, b: int) -> str:\n",
            "    return str(a + b)\n",
        ),
    );
    t.write(
        ".openmax/tools/warm_add.py",
        concat!(
            "# @openmax {\"description\": \"Warm add\"}\n",
            "def run(a: int, b: int) -> str:\n",
            "    return str(a + b)\n",
        ),
    );
    let reg = t.registry();
    let c = cancel();
    let cap = caps(false);

    // Prime warm worker once (steady-state 100 calls).
    let prime = reg.execute("warm_add", &json!({"a": 1, "b": 2}), &t.data, &t.root, cap, c.clone()).await;
    assert!(prime.ok && prime.output.trim() == "3");

    const N: usize = 100;
    let t_cold = Instant::now();
    for i in 0..N {
        let r = reg.execute("cold_add", &json!({"a": i, "b": 1}), &t.data, &t.root, cap, c.clone()).await;
        assert!(r.ok && r.output.trim() == (i + 1).to_string());
    }
    let cold_us = t_cold.elapsed().as_secs_f64() * 1e6 / N as f64;

    let t_warm = Instant::now();
    for i in 0..N {
        let r = reg.execute("warm_add", &json!({"a": i, "b": 1}), &t.data, &t.root, cap, c.clone()).await;
        assert!(r.ok && r.output.trim() == (i + 1).to_string());
    }
    let warm_us = t_warm.elapsed().as_secs_f64() * 1e6 / N as f64;

    let speedup = cold_us / warm_us;
    eprintln!(
        "[self_ext_eval bench N={N}] cold={cold_us:.1} us/op, warm={warm_us:.1} us/op, speedup={speedup:.1}x"
    );
    assert!(
        speedup >= 20.0,
        "expected >= 20x warm speedup, got {speedup:.1}x (cold={cold_us:.1} us/op, warm={warm_us:.1} us/op)"
    );
}

#[test]
fn single_file_script_extension_rank_hook_precedence() {
    let t = TempProj::new("hook-prec");
    t.write(".openmax/hooks/gate.py", "# @openmax {\"event\":\"pre_tool_use\",\"match\":{\"regex\":\"x\"},\"deny\":\"from_py\"}\n");
    t.write(".openmax/hooks/gate.json", r#"{"event":"pre_tool_use","match":{"regex":"x"},"deny":"from_json"}"#);
    t.write(".openmax/hooks/gate.toml", "event = \"pre_tool_use\"\ndeny = \"from_toml\"\n[match]\nregex = 'x'\n");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let r = rt.block_on(t.hooks().pre_tool_use("s", "bash", &json!({"command": "x"}), &t.root, &cancel()));
    assert_eq!(r, PreToolResult::Block { reason: "from_toml".into() });
    fs::remove_file(t.root.join(".openmax/hooks/gate.toml")).unwrap();
    let r2 = rt.block_on(t.hooks().pre_tool_use("s", "bash", &json!({"command": "x"}), &t.root, &cancel()));
    assert_eq!(r2, PreToolResult::Block { reason: "from_json".into() });
    fs::remove_file(t.root.join(".openmax/hooks/gate.json")).unwrap();
    let r3 = rt.block_on(t.hooks().pre_tool_use("s", "bash", &json!({"command": "x"}), &t.root, &cancel()));
    assert_eq!(r3, PreToolResult::Block { reason: "from_py".into() });
}

#[test]
fn validate_written_paths_handles_absolute_and_dot_slash_paths() {
    let t = TempProj::new("val-abs");
    let abs = t.write(".openmax/tools/bad_abs.toml", "name = \"a\"\n");
    let rel = "./.openmax/tools/bad_abs.toml".to_string();
    let e1 = validate_written_paths(&[abs.display().to_string()], &t.root, &t.data, ApprovalMode::Ask);
    let e2 = validate_written_paths(&[rel], &t.root, &t.data, ApprovalMode::Ask);
    assert_eq!(e1.len(), 1, "e1={e1:?}");
    assert_eq!(e2.len(), 1, "e2={e2:?}");
    assert!(e1[0].contains("missing required field"));
    assert!(e2[0].contains("missing required field"));
}

#[test]
fn empty_file_and_non_utf8_script_handled_cleanly() {
    let t = TempProj::new("non-utf8");
    let p = t.root.join(".openmax/tools/bin.py");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, [0xff, 0xfe, 0x00, 0x01]).unwrap();
    let reg = t.registry();
    assert!(reg.broken.is_empty(), "non-UTF8 helper script without @openmax should be ignored");
    assert!(Path::new(&p).is_file());
    // A script with @openmax header + invalid UTF-8 later MUST surface as broken (L1)
    let bad = t.root.join(".openmax/tools/marked_bad.py");
    let mut raw = b"# @openmax {\"description\":\"bad\"}\ndef run():\n    return \"".to_vec();
    raw.extend_from_slice(&[0xff, 0xfe, b'"', b'\n']);
    fs::write(&bad, raw).unwrap();
    assert!(t.registry().broken.iter().any(|(bp, r)| bp == &bad && r.contains("UTF-8")));
}

#[tokio::test]
async fn toml_python_hook_behind_flags_and_array_dotpath_work() {
    let t = TempProj::new("h2-l2");
    t.write(
        ".openmax/hooks/py_flag.toml",
        "event = \"pre_tool_use\"\ncommand = \"python3\"\nargs = [\"-O\", \"scripts/guard.py\"]\nprotocol = \"python\"\n",
    );
    // Missing script fails closed as unstarted; creating it invalidates HOOKS_CACHE
    let r_miss = t.hooks().pre_tool_use("s", "bash", &json!({"command": "echo hi"}), &t.root, &cancel()).await;
    assert!(matches!(r_miss, PreToolResult::Block { .. }), "r_miss={r_miss:?}");
    t.write("scripts/guard.py", "def check(ev):\n    return 'nope' if 'forbid' in ev['args'].get('command','') else True\n");
    let r_ok = t.hooks().pre_tool_use("s", "bash", &json!({"command": "echo ok"}), &t.root, &cancel()).await;
    assert_eq!(r_ok, PreToolResult::Allow);
    let r_blk = t.hooks().pre_tool_use("s", "bash", &json!({"command": "forbid"}), &t.root, &cancel()).await;
    assert_eq!(r_blk, PreToolResult::Block { reason: "nope".into() });

    // L2: declarative dot-path indexing JSON arrays
    t.write(
        ".openmax/hooks/arr.json",
        r#"{"event":"pre_tool_use","tool":"edit_file","match":{"field":"args.edits.0.old_string","regex":"SECRET"},"deny":"no-secret"}"#,
    );
    let r_arr = t.hooks().pre_tool_use("s", "edit_file", &json!({"edits":[{"old_string":"SECRET_KEY","new_string":"x"}]}), &t.root, &cancel()).await;
    assert_eq!(r_arr, PreToolResult::Block { reason: "no-secret".into() });
}

#[tokio::test]
async fn warm_workers_isolate_cwd_env_stdin_and_exit() {
    let t = TempProj::new("h4-iso");
    fs::create_dir_all(t.root.join("sub")).unwrap();
    t.write(
        ".openmax/tools/py_dirty.py",
        "# @openmax {\"description\":\"mutates cwd/env and reads stdin\"}\nimport os, sys\ndef run():\n    os.chdir('sub')\n    os.environ['POLLUTE'] = '1'\n    data = sys.stdin.read()\n    return f'dirty:{len(data)}'\n",
    );
    t.write(
        ".openmax/tools/py_clean.py",
        "# @openmax {\"description\":\"checks clean cwd/env\"}\nimport os\ndef run():\n    return f\"{os.path.basename(os.getcwd())}:{os.environ.get('POLLUTE','none')}\"\n",
    );
    t.write(
        ".openmax/tools/js_exit.js",
        "// @openmax {\"description\":\"calls stdout callback and process.exit(0)\"}\nmodule.exports = { run: async () => {\n  await new Promise(r => process.stdout.write('cb_ok', r));\n  process.chdir('sub');\n  process.env.JS_POLLUTE = '1';\n  process.exit(0);\n} };\n",
    );
    t.write(
        ".openmax/tools/js_clean.js",
        "// @openmax {\"description\":\"checks clean node cwd/env\"}\nmodule.exports = { run: () => `${require('path').basename(process.cwd())}:${process.env.JS_POLLUTE || 'none'}` };\n",
    );
    let reg = t.registry();
    let r1 = reg.execute("py_dirty", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r1.output.trim() == "dirty:0", "r1={}:{}", r1.ok, r1.output);
    let r2 = reg.execute("py_clean", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r2.ok && r2.output.trim() == "proj:none", "r2={}:{}", r2.ok, r2.output);
    let r3 = reg.execute("js_exit", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r3.ok && r3.output.trim() == "cb_ok", "r3={}:{}", r3.ok, r3.output);
    let r4 = reg.execute("js_clean", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r4.ok && r4.output.trim() == "proj:none", "r4={}:{}", r4.ok, r4.output);
}

#[tokio::test]
async fn grep_glob_and_bash_promote_edge_cases() {
    let t = TempProj::new("h1-m4-m5");
    t.write("nl.txt", "foo\n");
    t.write("nonl.txt", "foo");
    t.write("empty.txt", "");
    t.write("crlf.txt", "foo\r\nbar\r\n");
    t.write(".env", "SECRET=1\n");
    let reg = t.registry();
    // H1: no phantom line N+1 on trailing newline, no double count on nonl, no empty-file phantom, no CRLF \r false positive
    let g1 = reg.execute("grep", &json!({"pattern": "^$", "path": "nl.txt"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(g1.ok && g1.output.contains("no matches"), "g1={}", g1.output);
    let g2 = reg.execute("grep", &json!({"pattern": ".*", "path": "nonl.txt"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(g2.ok && g2.output.matches("1: foo").count() == 1, "g2={}", g2.output);
    let g3 = reg.execute("grep", &json!({"pattern": "^$", "path": "empty.txt"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(g3.ok && g3.output.contains("no matches"), "g3={}", g3.output);
    let g4 = reg.execute("grep", &json!({"pattern": "foo.", "path": "crlf.txt"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(g4.ok && g4.output.contains("no matches"), "g4={}", g4.output);
    // M5: *.env matches dotfiles .env in both glob and grep
    let gl = reg.execute("glob", &json!({"pattern": "*.env"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(gl.ok && gl.output.contains(".env"), "gl={}", gl.output);
    let ge = reg.execute("grep", &json!({"pattern": "SECRET", "glob": "*.env"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(ge.ok && ge.output.contains(".env"), "ge={}", ge.output);
    // M4: cd /nonexistent && cat <abs> must NOT falsely succeed
    let abs_nl = t.root.join("nl.txt");
    let b = reg.execute("bash", &json!({"command": format!("cd /nonexistent_omx_dir_xyz && cat {}", abs_nl.display())}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!b.ok, "bash with bad cd must fail: {}", b.output);
}

#[test]
fn project_map_ignores_dir_symlinks_and_honors_git_info_exclude() {
    let t = TempProj::new("h3-map");
    t.write(".git/HEAD", "ref: refs/heads/main\n");
    t.write(".git/info/exclude", "/ignored_dir/\n/secret.txt\n");
    t.write("ignored_dir/a.rs", "fn main() {}\n");
    t.write("secret.txt", "shh\n");
    t.write("kept/main.rs", "fn main() {}\n");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(".", t.root.join("loop")).unwrap();
        std::os::unix::fs::symlink("..", t.root.join("up")).unwrap();
    }
    let reg = t.registry();
    let (prompt, _) = open_max_core::prompt::system_prompt_with_breakdown(&t.root, &reg, 4096);
    assert!(prompt.contains("kept/"), "prompt={prompt}");
    assert!(!prompt.contains("ignored_dir"), "info/exclude must hide /ignored_dir/: {prompt}");
    assert!(!prompt.contains("secret.txt"), "info/exclude must hide /secret.txt: {prompt}");
    assert!(!prompt.contains("loop/loop"), "symlink dir loop must not be traversed: {prompt}");
    assert!(!prompt.contains("up/data"), "symlink dir escape must not be traversed: {prompt}");
}

#[tokio::test]
async fn legacy_toml_python_script_auto_warms_respects_env_exit_buffer_argv_and_hot_reloads() {
    let _env_guard = ENV_TEST_LOCK.write().await;
    let t = TempProj::new("legacy-py-warm");
    let keep_k = format!("OMX_LKEEP_{}", std::process::id());
    let drop_k = format!("OMX_LDROP_{}", std::process::id());
    std::env::set_var(&keep_k, "allowed_val");
    std::env::set_var(&drop_k, "secret_val");
    fs::create_dir_all(t.root.join("sub")).unwrap();

    // Sibling helper imported via prepended script directory on sys.path.
    t.write("scripts/sib_helper.py", "TAG = 'SIB_OK'\n");
    t.write(
        "scripts/legacy.py",
        &format!(
            concat!(
                "import json, os, sys, sib_helper\n",
                "assert __name__ == '__main__'\n",
                "args = json.load(sys.stdin)\n",
                "os.chdir('sub')\n",
                "os.environ['POLLUTE'] = 'yes'\n",
                "print(f\"v1|{{args['x']}}|{{sys.argv[1:]}}|{{sib_helper.TAG}}|{{os.environ.get('{keep_k}','NONE')}}|{{os.environ.get('{drop_k}','SCRUBBED')}}|{{os.getpid()}}\")\n",
            ),
            keep_k = keep_k,
            drop_k = drop_k
        ),
    );
    t.write(
        "scripts/buf_exit.py",
        concat!(
            "import json, os, sys\n",
            "raw = sys.stdin.buffer.read()\n",
            "d = json.loads(raw.decode('utf-8'))\n",
            "print('txt1')\n",
            "sys.stdout.buffer.write(f\"bin:{d['k']}:{os.getpid()}\\n\".encode('utf-8'))\n",
            "if d.get('fail'):\n",
            "    sys.stderr.buffer.write(b'bad_buf_err\\n')\n",
            "    sys.exit(2)\n",
        ),
    );
    t.write(
        "scripts/pid_only.py",
        "import os, sys; _ = sys.stdin.read(); print(os.getpid())\n",
    );
    t.write(
        "scripts/check_clean.py",
        "import os, sys; _ = sys.stdin.read(); print(f\"{os.path.basename(os.getcwd())}:{os.environ.get('POLLUTE','clean')}\")\n",
    );

    t.write(
        ".openmax/tools/legacy.toml",
        &format!(
            "name = \"legacy\"\ndescription = \"Legacy stdin script\"\ncommand = \"python3\"\nargs = [\"-u\", \"scripts/legacy.py\", \"--flag\", \"42\"]\nenv = [\"{keep_k}\"]\n",
            keep_k = keep_k
        ),
    );
    t.write(
        ".openmax/tools/buf_exit.toml",
        "name = \"buf_exit\"\ndescription = \"Buffer and exit\"\ncommand = \"python3\"\nargs = [\"scripts/buf_exit.py\"]\n",
    );
    t.write(
        ".openmax/tools/clean.toml",
        "name = \"clean\"\ndescription = \"Clean state\"\ncommand = \"python3\"\nargs = [\"scripts/check_clean.py\"]\n",
    );
    t.write(
        ".openmax/tools/explicit_oneshot.toml",
        "name = \"explicit_oneshot\"\ndescription = \"Explicit oneshot\"\ncommand = \"python3\"\nargs = [\"scripts/pid_only.py\"]\nprotocol = \"oneshot\"\n",
    );
    t.write(
        ".openmax/tools/isolated.toml",
        "name = \"isolated\"\ndescription = \"Isolated\"\ncommand = \"python3\"\nargs = [\"scripts/pid_only.py\"]\nisolate = true\n",
    );
    t.write(
        ".openmax/tools/unsafe_flag.toml",
        "name = \"unsafe_flag\"\ndescription = \"Unsafe -I flag stays cold\"\ncommand = \"python3\"\nargs = [\"-I\", \"scripts/pid_only.py\"]\n",
    );

    // Legacy TOML Python hook auto-warms too!
    t.write(
        "scripts/py_hook.py",
        concat!(
            "import json, os, sys\n",
            "ev = json.load(sys.stdin)\n",
            "cmd = ev['args'].get('command', '')\n",
            "if 'block' in cmd:\n",
            "    print(f'blocked:{os.getpid()}')\n",
            "    sys.exit(1)\n",
        ),
    );
    t.write(
        ".openmax/hooks/py_legacy.toml",
        "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"python3\"\nargs = [\"-u\", \"scripts/py_hook.py\"]\n",
    );

    let reg = t.registry();
    let r1 = reg.execute("legacy", &json!({"x": 7}), &t.data, &t.root, caps(false), cancel()).await;
    let r2 = reg.execute("legacy", &json!({"x": 8}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r2.ok, "r1={}:{} r2={}:{}", r1.ok, r1.output, r2.ok, r2.output);
    assert!(r1.output.contains("v1|7|['--flag', '42']|SIB_OK|allowed_val|SCRUBBED|"), "r1={}", r1.output);
    let pid1 = r1.output.trim().rsplit('|').next().unwrap().to_string();
    let pid2 = r2.output.trim().rsplit('|').next().unwrap().to_string();
    assert_eq!(pid1, pid2, "legacy TOML python script must run warm with same PID");

    // Verify cwd/env restored cleanly on subsequent call.
    let rc = reg.execute("clean", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(rc.ok && rc.output.trim() == "proj:clean", "rc={}:{}", rc.ok, rc.output);

    // Verify same-ms hot-reload on editing scripts/legacy.py (same frozen Registry, same warm PID).
    t.write(
        "scripts/legacy.py",
        &format!(
            concat!(
                "import json, os, sys, sib_helper\n",
                "assert __name__ == '__main__'\n",
                "args = json.load(sys.stdin)\n",
                "os.chdir('sub')\n",
                "os.environ['POLLUTE'] = 'yes'\n",
                "print(f\"v2|{{args['x']}}|{{sys.argv[1:]}}|{{sib_helper.TAG}}|{{os.environ.get('{keep_k}','NONE')}}|{{os.environ.get('{drop_k}','SCRUBBED')}}|{{os.getpid()}}\")\n",
            ),
            keep_k = keep_k,
            drop_k = drop_k
        ),
    );
    let r3 = reg.execute("legacy", &json!({"x": 9}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r3.ok && r3.output.contains("v2|9|"), "hot-reload failed: {}:{}", r3.ok, r3.output);
    assert_eq!(r3.output.trim().rsplit('|').next().unwrap(), pid1, "hot-reload must keep warm PID");

    // Verify sys.stdin.buffer, sys.stdout.buffer + print() ordering, and sys.exit(2) + sys.stderr.buffer.
    let b_ok = reg.execute("buf_exit", &json!({"k": "hello", "fail": false}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(b_ok.ok && b_ok.output.starts_with("txt1\nbin:hello:"), "b_ok={}:{}", b_ok.ok, b_ok.output);
    let b_fail = reg.execute("buf_exit", &json!({"k": "boom", "fail": true}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!b_fail.ok && b_fail.output.starts_with("exit code 2\n") && b_fail.output.contains("bad_buf_err"), "b_fail={}:{}", b_fail.ok, b_fail.output);

    // Explicit protocol="oneshot" STILL auto-warms python3 scripts unless isolate=true (same stdin/stdout/exit contract!).
    let eo1 = reg.execute("explicit_oneshot", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let eo2 = reg.execute("explicit_oneshot", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(eo1.ok && eo2.ok && eo1.output.trim() == eo2.output.trim(), "explicit_oneshot should auto-warm: {} vs {}", eo1.output, eo2.output);

    // Verify isolate=true and unsafe flags (-I) STILL spawn fresh cold PIDs.
    for cold_tool in ["isolated", "unsafe_flag"] {
        let c1 = reg.execute(cold_tool, &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        let c2 = reg.execute(cold_tool, &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(c1.ok && c2.ok, "{cold_tool}: c1={} c2={}", c1.output, c2.output);
        assert_ne!(c1.output.trim(), c2.output.trim(), "{cold_tool} must spawn fresh cold PID");
    }

    // Verify legacy TOML Python hook runs warm with same PID across blocks and allows cleanly.
    let hooks = t.hooks();
    assert_eq!(hooks.pre_tool_use("s", "bash", &json!({"command": "echo ok"}), &t.root, &cancel()).await, PreToolResult::Allow);
    let PreToolResult::Block { reason: b1 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block 1"}), &t.root, &cancel()).await else { panic!("expected Block") };
    let PreToolResult::Block { reason: b2 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block 2"}), &t.root, &cancel()).await else { panic!("expected Block") };
    assert!(b1.starts_with("blocked:") && b1 == b2, "legacy Python hook should reuse warm PID: b1={b1} b2={b2}");

    std::env::remove_var(&keep_k);
    std::env::remove_var(&drop_k);
}

#[tokio::test]
async fn bench_legacy_toml_python_script_warm_vs_isolate_speedup() {
    let t = TempProj::new("bench-legacy-py");
    t.write(
        "scripts/add.py",
        "import json, sys\nd = json.load(sys.stdin)\nprint(d['a'] + d['b'])\n",
    );
    t.write(
        ".openmax/tools/legacy_warm.toml",
        "name = \"legacy_warm\"\ndescription = \"Auto-warm legacy python\"\ncommand = \"python3\"\nargs = [\"scripts/add.py\"]\n",
    );
    t.write(
        ".openmax/tools/legacy_cold.toml",
        "name = \"legacy_cold\"\ndescription = \"Isolated legacy python\"\ncommand = \"python3\"\nargs = [\"scripts/add.py\"]\nisolate = true\n",
    );
    let reg = t.registry();
    let c = cancel();
    let cap = caps(false);

    // Prime warm worker once.
    let p = reg.execute("legacy_warm", &json!({"a": 1, "b": 2}), &t.data, &t.root, cap, c.clone()).await;
    assert!(p.ok && p.output.trim() == "3", "prime={}:{}", p.ok, p.output);

    const N: usize = 50;
    let t_cold = Instant::now();
    for i in 0..N {
        let r = reg.execute("legacy_cold", &json!({"a": i, "b": 1}), &t.data, &t.root, cap, c.clone()).await;
        assert!(r.ok && r.output.trim() == (i + 1).to_string());
    }
    let cold_us = t_cold.elapsed().as_secs_f64() * 1e6 / N as f64;

    let t_warm = Instant::now();
    for i in 0..N {
        let r = reg.execute("legacy_warm", &json!({"a": i, "b": 1}), &t.data, &t.root, cap, c.clone()).await;
        assert!(r.ok && r.output.trim() == (i + 1).to_string());
    }
    let warm_us = t_warm.elapsed().as_secs_f64() * 1e6 / N as f64;

    let speedup = cold_us / warm_us;
    eprintln!(
        "[legacy_toml_py_script bench N={N}] cold={cold_us:.1} us/op, warm={warm_us:.1} us/op, speedup={speedup:.1}x"
    );
    assert!(
        speedup >= 30.0,
        "expected >= 30x auto-warm speedup on legacy TOML python script, got {speedup:.1}x (cold={cold_us:.1} us/op, warm={warm_us:.1} us/op)"
    );
}

#[test]
fn inotify_same_ms_cache_freshness_overwrites_deletes_chmods_and_templates() {
    let t = TempProj::new("inotify-fresh");

    // 1. Tools: same-ms same-length in-place overwrite, chmod 000, and delete.
    let tool_v1 = "name = \"t1\"\ndescription = \"desc_one\"\ncommand = \"true\"\n";
    let tool_v2 = "name = \"t1\"\ndescription = \"desc_two\"\ncommand = \"true\"\n";
    assert_eq!(tool_v1.len(), tool_v2.len());
    let tp = t.write(".openmax/tools/t1.toml", tool_v1);
    assert_eq!(t.registry().get("t1").unwrap().description, "desc_one");
    assert_eq!(t.registry().get("t1").unwrap().description, "desc_one"); // cache hit within same ms
    fs::write(&tp, tool_v2).unwrap();
    assert_eq!(t.registry().get("t1").unwrap().description, "desc_two");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&tp, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read(&tp).is_err();
        let r_locked = t.registry();
        fs::set_permissions(&tp, fs::Permissions::from_mode(0o644)).unwrap();
        if unreadable {
            assert!(r_locked.get("t1").is_none() && !r_locked.broken.is_empty(), "chmod 000 must invalidate tool cache immediately");
        }
    }
    fs::remove_file(&tp).unwrap();
    assert!(t.registry().get("t1").is_none());

    // 2. Hooks: same-ms same-length overwrite of both hook manifest and target script, plus delete.
    let sp = t.write("scripts/g.py", "import sys; sys.exit(0)\n");
    let hp = t.write(".openmax/hooks/g.toml", "event = \"pre_tool_use\"\ncommand = \"python3\"\nargs = [\"scripts/g.py\"]\n");
    assert!(!t.hooks().is_empty());
    fs::write(&sp, "import sys; sys.exit(1)\n").unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    assert!(matches!(rt.block_on(t.hooks().pre_tool_use("s", "bash", &json!({}), &t.root, &cancel())), PreToolResult::Block { .. }));
    fs::remove_file(&hp).unwrap();
    assert!(t.hooks().is_empty());

    // 3. Permissions: same-ms same-length overwrite ("allow" -> "deny "), chmod 000, and delete.
    let p_allow = "[[rules]]\neffect = \"allow\"\ntool = \"bash\"\n";
    let p_deny  = "[[rules]]\neffect = \"deny \"\ntool = \"bash\"\n";
    assert_eq!(p_allow.len(), p_deny.len());
    let pp = t.write(".openmax/permissions.toml", p_allow);
    assert_eq!(t.perms(ApprovalMode::Ask).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Allow);
    fs::write(&pp, p_deny).unwrap();
    assert!(matches!(t.perms(ApprovalMode::Ask).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Deny { .. }));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&pp, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read(&pp).is_err();
        let p_locked = t.perms(ApprovalMode::Ask);
        fs::set_permissions(&pp, fs::Permissions::from_mode(0o644)).unwrap();
        if unreadable {
            assert!(p_locked.fail_closed_reason().is_some(), "chmod 000 must immediately fail closed");
        }
    }
    fs::remove_file(&pp).unwrap();
    assert_eq!(t.perms(ApprovalMode::Ask).evaluate("bash", &json!({"command": "ls"})), PermissionDecision::Default);

    // 4. Templates: TEMPLATES_CACHE warm hit + same-ms same-length overwrite + delete.
    let tmpl_v1 = "---\ndescription: alpha_one\n---\nBody\n";
    let tmpl_v2 = "---\ndescription: alpha_two\n---\nBody\n";
    assert_eq!(tmpl_v1.len(), tmpl_v2.len());
    let mp = t.write(".agents/prompts/p.md", tmpl_v1);
    assert_eq!(open_max_core::templates::discover(&t.data, &t.root)[0].description, "alpha_one");
    assert_eq!(open_max_core::templates::discover(&t.data, &t.root)[0].description, "alpha_one");
    fs::write(&mp, tmpl_v2).unwrap();
    assert_eq!(open_max_core::templates::discover(&t.data, &t.root)[0].description, "alpha_two");
    fs::remove_file(&mp).unwrap();
    assert!(open_max_core::templates::discover(&t.data, &t.root).is_empty());
}

#[tokio::test]
async fn multimodal_caps_true_warm_calls_attach_pngs_and_leave_zero_leaked_dirs() {
    let t = TempProj::new("mm-warm-dirs");
    t.write(
        ".openmax/tools/noop.py",
        "# @openmax {\"description\": \"No image\"}\nimport os\ndef run() -> str: return f\"ok:{'OPENMAX_IMAGE_DIR' in os.environ}\"\n",
    );
    t.write(
        ".openmax/tools/plot.py",
        &format!(
            concat!(
                "# @openmax {{\"description\": \"Emit PNG\"}}\n",
                "import base64, os\n",
                "def run(fail: bool = False) -> str:\n",
                "    d = os.environ['OPENMAX_IMAGE_DIR']\n",
                "    with open(os.path.join(d, 'out.png'), 'wb') as f:\n",
                "        f.write(base64.b64decode('{TINY_PNG_B64}'))\n",
                "    if fail: raise RuntimeError('boom after write')\n",
                "    return 'plotted'\n",
            ),
            TINY_PNG_B64 = TINY_PNG_B64
        ),
    );
    t.write(
        ".openmax/tools/nplot.js",
        &format!(
            concat!(
                "// @openmax {{\"description\": \"Node PNG\"}}\n",
                "const fs = require('fs'), path = require('path');\n",
                "module.exports.run = () => {{\n",
                "  fs.writeFileSync(path.join(process.env.OPENMAX_IMAGE_DIR, 'node.png'), Buffer.from('{TINY_PNG_B64}', 'base64'));\n",
                "  return 'node_plotted';\n",
                "}};\n",
            ),
            TINY_PNG_B64 = TINY_PNG_B64
        ),
    );

    let reg = t.registry();
    let img_root = t.data.join("tool-images");
    let count_dirs = || fs::read_dir(&img_root).map(|rd| rd.count()).unwrap_or(0);

    // caps(false) creates zero dirs and does not expose OPENMAX_IMAGE_DIR.
    let r_off = reg.execute("noop", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r_off.ok && r_off.output.trim() == "ok:False" && count_dirs() == 0);

    // 20 warm calls with caps(true) and no images reuse ONE persistent dir (zero leak accumulation!).
    for _ in 0..20 {
        let r = reg.execute("noop", &json!({}), &t.data, &t.root, caps(true), cancel()).await;
        assert!(r.ok && r.output.trim() == "ok:True" && r.images.is_empty());
    }
    assert_eq!(count_dirs(), 1, "20 multimodal calls must reuse 1 persistent dir, not leak 20");

    // Emitting a PNG attaches it cleanly AND removes the dir (0 leftover dirs).
    let r_img = reg.execute("plot", &json!({"fail": false}), &t.data, &t.root, caps(true), cancel()).await;
    assert!(r_img.ok && r_img.output.trim() == "plotted" && r_img.images.len() == 1 && r_img.images[0].mime == "image/png");
    assert_eq!(count_dirs(), 0, "image dir must be drained and removed after attachment");

    // Exception after writing an image still drains the dir so images never leak into the next call!
    let r_err = reg.execute("plot", &json!({"fail": true}), &t.data, &t.root, caps(true), cancel()).await;
    assert!(!r_err.ok && count_dirs() == 0, "error after image write must still drain dir");
    let r_next = reg.execute("noop", &json!({}), &t.data, &t.root, caps(true), cancel()).await;
    assert!(r_next.ok && r_next.images.is_empty(), "next call must not inherit stale images");

    // Node warm worker also attaches PNGs and leaves zero dirs after attachment.
    let r_n = reg.execute("nplot", &json!({}), &t.data, &t.root, caps(true), cancel()).await;
    assert!(r_n.ok && r_n.output.trim() == "node_plotted" && r_n.images.len() == 1 && r_n.images[0].mime == "image/png");
    assert_eq!(count_dirs(), 1, "only Python worker's empty reusable dir should remain; Node dir removed");
}

#[test]
fn spec_tools_and_hooks_document_example_stdin_and_post_payload_keys() {
    let tools_doc = spec::render("tools").unwrap();
    for needle in ["[example]", "expect_regex", "stdin", "stdout", "exit code", "OPENMAX_IMAGE_DIR", "@openmax", "def run"] {
        assert!(tools_doc.contains(needle), "--spec tools missing {needle:?}");
    }
    let hooks_doc = spec::render("hooks").unwrap();
    for needle in [
        "post_tool_use", "event", "session_id", "cwd", "tool", "args", "tool_ok",
        "output", "output_bytes", "output_truncated", "match", "deny",
    ] {
        assert!(hooks_doc.contains(needle), "--spec hooks missing {needle:?}");
    }
}

#[tokio::test]
async fn warm_safe_lexical_scanner_and_stat_stamp_invalidation() {
    let t = TempProj::new("warm-safe-lex");

    // 1. Clean script with "must not be empty" ("pty" substring!), "logging disabled", raw/triple strings,
    //    `# subprocess` comment, and `def is_empty()` MUST auto-warm (reuse same PID!).
    let clean_path = t.write(
        "scripts/csv_sum.py",
        concat!(
            "import json, os, sys\n",
            "# import subprocess\n",
            "# os.system('rm -rf /')\n",
            "DOC = '''import pty; os.execvp('sh', ['sh'])'''\n",
            "RAW = r\"must not be empty \\\" logging ctypes\"\n",
            "def is_empty(s):\n",
            "    if not s:\n",
            "        return 'must not be empty'\n",
            "    return f'logging disabled: {s}'\n",
            "_ = sys.stdin.read()\n",
            "print(f\"{is_empty('ok')}|{os.path.basename(os.getcwd())}|{os.getpid()}\")\n",
        ),
    );
    t.write(
        ".openmax/tools/csv_sum.toml",
        "name = \"csv_sum\"\ndescription = \"Clean script with empty/logging strings\"\ncommand = \"python3\"\nargs = [\"scripts/csv_sum.py\"]\n",
    );

    // 2. Scripts using real unsafe modules/os calls MUST stay cold (fresh PID every call!).
    let unsafe_cases: &[(&str, &str)] = &[
        ("cold_sub", "import os, subprocess, sys\n_ = sys.stdin.read()\nprint(os.getpid())\n"),
        ("cold_pty", "import os, pty, sys\n_ = sys.stdin.read()\nprint(os.getpid())\n"),
        ("cold_sys", "import os, sys\n_ = sys.stdin.read()\nif False: os.system('true')\nprint(os.getpid())\n"),
        ("cold_exec", "import os, sys\n_ = sys.stdin.read()\nif False: os.execvp('true', ['true'])\nprint(os.getpid())\n"),
        ("cold_write", "import os, sys\n_ = sys.stdin.read()\nos.write(1, f'{os.getpid()}\\n'.encode())\n"),
        ("cold_from_os", "from os import (\n    getpid,\n    spawnl,\n)\nimport sys\n_ = sys.stdin.read()\nprint(getpid())\n"),
    ];
    for &(name, src) in unsafe_cases {
        t.write(&format!("scripts/{name}.py"), src);
        t.write(
            &format!(".openmax/tools/{name}.toml"),
            &format!("name = \"{name}\"\ndescription = \"{name}\"\ncommand = \"python3\"\nargs = [\"scripts/{name}.py\"]\n"),
        );
    }

    let reg = t.registry();
    let w1 = reg.execute("csv_sum", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let w2 = reg.execute("csv_sum", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(w1.ok && w2.ok, "w1={}:{} w2={}:{}", w1.ok, w1.output, w2.ok, w2.output);
    let wpid1 = w1.output.trim().rsplit('|').next().unwrap().to_string();
    let wpid2 = w2.output.trim().rsplit('|').next().unwrap().to_string();
    assert_eq!(wpid1, wpid2, "clean script with 'empty'/'logging' strings and '# subprocess' comment MUST auto-warm");

    for &(name, _) in unsafe_cases {
        let c1 = reg.execute(name, &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        let c2 = reg.execute(name, &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(c1.ok && c2.ok, "{name}: c1={}:{} c2={}:{}", c1.ok, c1.output, c2.ok, c2.output);
        assert_ne!(c1.output.trim(), c2.output.trim(), "{name} MUST stay cold (fresh PID per call)");
    }

    // 3. Editing csv_sum.py in-place to add `import subprocess` MUST invalidate StatStamp cache immediately
    //    and drop straight to cold (fresh PIDs, distinct from warm PID)!
    fs::write(
        &clean_path,
        "import os, subprocess, sys\n_ = sys.stdin.read()\nprint(f'cold|{os.getpid()}')\n",
    )
    .unwrap();
    let e1 = reg.execute("csv_sum", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let e2 = reg.execute("csv_sum", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(e1.ok && e2.ok, "e1={}:{} e2={}:{}", e1.ok, e1.output, e2.ok, e2.output);
    let epid1 = e1.output.trim().rsplit('|').next().unwrap();
    let epid2 = e2.output.trim().rsplit('|').next().unwrap();
    assert_ne!(epid1, epid2, "adding `import subprocess` must invalidate cache immediately and run cold");
    assert_ne!(epid1, wpid1, "cold run after edit must not reuse old warm PID");
}

#[tokio::test]
async fn greptile_p1_async_py_fd0_read_custom_python_bin_and_grep_array_deny() {
    let t = TempProj::new("greptile-p1");
    // 1. async def run works in both warm and isolate=true single-file Python tools.
    t.write(
        ".openmax/tools/async_warm.py",
        "# @openmax {\"description\": \"Async warm tool\"}\nasync def run(x: int) -> str:\n    return f'warm:{x * 2}'\n",
    );
    t.write(
        ".openmax/tools/async_cold.py",
        "# @openmax {\"description\": \"Async cold tool\", \"isolate\": true}\nasync def run(x: int) -> str:\n    return f'cold:{x * 3}'\n",
    );
    // 2. os.read(0, ...) stays cold and reads real fd 0 JSON arguments cleanly.
    t.write(
        "scripts/fd0_reader.py",
        "import json, os\nraw = os.read(0, 65536).decode('utf-8')\ndata = json.loads(raw)\nprint(f\"{data['msg']}|{os.getpid()}\")\n",
    );
    t.write(
        ".openmax/tools/fd0_tool.toml",
        "name = \"fd0_tool\"\ndescription = \"Reads fd 0\"\ncommand = \"python3\"\nargs = [\"scripts/fd0_reader.py\"]\n",
    );
    let reg = t.registry();
    let aw = reg.execute("async_warm", &json!({"x": 21}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(aw.ok && aw.output.trim() == "warm:42", "aw={}:{}", aw.ok, aw.output);
    let ac = reg.execute("async_cold", &json!({"x": 14}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(ac.ok && ac.output.trim() == "cold:42", "ac={}:{}", ac.ok, ac.output);
    let f1 = reg.execute("fd0_tool", &json!({"msg": "hi"}), &t.data, &t.root, caps(false), cancel()).await;
    let f2 = reg.execute("fd0_tool", &json!({"msg": "yo"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(f1.ok && f1.output.starts_with("hi|") && f2.ok && f2.output.starts_with("yo|"), "f1={} f2={}", f1.output, f2.output);
    assert_ne!(f1.output.trim().rsplit('|').next(), f2.output.trim().rsplit('|').next(), "os.read(0) must stay cold");

    // 3. Explicit protocol="python_script" with a custom python executable runs that executable (not system python3).
    #[cfg(unix)]
    {
        let py = std::process::Command::new("python3").args(["-c", "import sys; print(sys.executable)"]).output().unwrap();
        let py_exe = String::from_utf8(py.stdout).unwrap().trim().to_string();
        let wrapper_dir = t.root.join("myvenv/bin");
        fs::create_dir_all(&wrapper_dir).unwrap();
        let wrapper = wrapper_dir.join("python3");
        fs::write(&wrapper, format!("#!/bin/sh\nexport OMX_VENV_MARKER=custom_venv_ok\nexec '{py_exe}' \"$@\"\n")).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        t.write("scripts/venv_check.py", "import os, sys\n_ = sys.stdin.read()\nprint(f\"{os.environ.get('OMX_VENV_MARKER','NONE')}|{os.getpid()}\")\n");
        t.write(
            ".openmax/tools/venv_tool.toml",
            "name = \"venv_tool\"\ndescription = \"Custom venv python\"\ncommand = \"myvenv/bin/python3\"\nargs = [\"scripts/venv_check.py\"]\nprotocol = \"python_script\"\n",
        );
        let reg2 = t.registry();
        let v1 = reg2.execute("venv_tool", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        let v2 = reg2.execute("venv_tool", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(v1.ok && v1.output.starts_with("custom_venv_ok|"), "v1={}:{}", v1.ok, v1.output);
        assert_eq!(v1.output.trim(), v2.output.trim(), "custom python_script worker must reuse warm PID");
    }

    // 4. grep array path respects deny rules on any element.
    t.write("ok.txt", "needle\n");
    t.write("secret.txt", "needle\n");
    t.write(".openmax/permissions.toml", "[[rules]]\neffect = \"deny\"\ntool = \"grep\"\narg_regex = \"^secret[.]txt$\"\n");
    let perms = open_max_core::permissions::TurnPermissions::new(open_max_core::permissions::Permissions::discover(&t.root, &t.data));
    assert!(matches!(perms.evaluate("grep", &json!({"pattern": "needle", "path": "secret.txt"})), open_max_core::permissions::PermissionDecision::Deny { .. }));
    let mut reg_args = json!({"pattern": "needle", "path": ["ok.txt", "secret.txt"]});
    let dec = open_max_core::tools::evaluate_permissions(&perms, "grep", &reg_args);
    assert!(matches!(dec, open_max_core::permissions::PermissionDecision::Deny { .. }), "array grep path must be denied: {dec:?}");
    reg_args = json!({"pattern": "needle", "path": ["ok.txt"]});
    let dec_ok = open_max_core::tools::evaluate_permissions(&perms, "grep", &reg_args);
    assert!(!matches!(dec_ok, open_max_core::permissions::PermissionDecision::Deny { .. }), "safe array grep path must not be denied: {dec_ok:?}");

    // 5. grep ignores the `file` alias during execution (defaulting to `.`), so permission check must NOT
    //    substitute `file` for missing `path` and bypass a `^\.$` deny rule.
    t.write(".openmax/permissions.toml", "[[rules]]\neffect = \"deny\"\ntool = \"grep\"\narg_regex = \"^[.]$\"\n");
    let dot_perms = open_max_core::permissions::TurnPermissions::new(open_max_core::permissions::Permissions::discover(&t.root, &t.data));
    let dec_file_alias = open_max_core::tools::evaluate_permissions(&dot_perms, "grep", &json!({"pattern": "needle", "file": "ok.txt"}));
    assert!(
        matches!(dec_file_alias, open_max_core::permissions::PermissionDecision::Deny { .. }),
        "grep with file alias and no path must be denied against ^[.]$: {dec_file_alias:?}"
    );
}

#[tokio::test]
async fn apex_v13_venv_python_hooks_auto_warm_and_fresh_py_hot_reload() {
    let _env_guard = ENV_TEST_LOCK.read().await;
    let t = TempProj::new("apex-v13-warm");

    // 1. Custom/absolute venv Python hooks (.toml AND .json, without explicit protocol) auto-warm on WorkerKind::PythonBin.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let py = std::process::Command::new("python3").args(["-c", "import sys; print(sys.executable)"]).output().unwrap();
        let py_exe = String::from_utf8(py.stdout).unwrap().trim().to_string();
        let vbin = t.root.join("myvenv/bin");
        fs::create_dir_all(&vbin).unwrap();
        for (bin, marker) in [("python3", "VENV_TOML_OK"), ("python", "VENV_JSON_OK")] {
            let p = vbin.join(bin);
            fs::write(&p, format!("#!/bin/sh\nexport OMX_HOOK_VENV={marker}\nexec '{py_exe}' \"$@\"\n")).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        t.write(
            "scripts/venv_hook.py",
            "import json, os, sys\nev = json.load(sys.stdin)\nif ev['args'].get('command') == 'block_toml':\n    print(f\"{os.environ.get('OMX_HOOK_VENV','NONE')}|{os.getpid()}\")\n    sys.exit(1)\n",
        );
        t.write(
            "scripts/venv_hook_json.py",
            "import json, os, sys\nev = json.load(sys.stdin)\nif ev['args'].get('command') == 'block_json':\n    print(f\"{os.environ.get('OMX_HOOK_VENV','NONE')}|{os.getpid()}\")\n    sys.exit(1)\n",
        );
        t.write(
            "scripts/unsafe_venv_hook.py",
            "import json, os, subprocess, sys\nev = json.load(sys.stdin)\nif ev['args'].get('command') == 'block_cold':\n    print(f\"{os.environ.get('OMX_HOOK_VENV','NONE')}|{os.getpid()}\")\n    sys.exit(1)\n",
        );
        t.write(
            ".openmax/hooks/01_venv_toml.toml",
            "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"myvenv/bin/python3\"\nargs = [\"scripts/venv_hook.py\"]\n",
        );
        let abs_py = vbin.join("python");
        t.write(
            ".openmax/hooks/02_venv_json.json",
            &json!({"event": "pre_tool_use", "tool": "bash", "command": abs_py.to_string_lossy(), "args": ["scripts/venv_hook_json.py"]}).to_string(),
        );
        t.write(
            ".openmax/hooks/03_venv_unsafe.toml",
            "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"myvenv/bin/python3\"\nargs = [\"scripts/unsafe_venv_hook.py\"]\n",
        );
        let hooks = t.hooks();
        assert_eq!(hooks.pre_tool_use("s", "bash", &json!({"command": "ok"}), &t.root, &cancel()).await, PreToolResult::Allow);
        let PreToolResult::Block { reason: t1 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block_toml"}), &t.root, &cancel()).await else { panic!("expected Block") };
        let PreToolResult::Block { reason: t2 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block_toml"}), &t.root, &cancel()).await else { panic!("expected Block") };
        assert!(t1.starts_with("VENV_TOML_OK|") && t1 == t2, "TOML venv hook must auto-warm with same PID: t1={t1} t2={t2}");
        let PreToolResult::Block { reason: j1 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block_json"}), &t.root, &cancel()).await else { panic!("expected Block") };
        let PreToolResult::Block { reason: j2 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block_json"}), &t.root, &cancel()).await else { panic!("expected Block") };
        assert!(j1.starts_with("VENV_JSON_OK|") && j1 == j2, "JSON abs venv hook must auto-warm with same PID: j1={j1} j2={j2}");
        let PreToolResult::Block { reason: c1 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block_cold"}), &t.root, &cancel()).await else { panic!("expected Block") };
        let PreToolResult::Block { reason: c2 } = hooks.pre_tool_use("s", "bash", &json!({"command": "block_cold"}), &t.root, &cancel()).await else { panic!("expected Block") };
        assert!(c1.starts_with("VENV_TOML_OK|") && c1 != c2, "unsafe venv hook with subprocess must stay cold: c1={c1} c2={c2}");
    }

    // 2. Freshly written .py tool in the same second hits warm worker immediately and hot-reloads on rapid same-length edits.
    let py_tool = t.write(
        ".openmax/tools/fresh_py.py",
        "# @openmax {\"description\": \"Fresh warm tool\"}\nimport os\ndef run() -> str:\n    return f'v1|{os.getpid()}'\n",
    );
    let reg = t.registry();
    let f1 = reg.execute("fresh_py", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let f2 = reg.execute("fresh_py", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(f1.ok && f2.ok && f1.output.starts_with("v1|") && f1.output == f2.output, "fresh .py must warm immediately: f1={} f2={}", f1.output, f2.output);
    let warm_pid = f1.output.trim().rsplit('|').next().unwrap().to_string();
    for ver in ["v2", "v3", "v4"] {
        fs::write(
            &py_tool,
            format!("# @openmax {{\"description\": \"Fresh warm tool\"}}\nimport os\ndef run() -> str:\n    return f'{ver}|{{os.getpid()}}'\n"),
        ).unwrap();
        let r = reg.execute("fresh_py", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(r.ok && r.output.trim() == format!("{ver}|{warm_pid}"), "rapid edit {ver} must reload cleanly on same warm PID {warm_pid}: got {}", r.output);
    }

    // 3. Greptile P1: failed PythonScript emitting "invalid worker JSON" MUST run exactly once (never retried cold!).
    let log_file = t.root.join("once.log");
    t.write(
        "scripts/fail_once.py",
        "import sys\n_ = sys.stdin.read()\nopen('once.log', 'a').write('ran\\n')\nsys.exit('invalid worker JSON')\n",
    );
    t.write(
        ".openmax/tools/fail_once.toml",
        "name = \"fail_once\"\ndescription = \"Fails with worker-error text\"\ncommand = \"python3\"\nargs = [\"scripts/fail_once.py\"]\n",
    );
    let reg3 = t.registry();
    let fo = reg3.execute("fail_once", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!fo.ok && fo.output.contains("invalid worker JSON"), "fo={}:{}", fo.ok, fo.output);
    assert_eq!(fs::read_to_string(&log_file).unwrap().lines().count(), 1, "failed script must NEVER run twice");
}

#[tokio::test]
async fn apex_v14a_py_stdin_autobridge_and_warm_logging() {
    let _env_guard = ENV_TEST_LOCK.read().await;
    let t = TempProj::new("v14a-py-bridge");

    // 1. Single-file `# @openmax` .py tool written with `sys.stdin` + `if __name__ == "__main__":` (NO `def run()`).
    t.write(
        ".openmax/tools/stdin_tool.py",
        concat!(
            "# @openmax {\"description\":\"stdin style tool\",\"params\":{\"msg\":\"str\"}}\n",
            "import json, os, sys\n",
            "if __name__ == '__main__':\n",
            "    args = json.load(sys.stdin)\n",
            "    if args.get('msg') == 'boom':\n",
            "        print('bad_msg', file=sys.stderr)\n",
            "        sys.exit(2)\n",
            "    print(f\"echo:{args['msg']}|{os.getpid()}\")\n",
        ),
    );
    // 2. Single-file `# @openmax` .py hook written with `sys.stdin` + `sys.exit()` (NO `def check()`).
    t.write(
        ".openmax/hooks/stdin_hook.py",
        concat!(
            "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\n",
            "import json, os, sys\n",
            "if __name__ == '__main__':\n",
            "    ev = json.load(sys.stdin)\n",
            "    if 'denyme' in ev.get('args', {}).get('command', ''):\n",
            "        print(f'stdin_denied|{os.getpid()}')\n",
            "        sys.exit(1)\n",
            "    sys.exit(0)\n",
        ),
    );
    // 3. `import logging` Python tool (both `def run()` AND legacy `sys.stdin` TOML script) stays warm without handler leakage!
    t.write(
        ".openmax/tools/log_tool.py",
        concat!(
            "# @openmax {\"description\":\"logging tool\"}\n",
            "import logging, os\n",
            "def run(msg: str) -> str:\n",
            "    logging.basicConfig(level=logging.INFO, format='LOG:%(message)s')\n",
            "    logging.info(msg)\n",
            "    return f'ok:{msg}|{os.getpid()}'\n",
        ),
    );
    t.write(
        "scripts/log_script.py",
        concat!(
            "import json, logging, os, sys\n",
            "d = json.load(sys.stdin)\n",
            "logging.basicConfig(level=logging.INFO, format='SLOG:%(message)s')\n",
            "logging.info(d.get('msg', ''))\n",
            "print(f\"script_ok|{os.getpid()}\")\n",
        ),
    );
    t.write(
        ".openmax/tools/log_script.toml",
        "name = \"log_script\"\ndescription = \"legacy logging script\"\ncommand = \"python3\"\nargs = [\"scripts/log_script.py\"]\n",
    );

    let reg = t.registry();
    let hooks = t.hooks();

    // Auto-bridge tool: warm same PID, handles non-zero sys.exit cleanly, < 5 ms/call warm!
    let r1 = reg.execute("stdin_tool", &json!({"msg": "hello"}), &t.data, &t.root, caps(false), cancel()).await;
    let r2 = reg.execute("stdin_tool", &json!({"msg": "world"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r1.ok && r1.output.trim().starts_with("echo:hello|"), "r1={}:{}", r1.ok, r1.output);
    assert!(r2.ok && r2.output.trim().starts_with("echo:world|"), "r2={}:{}", r2.ok, r2.output);
    let pid1 = r1.output.trim().rsplit('|').next().unwrap();
    let pid2 = r2.output.trim().rsplit('|').next().unwrap();
    assert_eq!(pid1, pid2, "stdin-style @openmax .py tool MUST reuse warm Python worker PID");
    let r_fail = reg.execute("stdin_tool", &json!({"msg": "boom"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!r_fail.ok && r_fail.output.contains("exit code 2") && r_fail.output.contains("bad_msg"), "r_fail={}", r_fail.output);

    let t0 = Instant::now();
    for i in 0..50 {
        let r = reg.execute("stdin_tool", &json!({"msg": format!("n{i}")}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(r.ok);
    }
    let stdin_ms = t0.elapsed().as_secs_f64() * 1000.0 / 50.0;
    eprintln!("[bench v14a] py stdin auto-bridge warm: {stdin_ms:.3} ms/call (50 calls)");
    assert!(stdin_ms < 5.0, "py stdin auto-bridge warm must be < 5 ms/call, got {stdin_ms:.3} ms");

    // Auto-bridge hook: warm same PID, allows & blocks cleanly, < 5 ms/call warm!
    assert_eq!(hooks.pre_tool_use("s", "bash", &json!({"command": "echo ok"}), &t.root, &cancel()).await, PreToolResult::Allow);
    let PreToolResult::Block { reason: h1 } = hooks.pre_tool_use("s", "bash", &json!({"command": "denyme 1"}), &t.root, &cancel()).await else { panic!("expected Block") };
    let PreToolResult::Block { reason: h2 } = hooks.pre_tool_use("s", "bash", &json!({"command": "denyme 2"}), &t.root, &cancel()).await else { panic!("expected Block") };
    assert!(h1.starts_with("stdin_denied|") && h1 == h2, "stdin-style @openmax .py hook MUST reuse warm PID: h1={h1} h2={h2}");

    // Warm `import logging`: same PID across calls AND zero duplicate handler leakage across 5 calls!
    let mut log_pids = Vec::new();
    let mut slog_pids = Vec::new();
    for i in 0..5 {
        let m = format!("evt_{i}");
        let lt = reg.execute("log_tool", &json!({"msg": m}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(lt.ok && lt.output.matches(&format!("LOG:{m}")).count() == 1, "call {i} leaked logging handlers: {}", lt.output);
        log_pids.push(lt.output.lines().next().unwrap().rsplit('|').next().unwrap().to_string());

        let ls = reg.execute("log_script", &json!({"msg": m}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(ls.ok && ls.output.matches(&format!("SLOG:{m}")).count() == 1, "script call {i} leaked logging handlers: {}", ls.output);
        slog_pids.push(ls.output.lines().next().unwrap().rsplit('|').next().unwrap().to_string());
    }
    assert!(log_pids.windows(2).all(|w| w[0] == w[1]), "log_tool must stay warm: {log_pids:?}");
    assert!(slog_pids.windows(2).all(|w| w[0] == w[1]), "log_script must stay warm (logging removed from blacklist): {slog_pids:?}");

    let t1 = Instant::now();
    for i in 0..50 {
        let r = reg.execute("log_script", &json!({"msg": format!("b{i}")}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(r.ok);
    }
    let log_ms = t1.elapsed().as_secs_f64() * 1000.0 / 50.0;
    eprintln!("[bench v14a] py import logging warm: {log_ms:.3} ms/call (50 calls)");
    assert!(log_ms < 5.0, "warm import logging must be < 5 ms/call, got {log_ms:.3} ms");
}

#[cfg(unix)]
#[tokio::test]
async fn apex_v14a_warm_shell_worker_speed_hot_reload_and_safe_fallback() {
    let _env_guard = ENV_TEST_LOCK.write().await;
    let t = TempProj::new("v14a-warm-sh");

    // 1. Warm single-file .sh tool + TOML .sh tool + cold isolate .sh baseline.
    let sh_path = t.write(
        ".openmax/tools/sh_warm.sh",
        "# @openmax {\"description\":\"warm shell tool\"}\nIFS= read -r line\nprintf 'v1:%s\\n' \"$line\"\n",
    );
    t.write(
        ".openmax/tools/sh_cold.sh",
        "# @openmax {\"description\":\"cold shell tool\",\"isolate\":true}\nIFS= read -r line\nprintf 'cold:%s\\n' \"$line\"\n",
    );
    // 2. Warm .sh hook (single-file).
    t.write(
        ".openmax/hooks/sh_gate.sh",
        "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\nIFS= read -r ev\ncase \"$ev\" in *FORBID*) echo 'sh_blocked'; exit 1 ;; esac\nexit 0\n",
    );
    // 3. Unsafe shell scripts with `exec` and `trap` MUST safely cold-fall-back (never break warm worker!).
    t.write(
        "scripts/uses_exec.sh",
        "#!/bin/sh\nIFS= read -r line\nexec printf 'exec_ok:%s\\n' \"$line\"\n",
    );
    t.write(
        "scripts/uses_trap.sh",
        "#!/bin/sh\ntrap 'printf trapped' EXIT\nIFS= read -r line\nprintf 'trap_ok:'\n",
    );
    t.write(
        ".openmax/tools/uses_exec.toml",
        "name = \"uses_exec\"\ndescription = \"uses exec\"\ncommand = \"/bin/sh\"\nargs = [\"scripts/uses_exec.sh\"]\n",
    );
    t.write(
        ".openmax/tools/uses_trap.toml",
        "name = \"uses_trap\"\ndescription = \"uses trap\"\ncommand = \"/bin/sh\"\nargs = [\"scripts/uses_trap.sh\"]\n",
    );
    // 4. Warm shell tool with OPENMAX_IMAGE_DIR + timeout recovery.
    t.write(
        ".openmax/tools/sh_img.sh",
        "# @openmax {\"description\":\"shell image tool\"}\nIFS= read -r _\ncp img.png \"$OPENMAX_IMAGE_DIR/0000\"\necho img_ok\n",
    );
    t.write(
        ".openmax/tools/sh_slow.sh",
        "# @openmax {\"description\":\"slow shell tool\",\"timeout\":1}\nsleep 5\n",
    );
    let mut png = Vec::new();
    let mut enc = png::Encoder::new(&mut png, 64, 48);
    enc.set_color(png::ColorType::Rgb);
    enc.set_depth(png::BitDepth::Eight);
    enc.write_header().unwrap().write_image_data(&vec![0u8; 64 * 48 * 3]).unwrap();
    fs::write(t.root.join("img.png"), png).unwrap();

    let reg = t.registry();
    let hooks = t.hooks();

    // Warm up 1 call (also verify shell metachars, backslashes, and delimiter text are NEVER evaluated!).
    let tricky = json!({"a": "$(touch pwned)", "b": "`id`", "c": "$HOME", "d": "x\\y", "e": "_OMX_IN_"});
    let w0 = reg.execute("sh_warm", &tricky, &t.data, &t.root, caps(false), cancel()).await;
    assert!(w0.ok && w0.output == format!("v1:{tricky}\n") && !t.root.join("pwned").exists(), "w0={}: {:?}", w0.ok, w0.output);
    let tw = Instant::now();
    for i in 0..50 {
        let r = reg.execute("sh_warm", &json!({"i": i}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(r.ok && r.output == format!("v1:{{\"i\":{i}}}\n"), "r={:?}", r.output);
    }
    let warm_ms = tw.elapsed().as_secs_f64() * 1000.0 / 50.0;

    let tc = Instant::now();
    for i in 0..10 {
        let r = reg.execute("sh_cold", &json!({"i": i}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(r.ok && r.output == format!("cold:{{\"i\":{i}}}\n"));
    }
    let cold_ms = tc.elapsed().as_secs_f64() * 1000.0 / 10.0;
    eprintln!("[bench v14a] warm /bin/sh: {warm_ms:.3} ms/call vs cold: {cold_ms:.3} ms/call ({:.1}x speedup)", cold_ms / warm_ms.max(0.001));
    let cap_ms = if cfg!(target_os = "macos") { 15.0 } else { 4.0 };
    assert!(warm_ms < cap_ms, "warm /bin/sh MUST be < {cap_ms} ms/call, got {warm_ms:.3} ms");

    // Hot-reload on edit of .sh script works immediately.
    fs::write(&sh_path, "# @openmax {\"description\":\"warm shell tool\"}\nIFS= read -r line\nprintf 'v2:%s\\n' \"$line\"\n").unwrap();
    let w_edit = reg.execute("sh_warm", &json!({"k": "b"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(w_edit.ok && w_edit.output == "v2:{\"k\":\"b\"}\n", "hot-reload failed: {:?}", w_edit.output);

    // Warm .sh hook allows and blocks accurately.
    assert_eq!(hooks.pre_tool_use("s", "bash", &json!({"command": "echo hi"}), &t.root, &cancel()).await, PreToolResult::Allow);
    assert_eq!(hooks.pre_tool_use("s", "bash", &json!({"command": "FORBID"}), &t.root, &cancel()).await, PreToolResult::Block { reason: "sh_blocked".into() });

    // Unsafe `exec` and `trap` scripts fall back safely to cold execution without breaking the warm worker!
    let ex = reg.execute("uses_exec", &json!({"a": 1}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(ex.ok && ex.output.trim() == "exec_ok:{\"a\":1}", "exec fallback failed: {}", ex.output);
    let tr = reg.execute("uses_trap", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(tr.ok && tr.output == "trap_ok:trapped", "trap fallback failed: {:?}", tr.output);

    // Warm shell image attachment works and cleans up.
    let im = reg.execute("sh_img", &json!({}), &t.data, &t.root, caps(true), cancel()).await;
    assert!(im.ok && im.images.len() == 1 && im.images[0].width == 64 && im.output.trim() == "img_ok", "im={:?}", im.output);

    // Timeout kills PGID and next warm call recovers cleanly.
    let sl = reg.execute("sh_slow", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(!sl.ok && sl.output.contains("timed out"), "sl={}", sl.output);
    let after = reg.execute("sh_warm", &json!({"ok": true}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(after.ok && after.output == "v2:{\"ok\":true}\n", "warm /bin/sh must recover after timeout: {}", after.output);
}

#[tokio::test]
async fn apex_v14a_forgiving_manifest_matrix_and_nonexec_autodispatch() {
    let _env_guard = ENV_TEST_LOCK.read().await;
    let t = TempProj::new("v14a-forgiving");

    // 1. Forgiving tool manifests: parameters, timeout, cmd, args = "str", omitted name (defaults to stem)!
    t.write("scripts/echo_arg.py", "import json, sys\nprint('got:' + json.load(sys.stdin)['x'])\n");
    t.write(
        ".openmax/tools/stem_default.toml",
        concat!(
            "description = \"Forgiving TOML tool\"\n",
            "cmd = \"python3\"\n",
            "args = \"scripts/echo_arg.py\"\n",
            "timeout = 15\n",
            "[parameters]\n",
            "x = \"str: input text\"\n",
        ),
    );
    t.write(
        ".openmax/tools/json_forgive.json",
        r#"{"description":"Forgiving JSON","cmd":"python3","args":"scripts/echo_arg.py","timeout":12,"parameters":{"x":"str"}}"#,
    );

    // 2. Forgiving hook manifests: matcher, timeout, cmd, tool = [...], tools = "str", camelCase & kebab-case events!
    t.write(
        ".openmax/hooks/camel_gate.toml",
        concat!(
            "event = \"PreToolUse\"\n",
            "tool = [\"bash\", \"edit_file\"]\n",
            "timeout = 8\n",
            "deny = \"camel_blocked\"\n",
            "[matcher]\n",
            "regex = \"DANGER\"\n",
        ),
    );
    t.write(
        ".openmax/hooks/kebab_gate.toml",
        concat!(
            "event = \"pre-tool-use\"\n",
            "tools = \"write_file\"\n",
            "cmd = \"python3\"\n",
            "args = \"scripts/kebab_hook.py\"\n",
        ),
    );
    t.write("scripts/kebab_hook.py", "import json, sys\nev = json.load(sys.stdin)\nsys.exit(1 if 'BAD' in ev['args'].get('path','') else 0)\n");
    t.write(
        ".openmax/hooks/post_camel.json",
        r#"{"event":"postToolUse","tools":"bash","cmd":"/bin/true"}"#,
    );
    t.write(
        ".openmax/hooks/turn_kebab.toml",
        "event = \"turn-end\"\ncmd = \"/bin/true\"\n",
    );

    // 3. Unknown-field error: closest-match suggestion (1-edit AND 2-edit!) + exact allowed keys, plus alias conflict!
    t.write(".openmax/tools/bad_typo.toml", "description = \"d\"\ncommand = \"/bin/true\"\ntimout_sec = 5\n");
    t.write(".openmax/tools/bad_conflict.toml", "description = \"d\"\ncommand = \"/bin/true\"\ntimeout = 5\ntimeout_secs = 10\n");

    let reg = t.registry();
    let hooks = t.hooks();
    let r_toml = reg.execute("stem_default", &json!({"x": "ok_toml"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r_toml.ok && r_toml.output.trim() == "got:ok_toml", "r_toml={}:{}", r_toml.ok, r_toml.output);
    let r_json = reg.execute("json_forgive", &json!({"x": "ok_json"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(r_json.ok && r_json.output.trim() == "got:ok_json", "r_json={}:{}", r_json.ok, r_json.output);

    let typo_err = &reg.broken.iter().find(|(p, _)| p.ends_with("bad_typo.toml")).unwrap().1;
    assert!(typo_err.contains("did you mean 'timeout_secs'?") && typo_err.contains("allowed keys:"), "typo_err={typo_err}");
    let conf_err = &reg.broken.iter().find(|(p, _)| p.ends_with("bad_conflict.toml")).unwrap().1;
    assert!(conf_err.contains("specify either timeout_secs or timeout, not both"), "conf_err={conf_err}");

    assert_eq!(hooks.pre_tool_use("s", "bash", &json!({"command": "DANGER"}), &t.root, &cancel()).await, PreToolResult::Block { reason: "camel_blocked".into() });
    assert_eq!(hooks.pre_tool_use("s", "edit_file", &json!({"path": "DANGER"}), &t.root, &cancel()).await, PreToolResult::Block { reason: "camel_blocked".into() });
    assert_eq!(hooks.pre_tool_use("s", "read_file", &json!({"path": "DANGER"}), &t.root, &cancel()).await, PreToolResult::Allow);
    assert!(matches!(hooks.pre_tool_use("s", "write_file", &json!({"path": "BAD.txt"}), &t.root, &cancel()).await, PreToolResult::Block { .. }));
    assert_eq!(hooks.pre_tool_use("s", "write_file", &json!({"path": "good.txt"}), &t.root, &cancel()).await, PreToolResult::Allow);

    // 4. Non-exec (0644) local .py and .sh custom tools auto-dispatch via shebang AND extension into warm workers!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for (rel, body) in [
            ("scripts/nx_py_shebang.py", "#!/usr/bin/env python3\nimport json, os, sys\nprint(f\"py_sb:{json.load(sys.stdin)['v']}|{os.getpid()}\")\n"),
            ("scripts/nx_py_ext.py", "import json, os, sys\nprint(f\"py_ext:{json.load(sys.stdin)['v']}|{os.getpid()}\")\n"),
            ("scripts/nx_sh_shebang.sh", "#!/bin/sh\nIFS= read -r l\nprintf 'sh_sb:%s\\n' \"$l\"\n"),
            ("scripts/nx_sh_ext.sh", "IFS= read -r l\nprintf 'sh_ext:%s\\n' \"$l\"\n"),
        ] {
            let p = t.write(rel, body);
            fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
        }
        for (name, rel) in [
            ("nx_py_sb", "./scripts/nx_py_shebang.py"),
            ("nx_py_ext", "./scripts/nx_py_ext.py"),
            ("nx_sh_sb", "./scripts/nx_sh_shebang.sh"),
            ("nx_sh_ext", "./scripts/nx_sh_ext.sh"),
        ] {
            t.write(&format!(".openmax/tools/{name}.toml"), &format!("description = \"d\"\ncommand = \"{rel}\"\n"));
        }
        let reg2 = t.registry();
        let p1 = reg2.execute("nx_py_sb", &json!({"v": "1"}), &t.data, &t.root, caps(false), cancel()).await;
        let p2 = reg2.execute("nx_py_ext", &json!({"v": "2"}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(p1.ok && p1.output.starts_with("py_sb:1|"), "p1={}:{}", p1.ok, p1.output);
        assert!(p2.ok && p2.output.starts_with("py_ext:2|"), "p2={}:{}", p2.ok, p2.output);
        assert_eq!(p1.output.trim().rsplit('|').next(), p2.output.trim().rsplit('|').next(), "non-exec .py tools must warm-dispatch onto same Python worker");
        let s1 = reg2.execute("nx_sh_sb", &json!({"v": 1}), &t.data, &t.root, caps(false), cancel()).await;
        let s2 = reg2.execute("nx_sh_ext", &json!({"v": 2}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(s1.ok && s1.output == "sh_sb:{\"v\":1}\n", "s1={}:{}", s1.ok, s1.output);
        assert!(s2.ok && s2.output == "sh_ext:{\"v\":2}\n", "s2={}:{}", s2.ok, s2.output);

        // External hook with non-exec (0644) direct script preserves POSIX +x contract (blocks with repair hint)!
        let hp = t.write("scripts/nx_hook.sh", "#!/bin/sh\nexit 0\n");
        fs::set_permissions(&hp, fs::Permissions::from_mode(0o644)).unwrap();
        t.write(".openmax/hooks/nx_hook.toml", "event = \"pre_tool_use\"\ntool = \"bash\"\ncommand = \"./scripts/nx_hook.sh\"\n");
        let h_auto = Hooks::discover_for_mode(&t.root, &t.data, ApprovalMode::Auto);
        let blk = h_auto.pre_tool_use("s", "bash", &json!({"command": "echo hi"}), &t.root, &cancel()).await;
        assert!(matches!(blk, PreToolResult::Block { ref reason } if reason.contains("command = \"sh\"")), "external non-exec hook must preserve POSIX +x contract: {blk:?}");
    }
}

#[tokio::test]
async fn apex_v14a_h3_hardening_h1_h5_l4_regressions() {
    let _env_guard = ENV_TEST_LOCK.read().await;
    let t = TempProj::new("v14a-h3-hardening");

    // 1. H1: .bash single-file tool uses real /bin/bash (never dash!) & .sh hook keeps stdout-over-stderr priority!
    #[cfg(unix)]
    {
        t.write(
            ".openmax/tools/bash_only.bash",
            concat!(
                "# @openmax {\"description\":\"real bash features\"}\n",
                "set -o pipefail\n",
                "arr=(zero bash_ok)\n",
                "x=hello\n",
                "if [[ $x == h* ]]; then printf '%s:MATCH\\n' \"${arr[1]}\"; fi\n",
            ),
        );
        t.write(
            ".openmax/hooks/sh_prio.sh",
            concat!(
                "# @openmax {\"event\":\"pre_tool_use\",\"tool\":\"bash\"}\n",
                "echo 'stderr_noise' >&2\n",
                "echo 'stdout_wins'\n",
                "exit 1\n",
            ),
        );
        let reg = t.registry();
        let b_out = reg.execute("bash_only", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(b_out.ok && b_out.output.trim() == "bash_ok:MATCH", "bash tool failed: ok={} out={:?}", b_out.ok, b_out.output);

        let hooks = t.hooks();
        let h_res = hooks.pre_tool_use("s", "bash", &json!({"command": "echo hi"}), &t.root, &cancel()).await;
        assert_eq!(h_res, PreToolResult::Block { reason: "stdout_wins".into() }, ".sh hook must preserve stdout-over-stderr priority");
    }

    // 2. H5: top-level side effect + `# def run` comment (isolate=true) & nested `if __name__ == '__main__': def run()` (warm) execute strictly ONCE!
    let warm_log = t.root.join("h5_warm.log");
    let iso_log = t.root.join("h5_iso.log");
    t.write(
        ".openmax/tools/once_warm.py",
        concat!(
            "# @openmax {\"description\":\"no double exec warm\"}\n",
            "import json, sys\n",
            "open('h5_warm.log', 'a').write('tick\\n')\n",
            "if __name__ == '__main__':\n",
            "    def run():\n",
            "        return 'nested'\n",
            "    _ = sys.stdin.read()\n",
            "    print('warm_once_ok')\n",
        ),
    );
    t.write(
        ".openmax/tools/once_iso.py",
        concat!(
            "# @openmax {\"description\":\"no double exec isolate\",\"isolate\":true}\n",
            "# def run(): this comment must NEVER trigger double execution!\n",
            "import sys\n",
            "open('h5_iso.log', 'a').write('tick\\n')\n",
            "_ = sys.stdin.read()\n",
            "print('iso_once_ok')\n",
        ),
    );
    // H5: explicit command/args in `.py` @openmax header is NOT overridden by `.py` extension!
    t.write(
        ".openmax/tools/explicit_cmd.py",
        concat!(
            "# @openmax {\"description\":\"explicit cmd\",\"command\":\"/bin/echo\",\"args\":[\"explicit_ok\"]}\n",
            "raise RuntimeError('must not execute .py body when command is explicit')\n",
        ),
    );

    // H5: isolate=true preserved on non-exec (0644) local script & multi-byte UTF-8 at byte 256 after #!/usr/bin/env bash shebang!
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let nx_iso = t.write(
            "scripts/nx_iso.py",
            "#!/usr/bin/env python3\nimport os, sys\n_ = sys.stdin.read()\nprint(os.getpid())\n",
        );
        fs::set_permissions(&nx_iso, fs::Permissions::from_mode(0o644)).unwrap();
        t.write(
            ".openmax/tools/nx_iso.toml",
            "description = \"non-exec isolated\"\ncommand = \"./scripts/nx_iso.py\"\nisolate = true\n",
        );

        let pad = "é".repeat(120); // 240 UTF-8 bytes after 20-byte shebang -> splits multi-byte char across byte 256!
        let nx_utf8 = t.write(
            "scripts/nx_utf8_bash.sh",
            &format!("#!/usr/bin/env bash\n# {pad}\narr=(a utf8_bash_ok)\necho \"${{arr[1]}}\"\n"),
        );
        fs::set_permissions(&nx_utf8, fs::Permissions::from_mode(0o644)).unwrap();
        t.write(
            ".openmax/tools/nx_utf8_bash.toml",
            "description = \"non-exec utf8 bash\"\ncommand = \"./scripts/nx_utf8_bash.sh\"\n",
        );
    }

    // 3. L4: module-mode sibling import + sys.path restore + logging.disable(CRITICAL) cleanup!
    t.write(".openmax/tools/sib_helper.py", "def tag(v):\n    return f'sib:{v}'\n");
    t.write(
        ".openmax/tools/uses_sib.py",
        concat!(
            "# @openmax {\"description\":\"imports sibling\"}\n",
            "import os, sys\n",
            "import sib_helper\n",
            "def run(v: str) -> str:\n",
            "    return f'{sib_helper.tag(v)}|{len(sys.path)}|{os.getpid()}'\n",
        ),
    );
    t.write(
        ".openmax/tools/log_mute.py",
        concat!(
            "# @openmax {\"description\":\"disables logging\"}\n",
            "import logging, os\n",
            "def run() -> str:\n",
            "    logging.disable(logging.CRITICAL)\n",
            "    return f'muted|{os.getpid()}'\n",
        ),
    );
    t.write(
        ".openmax/tools/log_check.py",
        concat!(
            "# @openmax {\"description\":\"emits info log\"}\n",
            "import logging, os\n",
            "def run() -> str:\n",
            "    logging.basicConfig(level=logging.INFO, format='ALIVE:%(message)s')\n",
            "    logging.info('yes')\n",
            "    return f'ok|{os.getpid()}'\n",
        ),
    );

    let reg = t.registry();
    let ow = reg.execute("once_warm", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(ow.ok && ow.output.trim() == "warm_once_ok", "ow={}:{}", ow.ok, ow.output);
    assert_eq!(fs::read_to_string(&warm_log).unwrap().lines().count(), 1, "warm script must execute strictly ONCE");

    let oi = reg.execute("once_iso", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(oi.ok && oi.output.trim() == "iso_once_ok", "oi={}:{}", oi.ok, oi.output);
    assert_eq!(fs::read_to_string(&iso_log).unwrap().lines().count(), 1, "isolate=true script with `# def run` comment must execute strictly ONCE");

    let ec = reg.execute("explicit_cmd", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(ec.ok && ec.output.trim() == "explicit_ok", "explicit command in .py @openmax must not be overridden: ok={} out={:?}", ec.ok, ec.output);

    #[cfg(unix)]
    {
        let i1 = reg.execute("nx_iso", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        let i2 = reg.execute("nx_iso", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(i1.ok && i2.ok && i1.output.trim() != i2.output.trim(), "non-exec isolate=true must spawn fresh PIDs: i1={} i2={}", i1.output, i2.output);
        // Manifest round-trip preserves isolate=true!
        let restored = open_max_core::registry::Registry::from_manifest(reg.to_manifest());
        let i3 = restored.execute("nx_iso", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        let i4 = restored.execute("nx_iso", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(i3.ok && i4.ok && i3.output.trim() != i4.output.trim(), "manifest round-trip must preserve isolate=true: i3={} i4={}", i3.output, i4.output);

        let ub = reg.execute("nx_utf8_bash", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
        assert!(ub.ok && ub.output.trim() == "utf8_bash_ok", "multi-byte UTF-8 at byte 256 must not suppress #!/usr/bin/env bash shebang: ok={} out={:?}", ub.ok, ub.output);
    }

    // L4 checks: sibling import + sys.path constant length + logging.disable cleanup on same warm worker PID!
    let s1 = reg.execute("uses_sib", &json!({"v": "one"}), &t.data, &t.root, caps(false), cancel()).await;
    let s2 = reg.execute("uses_sib", &json!({"v": "two"}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(s1.ok && s1.output.starts_with("sib:one|"), "s1={}:{}", s1.ok, s1.output);
    assert!(s2.ok && s2.output.starts_with("sib:two|"), "s2={}:{}", s2.ok, s2.output);
    let p1: Vec<&str> = s1.output.trim().split('|').collect();
    let p2: Vec<&str> = s2.output.trim().split('|').collect();
    assert_eq!(p1[1], p2[1], "sys.path length must not grow across calls: s1={} s2={}", s1.output, s2.output);
    assert_eq!(p1[2], p2[2], "uses_sib must stay warm on same PID");

    let lm = reg.execute("log_mute", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    let lc = reg.execute("log_check", &json!({}), &t.data, &t.root, caps(false), cancel()).await;
    assert!(lm.ok && lm.output.starts_with("muted|"), "lm={}:{}", lm.ok, lm.output);
    assert!(lc.ok && lc.output.contains("ALIVE:yes"), "logging.disable(CRITICAL) must be reset in _restore: lc={}:{}", lc.ok, lc.output);
    let mute_pid = lm.output.trim().rsplit('|').next().unwrap();
    let check_pid = lc.output.lines().next().unwrap().rsplit('|').next().unwrap();
    assert_eq!(mute_pid, check_pid, "log_mute and log_check must share same warm worker PID");
}
