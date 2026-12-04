# Design

Open Max is one native Rust binary: an agent loop, seven built-in tools (`list_dir`, `read_file`, `write_file`, `edit_file`, `glob`, `grep`, `bash`), a fullscreen TUI, headless `-p`/`--stdio` modes, and file-based extensions. No desktop shell, no daemon, no telemetry.

## Core capabilities

| Property | Behavior |
| --- | --- |
| **Small frozen prefix** | Seven tools + short system prompt (< 700 tokens on repo fixture). Prompt and `tools` array stay byte-identical per session until `/reload`. |
| **Lossless compaction** | Keeps opening + newest exchanges byte-for-byte; model writes handoff notes (or deterministic digest fallback) citing the verbatim `~/.openmax/sessions/<id>.archive.jsonl`. |
| **Model agnostic** | Flat `base_url` or named endpoints in `~/.openmax/providers.json` (`chat_completions`, `responses`, `anthropic` native Messages). |
| **Fail-closed trust** | Canonical project root must be trusted before any turn. Newly trusted projects default to `auto` (`ask` and `readonly` opt-in). Controls dispatch, not OS isolation. |
| **File extensions** | Tools, skills, prompt templates, hooks, and permissions are plain files. Mutating calls auto-refreeze; any tool, skill, or memory added mid-session rides a note stored once, where it changes, preserving prompt caches. |
| **File memory & recall** | One fact per `.openmax/memory/<name>.md`, ACT-R recency/frequency ranked (zero prompt cost when empty). `openmax --recall "<query>"` streams BM25 + recency search across sessions, archives, digests, and memories. |
| **Local state & replay** | State lives under `~/.openmax/`. Every session logs `~/.openmax/sessions/<id>.events.jsonl` for offline `openmax --replay <log> --json` (exact `-p --json` output less `tool_progress`). |

## Design

Guiding question: *What is the smallest core Open Max must provide so the agent can construct richer behavior itself?*

| Need | Construct with |
| --- | --- |
| External service / MCP server | CLI-backed TOML tool + on-demand `SKILL.md` (`openmax --spec mcp`) |
| Reusable workflow / command | `SKILL.md` package or `.agents/prompts/*.md` slash template |
| Isolated / parallel work | `openmax --subagent "<task>" --worktree` (or `--readonly`), or child `openmax -p` / `--stdio` in tmux |
| Long-lived background job | Named `tmux` session |
| Planning / task state | `PLAN.md` and `TODO.md` |
| Lifecycle gates & policy | `.openmax/hooks/*.toml` + `.openmax/permissions.toml` |
| Compaction integration | Built-in summary + `compaction` hook event |
| Model routing & proxies | `~/.openmax/providers.json` |
| Custom UI / automation | `openmax --stdio` (`openmax-stdio/14`) |

Open Max intentionally omits a built-in MCP host, nested-agent scheduler, plan mode, background-job manager, TODO database, keybinding engine, pluggable compactor, and TUI plugin ABI.

## Extension surfaces

Zero prompt cost when unused; project files override global files on name collision. Unknown keys are rejected in tool, hook, permission, and settings files (`openmax --check` also flags unknown keys in `providers.json`). Run `openmax --spec <surface>` for the exact authoring contract (a one-line pointer rides the `bash` schema, costing zero extra system-prompt tokens).

| Surface | Path | Role |
| --- | --- | --- |
| **Tools** | `.openmax/tools/*.{toml,json}` | Schema-described native processes (JSON args on stdin, stdout result; `.toml` > `.json`) |
| **Skills** | `.agents/skills/*/SKILL.md` | On-demand workflow packages (only `name` + `description` enter prompt) |
| **Prompt templates** | `.agents/prompts/*.md` | User-invoked slash commands (`/<stem>`); never frozen |
| **Hooks** | `.openmax/hooks/*.toml` | Lifecycle process gates (`pre_tool_use`, `user_prompt_submit`, blocking `turn_end`) and observers |
| **Permissions** | `.openmax/permissions.toml` | First-match `allow`/`deny`/`ask` argument-regex rules; fail closed |

See [Extending](extending.md) for file formats, validation, and freezing.
