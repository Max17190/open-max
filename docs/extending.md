# Extending Open Max

Extensions cost zero prompt tokens when unused. Project paths override global paths on name collision. Run `openmax --spec <surface>` for the binary's exact authoring contract (`tools`, `skills`, `prompts`, `hooks`, `permissions`, `providers`, `settings`, `memory`, `recall`, `stdio`, `mcp`, `subagent`, `usage`).

## Tools

One TOML or JSON file per tool in `.openmax/tools/<name>.{toml,json}` (project) or `~/.openmax/tools/<name>.{toml,json}` (global; `.toml` wins over `.json` in the same directory, project wins over global). Spawns `command args...` in the project root with JSON args on stdin and returns stdout. Native host process (unconfined filesystem/network) with scrubbed env (`PATH`, `HOME`, `LANG`, `TERM`) + manifest `env` allowlist + `OPENMAX_SESSION=1`, `OPENMAX_BIN`.

| Field | Required | Contract |
| --- | --- | --- |
| `name` | yes | 1–64 chars `[a-zA-Z0-9_-]`; cannot shadow a built-in |
| `description` | yes | One line, capped at 200 chars |
| `command` | yes | Executable path/name (for scripts created by `write_file`, use interpreter e.g. `sh` + script in `args`) |
| `args` | no | Fixed argv strings |
| `timeout_secs` | no | Default `60`, clamped `1..=300` |
| `mutating` | no | Default `false`; scheduling/approval metadata only, **not OS isolation** |
| `env` | no | Forwarded env var names (max 16); rendered unclipped on approval cards |
| `params` | no | JSON Schema object (`type = "object"`; put `required = [...]` directly under `[params]`; serialized schema <= 4,096 B) |

Unknown keys are rejected. Max **64** tools load (sorted by name; overflow counted in prompt trailer and named by `openmax --check`). Mid-session additions/edits ride the transcript note (with a ready-to-run `printf '%s\n' '<JSON>' | ...` bash command, plus `timeout_secs` if > 60 s) so the frozen `tools` array never moves until `/reload` or a new session (calling by declared name still works on endpoints that permit undeclared names).

```toml
# .openmax/tools/todo_scan.toml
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
```

## Skills

Directory `.agents/skills/<name>/SKILL.md` (project) or `~/.openmax/skills/<name>/SKILL.md` (global). Top-level `---` frontmatter reads `name:` and `description:` (<= 200 chars; bare, quoted, or folded `>`/`|` block scalar); only those enter the prompt (~15 tokens each). Body loads on demand. Max **50** skills, **3,000-byte** index cap (first-fit in name order; dropped skills named by `openmax --check`).

```markdown
---
name: release
description: How to cut a release of this project
---
Full instructions, checklists, commands...
```

## MCP servers

No in-loop MCP host. Adopt an MCP stdio server as one proxy TOML tool (`{tool, arguments}`) + one `SKILL.md` listing its tools, bridged by `openmax` itself (`openmax --spec mcp`, [examples/mcp-tool](../examples/mcp-tool/README.md)):

```sh
openmax --mcp-list -- npx -y @modelcontextprotocol/server-filesystem ~/notes
echo '{"tool":"list_allowed_directories","arguments":{}}' |
  openmax --mcp-call -- npx -y @modelcontextprotocol/server-filesystem ~/notes
```

- `--mcp-list`: prints skill-body tool summary (`--json` for full definitions).
- `--mcp-call`: reads `{"tool","arguments"}` on stdin, prints result text (images pass via `OPENMAX_IMAGE_DIR` when `image_input` is on); errors exit 1, bad input exits 2.
- Stateless per invocation (JSON-RPC 2.0 over stdio, protocol 2024-11-05..2025-11-25, `--mcp-timeout` default 30 s, max 3,600 s). Persistent-session MCP servers are not supported.

## Memory

One durable fact per `.openmax/memory/<name>.md` (`name`: 1–64 chars `[a-z0-9-]`; first non-empty line = description <= 160 chars; project-scoped only, zero prompt cost when empty; `openmax --spec memory`).

- **Ranking & decay:** ACT-R base-level activation (`ln(sum(age_hours^-0.5))`) from file mtime + `.openmax/memory/.access.jsonl` (logged by `read_file`/`write_file`/`edit_file`), injected into a 1,500-byte frozen index. Entries unused for > **21 days** fade from the index but stay on disk (never auto-deleted). Mid-session writes ride the transcript note without refreezing.
- **Recall:** `openmax --recall "<query>"` streams BM25 + recency search across transcripts, compaction archives, digests, titles, and memories (64 MB scan cap; filters `path:<substr>`, `session:<id-prefix>`, `k:<n>`, `budget:<tokens>`, `excerpt:<chars>`, `--json`; `openmax --spec recall`).

## Prompt templates

`.agents/prompts/<name>.md` (project) or `~/.openmax/prompts/<name>.md` (global); optional `---` frontmatter `description:` (<= 200 chars). Invoked as `/<name> [args]` in TUI, `-p "/<name> args"`, or stdio `user` (built-in slash commands win in TUI). Single-pass expansion: `$ARGUMENTS` (raw), `$1`..`$9` (positionals), `$$` (literal `$`), or appended after a blank line if no placeholders. Re-read on every use; zero prompt cost. Example: [examples/plan-template](../examples/plan-template/README.md).

## Hooks

`.openmax/hooks/<name>.toml` (project) or `~/.openmax/hooks/<name>.toml` (global; project shadows same stem). Native host processes with inherited env; never enter the model prompt. Max **32** per event (sorted by filename). Unknown keys are rejected.

| Field | Required | Contract |
| --- | --- | --- |
| `event` | yes | `pre_tool_use`, `post_tool_use`, `user_prompt_submit`, `session_start`, `compaction`, `turn_end` |
| `command` | yes | Executable (run written scripts via interpreter + `args`) |
| `args` | no | Fixed argv strings |
| `timeout_secs` | no | Default `10`, max `60` (max `600` for `turn_end` with `blocking = true`; 60 s on non-model ends) |
| `tool` | no | Exact tool-name filter (`pre_tool_use`/`post_tool_use`) |
| `blocking` | no | `turn_end` only, default `false`; `true` makes it a completion gate |
| `max_refusals` | no | `blocking = true` only, `1..=8` (default `8`; turn-wide cap is `8`) |

| Event | Can block? | Stdin JSON payload fields |
| --- | --- | --- |
| `pre_tool_use` | yes (nonzero -> failed tool result, <= 500 chars) | `event`, `session_id`, `tool`, `args`, `cwd`, `tool_ok` (`null`) |
| `post_tool_use` | observe only (`hook_failed` on error) | `event`, `session_id`, `tool`, `args`, `cwd`, `tool_ok`, `output` (<= 16 KiB), `output_bytes`, `output_truncated`, `process_bytes` (or `null`), `process_truncated` |
| `user_prompt_submit` | yes (blocks prompt & mid-turn steers) | `event`, `session_id`, `cwd`, `text` |
| `session_start` | observe only | `event`, `session_id`, `cwd` |
| `compaction` | observe only | `event`, `session_id`, `cwd`, `record` |
| `turn_end` | only if `blocking = true` (refuses model end -> user msg; > cap -> `unverified`; all pass -> `turn_verified`) | `event`, `session_id`, `cwd`, `stop_reason`, `blockable`, `continuation`, `continuations_left` |

- **Enforcement & repair:** valid hooks in a trusted project load and run in every mode (`auto`, `ask`, `readonly`). Malformed hook files and over-cap gates fail closed (blocking tools and ending turns `unverified`) until fixed; `write_file`/`edit_file` on the offending project manifest (or its script, including recreating a deleted file) stays open. In `auto`, a gate also skips gating edits to its own project manifest/script (guard with a `deny` rule or another gate if needed).
- **Unstartable hooks in `auto`:** missing/non-executable `pre_tool_use` gate blocks matched calls (except repairing broken hooks); unstartable project `user_prompt_submit` lets prompts proceed with `hook_failed` (global still blocks); unstartable blocking `turn_end` reports `hook_failed` and ends `unverified`.
- **Activation:** manifest edits apply next turn (`-p`'s next prompt or child run); script edits apply next run. See [examples/done-gate](../examples/done-gate/README.md) and `/gate` ([Slash commands](usage.md#slash-commands)).

## Permissions

Optional `.openmax/permissions.toml` (project) then `~/.openmax/permissions.toml` (global). Zero prompt cost. First match wins. Call order: `pre_tool_use` -> permissions -> `approval_mode` -> execute -> `post_tool_use`.

```toml
# .openmax/permissions.toml
[[rules]]
effect = "deny"     # allow | deny | ask
tool = "bash"       # exact tool name, "*" wildcard, or tools = ["read_file", "write_file"]
arg_regex = "rm\\s+-rf"   # optional unanchored regex
```

- **Regex target:** `bash` -> command string; `read_file`/`write_file`/`edit_file`/`list_dir` -> resolved project-relative path (dirs also with `/`; `deny` also checks case-insensitive absolute path; `deny`/`ask` also match supplied spelling); `glob`/`grep` -> pattern (`deny`/`ask` on `grep` also match search root); external tools -> serialized JSON args. Omit/empty matches all calls.
- **Mode interaction:** `auto` applies `allow` in both files, skips `ask` prompts, enforces `deny`. Outside `auto` (`ask`/`readonly`), global `allow` rules in `~/.openmax/permissions.toml` are ignored so an `auto` project cannot relax `ask` projects; project `allow` applies normally.
- **One-directional turn activation:** re-read at turn start and after every mutating call; stricter rules (`deny`/`ask`) apply immediately, while relaxations/repairs apply next turn.
- **Fail closed + repair:** a malformed file denies every tool except `write_file`/`edit_file` on the broken project `.openmax/permissions.toml` (still subject to `approval_mode`; fix a broken global file from shell).

## Proof of life

Optional `[example]` in a tool TOML (`[example.args]` + optional `expect_regex`, matched after trimming trailing whitespace). Plain `openmax --check` runs no commands; `openmax --check --run-examples` runs each example through the real host spawn path in a trusted project behind `pre_tool_use` hooks, permission rules (`deny`, and `ask` outside `auto`, refuse), and `approval_mode` (`readonly` refuses mutating; `ask` refuses agent-spawned mutating). Reaps dead-run leftovers first ([Process records](execution.md#process-records)); refuses recursive `--run-examples`.

## Validation, visibility, and usage

- **`openmax --check [--all] [--json] [--run-examples]`:** validates tools, skills, templates, hooks, permissions, `providers.json`, memory, and session index (`ok`/`warn`/`err`; only `err` exits nonzero). Default prints `warn`/`err` + hooks + one-line `ok` counts; `--all` prints every row; `--json` emits `[{surface, path, status, message}]`. Untrusted projects grade in settings default mode with a `warn trust` header.
- **Visibility:** every re-freeze emits `refrozen` (listing added/modified/removed files); TUI also prints each added/changed tool's exact command (`tool <name> runs: ...`).
- **Self-measurement:** external tool calls and skill reads flush once per turn to `~/.openmax/ledger/<project-key>/usage.json`. `openmax --spec usage` joins call counts with frozen prompt byte cost; after 50 calls, `openmax --check` warns on unused extensions.

## Freezing and re-freezing

- **Frozen prefix:** system prompt (`messages[0]`: base rules, `AGENTS.md` capped by `agents_md_bytes`, memory index, layout map, skills index) + `tools` array freeze at session creation and stay byte-identical across turns and resumes.
- **Transcript note:** mid-session changes to tools, skills, memories (via `write_file`/`edit_file`), or `AGENTS.md` are recorded in a <= 6,000-byte note stored once where it changes (appended to the newest tool result or turn-start user prompt, or as a user message after an assistant reply; see [Multiple providers](configuration.md#multiple-providers)). Re-stored only if changed or pruned; bracket headers in tool output are sanitized to parentheses.
- **Auto re-freeze:** checked at turn start and after every executed mutating call (even failed ones) via content-fingerprinted snapshot; unchanged bytes do nothing. `/reload` rebuilds the frozen prefix (one cache re-prefill). Hooks, permissions, and templates re-discover per turn/invocation.
