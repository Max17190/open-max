# Native execution and privacy

## File tools & atomic writes

Built-in file tools (`list_dir`, `read_file`, `write_file`, `edit_file`, `glob`, `grep`) are confined to the project root.

- **Atomic replace (`write_file`, `edit_file`):** writes a `0600` temp file beside the target, copies permissions (less setuid/setgid), owner, group, and Linux ACLs (not default directory ACLs, xattrs, or file flags), then renames into place. Requires free space for the new file alongside the old one; creates a new inode (watch/bind-mount directories, not single files).
- **In-place fallback** (restores previous bytes on write error; refuses unreadable files; leaves temp file beside target in append-only dirs): used when the target has >1 hard link, cannot preserve owner/group/ACL (including macOS files with ACLs or inheritable dir ACLs), its directory denies file creation or rename (single-file bind mount), or the temp path exceeds OS limits.
- **`edit_file`:** supports `old_string`/`new_string`, `replace_all`, multi-replacement `edits[]`, multi-file atomic `files[]`, and optional post-edit `verify` command. All replacements match against the pre-call file, must not overlap, and apply atomically (no-op edits are skipped and noted; an all-no-op call fails). Output reports file path and +/- line counts without resending file contents.

## Native child processes & environment

`bash`, external TOML tools, and hooks run as native host processes with **no project-root confinement**, **no controlling terminal** (interactive password/host-key prompts fail immediately), and the host's filesystem and network access.

| Surface | Inherited environment | Injected defaults (only when unset; explicit/empty values kept) |
| --- | --- | --- |
| `bash`, hooks | Full host env + `OPENMAX_SESSION=1`, `OPENMAX_BIN`, `OPENMAX_RUN` (TUI); `OPENMAX_HUMAN_ATTEST` stripped | `GIT_TERMINAL_PROMPT=0`, `EMAIL=openmax@localhost`, `CARGO_CACHE_AUTO_CLEAN_FREQUENCY=never`, `PYTHONUNBUFFERED=1`, `DEBIAN_FRONTEND=noninteractive` |
| External tools | Scrubbed baseline (`PATH`, `HOME`, `LANG`, `TERM`) + manifest `env` allowlist + `OPENMAX_SESSION=1`, `OPENMAX_BIN` (`OPENMAX_HUMAN_ATTEST` stripped) | Same defaults above (not inherited from host unless listed in manifest `env`) |

- **`bash` invocation:** runs `bash -c` (`/bin/sh -c` fallback) with fixed script `eval "unset OPENMAX_COMMAND; $OPENMAX_COMMAND"` and command text in `OPENMAX_COMMAND` (reserved by harness). This keeps command text out of `argv` (`pkill -f`/`pgrep -f` never match the wrapper shell) and child environments (even under `SHELLOPTS=allexport`, though `BASH_ENV` runs before `unset`). `$0` is the shell path with no positional params.
  - `eval` quirks: `set -x` prefixes `++`; `$_` starts as `OPENMAX_COMMAND`; `BASH_EXECUTION_STRING` holds the fixed script; syntax errors cite `eval:` (macOS bash 3.2 exits 1 instead of 2); signal death reports `128+sig` instead of exec'ing the last command.
- **Process groups & sessions:** every `bash` and external tool call leads its own session and process group; leftover background processes in that group (and other groups in the same session on Linux, e.g. GNU `timeout`) are terminated on return. Processes calling `setsid` (or changing group on macOS) survive; use a named `tmux` session for intentional daemons. First cleanup in a session includes the tmux hint; later ones emit one line.

## What a session leaves running

On TUI exit (`/quit` or signal) and in `/status`, Open Max scans for surviving processes carrying the session's unique `OPENMAX_RUN` env value (inherited by `bash`, hooks, and sub-agents), reporting PID, command name, listening TCP ports (`/proc/<pid>/net/tcp{,6}` on Linux; `proc_pidfdinfo` on macOS), and one `kill` command (without killing them).

Not listed: processes with cleared/replaced env (e.g. pre-existing `tmux` server), external tools without `OPENMAX_RUN` in manifest `env`, other users' processes, macOS system binaries (`/bin`, `/usr/bin`), and `-p`/`--stdio` runs.

## Signals and cancellation

Tools run in their own session, so terminal `Ctrl+C`/`Ctrl+\` hits `openmax` only.

- **Signals (`SIGINT`, `SIGTERM`, `SIGHUP`, `SIGQUIT`, `SIGUSR1`, `SIGUSR2`):**
  - `-p` / `--stdio`: cancels the running turn, stops tool groups (`SIGTERM` -> `SIGKILL`), waits up to **3 s** for turn settle + empty-session cleanup (plus up to **100 ms** empty check and **250 ms** for in-flight spawns; kills lingering `turn_end` hooks), then exits `128 + sig` (no core dump on `SIGQUIT`). A **second signal** exits immediately and kills tools outright. Ignored signals (`nohup`) stay ignored.
  - TUI: ends like `/quit` and exits `128 + sig` (immediate before loop start).
  - Full stdout pipe blocks acting on the first signal until drained or a second signal arrives.
- **Closed stdout (`-p`):** broken pipe/socket or HUP cancels the turn, prints `openmax: stdout was closed; stopping the work left`, saves the session for `--continue`, stops remaining work (including `--second-look`), and exits **141** (unless all output was already written). Regular files and `/dev/null` are never stopped.

## Watcher and cleanup

To reap tool process groups after `SIGKILL` or an unhandled crash (sub-agent `git` commands are not tools and are excluded):

- On macOS/Linux, writing the first [process record](#process-records) spawns `openmax --lifeline <abs-record> <start>` (`/proc/self/exe` on Linux; executable path on macOS) in its own session, empty env, cwd `/`, stdio `/dev/null`, reading a close-on-exec pipe held open solely by the parent. (Relative `HOME` resolves against cwd; empty `HOME` exits 2 — see [Configuration](configuration.md).)
- On parent exit, EOF wakes the watcher. It waits up to 250 ms for parent exit, sends `SIGTERM` to each recorded group of any exited run, then SIGKILL if it is still there 50 ms later (using a QoS-immune `kevent` critical timer on macOS), removes stale records/dir, and exits.
- If the watcher itself dies or fails to start (e.g. deleted binary before first tool on macOS), the next `openmax` launch (`TUI`, `-p`, `--stdio`, `--subagent`, or `--check` except `--check --stdio`) performs the same cleanup before starting anything.
- **Thesis gates (`crates/tui/tests/thesis.rs`):** `zero_orphans_after_kill_9` asserts that a SIGTERM-ignoring shell + child + grandchild and the watcher are gone within 100 ms of the signal, and none of the three before the 50 ms grace (plus `_with_relative_home` and Linux `_once_its_binary_is_replaced`); `a_runs_watcher_ends_with_the_run` holds the watcher on a normal exit, which it outlives by less than 50 ms in a release build.

## Process records

- Stored in `~/.openmax/run/<pid>.groups` (macOS/Linux): records group leader PID + start time on spawn/exit (plus Linux boot ID to ignore pre-boot records); compacts at 4 KiB when idle; deleted on clean exit.
- Only signals groups whose owner PID is gone/reused and whose leader still matches its recorded start time (never signals the launching process's own group).
- Writes and watcher spawn run on a dedicated thread so a stalled filesystem never blocks tool execution or exit (100 ms flush wait on exit).
- **Limits:** processes killed in the brief window before record write, processes that change group/session, read-only/full home dirs, and shared `$HOME` across distinct Linux PID namespaces (use separate `HOME` dirs per container).

## Permissions and privacy

Permissions, approvals, and `mutating` metadata govern dispatch, **not OS isolation**.

- **Zero telemetry.** Network destinations initiated by the harness itself: (1) configured model endpoint, (2) OpenAI auth for an explicit ChatGPT account, (3) optional once-daily `api.github.com` release check in interactive installed sessions (`OPENMAX_NO_UPDATE_CHECK=1` disables it; see [Updating](install.md#updating)).
- All local state lives in `~/.openmax/` and your project directory. Run `/status` for configured destinations and runtime diagnostics (child processes may open arbitrary network connections).
