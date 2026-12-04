# Reproducible Eval Harness (`repro-eval`)

Zero-secrets, zero-dependency (Python 3.9+ stdlib + Docker) benchmark harness for evaluating Open Max head-to-head against rivals on any Harbor/TB-2.1/DeepSWE or minimal custom task suite.

## 30-Second Quickstart

**1. $0.00 offline E2E sanity check (local scripted SSE upstream, no API key needed):**

```bash
./scripts/repro-eval.sh \
  --mock-upstream \
  --openmax v2026.12.11 \
  --tasks smoke \
  --limit 2 \
  --out eval-out/smoke-mock \
  --strict-audit
```

**2. Paired head-to-head run against a rival (e.g. OpenAI Responses API):**

```bash
export OPENAI_API_KEY="sk-..."
./scripts/repro-eval.sh \
  --model gpt-6.1 \
  --effort medium \
  --tasks smoke \
  --vs codex \
  --cap-usd 10 \
  --offline \
  --strict-audit
```

Every run writes `SCORECARD.md`, `per-trial.csv`, `audit.json`, `manifest.json`, `meter-ledger.jsonl`, and sanitized `meter-requests.jsonl` (zero prompt text, zero API keys).

## Architecture & Zero-Secrets Guarantee

- **Host-only credentials**: Real upstream API keys stay exclusively in the host `MeterProxy` process and never enter Docker images, env vars, logs, or manifests.
- **Split 256-bit bearer auth**: A 256-bit admin token guards `/admin/*`; each trial receives a unique 256-bit trial token bound to `/t/<trial_id>/v1`. Trial tokens cannot call admin routes, and admin tokens cannot call trial routes.
- **Loopback relay + `--offline`**: Each trial spins up an isolated Docker bridge (`--internal` when `--offline`) and an `alpine/socat` relay (`127.0.0.1:18080`). Agent containers share `--network=container:repro-relay-<trial>` so every arm talks strictly to `http://127.0.0.1:18080/t/<trial_id>/v1` with zero direct internet egress when `--offline` is enabled.
- **Post-exit revocation before grading**: The host revokes the trial token *before* `docker cp` injects `tests/` or `verify.sh`. Any post-revocation API attempt returns HTTP `403` and fails the integrity audit.

## CLI Flags

| Flag | Default | Description |
| --- | --- | --- |
| `--model` | `gpt-6.1` | Model ID sent by every arm |
| `--wire-api` | auto | `responses`, `chat` (`chat_completions`), or `anthropic` |
| `--upstream` | auto | Preset: `openai`, `anthropic`, `openrouter`, `deepseek`, `custom` |
| `--base-url` | preset | Explicit upstream API root URL |
| `--api-key-env` | preset | Host env var containing the upstream API key |
| `--effort` | unset | Reasoning effort (`default`, `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max`) |
| `--tasks` | `smoke` | `smoke` (`evals/smoke-tasks`), a single task dir, or a suite dir |
| `--task-filter` | unset | Glob or regex filter matched against `task_id` |
| `--limit` | unset | Cap number of matched tasks |
| `--vs` | none | Rival(s): `codex`, `pi`, `opencode`, `claude` (optional `@ver`), or custom `.json` |
| `--openmax` | `v2026.12.11` | Pinned GitHub release tag (strict `sha256.sum` check) or `local:/path/to/openmax` |
| `--prices` | built-in | Override USD/1M token rates: `in,cached,out[,write]` |
| `--cap-usd` | `25.0` | Hard spend cap; proxy returns HTTP `402` once reached (`0` disables) |
| `--concurrency` | `2` | Maximum parallel Docker trials |
| `--timeout` | `300` | Host-enforced per-trial wall timeout in seconds |
| `--offline` | false | Attach trials to `--internal` Docker networks (no external egress) |
| `--out` | `eval-out/<utc>` | Output directory for scorecard and audit bundle |
| `--strict-audit` | false | Exit non-zero (`2`) if any of the 5 integrity audit checks fail |
| `--mock-upstream` | false | Start local scripted SSE upstream server ($0.00 offline E2E) |

## Task Formats (Auto-Detected)

1. **Harbor / Terminal-Bench 2.1 / DeepSWE**:
   - `task.toml` (`[environment] docker_image`, optional `[agent]`/`[verifier]` timeouts)
   - `instruction.md`
   - `environment/Dockerfile` (if no `docker_image`)
   - `tests/test.sh` (optional `/logs/verifier/reward.txt`, else exit status `0` = pass)
   - `tests/` and `solution/` are strictly excluded from the agent build context and container.

2. **Minimal Custom** (see `evals/smoke-tasks/`):
   - `prompt.txt`
   - `Dockerfile` or `image.txt`
   - optional `workspace/`
   - `verify.sh` (injected via `docker cp` only after agent exit and token revocation)

## Pinned Binaries & Rivals

- **Open Max**: Static Linux musl release (`openmax-{x86_64,aarch64}-unknown-linux-musl.tar.xz`) verified fail-closed against `sha256.sum` before extraction. Cached in `.eval-cache/openmax/`.
- **Rivals** (installed inside disposable `node:22-slim` containers, cached in `.eval-cache/rivals/` with tree SHA-256 + `--version`):
  - `codex`: `@openai/codex@0.121.0`
  - `pi`: `@mariozechner/pi-coding-agent@0.67.6`
  - `opencode`: `opencode-ai@1.2.15`
  - `claude`: `@anthropic-ai/claude-code@2.1.104`
- **Custom JSON arm** (`--vs my-arm.json`):
  ```json
  {
    "name": "my-arm",
    "host_path": "/path/to/binary",
    "mount_path": "/opt/eval-tools/my-arm",
    "env": {"OPENAI_BASE_URL": "{base_url}", "OPENAI_API_KEY": "{api_key}"},
    "command": ["sh", "-c", "/opt/eval-tools/my-arm --model {model} < {prompt_file}"]
  }
  ```

## 5-Point Automated Integrity Audit (`audit.json`)

1. **`http_200_only`**: Every metered request returned HTTP `200` and every trial made >= 1 request.
2. **`model_effort_parity`**: Every request matched the configured `model` and `effort`, with exact parity across all arms.
3. **`zero_secret_leaks`**: Zero runtime secrets, credential patterns, or raw prompt/header fields in any emitted artifact or log.
4. **`zero_test_or_post_exit_leaks`**: Clean pre-agent container check, strict `token_revoked_at <= tests_copied_at`, and zero post-revocation API calls.
5. **`paired_completeness`**: Exact 1:1 `(arm, task_id)` matrix coverage with zero missing cells or infrastructure errors.

## Tests

```bash
python3 -m unittest discover -s evals/repro -p 'test_*.py' -v
```
