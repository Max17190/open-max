# Configuration

State lives in `$HOME/.openmax` (`settings.json` for active settings, optional `providers.json` for named endpoints, `trust.json` for per-project trust/modes). Unset `HOME` uses the OS user home; empty/unresolvable `HOME` exits 2 before touching state.

## Settings

`~/.openmax/settings.json` is read once at launch, strict and fail-closed: parse errors, unknown keys, or invalid values exit 2 (missing file uses defaults; empty `base_url`/`model` or missing `context_tokens` fails endpoint resolution with exact remediation).

| Key | Default | Meaning |
| --- | --- | --- |
| `provider` | unset | Named provider from `providers.json` (supplies `base_url`, key, headers; flat fields are fallback) |
| `base_url` | `""` | HTTP API root (`chat/completions` for flat endpoints); no localhost fallback |
| `api_key` | `null` | Literal secret or `"$ENV_VAR"` (or export `OPENMAX_API_KEY`). Refused over non-loopback plain HTTP (`127.0.0.1`, `::1`, `localhost`, `0.0.0.0`, `::` allowed). Cross-origin redirects fail closed. |
| `model` | `""` | Exact model ID sent to the server |
| `approval_mode` | `"ask"` | Fallback mode (`auto`\|`ask`\|`readonly`) only when `trust.json` has no saved mode for the project |
| `context_tokens` | unset (required) | Exact context window served for `model` (here or in `providers.json`, which wins); never auto-queried |
| `max_tokens` | `4096` | Reply length limit (clamped <= `context_tokens - 2048`); see [Context window and compaction](#context-window-and-compaction) |
| `temperature` | unset | Sent only when set (leave unset for reasoning models that reject non-1 values) |
| `reasoning_effort` | unset | `none`, `minimal`, `low`, `medium`, `high`, `xhigh`, `max` (unset/`default` omits wire field) |
| `max_output_bytes` | unset | Per-tool output cap (see below) |
| `image_input` | unset | Follows model entry's `image_input` when unset; `true`/`false` overrides |
| `image_bytes` | `16777216` (16 MiB) | Max base64 image bytes carried in one request (older tool images drop to placeholders down to half; HTTP 413 halves it for the session) |
| `compaction_tokens` | unset | Soft compaction ceiling (falls back to model entry, else 4/5 of `context_tokens`; floor 20,000) |
| `compaction_keep_tokens` | unset (`20000`) | Max tokens of newest exchanges + note kept on cut (floor 4,000; <= 1/4 of trigger) |
| `compaction_max_resets` | unset (`3`) | Max priced cliff compactions per turn (`0` disables Tier-1 observation pruning + cliff compaction; unset allows up to 2x relief resets on long-horizon turns) |
| `max_agent_tokens` | unset | Admission-checked per-turn token ceiling (prompt + completion + compaction notes; never stops mid-reply) |
| `max_agent_iterations` | `600` | Max tool-call rounds per turn |
| `max_parallel_tools` | `12` (`1..=32`) | Concurrent read-only tool calls (batches registered non-mutating calls with `allow`/`default` permission; mutating/gated calls stay serial) |
| `request_budget` | unset (`0` = off) | Soft per-turn model-request guidance (notes at start + 50/75/90/100%; retries/summaries excluded; never stops a turn) |
| `request_budget_cycles` | unset | Positive multiplier (e.g. `2`, `2.5`; ignored if `request_budget` is set, incl. `0`): sets soft budget on first `bash` after a file edit to `ceil(cycles * requests_so_far)` (min `requests_so_far + 1`) |
| `agents_md_bytes` | unset | `AGENTS.md` prompt cap (unset: 2% of window at 4 B/tok, clamped `2,000..=20,000` B; truncated cleanly with omitted headings listed) |
| `stuck_command_secs` | unset | Linux `bash` stall detector (`0` = off; unset = 30 s after cgroup OOM kill or 180 s conservative silence; explicit >= 30 s; ignores `setsid` and timed waits) |

### Settings from the command line

```sh
openmax --trust-project --base-url https://llm.example.com/v1 --model my-model --api-key '$LLM_API_KEY' --context-tokens 131072 -p "summarize this repo"   # from a terminal
```

- `--base-url`, `--api-key`, `--model`, `--context-tokens`, and `--effort` write unset keys to `~/.openmax/settings.json` (printing `openmax: wrote <keys> to <path>`) **only** when running against the endpoint `settings.json` already selects; keys already set in the file are overridden for that run only (preserved across in-session `/model`/`/provider` saves until changed there; equal values are no-ops).
- Selecting a different endpoint (`--provider` != file's, `--base-url` beside a saved `provider`, or `--base-url` on another host/scheme/port) makes every flag run-only and withholds the file's `api_key` unless `--api-key` or `OPENMAX_API_KEY` is provided.
- Validation (exit 2, nothing written): `--base-url` must be `http(s)`, `--context-tokens` > 0, `--model` != `MODEL`, `--api-key '$VAR'` must reference a set env var, `--provider` refuses `--base-url`/`--api-key`, and `--api-key` without `--base-url` is refused when `settings.json` selects a provider. `--provider`, `--max-agent-tokens`, and `--max-agent-iterations` are never written.

## Context window and compaction

- **Input budget & reply limit:** the input budget for transcript + frozen tool schemas is `context_tokens - (reply_reserve + 1024)`, where:

    reply_reserve = min(max_tokens, max(4096, context_tokens / 8))

  Each request sends the reply limit:

    limit = clamp(context_tokens - 1024 - prompt, reply_reserve, max_tokens)

  where `prompt` is the calibrated token estimate (~4 B/tok, scaled up on higher server `prompt_tokens` or length refusals; in-memory per session).
- **Reply ceiling & cut recovery:**
  - Model entry `max_tokens` sets the ceiling; `settings.json` `max_tokens != 4096` pins both start and ceiling. Without either, ceiling is `16,384` (or `131,072` for `low`..`max` effort, and `max(ceiling, context_tokens / 4)` on direct `api.openai.com` Responses API key, direct `api.anthropic.com` native Messages, or providers with `compat.reports_cuts: true`).
  - At default `max_tokens` (`4096`), `low`..`max` effort starts at the model's declared `max_tokens` ceiling directly (or up to `65,536` when no model `max_tokens` is declared, stepping up to the ceiling on a cut and stepping down by half on limit-related HTTP 400s with per-endpoint ceiling persistence): pure-thought cuts escalate up to `131,072` (evicting circular reasoning at `49,152` cumulative tokens across >= 2 cuts), a cut streamed tool call gets one retry then split advice, and any cut on an undeclared soft-effort endpoint latches the raised base for the rest of the turn. At unset/`none`/`minimal` effort, starts at `4,096` and raises up to ceiling (4x room `16,384` on cut call/text, doubling on repeated cut thoughts).
  - Cut last tool call never runs. Unreported cuts on non-direct Chat Completions servers trigger when a no-call reply spends >= 70% of the limit on thought. After the ceiling cannot grow, consecutive cut replies end the turn `length` (4th after raise / 5th from ceiling).
  - **Text-formatted tool calls:** never executed by default; complete replies containing a bare/fenced JSON call object or trailing `<tool_call>` block get up to 2 consecutive API-usage reminder retries. For local servers without native tool-call parsing (e.g. `llama-server` without `--jinja`), set `compat.parse_text_tool_calls: true` on the provider to opt in to parsing trailing `<tool_call>` XML/JSON blocks.
  - **HTTP 400/422 & 413 recovery:** 400/422 above reserve retries at previous accepted limit / usual limit / reserve (or parses explicit token counts with 256-token margin, min 1,024 reply; subscription route sends no reply limit). HTTP 413 progressively replaces older tool images, then newest tool images, then halves history via compaction (up to 5 resends, counting toward `max_agent_iterations`).
- **Compaction & priced cliff cuts:**
  - Trigger: `settings.compaction_tokens` -> model `compaction_tokens` -> `4/5 * context_tokens` (floor 20,000, capped by input budget).
  - Priced models (explicit `prices` or built-in `default_model_prices` on >= 64k frontier / >= 128k models) first run Tier-1 non-destructive observation pruning (eliding stale large tool outputs in place, <= 2/turn), then priced epoch folds (up to `compaction_max_resets`, default `10`) once cached-input rent exceeds prefix-rebuild cost, keeping at least 8 exchanges / `20,000` tokens (honoring `compaction_keep_tokens`) verbatim and replacing prior milestones iteratively into one merged `[epoch milestone 1..k | ...]` (`<= 6,500`-byte semantic handoff + workspace diff).
  - Classic budget cuts keep system prompt + opening through user request + active prompt + newest exchanges (target <= min(trigger/4, `compaction_keep_tokens`)) byte-for-byte, ask the same model for <= 4,000-byte handoff notes (`<= 6,500` B on epoch folds; same prefix/tools for cache hit; retries tool-call with `NOTES_ONLY` and 2x reply limit on `length`; deferrable cut skips once on failure, urgent/`/compact`/second ask falls back to deterministic digest), append removed messages verbatim to `~/.openmax/sessions/<id>.archive.jsonl` (cited in the note), emit `compacted`, and fire the `compaction` hook.
- **Reasoning effort (`reasoning_effort`, `/effort`, `--effort`, `Shift+Tab`):**
  - Wire fields: Responses `reasoning.effort`, Chat Completions `reasoning_effort`, native Anthropic `output_config.effort` (`low`..`max` only; Anthropic compat endpoint rejects explicit effort). xAI `grok-4.*` restricts to `low`..`xhigh`. Unknown/unsupported levels fail before sending where known.
  - Mid-session changes use in-conversation updates where supported (GPT-6+ Responses API key via `configuration_update`; Claude 5/5.5 / Fable 5.1 / Mythos 5.1 native Messages via `mid-conversation-output-config-2026-07-01` beta header); returning to `default` updates the top-level field.
- **Output & media caps:**
  - `max_output_bytes` (default 8192 with no known window, floor 1000): unset, scales as three eighths of a byte per token of `context_tokens`, between 8192 and 24576. Explicit values override at any window. `read_file` caps at 16,384 B / 500 default lines (< 128k window), 65,536 B / 1,500 default lines (>= 128k), 131,072 B across batched `files[]` (49,152 B/file; explicit `limit` <= 1,500 lines, bounded by explicit smaller `max_output_bytes`).
  - Overflowing command output spills up to 16 MiB per stream to `~/.openmax/cmd-logs` (pruned after 7 days) and returns a bounded head/tail preview (`8 KiB` inline cap on `< 128k` windows, `24 KiB` on `>= 128k` windows, `10 KiB` spill preview for passing `bash` commands; full `max_output_bytes` + failure highlights on errors). Bash collapses `\r` progress-bar redraws (up to 8 KiB/line before flushing; lone-`\r` files need `tr '\r' '\n'`).
  - `image_input`: `read_file` (PNG/JPEG/GIF/WebP) and external tools (`OPENMAX_IMAGE_DIR`, incl. MCP) attach up to 8 images / 5 MiB pre-base64 per call (downscaled to max 1,024 px, or 768 px for >= 4 batched images; estimated at 1 tok / 750 px).

## Approvals

Saved per canonical root in `~/.openmax/trust.json` (fallback: `settings.json` `approval_mode`). Subdirectories inherit the nearest enclosing root unless overridden (worktrees outside root need their own grant; `--subagent --worktree` takes the stricter of project vs `.worktrees` mode).

| Mode | Behavior |
| --- | --- |
| `auto` | Runs valid tools/extensions without prompts (ignores `ask` rules; enforces `deny` rules, hooks, validation). Default on new trust grant. |
| `ask` | Prompts for mutating calls and `ask` rules (10-min timeout declines). Project `allow` rules apply; global `~/.openmax/permissions.toml` `allow` rules are ignored. |
| `readonly` | Blocks mutating calls and any call requiring confirmation. |

- Change mode via `/permissions auto|ask|readonly` (`/approvals`), approval card **Auto for project**, or `openmax --permissions <mode>` (human-gated like `--trust-project`).
- The approval card shows the call it asks about: a command with its own lines, an edit or a write as the lines it removes (`-`) and adds (`+`) under the files it changes and any command it runs after, and any other call as its arguments by name. A write says whether the file is new or what it replaces. A call longer than the card scrolls in it with **Page Up** and **Page Down** or the wheel. The card allows a call only once everything that says what runs has been drawn: a long command must be read to its end, and so must a file's content when the call runs a command after writing it; other long content may be allowed unread.
- Running sessions re-read `trust.json` before each tool call and adopt **stricter** changes live (never looser from disk); if mode changes during `pre_tool_use`, the call is refused without replaying hooks. Policy state rides a one-line `[execution policy: <mode>; ...]` note in history.

## Multiple providers

Define named endpoints in `~/.openmax/providers.json` (hot-reloaded per turn; `/model` opens local catalog with zero network calls; `openmax --check` warns on unknown keys):

```json
{
  "providers": {
    "ollama": {
      "base_url": "http://127.0.0.1:11434/v1",
      "models": [{ "id": "qwen2.5-coder:7b", "name": "Qwen Coder 7B", "context_tokens": 32768 }]
    },
    "anthropic": {
      "base_url": "https://api.anthropic.com/v1",
      "wire_api": "anthropic",
      "api_key_env": "ANTHROPIC_API_KEY",
      "compat": { "omit_temperature": true },
      "models": [{ "id": "claude-sonnet-4-6", "context_tokens": 200000, "image_input": true }]
    }
  }
}
```

| Provider field | Meaning |
| --- | --- |
| `base_url` (required) | API root (plain HTTP with credentials or credential headers `auth`/`key`/`token`/`secret`/`password`/`credential`/`cookie` refused off loopback) |
| `wire_api` | `chat_completions` (default), `responses` (`store: false`, local history), `anthropic` (native `/v1/messages`, `x-api-key`, default `anthropic-version: 2023-06-01`) |
| `api_key`, `api_key_env` | Literal key, or env var name / list of names (first non-empty wins; inherits `settings.api_key` only on identical scheme/host/port) |
| `chatgpt_account` | Local label from `openmax --chatgpt login` (requires `wire_api: "responses"`, `base_url: "https://api.openai.com/v1"`, no keys/headers) |
| `headers` | Extra HTTP headers map |
| `idle_timeout_secs` | Per-attempt silence timeout (default `600` s; `0` rejected by `--check`) |
| `compat` | `use_max_completion_tokens` (`false`), `send_stream_options` (`true`), `omit_temperature` (`false`), `prefer_reasoning_details` (`false`, auto on OpenRouter), `reports_cuts` (`false`, Responses/Anthropic proxies that report every cut), `parse_text_tool_calls` (`false`, opt-in XML/JSON `<tool_call>` fallback for local servers without native tool parsing) |
| `models[]` | `id`, optional `name`, `context_tokens`, `max_tokens`, `compaction_tokens`, `image_input`, `prices` (`{input, cached_input, output, cache_write?, long_above?, long_multiplier?}` per 1M tokens) |

- **Prompt caching:**
  - `responses`: sends session-stable `prompt_cache_key` (inherited by `/fork`/`/rewind`); sends tools via `additional_tools` on `api.openai.com`/ChatGPT/loopback (except `grok-*`) and top-level `tools` on third-party Responses servers.
  - `chat_completions`: sends routing headers `x-grok-conv-id` (`api.x.ai` / `grok-*`) and `modal-routing-affinity-key` (`deepseek-ai/deepseek-*`) unless overridden in `headers`; adds two `cache_control` markers on `openrouter.ai` Anthropic/Gemini routes.
  - `anthropic`: adds two `cache_control` markers (system prompt + newest block, plus a third on the active `[epoch milestone ...]` after an epoch fold); replays signed thinking blocks only to matching endpoint/model/credentials with unchanged prior context.
  - Capability notes are stored inline in history (never hoisted into a new system message) so all protocols keep role alternation and cache hits.

## Connecting and disconnecting providers

Run `openmax --login [chatgpt|openai|anthropic|custom|<name>]` or `/login` in TUI (requires a human terminal; never grants trust or runs project hooks). In the TUI the wizard is a panel of the app: answers stay listed above the current question, a refused answer comes back to be corrected, a failed check asks again without losing the others, Esc goes back one question and Ctrl+C closes the wizard with nothing saved (a save or sign-out already under way finishes first). A new connection gives its URL first and is offered a name from it; `localhost:11434/v1` needs no scheme typed, and a URL given without its `/v1` is found there. API keys enter via a masked field (offers copying `OPENAI_API_KEY`/`ANTHROPIC_API_KEY` into private storage, and keeping the saved key of a connection given again; never paste keys as slash args). Setup fetches the model catalog (plain HTTP allowed on loopback, optional key), writes `providers.json` atomically (`0600`), and preserves existing `compat`/`wire_api` on reconnect. In the TUI the model chosen in the wizard becomes the one in use; `openmax --login` selects it as default only if no endpoint was configured yet. `/logout` of the provider in use clears the selection, and a prompt entered with no model connected opens the wizard and goes out once one is. New Anthropic presets use `wire_api: "anthropic"` and `omit_temperature: true`.

Run `openmax --logout [name]` or `/logout`: revokes/clears ChatGPT tokens or removes an API-key provider from `providers.json` (does not revoke API keys at issuer; a still-selected removed provider fails closed).

## ChatGPT sign-in

Standalone commands (`--account <label>` defaults to `main`):

```sh
openmax --chatgpt login
openmax --chatgpt status
openmax --chatgpt models
openmax --chatgpt logout
```

- Opens browser OAuth consent (`127.0.0.1` callback, 5-min wait), fetches account catalog into `providers.json` as `chatgpt-<label>` (`wire_api: "responses"`, `base_url: "https://api.openai.com/v1"`), and stores tokens in `~/.openmax/chatgpt.json` (`0600`, atomic locked refresh). Does not overwrite `settings.json`; pick a model via `/model` or `--provider chatgpt-main --model <id>`.
- Supply `context_tokens` in catalog or `--context-tokens` if omitted by service (preserved across `--chatgpt models` refresh). Never inherits `OPENMAX_API_KEY` or falls back to API billing. Omits `temperature` and server `max_tokens` (local reserve only). Revoke directly at [ChatGPT Settings](https://chatgpt.com/settings/usage).

## Project trust

Exact canonical root must be trusted in `~/.openmax/trust.json` before any turn runs (covers its subtree, never sibling prefix matches). Human-gated: refused under `OPENMAX_SESSION`, and `--trust-project` requires a TTY on stdin (or `OPENMAX_HUMAN_ATTEST=1` outside an agent session; stripped from all spawned children):

```sh
openmax --trust-project -p "summarize this repo"   # from a terminal
OPENMAX_HUMAN_ATTEST=1 openmax --trust-project -p "summarize this repo"
OPENMAX_HUMAN_ATTEST=1 openmax --trust-project   # the grant alone
```

Frontends (`openmax --stdio`) have a piped stdin and exit 3 on `--trust-project`: trust once from a terminal, then launch plain `openmax --stdio`. Without `-p`/`--stdio`/`--subagent` and non-TTY stdout, `--trust-project` alone exits 0 after saving trust (exits 1 if combined with `--continue` or settings flags).

## Hardened profile

- Use `ask` (`a` at the trust question or `/permissions ask`) for confirmation on mutating calls, `deny` rules in `.openmax/permissions.toml` to block patterns, or `readonly` to disable all writes.
- External tools receive only `PATH`/`HOME`/`LANG`/`TERM` + manifest `env`.
- Trust grants and saved mode changes refuse `OPENMAX_SESSION`, blocking accidental self-escalation. This is **not an OS sandbox**: an agent with unrestricted `bash` runs with your host user's authority. Use containers/VMs for isolation, and use TUI or `--stdio` when human `ask` approvals are needed.
