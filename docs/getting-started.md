# Getting started

```sh
curl -fsSL https://useopenmax.dev/install.sh | sh
source ~/.openmax/bin/env
openmax --login
cd ~/code/my-app && openmax
```

Inspect the project before answering the trust question: `y` = `auto`, `a` = `ask`, `r` = `readonly` choose an answer and Enter confirms it (the selection starts on No; a letter chooses when typed by itself, so a line typed ahead by mistake lands on No, and a letter typed after a pause chooses again). `openmax --login` is optional: a launch with no provider connected opens the same wizard inside the app. A prompt typed before a model is connected waits for the wizard and goes out when it finishes. API login saves your chosen model as default on first setup; after ChatGPT browser sign-in, choose a model in the picker that follows or with `/model`. See [Install](install.md) for other install methods and [Unattended runs](unattended.md) for CI/scripts.

## Configure

Endpoints must return structured API tool calls by default (markup in text is never executed unless `compat.parse_text_tool_calls: true` is set on a provider; responses cap at 16 MiB and 128 tool calls). There is no default endpoint, model, or `context_tokens`: Open Max fails closed on missing or invalid settings (`~/.openmax/settings.json`).

Minimal `~/.openmax/settings.json` (or let first-run flags write unset keys automatically — see [Settings from the command line](configuration.md#settings-from-the-command-line)):

```json
{
  "base_url": "http://127.0.0.1:11434/v1",
  "model": "qwen2.5-coder:7b",
  "api_key": null,
  "approval_mode": "ask",
  "context_tokens": 32768,
  "max_parallel_tools": 4
}
```

- `api_key`: literal, `"$ENV_VAR"`, or export `OPENMAX_API_KEY`.
- `context_tokens`: exact context window your server serves for `model`.
- Project approval mode is stored per trusted canonical root in `~/.openmax/trust.json` (`auto` by default on trust; change via `/permissions auto|ask|readonly` or `openmax --permissions <mode>`). `settings.json`'s `approval_mode` is fallback only. See [Approvals](configuration.md#approvals).
- Reasoning effort: `Shift+Tab` steps for the current session only; `/effort [level]` or `--effort <level>` selects explicitly. See [Configuration](configuration.md) for named providers (`providers.json`) and `compat` flags.

## Use

- **Connect providers:** `openmax --login` (or `/login`, `/logout`, `/provider` in TUI) supports ChatGPT browser sign-in, OpenAI/Anthropic API keys, and compatible APIs ([details](configuration.md#connecting-and-disconnecting-providers)). For ChatGPT plans: `openmax --chatgpt login`, then select a returned model via `/model` or `--provider chatgpt-main --model <id>` ([details](configuration.md#chatgpt-sign-in)).
- **One-command local/custom first run** (trusts project in `auto`, writes unset keys to `settings.json`, runs prompt; add `--api-key '$ENV_VAR'` in single quotes if your server requires a key):

```sh
cd ~/code/my-app
openmax --trust-project --base-url http://127.0.0.1:11434/v1 --model qwen2.5-coder:7b --context-tokens 32768 -p "summarize this repo"   # from a terminal
```

- **Daily commands** (interactive TUI paints its first frame before reading trust/settings; headless `-p` and `--stdio` never prompt for trust):

```sh
openmax                                            # fullscreen TUI
openmax --continue                                 # resume latest session here
openmax --trust-project -p "summarize this repo"   # from a terminal
openmax --stdio                                    # JSONL frontend (once trusted)
openmax --subagent "fix the flaky retry test" --worktree
```

- **CI / no terminal:** pass `OPENMAX_HUMAN_ATTEST=1` on the trust-granting command (`OPENMAX_HUMAN_ATTEST=1 openmax --trust-project -p "<task>"`); Open Max strips it from all spawned tools ([project trust](configuration.md#project-trust)).
- **In TUI:** `/` opens slash commands, `@` mentions project files; print mode writes text to stdout, progress to stderr, or JSONL events with `--json`. See [Usage](usage.md) and [Sub-agents](usage.md#sub-agents).
- **Drop-in examples:** [done-gate](../examples/done-gate/README.md) (or `/gate <cmd>` in TUI), [mcp-tool](../examples/mcp-tool/README.md), and [plan-template](../examples/plan-template/README.md).
