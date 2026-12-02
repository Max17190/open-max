# Usage

## Run it

```sh
cd ~/code/my-app
openmax
```

If you have not connected a model, start with [getting started](getting-started.md).
On first setup, API login saves the model you choose as the default. After
browser sign-in, choose a model with `/model`. You can use `/model` to change
your selection later. For scripts and CI, see [unattended runs](unattended.md).

On the first interactive run, inspect the project and answer the trust
prompt: `y` trusts it in `auto` mode, `a` in `ask`, and `r` in `readonly`.
Change the mode later with `/permissions`, or `openmax --permissions <mode>`
from a shell. See [configuration](configuration.md#project-trust) for
headless and stdio trust.

## Keys

| Input | Action |
| --- | --- |
| **Enter** | Send; while a turn runs, steer it: the message joins the turn as a user message before its next request, which carries it, or the next turn's first request when the turn ends first (during a compaction it queues for after); one a `user_prompt_submit` hook blocks comes back to the composer |
| **/** | Slash commands · **Tab** or **Enter** completes |
| **@** | Mention a project file |
| Mouse drag | Select transcript or prompt text |
| Double / triple click | Select the word under the pointer · the whole logical line |
| **Ctrl+C**, or **y** in the conversation | Copy selected text (in the prompt **y** types itself; without a selection, **Ctrl+C** clears an idle prompt or cancels a running turn) |
| Click in the prompt | Put the cursor there in a wrapped draft |
| Wheel | Scroll the conversation · over the prompt, a long draft |
| **Shift+Tab** | Request the next reasoning effort level up, for this session only: from the model's default the first press requests `high`, and after the highest level it returns to default. Nothing is saved, and switching sessions restores the previous setting. `/effort` saves a level unless the endpoint is a temporary launch override. Inside the model picker or a completion list, select the previous row |
| **Esc** | Clear selection · close menu · cancel turn · return to composer |
| **Ctrl+R** | Search this project's prompt history (each project keeps its own) |
| Approval card | **y** allows the call once; **n** or **Esc** denies it; **a** asks to confirm auto for the project, then **y** saves auto and allows the call, and **Esc** goes back to the choices. A letter answers the card only once the card has been on screen for 300 ms and no other letter came in the 300 ms before it, and a key the terminal repeats while it is held never answers; every other letter goes to the prompt, as do **Backspace**, **Delete**, **←**, **→**, **Home** and **End**, so text typed ahead of the card answers nothing and is kept as corrected. A click on a choice answers once the card has been on screen for 300 ms and no other click came in the 400 ms before it, so a double click on **Auto for project** only asks |
| Paste | Lands in the prompt, line breaks kept whether they are LF, CRLF or a lone CR. A paste while an approval card or a picker is open answers nothing and is still in the prompt after it closes |
| In `/resume` | Typing filters the sessions by title and **Backspace** edits the filter; **↑**/**↓** move, **Enter** resumes. **Ctrl+D** or **Delete** asks to delete the selected session by name: **Enter** deletes it, **Esc** keeps it. Each row shows the session's turns where its index records them, and its age |
| **Ctrl+C** | Clear the current prompt when idle; press again to quit. Typing another key or pasting resets the quit confirmation |

While a shell command runs, a dim row under its block shows how many lines
it has printed and its last line, so a build that is still printing reads
differently from one that has stopped.

When a model request has streamed no reply text or thinking for 15 seconds,
counted from the request or its latest retry, the spinner line says for how
long, so a stalled reply reads differently from a slow one; **Esc** cancels
the turn. A reply that streams only a tool call's arguments shows no text
while it does.

## Slash commands

| Slash command | Action |
| --- | --- |
| `/help` | Keybindings and commands |
| `/model` | Search configured providers and select a model |
| `/model <id>` | Set an exact model id on the active endpoint; on a provider, only one with a context window: `/login <provider>` saves one for a model the server lists, and `context_tokens` in `providers.json` sets one for any |
| `/effort [level]` | Pick reasoning effort with arrow keys and Enter, or request an exact level for the next turn. `default` omits the setting; `none` is explicit. Model support varies |
| `/copy` | Copy the latest assistant response |
| `/provider [name]` | Pick a provider/model pair, or switch to a named provider |
| `/login [provider]` | Connect a provider through browser sign-in or hidden API-key entry |
| `/logout [provider]` | Disconnect a provider |
| `/permissions [auto\|ask\|readonly]` | Pick or save this project's permission mode. New trust grants default to `auto`; explicit `ask` and `readonly` choices are preserved |
| `/approvals auto\|ask\|readonly` | Alias for `/permissions` |
| `/new` · `/resume` | Fresh session (`/clear` does the same) · pick an earlier one, typing to filter by title |
| `/fork` · `/rewind [n]` | Branch this session into a new one at its end · at the end of turn `n`, and switch to the branch; `/rewind` alone lists the turns with their numbers. The original is not changed; `/resume` lists the branch as a fork of it. Files are not changed either: edits made after the cut stay on disk |
| `/reload` | Force a re-freeze now and rebuild the system prompt and the tools array, so the changes the note carried and an `AGENTS.md` edit move into them (the prompt cache re-prefills once). Extension changes re-freeze automatically and leave the prompt and the tools array as they are |
| `/tools` · `/skills` · `/context` | Session tools, skills, token budget. Your own tools show the calls and failures this project recorded, your skills how often their body was read |
| `/memory` | This project's memories under `.openmax/memory/`, which the agent writes: each one's description, how many reads and writes the file tools logged, how long since the last, and whether a new session's index carries it or it has faded (still on disk; `openmax --recall` searches it) |
| `/compact` | Compact the context now instead of waiting for the budget to force it |
| `/diff` · `/diff all` | The files this session's `write_file` and `edit_file` calls changed, each with its lines added and removed · their combined diff, in the order the tools made them. It reads the diffs the transcript holds, so it covers the file tools only: what a shell command changed is not in it, and `git diff` shows that. Counts a tool gave as an upper bound, for a change too large to compare in time, are marked so, and a file written with no line changed is named apart from the list. An edit replayed from a resumed session keeps its counts but not its diff, and edits from before a compaction of a resumed session are not listed, which `/diff` says. A prompt template named `diff` runs instead |
| `/gate <check>` · `/gate` · `/gate off` | Hold the end of every turn in this project to a check: it writes the two files of [examples/done-gate](../examples/done-gate/README.md) into `.openmax/hooks/`, with `<check>` run by `sh -c` in the project root. While the check fails, the end is refused and its output goes back to the model (keeping the complete message within 495 bytes so both the first error and final summary fit inside the 500-character hook limit, splitting long output into head + `\n...\n` + tail), up to 3 times in a turn, then the turn ends `unverified`. In `auto` the gate runs from the next turn. In `ask` and `readonly` a hook runs only once a person approves its exact content: typing `/gate` at the terminal approves it as `openmax --approve` does, and where that command would refuse (a session an agent started) the gate is written inert and the note names the command to run. `/gate` alone shows the check, the state `openmax --check` reports for its file and how it judged this session's latest end · `/gate off` removes the two files. It changes nothing while a turn runs (one a `/new` or `/resume` left winding down included), holds a prompt sent while its change is being written until the change is on disk, never replaces or removes a hook file it did not write or one edited since, and outside `auto` leaves an approved gate in place until `openmax --forget` retires its approval, since deleting an approved gate makes every tool call fail closed. A prompt template named `gate` runs instead |
| `/export [path]` | Write the transcript as markdown (default `openmax-<session>.md` in the project) |
| `/<template> [args]` | Run a prompt template from `.agents/prompts/` |
| `/status` | Endpoint, cache, token totals, performance, privacy, and network details, and the processes commands left running |
| `/usage` · `/cost` | What this session has spent in tokens: tokens in, of which cached, and tokens out, summed from the usage the provider reported for each request. They are read from the usage record the session keeps, one line for each request whose reply reported usage, so a resumed session shows everything it spent, each request once, and `/new` starts them again. If the record could not take a request's line (a full disk, say), a note under the totals says how many requests that arrived in this sitting they leave out. A provider that reports no usage shows "not reported", not zero. Tokens only: `/usage` prints token counts rather than monetary totals (compaction uses built-in default price ratios unless a model entry overrides `prices`) |
| `/update` | Update to the latest release, then resume this session in it |
| `/quit` · `/exit` | Exit. The session runs on the alternate screen, so once it has saved a session it prints on the shell the last answer as plain text (up to 20 rows of the terminal, then how many lines it left out; `/export` in the resumed session writes them all), how many files the edit and write tools changed with their lines added and removed, as `/diff` counts them, then any processes the session's commands left running, and last the command that resumes the session. A session that saved nothing prints none of these |

Turn `n` of `/rewind` is the `n`th prompt you sent that ran and stayed in
the transcript, cut where it finished: a completion gate's refusal and
other notes the harness writes during a turn stay in that turn. The full
counting rule, including compaction and sessions saved by an earlier
version, is in [the stdio protocol](stdio-protocol.md), whose `rewind`
counts the same way.

Some common command names print a pointer instead of running an action:
`/undo` points to `/diff` and `/rewind`, `/sessions` and `/history` to
`/resume`, `/config` and `/settings` to `openmax --spec settings`, and
`/hooks` to `.openmax/hooks/` and `/gate`. A prompt template with one of
those names runs instead.

## Command line

`openmax "fix the failing test"` starts an interactive session and sends the
prompt as its first message after trust and any session resume. Use `-p` to
send a prompt without a terminal. Use `--help` and `--version`, not `help`
or `version`. To resume a session, use `--continue` for the latest or
`--session <id>` for a specific one, rather than `--resume` or `-r`.

```sh
openmax --base-url http://127.0.0.1:11434/v1 --model qwen2.5-coder:7b --context-tokens 32768
openmax --continue                    # resume latest session here
openmax -c
openmax --session <id> -p "carry on"   # continue that session of this directory
openmax --provider ollama --model qwen2.5-coder:7b
openmax -p "summarize the top level layout of this repo"
openmax -p --json "list public modules in crates/core"
openmax --effort high -p "fix the failing test"         # request a reasoning effort level
openmax -p --second-look "fix the failing test"         # verify result in a clean session (auto mode)
openmax -p --second-look --check-effort medium --no-recovery "fix the failing test"   # set checker effort; disable Attempt 2 recovery
openmax --subagent "fix the flaky test" --worktree   # one task in a new worktree
openmax --subagent "summarize failures" --readonly   # read-only sub-agent in place (no git required)
openmax --check                       # validate extension files and the session index
openmax --spec hooks                  # print an extension surface's contract
openmax --recall "deploy port"        # search past sessions and memories
openmax --replay <id>.events.jsonl --json   # a session's events, offline
openmax --stdio                       # full session over JSONL pipes
openmax --permissions auto            # save this project's approval mode
openmax --mcp-list -- <server>        # list an MCP server's tools
openmax --login                     # choose a provider and connect it
openmax --login anthropic           # hidden API-key entry and model selection
openmax --logout                    # choose a connection to disconnect
openmax --chatgpt login              # browser sign-in and account model catalog
openmax --chatgpt status             # account labels, without credential values
openmax --chatgpt models --account work   # refresh one account's model catalog
openmax --chatgpt logout             # revoke and clear this account's tokens
openmax --update                     # update to the latest release
```

Use `/login` and `/logout` inside a session for the same setup flow. Open Max
returns to the conversation when setup finishes or you cancel. `/provider`
and `/model` open the searchable provider/model picker. If no provider or
endpoint is selected, API login saves and activates the model you choose.
Otherwise, choose a model in the picker to switch. See
[provider connections](configuration.md#connecting-and-disconnecting-providers).

ChatGPT account setup is a separate operation and cannot be combined with
session or trust flags. `--account` defaults to `main`. See
[ChatGPT sign-in](configuration.md#chatgpt-sign-in) for selecting its provider,
context-window configuration, and billing behavior.

`--effort high` requests a reasoning effort level at launch. **Shift+Tab**
steps up through the levels the active endpoint and model take, for the
running session only. Choose `default`,
`none`, `minimal`, `low`, `medium`, `high`, `xhigh`, or `max`. Levels depend on
model support; a level the route is known to refuse (for example `max` on
xAI's grok-4.x) is refused before any request, and provider errors are preserved. The setting follows the same
initial-configuration and run-only override rules as the endpoint flags below.

`--base-url`, `--model`, `--api-key` (a literal or `'$ENV_VAR'`) and
`--context-tokens` set the settings key of the same name. Each one is written
to `~/.openmax/settings.json` when the file leaves its key unset and the run
uses the endpoint the file selects, so the first run configures the install,
and the run prints the keys it wrote. A key the
file already sets is overridden for that run only, an in-session `/model` or
`/provider` save keeps the file's value for it until the session changes that
key or switches provider, and the run prints the keys it overrode; a flag
equal to the file's value does nothing. A `--base-url` for another server than
the file's is not sent the file's `api_key`. With
`--trust-project` and `-p`, the first run is one command that grants trust,
writes the endpoint and answers a first task. The full rule, `--provider`
included, is in [configuration](configuration.md#settings-from-the-command-line).

`--max-agent-tokens <n>` and `--max-agent-iterations <n>` bound each turn of
one `-p`, `--stdio` or `--subagent` run as the settings keys
`max_agent_tokens` and `max_agent_iterations` do, so a script or CI job can
bound the run it starts without editing settings.json. They are never written
to settings.json, even where it leaves the key unset, and an in-session save
keeps the file's value. A turn that reaches one ends as it does at the
setting, with `done` carrying `budget_exhausted` or `max_iterations`: a print
or `--subagent` run then exits 4 and in text mode its stop line names the
flag, while a `--stdio` run exits as [stdio](stdio-protocol.md) says, so its
client reads the `stop_reason`. A value that is not a positive whole number
is a usage error (exit 2), and so is either flag on an interactive session.
There is no ceiling in money: Open Max caps turns in tokens (compaction uses
built-in default price ratios unless a model entry sets `prices`, while `/usage`
and CLI budgets count tokens only).

`--session <id>` continues that session instead of the latest one, in a
session or with `-p` or `--stdio`, and implies `--continue`; it is a separate option because
`--continue` takes no value, so a word after it stays prompt text. The id is
the `session_id` every event line carries. An id that no session of this
directory has, one of another project's sessions, and one whose transcript is
missing or does not load are each refused with exit 2 and a line that says
which; a session at a terminal says which and starts fresh instead. Trust,
approvals and permissions are those of `--continue`.

### Print mode

A print prompt that starts with `-` parses as options, not text. Put it
last, after `--`, which ends the options: `openmax -p -- '- list the files'`.
Other unknown options after `-p` are refused with that advice. Every word after
`--` is prompt text, a later `-p` included, so in a multi-turn run only the
last turn can start with `-`:
`openmax -p "list crates" -p -- "- summarize the first one"`.

Print mode reads up to 8 MiB of UTF-8 from a pipe, socket or redirected file,
even when you pass a prompt: `cat notes.txt | openmax -p "summarize this"`.
The input follows the first prompt after a blank line, or supplies the prompt
if you give `-p` alone. Empty input adds nothing. Open Max waits for EOF
before starting the turn and prints a notice if a pipe stays open with no
input for three seconds. Use `</dev/null` to run with just the command-line
prompt. Add that redirection in a loop that reads stdin, or when the parent
process leaves stdin open without writing to it.

In print mode, text goes to stdout, and tool progress and errors to stderr. A
note the harness writes for the model (a `harness_note` event, such as the
execution policy notice) stays in the transcript and is written to neither
stream, so a parent agent reading a child run's stderr does not receive it.
With `--json`, each `AgentEvent` is one JSON line on stdout, `harness_note`
included, as is `tool_progress`, a running command's last line and line count,
which print mode without `--json` does not write. Warnings and errors also go to stderr in JSON mode.

Mutating tools honor the project's approval mode, and a print run
cannot ask, so it declines every approval request: unattended runs need
`auto`, the mode a trust grant records unless you pick another. A turn that
declined a request ends the run with exit 3, unless it failed (1) or stopped
short (4), and its last stderr line counts the requests and says how to allow
the work. To prepare a project in `ask` for print runs, select `auto` once
from a terminal in the project's directory (or `/permissions auto` in a
session):

```sh
openmax --permissions auto
```

It saves the mode every selector saves, which later sessions and print,
stdio and sub-agent runs use. With `-p`, `--stdio` or `--subagent` it then
runs under the new mode; alone it ends once the mode is saved, and beside
`--trust-project` or `--continue` it runs on as they do. Like a trust grant it
is a human act: it refuses a process an agent started, and with no terminal on
stdin it needs `OPENMAX_HUMAN_ATTEST=1`. The end line gives it with a `cd` to
the project, so it pastes into any shell.

A sub-agent held to a stricter mode saved inside the project, such as `ask`
saved for `.worktrees`, names that directory too, and its command selects
`auto` there as well as in the project when the project is in `ask`.

`--second-look`, with one `-p` in `auto`, checks a run whose turn ends with
status 0. A new session in the same project gets the prompt, the paths the run
changed, a short list of commits if git `HEAD` moved, outside-project regular
files named in the prompt or modified during the run (under `/etc`, `/var`,
`/usr/local`, `/opt`, `/root`, or `/tmp` when the prompt mentions it, up to 15
paths with sizes), their diff (cut
at 4 KB per file and 16 KB overall), the author's last non-inspect check
summary (when present, labeled unverified to avoid redundant discovery), and
the run's final message, never its reasoning or its calls. When `--check-effort`
is unset, clean verified runs (at least 3 author requests with zero reply
cuts or destructive compactions, at most 4 images up to 16 requests and 0 images
past 16 requests, no outside-project deliverables, a passing post-edit
verification command, and no caveats in the author's summary or last check
output) skip the checker session cleanly.
Otherwise, the checker runs focused checks in one bounded turn with a
risk-adaptive request budget (at most 5 requests on clean short author turns
with recorded usage of at most 16 requests, no reply cuts or compactions, and
at most 4 images; otherwise at most 8 requests, plus one 2-request flush turn
if the budget runs out before any objection is written) using a folder of its
own under the temporary directory (`openmax-check/<id>`), and appends each
concrete failure to `objections.jsonl` there. When `--check-effort` is unset
and the author runs at `high`, `xhigh`, or `max`, the checker session defaults
to `low` (falling back to `medium`) on clean short turns and `medium` otherwise
when supported by the endpoint (`--check-effort <level>` overrides it
explicitly).
The checker's own internal `done` event is suppressed from `--json` stdout so a
checker budget exhaustion (`max_iterations`) never overwrites a clean author
`stop_reason`.
With no model call, Open Max then stops every process the check started,
however it detached, and puts every file and link of the project back as the
run left it, from a copy taken when the run ended; dependency and cache
directories (such as `node_modules`, `.venv`, and `__pycache__`) are skipped
from the snapshot and diff so large repositories can still be checked, while a
project of more than 50,000 remaining files or 2 GiB is not checked. It drops
each objection whose quote is not grounded in the prompt (strict substring
matching for `reading` objections; normalized substring or token-overlap
matching for `fails`/`missing` objections), whose command is empty or longer
than 2,000 bytes (bounded multi-line commands are supported), or whose command
passes when Open Max runs it again itself (for at most 120 seconds, through the
project's permission rules and `pre_tool_use` hooks), keeps a difference of reading aside as information, and sends what is left, at
most five, with the output it just got, to the run's own session in one message
(bounded at 8 requests and 32,768 cumulative completion tokens, with a per-request cap of 16,384 at `low`/`minimal`/`none` effort, or a smaller `--max-agent-iterations` cap). After that
turn finishes, Open Max runs those commands again to verify the fixes (normalizing a hand-back iteration-cap exit `4` to `0` when all verified commands now pass); if that
turn exited 0 and any command still fails (while cumulative hand-back output stays under 32,768 tokens), it sends only the still-failing
commands and their fresh output back to the run's own session one final time
(bounded at 8 requests, with no second checker session) and runs them once more
to record the final pass/fail status. If deterministic failures still remain after that second repair turn
and a clean initial workspace snapshot was captured (enabled by default;
disable with `--no-recovery` or `OPENMAX_CHECK_NO_RECOVERY=1`), Open Max
snapshots Attempt 1, resets the workspace to the clean initial state, and runs
one fresh-context Attempt 2 with the original request and the remaining
verified failures; it then runs the exact same set of commands on Attempt 2 and
keeps Attempt 2 only if it strictly passes more commands than Attempt 1,
otherwise restoring Attempt 1's workspace and output monotonically. Every
verdict and rerun output log is kept in `~/.openmax/checks/<id>/` while the
temporary snapshot copies are removed once the check finishes; stderr has a
line for each step. A run in another mode is not checked.

A request for an agent-written tool no human has approved names its
`openmax --approve` command instead. A print run an agent started (one whose
environment carries `OPENMAX_SESSION`) declines such a tool without a request
at all, as no human could answer one: the model's tool result names the
command, and the run's exit code does not change. With `--json`, each decline is the
`approval_settled` line with `outcome` `declined` that the stream already
carries, and the exit code is the same. A run in `ask` that asked for nothing,
such as a question, exits 0.

A print run has no overall deadline, like a TUI or stdio session. A turn keeps
going while the endpoint sends anything, keepalives and tool call arguments
included; silence for the provider's idle timeout ends the attempt (see
[configuration](configuration.md#multiple-providers)). A request that got no
response, or a stream that went silent before any reply text, is resent until
the client's attempts are spent, so a server that takes requests and never
answers holds the turn for about 80 minutes at the default interval, sooner
with a lower `idle_timeout_secs`.

Any other silence fails the turn after one interval: a stream that stops
partway through a reply ends it as truncated, and a server that stalls while sending a reply as one JSON body is not
resent. A connection that drops partway through a reply is asked for the
whole reply again, at most twice in a row; nothing from the cut reply runs,
and the fresh reply prints from the start of a new line. An address with
nothing listening fails within seconds.

A tool that runs past its own timeout is stopped and the turn goes on. A
`bash` call is stopped after 60 seconds unless it sets `timeout_secs` (1 to
600; a wait named `timeout` is read the same way, and a call that names both gets the
longer). A larger request is held to 600, and if that command times out, its
result names the ceiling and the number requested. A caller that needs a
deadline sets one, for example the `timeout_secs` of the bash call that runs
a child `openmax -p`.

A run stopped by a signal ends with that signal's status (a shell reports
128 plus its number). A run whose output's reader is gone, as when the
reader of its pipe exits (`openmax -p ... | head -1`) or the process holding
the other end dies, stops the same way, starts no later prompt, and exits
141, the status of a job a closed pipe ended; so does a finished turn whose
last output found the reader gone, while a run that wrote all of its output
keeps its own status. Output to a file or to /dev/null is never
stopped, and a write error there, such as a full disk, only drops the text
([details](execution.md#signals-and-cancellation)). Otherwise the exit code says how the run ended, and a turn that
ends with any code but 0 skips the prompts after it.

| Code | Meaning |
| --- | --- |
| 0 | Every turn finished, even if it reported a warning such as a failed session save |
| 1 | An operational failure: a turn failed or could not start, ended on any other stop reason (`truncated`, `empty`, `blocked`, a model's `refusal`, or a provider's own, such as `content_filter`), or the session could not be opened |
| 2 | A usage or configuration error before any turn, `--continue` found no prior session here, or `--session` named one this directory cannot continue |
| 3 | The project is not trusted, or trust cannot be granted or a `--permissions` mode selected from this process, or a turn that otherwise finished declined an approval request, as a print run does in `ask` (see above) |
| 4 | A turn stopped short (`length` when replies in a row kept reaching their `max_tokens` before any tool call once it was raised to its ceiling, which the stderr line names with where it is set, `max_iterations`, `budget_exhausted`, or `unverified`). Resubmit to continue. An `unverified` from a gate that could not start, or from a hook file failing closed, repeats until the hook is repaired |

[examples/run-task](../examples/run-task/README.md) is a caller built on these
codes: it hands a print run one task and its own checks, a `turn_end` gate
refuses the turn's end while a check fails, and it returns one JSON result
with the checks, the changes and the replay command.
[Hold a run to your own checks](verified-execution.md) walks a caller through it.

See [signals and cancellation](execution.md#signals-and-cancellation) for signal
handling and [watcher and cleanup](execution.md#watcher-and-cleanup) for what
happens to tool processes.

### Checks and MCP

`openmax --mcp-list` and `openmax --mcp-call` are a one-shot MCP stdio
client, used by the proxy tool an MCP server is adopted through; see
[extending](extending.md#mcp-servers) and `openmax --spec mcp`.

`openmax --check` prints the rows of each file that needs attention (`warn` or
`err`) and of each hook, then one line counting, per surface, the files that
loaded with nothing to report (and how many memories are not in the index).
The report names files under the current directory relative to it, in each
row's path and in the paths and repair commands it writes into a message
(`openmax --approve '.openmax/tools/x.toml'`); text a message quotes, such as
a manifest line in a parse error, prints as written.
`openmax --check --all` prints every row.

`--check` needs no trust, but no session runs in a project until it is
trusted, so in an untrusted project the rows are graded in the settings
default mode (ask when unset). When any row is a `warn` or `err` there, the
report opens with one `warn trust` row that says so and names the command
that trusts the project. A hook that is inert in ask, for one, loads without
approval once `--trust-project` trusts the project in auto. The row never
changes the exit code.

`openmax --check --json` prints every finding as one JSON array of
`{surface, path, status, message}` objects (status `ok`, `warn`, or `err`),
with absolute paths and the same exit code, so the agent can parse its own
verification.

`openmax --check --run-examples` adds one `example` surface row per declared
`[example]`, in text and in JSON, and fails the check when one fails. It is
the only `--check` mode that runs a command, so it needs a trusted project
and follows the saved project mode. Like the TUI, `-p`, `--stdio` and
`--subagent`, plain `--check` first stops the tools a killed openmax left
running and removes that openmax's [process records](execution.md#process-records).
Auto runs valid examples without content approval; ask uses the documented approval and sandbox rules.
It honors permission rules, `pre_tool_use` hooks, and `approval_mode` exactly
as a turn does. See [extending](extending.md#proof-of-life).

### Stdio

`openmax --stdio` is the contract for custom frontends, editor integrations,
and one openmax driving another. It is specified in
[stdio protocol](stdio-protocol.md).

## Sessions and replay

A writable session can be open in only one process at a time, including while
it is idle. Close it in the other process or start a new session to continue
working. `/new` and switching sessions release the old attachment after any
in-flight work settles. A process exit releases its session locks. Read-only
history and recall remain available.

Each session keeps an event log, `~/.openmax/sessions/<id>.events.jsonl`: a
format line, then every event sent to a frontend for the session while an
openmax held it, except a running command's `tool_progress`, each as the line
`-p --json` prints for it. `openmax --replay <file> --json` prints those lines
from that one file and reads nothing else, so a log copied to another machine
replays there with no endpoint, settings, trust or data dir, and no tool runs;
for a `-p --json` run it prints that run's stdout byte for byte, less its
`tool_progress` lines, for every turn that finished.

The log is written when a turn or a `/compact` ends, before the events that close
it are sent; while a turn runs, each time 64 KiB of lines wait; and when the
session is released. A turn that ends with its process (a crash, or a TUI quit
while it runs) leaves out what it had not yet written, often all of it, and a
final line a crash cut off is passed over. The transcript is saved apart from
the log, so `openmax -c` still continues such a session, and the log goes on
from the continued turn.

A continued session appends to its log, a `/fork` or
`/rewind` branch's log starts at the branch, a session saved before logs
existed starts one when it is next continued, and deleting a session deletes
its log. A file that is not an event log, a log in another format, or a damaged
line exits 1 with the reason on stderr, after the lines before the damage.

A damaged or unreadable transcript stops continuation with its path and the
failure reason. Open Max preserves the original bytes and does not silently
skip records or replace the transcript. Repair or recover a copy explicitly
before resuming. A crash or power loss mid-save is not damage. A final
record it cut off never became a message, so the session resumes from the
last complete record and the next save removes the fragment. A session whose
first save it interrupted has no transcript yet, and like any session that
has never saved messages, starts fresh.

A damaged or unreadable session index (`~/.openmax/sessions/index.json`)
refuses new sessions and continuation with its path, and the app keeps
running. Open Max never replaces it with an empty index. Run `openmax --check`
for the repair: close every openmax, then move the file aside.

## Sub-agents

```sh
openmax --subagent "make the flaky retry test deterministic" --worktree
openmax --subagent "list the public modules" --worktree --json
openmax --subagent "summarize the failing tests" --readonly --effort low
```

`--subagent "<task>" --worktree` hands one task to one child session in a new
git worktree of the repository, and `--subagent "<task>" --readonly` runs one
child session in place under `readonly` mode without requiring a git repository
or creating a worktree; both accept `--effort <level>` as a run-only override
(never saved to `settings.json`). This is how an agent delegates through
`bash`; `openmax --spec subagent` prints the recipe. One command runs one
child, and nothing queues or schedules them. The flag adds nothing to any
request: the prompt and the tool schemas do not mention it, and the child's
first request is the one `openmax -p "<task>"` sends from the project, its path
aside. An agent's `bash` call that outlives its `timeout_secs` (120 unless set,
at most 600) is stopped with signals to its whole process group, which end a
sub-agent in it as a second signal does, before its cleanup; the recipe runs
longer tasks in a tmux session instead.

- It is refused, leaving nothing behind, when the project is not trusted
  (exit 3); when the endpoint does not resolve, or (with `--worktree`) outside
  a git repository, in a repository with no commit yet, or in a directory HEAD
  does not have or holds as a link that leads out of the worktree (exit 2);
  and when git cannot make the worktree, as when a `post-checkout` hook fails
  (exit 1). A signal while git makes the worktree leaves nothing either: it
  does not wait for git, whose process group, a `post-checkout` hook still
  running included, gets SIGTERM, then SIGKILL within a quarter of a second.
  `--subagent` without `--worktree` or `--readonly` is a usage error, and so is
  `--continue` beside it. With `--worktree`, git's variables that name a
  repository, a working tree or an index (`GIT_DIR`, `GIT_WORK_TREE`,
  `GIT_INDEX_FILE` and the others `git rev-parse --local-env-vars` lists) are
  cleared first, for the run's own git commands and for the child's tools, so a
  caller's (a git hook's, say) cannot point either at another repository.

- The worktree is a checkout of HEAD at `.worktrees/<name>` under the
  directory the command runs in, on a new branch `subagent/<name>`, where
  `<name>` is the task's first words (up to 32 characters) and eight hex
  digits; the run names both on stderr before the child starts. Uncommitted
  changes in the tree, staged, unstaged or untracked, are not in the
  worktree, and the run says so on stderr when there are any; nor are files
  the repository ignores, such as a `.env` or build output. The tree itself
  is not changed: once its worktree is made and checked, a run adds the line
  `.worktrees/` to the repository's own exclude file (`.git/info/exclude`,
  never committed) when it is not there yet, which keeps the worktrees out
  of the tree's `git status`, glob and grep, and it removes `.worktrees`
  once that is empty.

- The child runs in the same process, at the command's directory inside the
  worktree, as one print-mode turn: text on stdout and tool progress on
  stderr, or with `--json` the event lines `-p --json` prints, as they arrive,
  with the final answer last. Its session is recorded under the worktree's
  path.

- Trust: the worktree lies inside the project, so the trust a human granted
  the project covers it, as it covers any subdirectory. The flag grants
  nothing: an untrusted project is refused, and a sub-agent never asks, even
  at a terminal. Approval mode: the child runs in the project's mode, or in a
  stricter one saved for a path inside `.worktrees`, never in a looser one.
  Like any print run it declines every approval, so in `ask` its mutating
  calls are declined and it exits 3.

- When the turn ends, or a signal stops it as it stops a print run (SIGINT,
  SIGTERM, SIGHUP, SIGQUIT, SIGUSR1 or SIGUSR2), the child's tool processes
  are stopped and everything it changed is committed to its branch:
  `git add --all`, then a commit that is not signed, on the run's branch or
  on a detached HEAD, never on a branch of the user's the child switched
  to. That and every other git command of the run but `git worktree add` run
  none of the repository's hooks and no file-system monitor, so nothing of
  the repository's can fail them or hold up a stop that waits for them; one
  still running 3 seconds after a stop (a clean filter of the repository's
  that takes its time, say) is stopped, and the worktree stays. The branch
  is set to the worktree's last commit even if the child switched branches
  or detached HEAD there. Files the repository ignores are not committed and go
  with the worktree, which is removed with `git worktree remove --force`.
  The last line on stderr names the branch and its diffstat, as in
  `openmax: the sub-agent's changes are on branch subagent/<name>: 1 file changed, 2 insertions(+)`,
  or says the child changed nothing, and then no branch is kept.

- The exit status is 128 plus the signal's number after a signal, and
  otherwise the turn's, as for `-p` (0, 1, 3 or 4), except that a finished turn
  exits 1 when its work cannot all be put on its branch (git has no identity
  configured, the branch is locked, or the child changed files inside a
  nested repository or a submodule, or committed there what no
  remote-tracking branch of that repository holds: a commit of this
  repository records only that repository's commit id), or when its
  worktree cannot be removed (the child locked it, for example). The
  worktree then stays, with the work, and stderr names it and the branch.

A second signal exits at once, as in print mode, and can leave the worktree
in place. So does a turn that is still running when the stop's 3-second
deadline passes (its transcript save waits on another openmax holding the
session index, for example): a file tool of it, which runs inside openmax,
can still be writing in the worktree, so the run leaves the worktree as it
is, uncommitted, and names it on stderr. SIGKILL, or a crash, runs no
cleanup. The child's tool processes are recorded as the tools of the openmax
process that ran it, so its watcher, or failing that the next launch, stops
them (see [watcher and cleanup](execution.md#watcher-and-cleanup)).

Nothing cleans up the worktree, the changes it holds or its branch:
`git worktree list` names the worktree, and
`git worktree remove --force <path>` removes it once its changes are saved. A
git command the run had started (making the worktree, with the repository's
checkout hook, the commit, or the removal) runs to its end on its own: the
run's git commands are not tools, so no record lists them, and neither its
watcher nor a later launch stops them.

## Terminal display

At a terminal, the first frame (the project path, an empty conversation and
the prompt) is painted before Open Max reads trust, settings or the session,
and the status line fills in the model and approval mode once they are read.
An empty conversation shows READY only once the model configuration resolves.
Otherwise it shows a setup hint or the configuration error.
The trust question, and a refusal to start (a trust or settings file that does
not parse, a trust grant asked for from an agent session), then show on your
shell, which the interface hands back for them.

When the conversation scrolls, as a reply gains a row or a wheel step moves
it, Open Max has the terminal move the rows already on screen with a scroll
region and writes only what the move does not bring, so a scrolling frame
sends the terminal, tmux or an SSH connection a fraction of the bytes it
would otherwise. On a terminal that mishandles scroll regions, set
`OPENMAX_NO_SCROLL_REGION=1` to write every frame cell by cell instead.

The interface uses your terminal's own foreground and background colors. The
palette's gray (color 8) marks secondary text, selection, and every border
except the focused prompt's and the approval card's. There is no color
setting.

The persistent status line stays short so the transcript remains readable.
On its right are the model (with the requested reasoning effort, if any),
context use, the share of prompt tokens served from cache once the provider
reports it, and the approval mode. The cache share shows at 100 columns and
wider. The tokens the session has spent are in `/usage`, not on this line.
On its left are the keys for the moment: while nothing else is going on, it
points to `/help`, which lists every key and command. `/status` is where the full runtime detail lives.
