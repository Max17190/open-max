# stdio protocol (`openmax-stdio/14`)

Normative reference for `openmax --stdio` (line-delimited JSON in both directions). Validate streams with `openmax --check --stdio`; print the binary's contract with `openmax --spec stdio`.

## Handshake

First stdout line:

```json
{"type":"hello","proto":"openmax-stdio/14","protocol_version":14,"session_id":"...","version":"0.2.0","project":"/abs/path","continued":false}
```

Compare `protocol_version` (integer) directly; any wire change bumps both `protocol_version` and `proto`. With `--continue` or `--session <id>`, `continued` is `true` and the next line is:

```json
{"type":"transcript","session_id":"...","messages":[{"role":"user","content":"..."}],"truncated":false}
```

`messages` carries user/assistant text only (4,096 chars/message max, 262,144 chars total; `truncated` flags cuts). No synthetic live events are replayed. Unreadable/locked continued sessions exit nonzero before `hello`; empty/missing `HOME` exits 2 ([Configuration](configuration.md)). Session ownership holds while waiting between turns.

## Commands (stdin)

One JSON object per line. Unknown `cmd` emits `{"type":"protocol_error","message":"..."}`; extra fields ignored; blank lines skipped; EOF acts as `quit`. Lines > 8 MiB or invalid UTF-8 emit `protocol_error` and resync at the next newline.

| `cmd` | Fields | Behavior |
| --- | --- | --- |
| `user` | `text` | Start a turn when idle; steer the active turn when in flight (see Steering). |
| `approve` | `approval_id`, `approved` (bool) | Answer a pending `approval_request`. Unknown/settled id -> `protocol_error`. |
| `approval_mode` | `mode` (`auto`\|`ask`\|`readonly`) | Persist project mode in `trust.json` (blocked for agent-spawned clients). Replies `{"type":"approval_mode","mode":"..."}` or `protocol_error`. |
| `reload` | — | Re-freeze tools/skills/prompt into a new prompt prefix; replies `refrozen` (`protocol_error` mid-turn). |
| `fork` | — | Branch at session end into a new session and switch to it (`protocol_error` mid-turn or empty). |
| `rewind` | `turn` (1-based int) | Branch at end of completed turn `turn` and switch to it (`protocol_error` mid-turn or invalid turn). |
| `cancel` | — | Cancel the running turn. |
| `quit` | — | Drain in-flight turn (declining pending/later approvals), then exit. |

**`fork` / `rewind`:** never modify the original session or revert files on disk. The branch copies messages `[0..message_index)`, frozen prompt/tools/skills, and compaction records (sharing the original's archive file), releases the original lock, and emits:

```json
{"type":"forked","session_id":"...","parent_id":"...","message_index":3}
```

Later lines use the new `session_id`. Turn `n` ends where the `n`th kept user turn emitted `done` (harness-injected user messages stay inside that turn; refused prompts do not count; compacted turns end together after their summary; legacy sessions without recorded turn ends fall back to user-message runs until the next saved turn).

## Events (stdout)

Every event carries flattened `session_id`, `type`, and its fields (matching `openmax -p --json` byte-for-byte). Only `protocol_error` and `approval_mode` omit `session_id` (`hello`, `transcript`, `forked` include it). Parse by field name, not key order.

```json
{"session_id":"s1","type":"tool_start","call_id":"c1","name":"read_file","args":{"path":"a.rs"}}
```

| `type` | Fields & semantics |
| --- | --- |
| `token` | `text` — assistant text delta |
| `thinking` | `text` — reasoning delta |
| `message_done` | `text` — completed assistant reply (voided on retry; carries partial text on `truncated`) |
| `budget` | `used_tokens` (estimated transcript + frozen tool schemas, scaled by server usage/length refusals), `context_tokens` |
| `usage` | `prompt_tokens`, `completion_tokens` (provider-billed output incl. reasoning), `cached_tokens` (or `null`) |
| `tool_start` | `call_id`, `name`, `args` (object) |
| `tool_end` | `call_id`, `ok` (bool), `output`, `duration_ms` (wall time since `tool_start`, incl. approval wait; or `null`) |
| `tool_progress` | `call_id`, `line`, `lines` — running `bash` last redacted non-blank line + count (<= 4/s + stream close; lines > 8 KiB/split counted only; display-only, not in transcript/event log) |
| `harness_note` | `call_id` (empty for pre-prompt notes), `text` — refreeze receipt, policy/providers/settings/approval notice, duplicate-call note, or continuation/text-tool-call note |
| `retry` | `attempt`, `max_attempts`, `reason` — emitted before backoff wait (+ up to 25% jitter, honoring `Retry-After` <= 60 s). Budget: 8 attempts (20 after non-quota 429; 3 consecutive connect/timeout failures abort early). Streams cut/failing with retryable faults after text began retry <= 2x in a row, voiding prior `token`/`thinking`. |
| `diff` | `call_id`, `path`, `diff`, `added`, `removed` |
| `approval_request` | `approval_id`, `name`, `summary`, `detail`, `reason` (`"gate"`), `source_path` (`""`), `source_sha` (`""`), optional `env` (omitted when empty; forwarded env var names — **render on its own unclipped line**, never folded into `detail`) |
| `approval_settled` | `approval_id`, `outcome` (`approved`\|`declined`\|`timed_out`\|`cancelled`) |
| `refrozen` | `tools`, `skills`, `changes` (per-file added/modified/removed receipt) |
| `schemas_over_budget` | `schema_tokens`, `budget_tokens` — advisory (<= 1/session) when frozen tool schemas crowd compaction budget |
| `compaction_skipped` | `reason` — summary notes unavailable (deferrable cut skipped; urgent/`/compact` proceeds with digest) |
| `compacted` | `tokens_before`, `tokens_after`, `compacted_messages` (0 = already under target) |
| `hook_failed` | `hook`, `event`, `detail` — observe/load error, unstartable `user_prompt_submit` or blocking `turn_end` in `auto`, or fail-closed hook file |
| `turn_refused` | `hook`, `reason` (persisted as user message before emit — render it), `continuation`, `continuations_left` |
| `turn_verified` | `hooks` — ordered stems of passing blocking `turn_end` gates before `done` (absent if no blocking gate ran, `unverified`, or non-model end) |
| `steer_accepted` | `text` — expanded steer accepted at iteration boundary before next request (when persistence succeeds it survives cancel/budget/compaction error for next turn; a failed save emits `error` first, so `steer_accepted` alone does not prove the text reached disk) |
| `steer_blocked` | `text`, `reason` — steer rejected by `user_prompt_submit` gate (enters nothing) |
| `done` | `stop_reason` |
| `error` | `message` |

- **Approvals:** only `ask` emits `approval_request` (`auto` runs valid calls/extensions without prompts; `readonly` refuses mutating/gated calls; deny rules/validation always apply). Pending requests still require `approve`/`cancel` after a mode change.
- **Steering:** mid-turn `user` expands `/name args` templates, passes `user_prompt_submit`, and queues (<= 8 MiB waiting total) for the next iteration boundary without its own `done`. Match `steer_accepted`/`steer_blocked` by expanded `text` (blocked emits immediately; accepted emits after save). Unprocessed steers when a turn ends get no answer and may be resent after `done`. Empty text, > 8 MiB waiting, or arrivals while settling emit `protocol_error`.

## Turn guarantees, stop reasons, and exit codes

Every idle `user` command terminates with exactly one `done` (the only guaranteed terminator), emitted after state/cancel release so the next turn can start immediately. Empty text or untrusted project emits `protocol_error` then `done` (`refused`). Dropped/unreadable streams past retries emit partial `message_done`, `error`, `done` (`truncated`, no tool calls dispatched).

| `stop_reason` | Meaning |
| --- | --- |
| provider `finish_reason` | Normal end (`stop`, `tool_calls`, `length`, `refusal`, or provider-specific e.g. `content_filter`) |
| `truncated` | Stream ended without completion signal, unreadable frame past retries, idle silence after text, or client limit exceeded |
| `empty` | Empty reply (no text/calls) repeated after retry (`error` precedes it) |
| `max_iterations` | Reached tool-call round cap |
| `budget_exhausted` | `max_agent_tokens` refused next request at admission |
| `unverified` | Blocking `turn_end` gate exceeded cap (8 or `max_refusals`), unsaved refusal, unstartable gate in `auto`, or fail-closed hook file |
| `blocked` | `user_prompt_submit` hook rejected prompt |
| `cancelled` | `cancel`, signal, or shutdown |
| `error` | Turn/stream failure (`error` precedes it) |
| `refused` | Command rejected before starting a turn (`protocol_error` precedes it) |

- **Process exit codes:** `0` normal (including `length`, `max_iterations`, `budget_exhausted`, `unverified` — client checks `done.stop_reason`; see [Print mode](usage.md#print-mode) for `-p`), `1` any turn ended `error` or session failed to open, `2` usage/config/resume error, `3` untrusted project or refused trust grant, `128 + sig` on `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGQUIT`/`SIGUSR1`/`SIGUSR2` (cancels turn, declines approvals, bounded to 3 s + 100 ms empty check + 250 ms spawn wait; [Signals and cancellation](execution.md#signals-and-cancellation)).

## Version history

| Ver | Change |
| --- | --- |
| 14 | `tool_progress` event |
| 13 | Mid-turn `compacted` + `compaction_skipped` before digest fallback |
| 12 | `tool_end.duration_ms` |
| 11 | `compaction_skipped` event |
| 10 | `retry` after `token` lines (<= 2x resend on mid-reply drop/fault) |
| 9 | `turn_verified` event |
| 8 | Mid-turn `user` steering; `steer_accepted` and `steer_blocked` |
| 7 | `fork`, `rewind`, and `forked` |
| 6 | `retry` event |
| 5 | `harness_note` event |
| 4 | `turn_refused` event |
| 3 | `approval_request.source_path` and `source_sha` |
| 2 | `refrozen.changes` receipt |
| 1 | Initial versioned contract |
