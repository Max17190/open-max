pub const SURFACES: [&str; 13] = [
    "tools", "skills", "prompts", "hooks", "permissions", "providers", "settings", "memory", "recall", "stdio", "mcp",
    "subagent", "usage",
];
pub fn render(surface: &str) -> Option<&'static str> {
    Some(match surface {
        "tools" => TOOLS, "skills" => SKILLS, "prompts" => PROMPTS, "hooks" => HOOKS, "permissions" => PERMISSIONS,
        "providers" => PROVIDERS, "settings" => SETTINGS, "memory" => MEMORY, "recall" => RECALL, "stdio" => STDIO,
        "mcp" => MCP, "subagent" => SUBAGENT,
        _ => return None,
    })
}
const REQUIRED_FIELDS: [(&str, &str); 2] = [("tools", "name, description, command"), ("hooks", "event, command")];
pub(crate) fn manifest_toml_error(err: &toml::de::Error, surface: &str) -> String {
    let msg = err.message();
    let loc = err.span().map(|s| {
        let raw = err.to_string();
        raw.lines()
            .next()
            .and_then(|l| l.strip_prefix("TOML parse error at line "))
            .and_then(|r| r.split_once(", column "))
            .filter(|(l, c)| {
                !l.is_empty()
                    && !c.is_empty()
                    && l.bytes().chain(c.bytes()).all(|b| b.is_ascii_digit())
            })
            .map_or_else(
                || format!(" at byte {}", s.start),
                |(l, c)| format!(" at line {l}, column {c}"),
            )
    });
    let fallback = match loc {
        Some(at) => format!("invalid TOML{at}: {msg}"),
        None => format!("invalid TOML: {msg}"),
    };
    manifest_parse_error(msg, &fallback, surface)
}
pub(crate) fn manifest_json_error(err: &serde_json::Error, surface: &str) -> String {
    let raw = err.to_string();
    manifest_parse_error(raw.split(" at line ").next().unwrap_or(&raw), &format!("invalid JSON: {err}"), surface)
}
fn manifest_parse_error(msg: &str, fallback: &str, surface: &str) -> String {
    let mut reason = match msg.strip_prefix("missing field `").and_then(|r| r.strip_suffix('`')) {
        None => fallback.to_string(),
        Some(f) => match REQUIRED_FIELDS.iter().find(|(n, _)| *n == surface) {
            Some((_, req)) => format!("missing required field '{f}': required fields are {req} (openmax --spec {surface})"),
            None => format!("missing required field '{f}' (openmax --spec {surface})"),
        },
    };
    if let Some((bad, after)) = msg.strip_prefix("unknown field `").and_then(|r| r.split_once('`')) {
        let exp: Vec<&str> = after.split('`').skip(1).step_by(2).collect();
        let alias = "parameters:params timeout:timeout_secs matcher:match desc:description cmd:command rule:rules"
            .split(' ').filter_map(|p| p.split_once(':')).find_map(|(k, v)| (k == bad && exp.contains(&v)).then_some(v));
        if let Some(hit) = alias.or_else(|| exp.into_iter().find(|c| crate::doctor::near(bad, c))) {
            reason.push_str(&format!("; did you mean '{hit}'?"));
        }
    }
    if fallback.starts_with("invalid TOML") && (msg.contains("escape") || fallback.contains("escape")) {
        reason.push_str(" (tip: use single-quoted TOML literal strings like '\\s+' for regexes)");
    }
    crate::text::one_line(&reason)
}
const TOOLS: &str = r#"# External tools
In bash bare `openmax` finds THIS binary; tools/hooks keep inherited PATH (`$OPENMAX_BIN`).
Files in `.openmax/tools/` (project) or `~/.openmax/tools/` (global): single-file warm `.py`/`.js`/`.mjs` (or `.sh`/`.bash`) with `# @openmax {...}` / `// @openmax {...}` JSON in first 32 lines (helpers without `@openmax` ignored), OR `.toml`/`.json` manifests. Precedence: project > global; `.toml` > `.json` > script; built-ins ignored; cap 64 sorted by name; unknown keys rejected with near-miss hints.
Fields (single-file scripts default `name` to stem and `command` to interpreter):
- `name` (required): 1-64 chars `[a-zA-Z0-9_-]`.
- `description` (required): one line, capped at 200 chars in schema.
- `command` (required): executable spawned in project root (`write_file` creates non-exec files, so use an interpreter or single-file script).
- `params` (`"parameters"` alias in `.json`/`@openmax`): JSON Schema (`type = "object"`, <=4096B), shorthand `{"path":"string","limit?":"integer"}`, or auto-synthesized from `.py` `def run(...)` annotations/defaults.
- `args`, `protocol` (`oneshot`|`python`|`python_script`|`node`|`ndjson`|`mcp`; single-file `.py`->`python` `run(**args)`, `.js`/`.mjs`->`node` `run(args)`, `.sh`/`.bash`->`oneshot`), `isolate` (bool, force cold OS fork — NOT needed for `env` scrubbing), `timeout_secs` (1..300, default 60), `mutating` (bool), `env` (<=16 forwarded past PATH/HOME/LANG/TERM; rest scrubbed identically in warm and isolated modes).
- `[example]`: optional smoke test with `args = { ... }` (default `{}`) and optional `expect_regex = "..."` — works in TOML/JSON and `# @openmax` headers; run via `openmax --check --run-examples`.
Runtime contract:
- `oneshot` (stdin JSON -> stdout/stderr -> exit 0, nonzero fails with `exit code N`; optional `$OPENMAX_IMAGE_DIR` images): `.toml`/`.json` `python3` scripts auto-warm in-process (`270x` faster, same stdin/env/cwd isolation) unless `isolate = true`.
- Warm `python`/`node` hot-reload on file edit and support `$OPENMAX_IMAGE_DIR`; `ndjson` exchanges `{"tool","args"}`<->`{"ok","stdout","stderr","exit_code"}`; `mcp` holds a persistent JSON-RPC 2.0 session.
TOML manifest (`.openmax/tools/todo_scan.toml`):
```toml
name = "todo_scan"
description = "List TODO/FIXME comments with file and line"
command = "sh"
args = ["./scripts/todo-scan.sh"]
timeout_secs = 30
mutating = false
[params]
type = "object"
required = ["path"]
[params.properties.path]
type = "string"
description = "Directory to scan"
[example]
args = { path = "src" }
expect_regex = "TODO|FIXME|^$"
```
Single-file warm Python (`.openmax/tools/adder.py`, preferred — zero manifest, auto-synthesized schema):
```python
# @openmax {"description": "Add two integers"}
def run(a: int, b: int = 1) -> str:
    return str(a + b)
```
Auto-reloads on edit (`/reload` freezes); verify with `openmax --check` (`--run-examples`)."#;
const SKILLS: &str = r#"# Skills
`.agents/skills/<name>/SKILL.md` (project) or `~/.openmax/skills/<name>/SKILL.md` (global; project wins). Cap: 50 skills / 3000B index. Top-level `---` frontmatter: `name:` (required), `description:` (<=200 chars, carries "when"). Body loads on demand.
```markdown
---
name: release
description: How to cut a release of this project
---
Full instructions, checklists, and commands, read on demand.
```
Auto-reloads on change (`/reload` freezes); verify with `openmax --check`."#;
const PROMPTS: &str = r#"# Prompt templates
`.agents/prompts/<name>.md` (project) or `~/.openmax/prompts/<name>.md` (global; project wins). Stem (`[a-zA-Z0-9_-]`, 1-64 chars) becomes `/<name>` (re-read every invocation, zero prompt tax). Optional `---` frontmatter `description:` (<=200 chars); non-empty body; unclosed `---` invalid. Substitutions: `$ARGUMENTS`, `$1`..`$9`, `$$` literal `$`.
```markdown
---
description: Fix a GitHub issue by number
---
Fetch issue $1 with `gh issue view $1`, reproduce it, fix it, and add a test.
```
Verify with `openmax --check`."#;
const HOOKS: &str = r#"# Hooks
`.openmax/hooks/<name>.{toml,json,py,sh,bash,js,mjs}` (project) or `~/.openmax/hooks/` (global). Scripts need `# @openmax {...}` / `// @openmax {...}` in first 32 lines (helpers ignored). Precedence: project > global; `.toml` > `.json` > script; cap 32/event; unknown keys rejected.
- `event` (required): `pre_tool_use`, `post_tool_use`, `user_prompt_submit`, `session_start`, `compaction`, `turn_end`.
- `command` (required): executable spawned in project root (omitted for declarative `match` or single-file scripts).
- `args`, `tool` or `tools = [...]`, `match = { field?, regex }` + `deny` (zero-fork gate on `pre_tool_use`/`user_prompt_submit`), `protocol`/`isolate` (single-file `.py`/`.js`/`.mjs` run `check(event)` warm; `.toml`/`.json` `python3` hooks auto-warm unless `isolate = true`), `timeout_secs` (1..60, default 10; up to 600 for blocking `turn_end`), `blocking` & `max_refusals` (1..8, `turn_end` only).
Gates (`pre_tool_use`, `user_prompt_submit`, blocking `turn_end`) block on nonzero exit (reason capped at 500 chars keeping head + tail); malformed/over-cap gates fail closed (`write_file`/`edit_file` on offending file exempt).
Stdin JSON payload keys:
- Common: `event`, `session_id`, `cwd`.
- `pre_tool_use`: `event`, `session_id`, `cwd`, `tool`, `args`, `tool_ok` (`null`).
- `post_tool_use`: `event`, `session_id`, `cwd`, `tool`, `args`, `tool_ok`, `output`, `output_bytes`, `output_truncated`, `process_bytes`, `process_truncated`.
- `user_prompt_submit`: adds `text`; `compaction`: adds `record`; `turn_end`: adds `stop_reason`, `blockable`, `continuation`, `continuations_left`.
TOML hook (`.openmax/hooks/deny-rm.toml`):
```toml
event = "pre_tool_use"
command = "sh"
args = ["./scripts/deny-rm.sh"]
tool = "bash"
timeout_secs = 5
```
Declarative zero-fork JSON hook (`.openmax/hooks/no-force-push.json`, preferred for regex gates):
```json
{"event":"pre_tool_use","tools":["bash"],"match":{"field":"args.command","regex":"git push.*--force"},"deny":"force push blocked"}
```
Single-file warm Python hook (`.openmax/hooks/guard.py`): `# @openmax {"event":"pre_tool_use","tool":"bash"}` + `def check(event): return True` (`check(event)` return contract: `True`/exit 0 = allow; `False`/nonzero/`str`/dict `{"decision":"block","reason":"..."}`/`{"allow":false}`/`(False,"msg")` = block).
Verify with `openmax --check` (`--spec stdio`)."#;
const PERMISSIONS: &str = r#"# Permission rules
`.openmax/permissions.{toml,json}` (project), then `~/.openmax/permissions.{toml,json}` (global; `.toml` > `.json` in same dir). First match wins (`hooks pre -> permissions -> approval_mode -> execute -> hooks post`).
`[[rules]]` (TOML) or `{"rules":[...]}` (JSON); unknown keys rejected. Fields: `effect` (`allow`|`deny`|`ask`), `tool` or `tools` (`"*"` or list), optional `arg_regex` (text-based gate, not a sandbox). Global `allow` ignored outside `auto`; malformed/unreadable fails closed (project file stays repairable via `write_file`/`edit_file`); within a turn policy only narrows.
```toml
[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "rm\\s+-rf"
[[rules]]
effect = "allow"
tool = "bash"
arg_regex = "^cargo (test|check|build)"
```
JSON equivalent (`.openmax/permissions.json`): `{"rules":[{"effect":"deny","tool":"bash","arg_regex":"rm\\s+-rf"},{"effect":"allow","tool":"bash","arg_regex":"^cargo (test|check|build)"}]}`.
Verify with `openmax --check`."#;
const PROVIDERS: &str = r#"# Providers (`~/.openmax/providers.json`, global only, hot per turn)
Shape: `{"providers":{"<name>":{...}}}`. Fields: `base_url` (required; creds never sent over plain http except loopback), `api_key`, `api_key_env` (name or list), `wire_api` (`chat_completions`|`responses`|`anthropic`), `chatgpt_account` (`responses` + `https://api.openai.com/v1`), `headers`, `models` (`id`,`name?`,`context_tokens?`,`max_tokens?`,`compaction_tokens?`,`image_input?`,`prices?`/1M for priced cliff compaction), `compat` (`use_max_completion_tokens`,`send_stream_options`,`omit_temperature`,`prefer_reasoning_details`,`reports_cuts`,`parse_text_tool_calls`), `idle_timeout_secs` (>0, default 600).
```json
{"providers":{"ollama":{"base_url":"http://127.0.0.1:11434/v1","models":[{"id":"qwen2.5-coder:7b","name":"Qwen Coder 7B"}]},"openrouter":{"base_url":"https://openrouter.ai/api/v1","api_key_env":"OPENROUTER_API_KEY","compat":{"use_max_completion_tokens":true}}}}
```
See `openmax --spec settings` and `openmax --check`."#;
const SETTINGS: &str = r#"# Settings (`~/.openmax/settings.json`, read once at launch, exit 2 if malformed; `/reload` skips it; project trust in `trust.json`)
Fields: `provider`, `base_url`, `api_key` (literal or `$ENV`/`OPENMAX_API_KEY`), `model`, `approval_mode` (`auto`|`ask`|`readonly`), `context_tokens`, `max_tokens` (4096), `temperature`, `reasoning_effort` (`none`|`minimal`|`low`|`medium`|`high`|`xhigh`|`max`), `max_output_bytes`, `image_input`, `image_bytes` (16 MiB), `compaction_tokens`, `compaction_keep_tokens`, `compaction_max_resets`, `max_agent_tokens`, `max_agent_iterations` (600), `max_parallel_tools` (1..32), `request_budget`, `request_budget_cycles`, `agents_md_bytes`.
```json
{"provider":"xai","base_url":"https://api.x.ai/v1","api_key":"$XAI_API_KEY","model":"grok-4.5","approval_mode":"ask","context_tokens":131072,"max_tokens":4096}
```
Model switch: edit `~/.openmax/providers.json` (`openmax --spec providers`), run `openmax --check`, then `/model <id>`."#;
const MEMORY: &str = r#"# Project memory
`.openmax/memory/<name>.md` (flat, project-only; stem 1-64 chars `[a-z0-9-]`). First non-empty line is index description (`#` stripped, <=160 chars); body read on demand. Frozen index capped at 1500 bytes, ranked by ACT-R activation (`t^-0.5` from mtime + `.access.jsonl`), fades after 21 days unused (never deleted). Writes append a history note without breaking prompt cache; `/reload` rebuilds index. See `openmax --spec recall` and `openmax --check`."#;
const RECALL: &str = r#"# Recall
`openmax --recall "<query>"` searches transcripts, compaction archives/digests, and memory on disk (newest first, 64 MiB cap, BM25 + recency, `--json`). Citations: absolute `path:line` (JSONL) or bare path (memory), with `role` (`user`/`assistant`/`tool`). Filters: `path:<substr>`, `session:<prefix>`, `k:<n>` (8..50), `budget:<tokens>` (2000..20000), `excerpt:<chars>` (480, 120-1200)."#;
const STDIO: &str = r#"# stdio protocol (openmax-stdio/14)
`openmax --stdio` speaks JSONL: commands on stdin, `AgentEvent` envelopes on stdout. First line: `{"type":"hello","proto":"openmax-stdio/14","protocol_version":14,"session_id":"...","version":"...","project":"/abs/path","continued":false}` (`--continue`/`--session` emits `transcript` next). Commands: `user` (text, steers), `approve` (approval_id, approved), `approval_mode` (mode: `auto`|`ask`|`readonly`), `reload`, `fork`, `rewind` (turn), `cancel`, `quit` (EOF=quit; unknown/>8 MiB -> `protocol_error`).
Events (`session_id` + `type`): `token` (text), `thinking` (text), `message_done` (text), `budget` (used_tokens, context_tokens), `usage` (prompt_tokens, completion_tokens, cached_tokens), `tool_start` (call_id, name, args), `tool_end` (call_id, ok, output, duration_ms), `tool_progress` (call_id, line, lines), `harness_note` (call_id, text), `diff` (call_id, path, diff, added, removed), `retry` (attempt, max_attempts, reason), `approval_request` (approval_id, name, summary, detail, reason, source_path, source_sha, env), `approval_settled` (approval_id, outcome), `schemas_over_budget` (schema_tokens, budget_tokens), `compacted` (tokens_before, tokens_after, compacted_messages), `compaction_skipped` (reason), `hook_failed` (hook, event, detail), `turn_refused` (hook, reason, continuation, continuations_left), `turn_verified` (hooks), `steer_accepted` (text), `steer_blocked` (text, reason), `done` (stop_reason), `error` (message).
- `refrozen` (tools, skills, changes: refreeze receipt per added/changed/removed file). Validate with `openmax --check --stdio`."#;
const MCP: &str = r#"# MCP servers
Bridge stdio MCP servers (JSON-RPC 2.0, 2024-11-05..2025-11-25) via one proxy tool + one skill (zero extra schemas in frozen prompt). Set `protocol = "mcp"` on the proxy tool for a persistent warm session (`initialize` once per worker), or use `openmax --mcp-list [--json] -- <cmd...>` and `openmax --mcp-call [--mcp-timeout <secs>] -- <cmd...>` (`{"tool","arguments"}`, supports `image_input`).
```sh
tools=$(openmax --mcp-list -- notes-server --stdio) && mkdir -p .agents/skills/notes && printf '%s\n' '---' 'name: notes' 'description: Tools of the notes MCP server; call them with the notes tool' '---' "$tools" > .agents/skills/notes/SKILL.md
```
Proxy `.openmax/tools/notes.toml` (add `protocol = "mcp"`, `command = "notes-server"`, `args = ["--stdio"]` for warm persistent sessions):
```toml
name = "notes"
description = "Call a notes MCP server tool; the notes skill lists names and arguments"
command = "sh"
args = ["-c", "exec \"$OPENMAX_BIN\" --mcp-call -- \"$@\"", "mcp", "notes-server", "--stdio"]
env = ["NOTES_TOKEN"]
timeout_secs = 120
mutating = true
[params]
type = "object"
required = ["tool", "arguments"]
[params.properties.tool]
type = "string"
[params.properties.arguments]
type = "object"
```
Verify with `openmax --check` (`openmax --spec tools`, `openmax --spec skills`)."#;
const SUBAGENT: &str = r#"# Sub-agents
Run `openmax --subagent "<task>" --worktree` (isolated HEAD worktree at `.worktrees/<name>` on `subagent/<name>`, auto-commits and cleans up on exit, inherits trust/approval_mode) or `openmax -p "<task>"` (in-tree print turn). Use `tmux new-session -d` for long/parallel runs."#;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn example(spec: &str) -> &str {
        let after = &spec[spec.find("```").unwrap() + 3..];
        let body = &after[after.find('\n').unwrap() + 1..];
        &body[..body.find("```").unwrap()]
    }

    #[test]
    fn contracts_fit_bash_cap_pointers_render_and_required_fields_match() {
        let cap = crate::tools::OutputCaps::from_settings(&crate::config::Settings::default(), Some(128_000)).command_bytes;
        assert_eq!(cap, 24 * 1024);
        assert!(render("nope").is_none() && render("").is_none());
        for surface in SURFACES {
            let Some(text) = render(surface) else {
                assert_eq!(surface, "usage");
                continue;
            };
            assert!(!text.trim().is_empty() && text.len() < cap, "--spec {surface} len={}", text.len());
            for (at, m) in text.match_indices("openmax --spec ") {
                let rest = &text[at + m.len()..];
                let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.')).unwrap_or(rest.len());
                let name = rest[..end].trim_end_matches('.');
                if !name.is_empty() && name != "usage" {
                    let target = render(name).unwrap_or_else(|| panic!("missing --spec {name}"));
                    assert!(target.len() < cap, "--spec {name} len={}", target.len());
                }
            }
        }
        for (surface, required) in REQUIRED_FIELDS {
            let marked = render(surface)
                .unwrap()
                .lines()
                .filter(|l| l.contains("(required)"))
                .filter_map(|l| l.split('`').nth(1))
                .collect::<Vec<_>>()
                .join(", ");
            assert_eq!(marked, *required, "{surface}");
        }
    }

    #[test]
    fn spec_examples_round_trip_through_real_parsers() {
        let root: PathBuf = std::env::temp_dir().join(format!("omx-spec-{}", uuid::Uuid::new_v4()));
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, body).unwrap();
        };
        for script in ["scripts/todo-scan.sh", "scripts/deny-rm.sh"] {
            write(script, "#!/bin/sh\nexit 0\n");
        }
        write(".openmax/tools/todo_scan.toml", example(TOOLS));
        write(".agents/skills/release/SKILL.md", example(SKILLS));
        write(".agents/prompts/fix-issue.md", example(PROMPTS));
        write(".openmax/hooks/deny-rm.toml", example(HOOKS));
        write(".openmax/permissions.toml", example(PERMISSIONS));
        let findings: Vec<_> = crate::doctor::check_at(&root, &root.join("data"))
            .into_iter()
            .filter(|f| f.path.starts_with(&root))
            .collect();
        assert_eq!(findings.len(), 5);
        assert!(findings.iter().all(|f| matches!(f.status, crate::doctor::Status::Ok(_))), "{findings:?}");

        let tool = crate::registry::parse_tool_file_from_text_for_tests(example(TOOLS)).unwrap();
        assert_eq!(tool.parameters["required"], serde_json::json!(["path"]));

        write("cfg/settings.json", example(SETTINGS));
        let s = crate::config::load(&root.join("cfg")).unwrap();
        assert_eq!((s.provider.as_deref(), s.model.as_str()), (Some("xai"), "grok-4.5"));

        write("cfg/providers.json", example(PROVIDERS));
        assert_eq!(crate::providers::check_file(&root.join("cfg/providers.json")), Some(Ok((2, vec![]))));

        let mcp_text = render("mcp").unwrap();
        let start = mcp_text.find("```toml\n").unwrap() + 8;
        let end = start + mcp_text[start..].find("```").unwrap();
        let mcp = crate::registry::parse_tool_file_from_text_for_tests(&mcp_text[start..end]).unwrap();
        assert!(mcp.mutating && mcp.parameters["required"] == serde_json::json!(["tool", "arguments"]));
        let crate::registry::ToolKind::External(ext) = mcp.kind else { panic!("external") };
        assert_eq!(ext.env, ["NOTES_TOKEN"]);
        assert_eq!(ext.args[3..], ["notes-server", "--stdio"]);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn stdio_spec_names_every_event_and_field_on_the_wire() {
        use crate::types::AgentEvent as E;
        let text = render("stdio").unwrap();
        let s = String::new;
        let samples = [
            E::Token { text: s() },
            E::Thinking { text: s() },
            E::MessageDone { text: s() },
            E::Budget { used_tokens: 0, context_tokens: 0 },
            E::Usage { prompt_tokens: 0, completion_tokens: 0, cached_tokens: None },
            E::ToolStart { call_id: s(), name: s(), args: serde_json::Value::Null },
            E::ToolEnd { call_id: s(), ok: true, output: s(), duration_ms: None },
            E::ToolProgress { call_id: s(), line: s(), lines: 0 },
            E::HarnessNote { call_id: s(), text: s() },
            E::Retry { attempt: 0, max_attempts: 0, reason: s() },
            E::Diff { call_id: s(), path: s(), diff: s(), added: 0, removed: 0 },
            E::ApprovalRequest {
                approval_id: s(), name: s(), summary: s(), detail: s(), reason: s(),
                source_path: s(), source_sha: s(), env: vec!["TOKEN".into()],
            },
            E::ApprovalSettled { approval_id: s(), outcome: s() },
            E::Refrozen { tools: 0, skills: 0, changes: vec![], runs: vec![] },
            E::SchemasOverBudget { schema_tokens: 0, budget_tokens: 0 },
            E::Compacted { tokens_before: 0, tokens_after: 0, compacted_messages: 0 },
            E::CompactionSkipped { reason: s() },
            E::HookFailed { hook: s(), event: s(), detail: s() },
            E::TurnRefused { hook: s(), reason: s(), continuation: 0, continuations_left: 0 },
            E::TurnVerified { hooks: vec![] },
            E::SteerAccepted { text: s() },
            E::SteerBlocked { text: s(), reason: s() },
            E::Done { stop_reason: s() },
            E::Error { message: s() },
        ];
        for ev in samples {
            let v = serde_json::to_value(&ev).unwrap();
            let obj = v.as_object().unwrap();
            let ty = obj["type"].as_str().unwrap();
            assert!(text.contains(&format!("`{ty}`")), "missing `{ty}`");
            for k in obj.keys().filter(|k| *k != "type") {
                assert!(text.contains(k.as_str()), "missing `{ty}.{k}`");
            }
        }
        assert!(!text.lines().find(|l| l.starts_with("- `refrozen`")).unwrap().contains("runs"));
    }

    #[test]
    fn hooks_and_permissions_specs_document_return_contract_and_json_example() {
        let hooks = render("hooks").unwrap();
        assert!(hooks.contains("check(event)") && hooks.contains("{\"decision\":\"block\""));
        let perms = render("permissions").unwrap();
        assert!(perms.contains("permissions.json") && perms.contains("{\"rules\":["));
    }

    #[test]
    fn manifest_toml_error_omits_source_lines_and_keeps_location() {
        let secret_json = r#"{"accounts":{"work":{"tokens":{"access":"eyJ_SUPER_SECRET_CHATGPT_JWT_TOKEN_1234567890"}}}}"#;
        let err = toml::from_str::<toml::Value>(secret_json).unwrap_err();
        let msg = manifest_toml_error(&err, "tools");
        assert!(msg.starts_with("invalid TOML at line 1, column "), "{msg}");
        assert!(!msg.contains("SUPER_SECRET"), "leaked secret line: {msg}");
        assert!(!msg.contains("access"), "leaked file content: {msg}");

        let esc_err = toml::from_str::<toml::Value>("re = \"\\s+\"\n").unwrap_err();
        let esc_msg = manifest_toml_error(&esc_err, "permissions");
        assert!(esc_msg.contains("literal strings"), "{esc_msg}");
    }
}
