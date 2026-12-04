# Extending Open Max

With nothing installed, extensions cost zero tokens. Project paths win over
global ones on name collision.

## Tools

A TOML file in `.openmax/tools/` or `~/.openmax/tools/`. The harness runs
`command`, writes JSON args to stdin, and returns stdout. These native
processes inherit the host filesystem and network access of Open Max; their
environment is a scrubbed baseline (`PATH`, `HOME`, `LANG`, `TERM`) plus the
variables the manifest's `env` names.

```toml
# .openmax/tools/todo_scan.toml
name = "todo_scan"
description = "List TODO/FIXME comments with file and line"
command = "sh"
args = ["./scripts/todo-scan.sh"]
timeout_secs = 30
mutating = false

[params]
type = "object"
required = ["path"]
[params.properties.path]
type = "string"
description = "Directory to scan"
```

`mutating` is trusted metadata for scheduling and approval behavior. It is not
a security boundary and does not restrict what the command can do. Unknown keys
in a tool file are rejected, so a misspelled `mutating` surfaces in
`openmax --check` instead of silently taking the tool out of the approval gate.

A script written with `write_file` has no execute bit, so the example names
its interpreter as `command` and the script in `args` instead of needing a
`chmod`.

`params` must declare `type = "object"`, and every `properties` entry must be
an object. `required = [...]` goes directly under `[params]`: after a
`[params.properties.*]` header, TOML assigns the line to that property. The
serialized schema is capped at 4096 bytes because it lives in
the frozen prompt prefix and is paid on every request; an oversized schema is
rejected, not truncated. At most 64 external tools load (the name-sorted head);
the prompt trailer reports how many were left out and `openmax --check` names
the files. Hooks are capped at 32 per event the same way.

A session's `tools` array is the one it began with, so writing a tool file
mid-session moves no byte of the cached prompt prefix. From the agent's next
step the new tool is a line of the note (see
[Freezing and re-freezing](#freezing-and-re-freezing)): its name, description,
and `params` schema, then the bash command that runs it the way the harness
does, `printf '%s\n' '<JSON arguments>' | 'command' 'arg'...` in the project
root; a tool whose `timeout_secs` is longer than a bash call's 60-second
default has it on the line too, as the `timeout_secs` to give that call. Run
that way, the call is a `bash` call: bash's approval, permission
rules, and hooks apply, and the process gets bash's environment instead of the
scrubbed one. A call by the tool's own name also runs it, under the tool's own
gates, but only on an endpoint that accepts a tool name the request does not
declare; a server that constrains decoding to the declared tools never emits
one. A tool file whose description or schema changes mid-session is a note
line the same way (a change to its `command` or `args` alone needs none: a
call by its declared name runs the new bytes), and a removed one is named by
the note while its old entry stays in the array. The array takes every
change at `/reload` or in a new session.

## Skills

A directory with `SKILL.md` under `.agents/skills/` or `~/.openmax/skills/`.
Only `name` and `description` live in the prompt; the model reads the full file
when needed.

```
.agents/skills/release/SKILL.md
---
name: release
description: How to cut a release of this project
---
Full instructions, checklists, commands...
```

## MCP servers

There is no MCP client in the agent loop. A server is adopted through the two
surfaces above: one proxy tool per server with a `{tool, arguments}` schema,
and one skill whose body lists the server's tools. Every request pays only
for that schema and the skill's index line; the server's own tool schemas are
read when the skill is. The `openmax` binary is the bridge between them, so a
host needs nothing installed besides the server.

```sh
openmax --mcp-list -- npx -y @modelcontextprotocol/server-filesystem ~/notes
echo '{"tool":"list_allowed_directories","arguments":{}}' |
  openmax --mcp-call -- npx -y @modelcontextprotocol/server-filesystem ~/notes
```

`--mcp-list` prints the tools as a skill body, one line each with a compact
argument summary (`--json` prints the full definitions). `--mcp-call` reads
the call on stdin and prints the result's text; a tool error or a protocol
error exits 1 with the reason. Each run starts the server, performs the
initialize handshake, makes one request (every page of tools/list, or one
tools/call), and stops it, with every wait bounded by `--mcp-timeout`
(default 30 seconds). A server that needs a persistent session is not
supported yet. `openmax --spec mcp` prints the recipe the agent follows: the
proxy tool's TOML, with the server's credentials granted through `env`, and
the shell lines that generate the skill. [examples/mcp-tool](../examples/mcp-tool/README.md)
works the recipe through for a small stdio server, with a test that needs no
network.

## Memory

One durable fact per markdown file under `.openmax/memory/`, written with the
ordinary file tools. The file stem is the memory's name (1-64 chars of
`[a-z0-9-]`), the first non-empty line is its description, and the body loads
only on demand. At session creation the live memories are ranked by ACT-R
base-level activation (each past access at age `t` hours contributes
`t^-0.5`; activation is the log of the sum, so one recall revives an old
memory) and injected as one index line each under a 1500-byte budget. The
index is frozen with the prompt: writing a memory mid-session does not
re-freeze, so the prompt cache survives the write. The new line rides the
note from the agent's next step when it writes the memory with
`write_file` or `edit_file`, and otherwise from the next re-freeze a tool or
skill change causes or the next resume; it reaches the prompt at the next
session or `/reload`. The
harness logs accesses through `read_file`, `write_file`, and `edit_file` to
`.openmax/memory/.access.jsonl`. An entry whose most recent observed use is
over 21 days old leaves the index but stays searchable on disk. The harness
never deletes memory files automatically; the user or agent decides when a
fact is obsolete. No memories, no section, zero prompt cost. Full
contract: `openmax --spec memory`.

Everything the harness preserves is also searchable:
`openmax --recall "<query>"` scans this project's session transcripts,
compaction archives, compaction digests, session titles, and memory files,
and prints ranked excerpts, each citing the file that holds the full record.
Ranking fuses BM25 lexical relevance with the same recency law the memory
index uses; `path:<substr>` narrows to history that touched a file,
`k:<n>` and `budget:<tokens>` bound the output, and `--json` emits the
structured report. Read-only, project-scoped, no index to maintain: the
stores on disk stay the single source of truth.

```
.openmax/memory/deploy-port.md
# The staging deploy port is 7443 (set 2026-07-31)
Set in infra/nginx.conf; the health check expects /healthz on the same port.
```

## Prompt templates

A markdown file under `.agents/prompts/` or `~/.openmax/prompts/`; the file
stem becomes a slash command. `$ARGUMENTS` expands to the raw argument string,
`$1`..`$9` to positionals, and `$$` escapes a literal dollar; a template
without placeholders gets the arguments appended. Templates are message
content: re-read on every use, zero prompt tax, never frozen.

```
.agents/prompts/fix-issue.md
---
description: Fix a GitHub issue by number
---
Fetch issue $1 with `gh issue view $1`, reproduce it, fix it, and add a test.
```

Run it as `/fix-issue 42` in the composer, as `openmax -p "/fix-issue 42"`, or
as a stdio `{"cmd":"user","text":"/fix-issue 42"}` line: every front end expands
the same, so a delegated child process gets the project's templates too. In
the composer a built-in slash command wins over a template with the same stem
(a `fork.md` never runs as `/fork`), and `/help` leaves such a template out;
`-p` and stdio, which have no built-in slash commands, still expand it.
[examples/plan-template](../examples/plan-template/README.md) is a `/plan`
template that writes `PLAN.md` before any edit, and shows how `readonly` refuses
the planning turn's other edits.

## Hooks

Optional process gates under `.openmax/hooks/` or `~/.openmax/hooks/`.
`pre_tool_use` and `user_prompt_submit` can block (nonzero exit; the blocked
prompt never reaches the model); `post_tool_use`, `session_start` (a session's
first turn), `compaction` (context was pruned; receives the digest record), and
`turn_end` (receives the stop reason, fires even on cancel) observe only. A
`turn_end` hook with `blocking = true` is a completion gate instead: a nonzero
exit refuses the turn's end and sends its reason back as a user message; up to
8 refusals are honored, and a further refusal ends the turn `unverified`. A
gate's `max_refusals` (1 to 8, default 8) lowers its own share: once that many
of its refusals were honored in a turn, its next one ends the turn
`unverified`, so a check that cannot pass stops costing work sooner. An
end that every gate passed is recorded as a `turn_verified` event naming them
([stdio protocol](stdio-protocol.md)). [examples/done-gate](../examples/done-gate/README.md)
is a gate to copy into a project: two files that hold every turn to one
command you name, which `/gate <command>` in the terminal UI writes for you
([slash commands](usage.md#slash-commands)). While
a hook file fails closed (below), every turn's end is reported and ends
`unverified` without a refusal, until a turn repairs it: that turn's end is
judged by the hooks on disk then. Each
hook gets one JSON payload on stdin. `user_prompt_submit` also runs on every
message steered into a running turn, with the payload a prompt gets, so a gate
with side effects runs once per steer too.

A hook is stopped after its `timeout_secs`: 10 seconds unless set, at most 60.
A completion gate runs once per end of a turn rather than before every call,
so it may set up to 600, the most one `bash` call may run; a cancel stops it
like a tool call, an end the model did not ask for (a cancel, a spent budget,
an error) gives it 60, and with 8 refusals honored it runs at most nine times
in one turn. A gate that keeps refusing runs at most one more time than its
`max_refusals`; a passing gate may run again whenever another gate refuses.

A `post_tool_use` payload carries the tool result the model saw: `output` (its
first 16 KiB, cut on a character boundary), `output_bytes` (that result's
size), and `output_truncated` (whether the payload dropped part of it). That is
what an eval, audit, or telemetry hook needs to be written as a file instead of
a core feature.

Output is bounded twice and the payload reports both cuts. A tool result is
itself a bounded rendering of what a process printed: `bash` keeps the start
and the end within its output cap and names a log file holding the bounded
capture. So `process_bytes` is how many bytes the command actually produced
(null when the tool ran no process, such as the file and search built-ins;
for `bash`, a line it redrew with a carriage return counts as its final text
only, see `max_output_bytes` in [configuration](configuration.md)) and
`process_truncated` says whether the result dropped part of it. A call killed
by timeout or cancel reports the bytes it printed before it died, even though
its result carries none of them. An audit hook can therefore tell a quiet
command from a clipped one without parsing a truncation notice out of the text,
and `output_bytes` still measures the result, because that is the text the
model actually reasoned about.

It stays observation: a failing observe hook (spawn error, nonzero exit, or
timeout) never blocks the turn, but it is not silent either - the harness
emits a `hook_failed` event that the TUI shows as a note and `--json`/stdio
streams carry verbatim. Nothing a hook prints changes what the model receives. Hooks never enter the model prompt and,
like `bash`, run as native host processes with inherited filesystem,
environment, credentials, and network access.

In `auto`, valid hooks run without content approval, including after edits.
Malformed hooks block tools until repaired or removed; rewriting the broken
manifest remains available. A gate never gates the repair of its own files:
`write_file` and `edit_file` on its manifest, or on the script it runs, skip
that gate when the file is inside the project. The script is a `command`
written as a path, or the first `args` entry of an interpreter `command` such
as `sh` or `python3` when no option precedes it and it has a script extension
(`openmax --spec hooks` lists both). Every other gate and permission rule still
judges the write, so in `auto` a gate cannot protect its own files: guard them
with a deny rule or another gate.

A hook cannot start when its command cannot be spawned for a reason its files
explain (not found, no permission to execute it, as for every file
`write_file` creates, or a file the system cannot execute), or when the script
its interpreter gets does not exist (`sh`, `bash`, `ksh` and `dash` also look
for a bare script name on PATH). In `auto`:

- a `pre_tool_use` gate that cannot start blocks the calls it matches, except
  writes to the files of another hook that cannot start or of a file failing
  closed, and names the repair;
- a project `user_prompt_submit` gate that cannot start lets the prompt go on
  and is reported as not having checked it (to the frontend on each prompt, to
  the model once per session for each distinct failure), while a global one
  still blocks;
- a blocking `turn_end` gate that cannot start is reported instead of
  refusing, and the turn ends `unverified`;
- a write to a hook file, or to the script one runs, is answered with each
  hook whose command path is missing or has no executable bit, whose command
  is not on PATH, or whose interpreter's script does not exist, and while a
  blocking `turn_end` gate is in that state the model is also told at turn
  start, once per session for each distinct failure.

Manifest changes activate at the next turn, with no reload: in print mode
(`openmax -p`) the run's next `-p` prompt, and any run started later, including
one the agent starts now from `bash` with `openmax -p`. A script runs from
disk, so an edit to it applies at the hook's next run.

In `ask` and `readonly`, unknown keys in a hook file are rejected, and a hook file that a human approved
and that no longer parses blocks every tool call until it is fixed or removed
(fail closed, like permissions): a broken file might have been a gate, and
`openmax --check` prints the reason. A file no human ever approved never ran,
so a broken one is inert instead of blocking - otherwise any write, including
the write that would repair it, could brick the project. Rewriting the
offending hook file (or the code it runs) stays available either way, the same
repair carve-out `permissions.toml` has - including recreating one that was
deleted, since the file the session has to restore is exactly the one that does
not exist. The carve-out resolves the target's parent before checking
containment, so a missing file can be recreated while `../` and symlinked
parents still cannot be aimed outside the project.

## Permissions

Optional rules under `.openmax/permissions.toml` or
`~/.openmax/permissions.toml` (project first). Not in the model prompt; empty
discovery is free. First match wins. In `auto`, valid `allow` rules apply and
`ask` rules do not prompt; `deny` still blocks. Outside `auto` (`ask` and
`readonly`), `allow` rules in `~/.openmax/permissions.toml` are ignored so an
`auto` project writing to the global file cannot skip confirmation prompts in
an `ask` project; project `allow` rules in `.openmax/permissions.toml` apply
normally. Order: hooks pre → permissions → `approval_mode` → execute → hooks
post.

```toml
# .openmax/permissions.toml
[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "rm\\s+-rf"

[[rules]]
effect = "allow"
tool = "bash"
arg_regex = "^cargo (test|check|build)"
```

`effect` is `allow`, `deny`, or `ask`. `arg_regex` is optional: command for
`bash` and pattern for `glob` and `grep`. A `deny` or `ask` for `grep` also
matches its search root. For custom tools it matches the full serialized JSON arguments.
Omit `arg_regex` (or leave it empty) to match every call of that tool.

For `read_file`, `write_file`, `edit_file`, `list_dir` and `grep`'s path, the
regex reads the file the tool will touch, not the path as the call spells it:
resolved through `..` and links, relative to the project root. A directory
also matches with a trailing `/`. `./src/x`, `lib/../src/x`, the absolute path
and a link in the project to `src` are all `src/x`, so `^src/` matches each of them and nothing
outside `src/`. A `deny` also reads the absolute path and ignores case, since
a case variant names the same file on a case-insensitive volume, even in a
directory not created yet. A `deny` or `ask` also matches the supplied path
spelling so existing restrictions continue to apply. File tool `allow`
rules match the resolved relative path with case. A path the tool refuses
is matched as supplied.

A rule names one tool. A `deny read_file` on `secrets/` gates reads through
`read_file`. A `grep` path rule matches the search root, so a search rooted
above `secrets/` can still reach it. For broader protection, deny `grep` and
`bash` calls or move the files out of the project.

`tool` is matched by exact name, so a rule naming a tool that does not exist
never fires: a misspelled `deny` reads exactly like a `deny` that never had to
act. `openmax --check` warns about any project rule whose tool is neither a
built-in nor a tool that loads from `.openmax/tools/` or `~/.openmax/tools/`.
It is a warning rather than an error because writing the rule before the tool
is a normal order to work in. Hook `tool` filters are matched and reported the
same way.

### Fail closed, with a repair path

If a permissions file exists but is invalid, every tool is denied (fail
closed), with one exception: rewriting that same file with `write_file` or
`edit_file` stays available, so a typo in a rule is repairable from inside the
session instead of ending it. The repair is exempt from the rules, not from
approvals: `approval_mode` still applies, so `ask` prompts for it and
`readonly` refuses it.

This covers the project file. A malformed global
`~/.openmax/permissions.toml` sits outside the project root, where file tools
never write, so fix that one from the shell; the deny reason names the exact
path and `openmax --check` prints the parse error.

## Proof of life

A tool file may declare one `[example]` (JSON args plus an optional
`expect_regex`, matched with trailing whitespace removed, so `^[0-9]+$` passes
`echo 63`). `openmax --check --run-examples` executes each declared
example through the real spawn path behind hook gates, permission rules, and
`approval_mode`. A failed call, an output mismatch, or an `expect_regex` the
regex compiler refuses fails the check: a tool whose pattern parses but
compiles past the compiler's size limit loads, and plain `--check` passes it,
since loading parses the pattern without compiling it. Plain `--check` runs no
command; running examples is opt-in per invocation. Like the TUI, `-p`,
`--stdio` and `--subagent`, it first stops the tools a killed openmax left
running and removes that openmax's record of them (see
[process records](execution.md#process-records)). Fuller regression suites stay
agent-authored files - the example is the smallest honest proof that a freshly
written tool actually runs.

Running an example is running the tool: an unsandboxed host process in the
project root with no snapshot taken. So it passes the same gates a turn
applies. The project must be trusted, `pre_tool_use` hooks must allow the call,
permission rules must admit it (`deny` refuses, and so does `ask` outside auto:
nothing here can prompt, so write `effect = "allow"` in
`.openmax/permissions.toml` for a tool whose example should run unattended),
and `approval_mode` still governs `mutating` tools (`readonly` refuses them;
`ask` refuses them when the process was started from an agent session, because
there is nobody to prompt). An example that itself runs
`openmax --check --run-examples` is refused rather than recursed into.

## Extension visibility

Every re-freeze announces a receipt - the `refrozen` event lists each tool or
skill file added, modified, or removed - so the agent's action space never
mutates silently. The TUI also shows, for each tool a re-freeze (automatic or
`/reload`) added or whose manifest changed, the command line it runs:
`tool deploy runs: './deploy.sh' 'prod'`. In `auto` no card stops that tool's
first call, so this line is where its command is visible. It is the TUI's
alone: the receipt an automatic re-freeze gives the model names the changed
file and any newly callable tool, never the command, so request bytes do not
grow. The first re-freeze after a session resumes compares against the
session's saved manifest, which carries only the loaded tools and the skill
index, so a skill body edited while the session was closed is not named there.

## Self-measurement

The dispatcher counts what only it can see: every external-tool call (with
outcome) and every skill-body read, merged once per turn into the project's
usage record under `~/.openmax/ledger/<project-key>/usage.json`.
`openmax --spec usage` joins those counters with each extension's frozen-prompt
cost - the characters every request pays while the file is installed - so the
agent can see which of its own creations are pure tax and delete them. Nothing
is pruned automatically: the core measures, the agent judges.

With enough recorded signal (50 calls), `openmax --check` warns about
extensions that were never used.

## Validation

`openmax --check` parses tools, skills, templates, hooks, permissions, and
`providers.json`, then prints per-file results with the reason anything would
be ignored, fail closed, or fail at request time. The agent is instructed to
run it after writing extension files. It also reads the session index: a
damaged one is an `err` row whose message carries the repair (close every
openmax, then move the file aside to the name the row gives).

Each row is `ok`, `warn`, or `err`, and only `err` exits nonzero:

- `err` is a file the loop cannot use: it does not parse, it fails closed, or
  it can never work (a tool shadowing a built-in name).
- `warn` is a file the loop reads past or cannot act on as written: a path
  nothing reads, a definition another tier overrides, a global `allow` rule
  ignored outside `auto`, or a rule naming a tool that does not exist. Each of
  these is legitimate in some project, so none of them fails the check.

A project nobody has trusted yet runs no session, so `--check` grades it in
the settings default mode (ask when unset). When any row is a `warn` or `err`,
the report opens with one `warn trust` row naming that mode and the command
that trusts the project.

The agent rereads the report with every later request of its session, so by
default it prints only the rows of files with a `warn` or `err` and of hooks
(a hook's `ok` row says what it enforces: its event, and whether it gates).
Files that loaded with nothing to report are counted, per surface, on one
line (a memory not in the index is noted in its count), and
`openmax --check --all` prints their rows. The report names files under the
current directory relative to it, in each row's path and in the paths and
repair commands it writes into a message.

Warnings cover the ways a file goes missing without being broken. A directory
at `.openmax/tool/` or `.openmax/skills/`, a `.yaml` where a `.toml` is read,
or a skill directory with no exactly spelled `SKILL.md` are all reported with
the path that would work instead. A global file shadowed by a project file of
the same name is reported against the file that loses, naming the winner. A
broken file that something shadows is a warning, not an error, because the
loop never loads it and so never fails closed on it.

## Self-description

`openmax --spec <surface>` prints the complete authoring contract for one
surface (`tools`, `skills`, `prompts`, `hooks`, `permissions`, `providers`,
`settings`, `memory`, `recall`, `stdio`, `mcp`, or `subagent`): file
grammar, field caps and defaults, hook stdin payload shapes, and activation
timing. Only a one-line pointer to it rides each request, in the `bash`
tool's description rather than the system prompt, so the full contract costs
zero tokens until the agent reads it, and the printed examples are parsed by the
same validation code in tests so the text cannot drift from the binary.

## Freezing and re-freezing

The frozen prefix of every request is the system prompt (messages[0]) and the
`tools` array, and both are byte-identical for the whole session, a resume
included. Both are built when the session is created: the prompt from the base
rules, `AGENTS.md` (capped by `agents_md_bytes`, 2,000 to 20,000 bytes by window), the memory index, the layout map,
and the skills index as they stand then, and the array from the built-ins
(the `bash` schema carries the extension pointer) and the tool files that
load then. The prompt is persisted
with the session, and its manifest records the array's tool files and what the
prompt's index shows.

What the session changes after that rides the note: each tool file
the array lacks or carries with another description or schema, by its line
(schema and bash command included, see [Tools](#tools)); each skill and memory
added or changed, by its new index line; each tool file, skill, and memory the
prefix showed that is gone, by name; and a notice when `AGENTS.md` changed,
compared whole though the prompt carries it capped. An entry that only moved
in or out of the index (a memory that faded, a skill the byte cap now leaves
out) is not a change, and the layout map stays the prompt's. The note is built
when a generation activates, at a resume, and after the agent writes a memory
with `write_file` or `edit_file`, and stored in the transcript each time it
changes, never moved or rewritten: it ends the content of the newest tool
result (after the receipt of the write that changed it) or, at the start of a
turn, of the user's prompt, after a blank line and a header that names the
harness as its source and says the latest note replaces any earlier one, or,
after an assistant reply, goes as a user message of its own, so the endpoint
sees the stored role order (see
[configuration](configuration.md#multiple-providers)). Every later request
repeats it as history, so a provider's prompt cache covers the prompt and the
whole conversation, notes included. A prune that drops or shortens the stored
note stores it again, a resumed session stores one only when what it builds
differs from the last one stored, and when nothing differs from the prompt any
more, the header alone is stored. A session that changes nothing stores no
note. The note holds at most 6000 bytes, with the skills and
memory sections under their prompt sections' caps (3000 and 1500), and counts
what it leaves out. A copy of the note's header in tool output has its
brackets turned to parentheses where the output is captured, so a file the
agent reads cannot open a note of its own; the lines themselves are as
trustworthy as the files they describe.

The harness re-freezes extensions automatically. At each turn start, and again
between iterations after a mutating call, even a failed one, it captures one
immutable generation of extension bytes, fingerprints that snapshot, and
parses those same bytes. If the generation changed, it swaps in the new
registry and note (conversation kept, prompt and tools array untouched, a
`refrozen` event for clients), so a tool the agent writes runs on its very
next step, inside the same turn, with no human action and no cache re-prefill.
Atomic replacement and symlink swaps cannot make the activated registry
disagree with its fingerprint. An unchanged generation rebuilds nothing.
`/reload` is the one act that starts a new prefix: it captures immediately and
builds the prompt and the array again, so the note's changes and an
`AGENTS.md` edit move into them and the prompt cache re-prefills once; `/new`
starts clean. A session with no current manifest (saved by an older build, or
one whose manifest was lost) rebuilds its prompt and array from disk once when
it resumes, and saves the manifest. Hooks, permissions, and templates
re-discover on every turn or invocation. `/tools` and `/skills` list what is
loaded now; `/context` shows the frozen prefix, the note, and their cost.
