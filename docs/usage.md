# Usage

Run `openmax` inside your project directory (`openmax "prompt"` sends an initial prompt interactively). On first interactive run, answer the trust question (`y` = `auto`, `a` = `ask`, `r` = `readonly`, then Enter; the selection starts on No), then connect a provider in the wizard that opens when none is configured. See [Getting started](getting-started.md), [Unattended runs](unattended.md), and [Project trust](configuration.md#project-trust).

## Keys

| Input | Action |
| --- | --- |
| **Enter** | Send prompt; mid-turn, steers the active turn before its next request (blocked steers return to composer) |
| **/** · **@** | Slash commands (**Tab**/**Enter** completes) · mention a project file |
| Mouse drag · 2x/3x click | Select text · select word / logical line |
| **Ctrl+C** · **y** (transcript) | Copy selection; without selection, **Ctrl+C** clears idle prompt (2x quits) or cancels turn |
| Click in prompt · Wheel | Place cursor in wrapped draft · scroll transcript (or draft over prompt) |
| **Shift+Tab** | Step reasoning effort up for this session only (unsaved; first press = `high`; wraps to default); the status line shows the level; in pickers, previous row |
| **Tab** · **↑**/**↓** · **Enter** (transcript) | Move between the prompt and the transcript · select a block · fold or open it |
| **Esc** | Clear selection -> close menu -> cancel turn -> return to composer |
| **Ctrl+R** | Search per-project prompt history |
| Approval card | **y** allow once; **n**/**Esc** deny; **a** then **y** confirm `auto` for project (300 ms display/key guard, 400 ms click guard, ignores key-repeat; other typing/paste stays in prompt) |
| `/resume` picker | Type to filter by title, **↑**/**↓** move, **Enter** resume, **Ctrl+D**/**Delete** + **Enter** delete |

## Slash commands

| Command | Action |
| --- | --- |
| `/help` | Keybindings and commands |
| `/login [provider]` · `/logout [provider]` | Connect / disconnect a provider ([details](configuration.md#connecting-and-disconnecting-providers)) |
| `/model [id]` · `/provider [name]` | Searchable provider/model picker, or set exact id / switch provider |
| `/effort [level]` | Pick or save reasoning effort (`default` omits field; `none` is explicit) |
| `/permissions [auto\|ask\|readonly]` | Pick or save project mode (alias: `/approvals`) |
| `/new` · `/clear` · `/resume` | Start fresh session · filter and resume an earlier session |
| `/fork` · `/rewind [n]` | Branch at session end · list turns or branch at end of turn `n` (never modifies original or files on disk; turn counting matches [stdio](stdio-protocol.md)) |
| `/copy` · `/export [path]` | Copy latest reply · export transcript to markdown (default `openmax-<session>.md`) |
| `/diff [all]` | Changed files (+/- lines) from `write_file`/`edit_file` · combined diff (templates named `diff` win) |
| `/gate [check\|off]` | Install/inspect/remove `.openmax/hooks/` completion gate ([done-gate](../examples/done-gate/README.md); max 3 refusals, <= 495 B msg; templates named `gate` win) |
| `/tools` · `/skills` · `/memory` | Frozen tools (with call/fail counts), skills (read counts), project memories (access stats, faded state) |
| `/reload` · `/compact` | Rebuild frozen prompt/tools prefix now · trigger compaction now |
| `/context` · `/status` | Prompt/tool token breakdown + cache share · endpoint, perf, privacy, leftover processes |
| `/usage` · `/cost` | Session token totals (in, cached, out from `<id>.usage.jsonl`; tokens only, no prices) |
| `/update` | Update to latest release and resume this session |
| `/quit` · `/exit` | Exit TUI; if saved, prints last reply (<= 20 rows), file diffstat, leftover processes, and resume command |
| `/<template> [args]` | Run prompt template from `.agents/prompts/` |

Pointer commands (unless shadowed by a prompt template): `/undo` -> `/diff` & `/rewind`, `/sessions`/`/history` -> `/resume`, `/config`/`/settings` -> `openmax --spec settings`, `/hooks` -> `.openmax/hooks/` & `/gate`.

## Command line

Use `--help`/`--version` (not `help`/`version`), `--continue`/`--session` (not `--resume`/`-r`).

| Flag | Purpose |
| --- | --- |
| `--login [provider]`, `--logout [provider]` | Interactive provider setup / removal |
| `--chatgpt <login\|logout\|status\|models>` `[--account <label>]` | ChatGPT account management (default `main`; standalone; [details](configuration.md#chatgpt-sign-in)) |
| `-c`, `--continue` · `--session <id>` | Resume latest or specific session in this directory (`--session` implies `--continue`; missing/other-dir/damaged exits 2 in `-p`/`--stdio`) |
| `--base-url <url>`, `-m`/`--model <id>`, `--api-key <key>`, `--context-tokens <n>`, `--effort <level>`, `--provider <name>` | Endpoint/model/effort settings; writes unset keys to `settings.json` on matching endpoint, otherwise run-only override ([details](configuration.md#settings-from-the-command-line)) |
| `--max-agent-tokens <n>`, `--max-agent-iterations <n>` | Per-turn caps for `-p`, `--stdio`, `--subagent` (never written to `settings.json`; exit 2 interactively) |
| `-p`, `--print` `[--json]` | Headless print mode (repeatable for multi-turn; `--json` emits JSONL `AgentEvent`s) |
| `--second-look` `[--check-effort <level>]` `[--no-recovery]` | Post-run verification for a single `-p` in `auto` exiting 0 |
| `--subagent <task> --worktree \| --readonly` | Run one isolated/readonly child session (supports `--json`, `--effort`) |
| `--stdio` | Bidirectional JSONL frontend protocol ([stdio protocol](stdio-protocol.md)) |
| `--recall <query>` `[--json]` | Stream search over project sessions, archives, digests, memories (`--spec recall`) |
| `--replay <file> --json` | Replay `<id>.events.jsonl` offline (no endpoint, settings, trust, or tools) |
| `--check` `[--all] [--json] [--run-examples] [--stdio]` | Validate extensions/index, run tool `[example]`s, or validate stdio JSONL on stdin |
| `--spec <surface>` | Print authoring contract (`tools`, `skills`, `prompts`, `hooks`, `permissions`, `providers`, `settings`, `memory`, `recall`, `stdio`, `mcp`, `subagent`, `usage`) |
| `--mcp-list -- <cmd...>`, `--mcp-call -- <cmd...>`, `--mcp-timeout <secs>` | Stateless MCP stdio bridge (default timeout 30 s, max 3,600 s; [MCP servers](extending.md#mcp-servers)) |
| `--trust-project`, `--permissions <auto\|ask\|readonly>` | Trust project (default `auto`) / save mode; human-gated (`OPENMAX_HUMAN_ATTEST=1` without TTY; refused under `OPENMAX_SESSION`) |
| `--update`, `-V`/`--version`, `-h`/`--help` | Self-update, version, help |

### Print mode

- **Options & stdin:** place prompts starting with `-` after `--` (`openmax -p -- '- list files'`). Piped/redirected stdin (<= 8 MiB UTF-8) supplies the prompt or appends after the first CLI prompt (warns if pipe stays silent 3 s; pass `</dev/null` to skip).
- **Streams:** text -> stdout, progress/errors -> stderr (`harness_note` and `tool_progress` omitted in plain text; included in `--json` stdout, warnings/errors on stderr).
- **Approvals:** print mode cannot prompt and declines all approvals (`ask` with declined calls exits 3; run `openmax --permissions auto` once from a terminal).
- **Timeouts & retries:** no overall turn deadline; per-attempt silence uses provider `idle_timeout_secs` (default 600 s; silent/unanswered requests retry up to 8x ≈ 80 min; mid-reply connection drops retry <= 2x; [Multiple providers](configuration.md#multiple-providers)). `bash` defaults to 180 s (`timeout_secs`/`timeout` up to 600 s).
- **`--second-look` (single `-p` in `auto` exiting `0`):**
  - Skips cleanly when `--check-effort` is unset and the author turn meets clean-verified criteria.
  - Otherwise snapshots the workspace (skipping dependency/cache dirs like `node_modules`/`.venv`/`__pycache__`; skips repos > 50,000 files or 2 GiB), forks the author's prefix (when possible) into a bounded checker session (default effort `low`/`medium` when author is `high`+, or `--check-effort`), stops all checker processes, and restores any paths the checker touched.
  - Verifies reported command objections (re-running on the clean author tree if the checker modified files). If verified failures remain, hands them back to the author session for one bounded repair turn (<= 8 rounds, 16,384 output tokens) and re-runs each command (promoting exit `4` to `0` if all pass; rolling back to pre-handback snapshot on failed repair or dead tree). Records verdicts/logs in `~/.openmax/checks/<id>/`. (`--no-recovery` is accepted for compatibility.)
- **Exit codes** (nonzero turn skips later `-p` prompts; see [Signals and cancellation](execution.md#signals-and-cancellation) and [Verified execution](verified-execution.md)):

| Code | Meaning |
| --- | --- |
| `0` | All turns completed |
| `1` | Operational error, session open error, or `truncated`/`empty`/`blocked`/`refusal`/`content_filter` |
| `2` | Usage/config error, or `--continue`/`--session` target not found |
| `3` | Untrusted project, refused trust/mode grant, or declined approval |
| `4` | Stopped short: `length`, `max_iterations`, `budget_exhausted`, or `unverified` (resubmit to continue) |
| `128 + N` | Stopped by signal `N` (`141` = closed stdout pipe) |

### Checks and MCP

- `openmax --check` grades untrusted projects in settings default mode (printing a `warn trust` header if any `warn`/`err`), prints `warn`/`err` + hooks + `ok` summary (`--all` shows all rows; `--json` emits JSON array with absolute paths).
- `openmax --check --run-examples` requires a trusted project and runs declared tool `[example]`s through the real spawn path behind `pre_tool_use` hooks, permission rules, and `approval_mode` ([Proof of life](extending.md#proof-of-life)). Plain `--check` (not `--check --stdio`) also reaps dead-run tool groups ([Process records](execution.md#process-records)).

## Sessions and replay

- **Single-writer lock:** one process holds a writable session at a time (including idle); `/new`, switching, or exit releases it. Recall/history reads never block.
- **Event log & replay:** `~/.openmax/sessions/<id>.events.jsonl` records every event except `tool_progress` (flushed on turn/compaction end, release, and every 64 KiB mid-turn). `openmax --replay <file> --json` replays it offline anywhere (exact `-p --json` output for completed turns; damaged lines exit 1).
- **Crash & damage handling:** truncated final transcript records from a crash are ignored on resume. Damaged transcripts or `~/.openmax/sessions/index.json` fail closed with exact path and never overwrite silently (run `openmax --check` for index repair). A prompt refused this way returns to the composer.

## Sub-agents

```sh
openmax --subagent "make the flaky retry test deterministic" --worktree --json --effort low
openmax --subagent "summarize the failing tests" --readonly --effort low
```

`--json` and `--effort` are optional. One command runs one child turn (`openmax --spec subagent`; adds zero bytes to model prompts; run longer/parallel jobs inside `tmux` since `bash` `timeout_secs` caps at 600 s).

- **Modes:** `--worktree` checks out `HEAD` at `.worktrees/<name>` on branch `subagent/<name>` (adds `.worktrees/` to `.git/info/exclude`; ignores uncommitted/gitignored files; clears `git rev-parse --local-env-vars`); `--readonly` runs in place in `readonly` mode without requiring git. Refuses untrusted projects (exit 3), missing git/HEAD or bad flags (exit 2), or worktree creation failure (exit 1).
- **Policy:** inherits project trust (never prompts) and project approval mode or any stricter mode saved under `.worktrees/` (`ask` declines writes and exits 3).
- **Cleanup:** on finish or first signal, stops tool processes, commits changes with `git add --all` + unsigned commit (hooks/fsmonitor disabled, 3 s cap on stop), removes worktree, and prints branch + diffstat on stderr (drops branch if unchanged). Exits 1 and keeps worktree if commit/removal fails (e.g. missing git identity or dirty submodule). Second signal, 3 s timeout, or `SIGKILL` may leave the worktree (tool processes are still reaped by the watcher; see [Watcher and cleanup](execution.md#watcher-and-cleanup)); sub-agent `git` commands run outside tool process records.

## Terminal display

- Paints the first frame before reading trust/settings/session; shows `READY` only when model config resolves (otherwise setup hint/error).
- Uses terminal scroll regions (`DECSTBM`/`SU`/`SD`) to cut scrolling bytes; disable with `OPENMAX_NO_SCROLL_REGION=1`.
- Uses terminal native foreground/background + color 8 for secondary chrome (no theme setting).
- Tool rows: three or more tool rows in a row fold under one line (`▸ 4 tool calls`, with a count of any that failed). While a turn runs, the latest finished call stays in sight under that line, and the line counts the calls before it as they finish. When the turn ends as it meant to, the rest folds too; a turn that is cancelled or hits an error keeps its latest row. A file change keeps its own row. Rows do not fold while you are scrolled up or have a block selected. A resumed session folds every run in it. Select the line in the transcript and press **Enter** to open or close its rows. Find, `/copy`, `/export` and `/diff` read folded rows as before, and a match inside a folded run opens it.
- Terminal status: sets the terminal title to the project and what the session is doing (`working`, `needs approval`), and reports the same with the Program Status Protocol (`OSC 7501`, `app=openmax`): `idle`, `working`, `blocked` with `kind=permission` while an approval waits, and `done` when a turn ends while the terminal is out of focus. A terminal that tracks its programs can show that state, and tell Open Max from a shell, without reading the title; one that does not ignores the report.
- Live cues: dim progress row under running `bash` calls (line count + last line); 15 s silence timer on stalled model responses; status bar shows keys/hints (left) and model/effort, context usage, cache share (at >= 100 cols), and mode (right).
