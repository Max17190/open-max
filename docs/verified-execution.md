# Hold a run to your own checks

Reference for scripts, CI jobs, and orchestrators that hold an Open Max run to external checks and inspect verifiable results. For interactive sessions, use `/gate <command>` in TUI (writes [examples/done-gate](../examples/done-gate/README.md)).

## Scope and boundaries

A completion gate (`turn_end` hook with `blocking = true`) rejects a turn's end while checks fail, feeding failing output back to the model.

- **Not a sandbox:** in `auto`, tools/hooks run with your user's access ([Native execution](execution.md)); run inside a container if you need isolation.
- **Not proof beyond your checks:** passing only asserts what the commands test.
- **Model can reach workspace files:** `examples/run-task/run_task.py` addresses this by re-running its own copy of your checks *after* `openmax` exits (only that post-run decides `verified`) and returning the full `changes.patch`.

## One-minute offline demo

Requires `openmax`, Python >= 3.9, and Git (no model account; uses a loopback stub):

```sh
python3 examples/run-task/demo.py    # --openmax <path> if not on PATH
```

## Using `examples/run-task`

`run_task.py` composes `openmax -p --json`, a blocking `turn_end` hook, and offline event replay:

```sh
mkdir -p ~/.openmax/hooks
cp examples/run-task/run-task-checks.toml ~/.openmax/hooks/
cd ~/code/my-app
openmax --trust-project -p "summarize this repo"   # from a terminal
```

(`run-task-checks.toml` exits `0` immediately outside `run_task.py` runs; verify with `openmax --check`. For headless CI trust, see [Project trust](configuration.md#project-trust).)

```sh
python3 ~/open-max/examples/run-task/run_task.py --repo ~/code/my-app \
  --check "make test" \
  --final-check "make lint" \
  "Make the failing test pass."
```

- `--check` (repeatable): runs before work, inside the `turn_end` gate (`sh -c` in repo root; nonzero refuses turn end), and after exit.
- `--final-check`: runs only after exit (decides `verified`, never refuses mid-run; suited for slow checks).
- Writes JSON to stdout and `result.json` (`verified`, `reason`, `stop_reason`, check `before`/`after` codes, `refusals`, `gates_passed`, `changes`, `replay`; full schema in [examples/run-task](../examples/run-task/README.md#the-result), [exit codes](../examples/run-task/README.md#exit-codes)):

| Code | Meaning |
| --- | --- |
| `0` | Run finished and all post-exit checks passed |
| `1` | Open Max operational failure |
| `2` | Usage error, missing/modified gate hook, or `--check` slower than gate timeout |
| `3` | Untrusted repo or declined approval (project not in `auto`) |
| `4` | Turn ended `unverified` / `length` / `max_iterations` / `budget_exhausted`, or post-exit check failed |
| `128 + N` | Stopped by signal `N` |

## Completion gate mechanics

Contract: `openmax --spec hooks` (`event = "turn_end"`, `blocking = true`).

| Aspect | Rule |
| --- | --- |
| **Blockable ends** | Only model-initiated completion (reply with no tool calls). Non-blockable ends (`max_iterations`, `budget_exhausted`, `cancelled`, `error`, `truncated`, `empty`) still invoke the hook (capped at 60 s, non-cancellable by stdio `cancel`), but refusals are only reported. |
| **Refusal flow** | Nonzero exit refuses completion. First 500 chars of stdout (or stderr if stdout empty) are persisted as a user message, `turn_refused` (`hook`, `reason`, `continuation`, `continuations_left`) is emitted, and the turn continues within the same budgets. |
| **Refusal bounds** | Max **8** honored refusals per turn across all gates; per-gate `max_refusals` (1..8, default 8; `run_task.py` sets 3) caps that gate's share. |
| **Timeouts** | Blocking `turn_end` allows `timeout_secs` up to **600 s** (other hooks: default 10 s, max 60 s). Timeout counts as refusal. Cancel/signal stops an active gate like a tool call (signal waits <= 3 s before killing). |
| **`unverified` (exit 4 in `-p`; exit 0 in `--stdio`)** | Emitted when: refusal exceeds turn cap (8) or `max_refusals`; refusal message cannot be saved; gate fails to start in `auto` (`hook_failed`, no refusal spent); or a hook file fails closed (parse error or over-cap gate — reported in `hook_failed`, model notified once at turn start; repairing the file restores judging at turn end). |
| **`turn_verified`** | Emitted before `done` with ordered `hooks[]` only when the model ended the turn and every loaded blocking `turn_end` gate exited `0`. Proves gate exit codes only (not post-exit check state). |

## Bounds, continuation, and offline replay

- **Run caps (never written to `settings.json`, exit 4 in `-p`):** `--max-agent-iterations <n>` (default 300 -> `max_iterations`), `--max-agent-tokens <n>` (admission-checked -> `budget_exhausted`; no monetary cap). `run_task.py` forwards both and adds `--timeout <seconds>` (`SIGTERM`, then `SIGKILL` after 10 s -> exit `143`/`137`).
- **Continue a session:** `openmax --session <id> --json -p "Also handle empty input."` (exit 2 if unknown/other-project/damaged). To keep `run_task.py`'s gate active on a manual follow-up, pass `RUN_TASK_DIR="$OUT"` (then re-run final checks yourself).
- **Offline replay:** `openmax --replay ~/.openmax/sessions/<id>.events.jsonl --json` reproduces `-p --json` stdout byte-for-byte for completed turns with zero endpoint, settings, trust, or tool execution. A mid-turn crash omits unflushed events; logs are plain editable files (replay record, not tamper-proof evidence).

## Quick reference

| Need | Use |
| --- | --- |
| Offline end-to-end demo | `python3 examples/run-task/demo.py` |
| Gate a script/CI run | `run_task.py --check "<cmd>"` (or blocking `turn_end` hook) |
| Gate interactive TUI sessions | `/gate <cmd>` (or [examples/done-gate](../examples/done-gate/README.md)) |
| Post-exit-only slow check | `run_task.py --final-check "<cmd>"` |
| Lower per-gate refusal cap | `max_refusals` in hook TOML (1..8) |
| Bound rounds / tokens / wall time | `--max-agent-iterations`, `--max-agent-tokens`, `run_task.py --timeout` |
| Continue / replay a run | `openmax --session <id>` / `openmax --replay <file> --json` |
