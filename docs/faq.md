# FAQ

## How big is each request, and how do I see it?
The built-in prefix (base rules, top-2-level layout map capped at 1,200 bytes, and 7 built-in tool schemas) is < 700 tokens on the repo fixture. `AGENTS.md`, skill/memory index lines, and external tool schemas add to it. Run `/context` for per-section costs and cache hit share, and `/usage` for session token totals (no prices). See [slash commands](usage.md#slash-commands).

## Why does the prompt not change mid-session?
System prompt and `tools` array freeze at session start so prompt caches survive every turn until `/reload`. Mid-session tool, skill, or memory edits ride an in-transcript note; `AGENTS.md` edits apply after `/reload` or in a new session. See [freezing and re-freezing](extending.md#freezing-and-re-freezing).

## Does a release change the built-in prompt?
Only explicitly. `crates/core/tests/fixtures/built-in-prompt/` commits the exact bytes, CI gates any mismatch, and GitHub release notes report before/after byte sizes and diff counts per file (a changed byte invalidates prompt caches from that offset). See [development](development.md).

## What keeps the built-in prompt small between releases?
PR gate `frozen_prefix_is_under_700_tokens` enforces a 3,036-byte cap (700 tokens target) alongside the committed prompt record. See [development](development.md).

## What does it leave running, and what can it not stop?
Each `bash` or external tool runs in its own process group and background leftovers are terminated when the call returns; after `kill -9`, a watcher reaps tool groups within 100 ms. Processes calling `setsid` (or changing process group on macOS) are out of reach; use a named `tmux` session for intentional daemons. TUI exit and `/status` list remaining `OPENMAX_RUN` processes, listening TCP ports, and a `kill` command. See [signals](execution.md#signals-and-cancellation) and [leftover processes](execution.md#what-a-session-leaves-running).

## What is left on the screen when a session ends?
TUI uses the alternate screen. If the session saved messages, exit prints the last answer (up to 20 rows; use `/export` for all), edited file count/diffstat, leftover processes, and the `openmax --session <id>` resume command.

## How much memory does it use, and how fast does it start?
Targets and CI ratchets live in [development](development.md): two-round headless peak RSS is ~6,544 KiB median (target 4 MB); Apple M5 startup work ratchet is 450 us (target 100 us); 100 extensions load in < 10 ms.

## What does it send over the network?
Zero telemetry. Only your configured model endpoint, OpenAI auth when using a ChatGPT plan, and an optional once-daily `api.github.com` version check in interactive installed sessions (`OPENMAX_NO_UPDATE_CHECK=1` disables it). Child processes inherit your network access. See [privacy](execution.md#permissions-and-privacy) and [updating](install.md#updating).

## Can I use my own model or subscription?
Yes: OpenAI/Anthropic API keys, any compatible local/cloud/proxy endpoint, or an eligible ChatGPT plan (`openmax --chatgpt login`), switchable via `/model`. Subscription use is governed by the provider's terms. See [getting started](getting-started.md), [multiple providers](configuration.md#multiple-providers), and [ChatGPT sign-in](configuration.md#chatgpt-sign-in).

## The agent said done, but the tests fail. What now?
Install a completion gate: `/gate <command>` in TUI (`/gate off` removes it) or copy [examples/done-gate](../examples/done-gate/README.md). For scripts/CI, see [verified execution](verified-execution.md).

## How does it remember, and how do I see it?
One durable fact per `.openmax/memory/<name>.md`, indexed into new sessions by recency/frequency. Inspect with `/memory` or search history and memories with `openmax --recall "<query>"`. See [memory](extending.md#memory).

## Can I use MCP servers?
Yes, via one proxy TOML tool + one `SKILL.md` per server using `openmax --mcp-list` / `--mcp-call` (stateless per call). See [examples/mcp-tool](../examples/mcp-tool/README.md) and [MCP servers](extending.md#mcp-servers).

## How do I make it plan before editing?
Copy [examples/plan-template](../examples/plan-template/README.md) for `/plan <task>` (writes `PLAN.md` and stops), or run in `readonly` mode so edits are refused.

## Can it work in parallel or in isolation?
Run `openmax --subagent "<task>" --worktree` (commits changes to a new branch, removes worktree) or launch multiple sub-agents in `tmux`. See [sub-agents](usage.md#sub-agents).

## Why is there no built-in MCP host, plan mode, or agent scheduler?
Each would tax every request's frozen prefix even when unused. File-based extensions (proxy tool + skill, prompt template, `--subagent`) deliver the same workflows with zero idle prompt cost. See [design](design.md#design).
