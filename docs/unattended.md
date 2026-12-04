# Unattended runs

Use print mode (`-p`) for scripts and CI. Print runs never prompt for trust or approvals and never check for updates.

## Install a pinned release

Download the target tarball and `sha256.sum` from a pinned [GitHub Release](https://github.com/Max17190/open-max/releases) (avoids first-run npm/bun launcher downloads). Example for static Linux `x86_64` (`sha256sum -c` if available):

```sh
archive=openmax-x86_64-unknown-linux-musl.tar.xz
awk -v archive="$archive" '$2 == archive || $2 == "*" archive { print; exit }' sha256.sum > archive.sha256
test -s archive.sha256 && shasum -a 256 -c archive.sha256 && tar -xf "$archive"
```

Add the extracted directory to `PATH` and verify `openmax --version`. See [Install](install.md) for platforms.

## Set up state and the model

- Set `HOME` to an absolute writable path outside the project (`$HOME/.openmax` stores settings, trust, sessions, and command logs). Give jobs in separate PID namespaces separate `HOME` dirs.
- **Flat endpoint:** pass `--base-url`, `--model`, `--context-tokens`, and `--api-key '$MODEL_API_KEY'` (single quotes store the env-var reference, not the literal secret). Export the key before running. Credentials are refused over non-loopback plain HTTP (use HTTPS or a loopback relay like `http://127.0.0.1:8080/v1`).
- **Named provider:** write `$HOME/.openmax/providers.json` and pass `--provider ci --model my-model` (or set `"provider"` and `"model"` in `settings.json`):

```json
{
  "providers": {
    "ci": {
      "base_url": "https://llm.example.com/v1",
      "api_key_env": "MODEL_API_KEY",
      "models": [{ "id": "my-model", "context_tokens": 131072, "max_tokens": 32768 }]
    }
  }
}
```

`context_tokens` is required (no default or auto-query). Setting `max_tokens` on the model entry sets the reply ceiling while keeping `settings.json` default adaptive checkpoints; setting `max_tokens != 4096` in `settings.json` pins the limit. See [Context window and compaction](configuration.md#context-window-and-compaction) and [Settings from the command line](configuration.md#settings-from-the-command-line).

## Trust the project and run a task

Print runs decline every approval request, so unattended write tasks require `auto` mode (`auto` does not sandbox commands or disable deny rules; see [Approvals](configuration.md#approvals)). Without a terminal, set `OPENMAX_HUMAN_ATTEST=1` on the trust-granting command (refused under `OPENMAX_SESSION` and stripped from spawned tools). `--trust-project` preserves an existing mode; `--permissions auto` sets `auto` explicitly:

```sh
cd ~/code/my-app
OPENMAX_HUMAN_ATTEST=1 openmax --trust-project --permissions auto --base-url https://llm.example.com/v1 --model my-model --api-key '$MODEL_API_KEY' --context-tokens 131072 -p --json "summarize this repo"
```

- **Streams:** text mode writes the answer to stdout and progress/errors to stderr; `--json` writes one `AgentEvent` JSON line per event to stdout and warnings/errors to stderr.
- **Stdin & multi-turn:** `openmax -p --json < task.txt > events.jsonl` reads piped stdin (up to 8 MiB UTF-8, appended after any CLI prompt). Pass `</dev/null` when stdin stays open. Repeat `-p` for multiple turns in one session; any nonzero turn skips later prompts. See [Print mode](usage.md#print-mode).

## Exit codes

Check exit code first, then the final `done.stop_reason` in `--json` (an interrupted run or startup error may emit no `done`). In `readonly`, blocked mutating calls do not trigger approval declines, so the turn can still exit 0 — verify expected outputs or tool results.

| Code | Meaning |
| --- | --- |
| `0` | Every turn finished (warnings such as a failed save do not change status) |
| `1` | Operational failure, session open failure, or `truncated` / `empty` / `blocked` / `refusal` / `content_filter` |
| `2` | Usage/config error, or `--continue` / `--session` target not found in this directory |
| `3` | Untrusted project, human-gate refusal on `--trust-project`/`--permissions`, or declined approval (`ask` mode) |
| `4` | Turn stopped short: `length`, `max_iterations`, `budget_exhausted`, or `unverified` (resume with `openmax --continue -p "<follow-up>"`; repair broken hooks first if `unverified`) |
| `128 + N` | Stopped by signal `N` (e.g. `143` = `SIGTERM`, `141` = closed stdout pipe) |

## Bounds, verification, and signals

| Option | Effect |
| --- | --- |
| `--max-agent-iterations <n>` | Hard tool-round cap per turn (default `300`, run-only, ends `max_iterations`) |
| `--max-agent-tokens <n>` | Admission-checked token spend cap per turn (off by default, run-only, ends `budget_exhausted`) |
| `request_budget` (`settings.json`) | Soft request target with 50/75/90/100% notes; never stops a turn |
| `idle_timeout_secs` (`providers.json`) | Per-attempt silence timeout (default `600` s; up to 8 retries ≈ 80 min if silent; set a caller deadline) |
| `--effort <level>` | Reasoning effort (`default`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) |
| `--second-look` | Post-run verification for a single `-p` in `auto` exiting `0`: forks/runs a clean checker session, restores any checker edits, verifies failing commands, and runs a bounded repair hand-back + recheck ([Print mode](usage.md#print-mode)) |
| `--check-effort <level>` | With `--second-look`, overrides checker reasoning effort |
| `--no-recovery` | Accepted with `--second-look` (disables post-hand-back recovery) |

- **Stopping & resuming:** send `SIGTERM` while draining stdout (3 s settle window; [Signals and cancellation](execution.md#signals-and-cancellation)). Keep `$HOME/.openmax` to resume with `openmax --session <id> -p "<follow-up>"` or replay `$HOME/.openmax/sessions/<id>.events.jsonl` via `openmax --replay <file> --json` ([Sessions and replay](usage.md#sessions-and-replay)).
- **Tool environment:** tools have no controlling terminal; preconfigure credentials and Git `user.name`. Defaults `GIT_TERMINAL_PROMPT=0`, `EMAIL=openmax@localhost`, `CARGO_CACHE_AUTO_CLEAN_FREQUENCY=never`, `PYTHONUNBUFFERED=1`, `DEBIAN_FRONTEND=noninteractive` apply when unset ([Native execution](execution.md)).

## Checklist

1. Verify release tarball SHA-256 and `openmax --version`.
2. Isolate writable `HOME` outside the project; pass keys via env vars.
3. Configure exact `context_tokens` and `max_tokens`; inspect repo before trusting.
4. Set `--max-agent-iterations` / `--max-agent-tokens` and an external wall-clock timeout; check both exit code and `done.stop_reason`.
