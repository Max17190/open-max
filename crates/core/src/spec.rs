//! `openmax --spec <surface>`: the complete authoring contract for each
//! extension surface, printed by the binary that enforces it.
//!
//! The frozen prompt names the extension surfaces and this command. This
//! module supplies the contracts the agent reads on demand (via bash), the
//! same progressive disclosure skills
//! use, so knowing the exact grammar of a hook payload or a permissions rule
//! costs zero prompt tokens until the moment it is needed. Every fenced
//! example below is written to disk and run through the real extension
//! parsers in tests, so the printed contract cannot drift from the loop.

/// Every surface `render` accepts, in the order the help text lists them.
pub const SURFACES: [&str; 13] = [
    "tools",
    "skills",
    "prompts",
    "hooks",
    "permissions",
    "providers",
    "settings",
    "memory",
    "recall",
    "stdio",
    "mcp",
    "subagent",
    "usage",
];

/// One surface's authoring contract (or the `.approval` part it names), or None.
pub fn render(surface: &str) -> Option<&'static str> {
    match surface {
        "tools" => Some(TOOLS),
        "tools.approval" => Some(TOOLS_APPROVAL),
        "skills" => Some(SKILLS),
        "prompts" => Some(PROMPTS),
        "hooks" => Some(HOOKS),
        "hooks.approval" => Some(HOOKS_APPROVAL),
        "permissions" => Some(PERMISSIONS),
        "providers" => Some(PROVIDERS),
        "settings" => Some(SETTINGS),
        "memory" => Some(MEMORY),
        "recall" => Some(RECALL),
        "stdio" => Some(STDIO),
        "mcp" => Some(MCP),
        "subagent" => Some(SUBAGENT),
        _ => None,
    }
}

/// The keys each TOML manifest surface cannot omit, in the order its contract
/// above lists them. They live beside the contract so the message about an
/// absent key and the document that demands it cannot drift apart.
const REQUIRED_FIELDS: [(&str, &str); 2] =
    [("tools", "name, description, command"), ("hooks", "event, command")];

/// Render a manifest's `toml::de::Error` for one surface.
///
/// A toml error Displays as `TOML parse error at line L, column C` over a
/// caret block. For a required key that is simply absent that header is
/// false: the file parsed, serde then asked for a key nobody wrote, and the
/// span it reports covers the whole document, so the carets land on line 1
/// and invite an edit to an innocent line. Absent keys are named plainly
/// instead, with the surface's required set and where to read the rest of the
/// contract. Syntax and type errors keep the location, which is where they
/// really are.
///
/// Both manifest structs are flat, so `missing field` can only mean a
/// top-level key: there is no nested span this discards.
pub(crate) fn manifest_toml_error(err: &toml::de::Error, surface: &str) -> String {
    // Flattened at the producer because this is the one reason in the harness
    // that is multi-line BY CONSTRUCTION: `toml::de::Error`'s Display renders a
    // caret block that quotes the manifest's own offending source line back
    // verbatim. That reason is the agent's own bytes, and it reaches both
    // `openmax --check` (one verdict per row) and the refreeze receipt's "NOT
    // loaded" clause (a user-role message the model reads as the human's).
    // Every caller inherits the rule; none has to remember it.
    crate::text::one_line(&manifest_toml_reason(err, surface))
}

fn manifest_toml_reason(err: &toml::de::Error, surface: &str) -> String {
    let Some(field) = err
        .message()
        .strip_prefix("missing field `")
        .and_then(|rest| rest.strip_suffix('`'))
    else {
        return format!("invalid TOML: {err}");
    };
    match REQUIRED_FIELDS.iter().find(|(name, _)| *name == surface) {
        Some((_, required)) => format!(
            "missing required field '{field}': required fields are {required} (openmax --spec {surface})"
        ),
        None => format!("missing required field '{field}' (openmax --spec {surface})"),
    }
}

const TOOLS: &str = r#"# External tools

(Every `openmax ...` command below means the binary hosting THIS session. In
bash, a bare `openmax` finds it first on PATH whenever the harness can place
a link to it there. A hook or tool keeps the inherited PATH, where a bare
`openmax` may be an older build printing the same version: name
`$OPENMAX_BIN`, set in every process the harness spawns outside a sandboxed
probe.)

One TOML file per tool: `.openmax/tools/<name>.toml` (project) or
`~/.openmax/tools/<name>.toml` (global). Project wins on name collision.
A tool named like a built-in (list_dir, read_file, write_file, edit_file,
glob, grep, bash) is ignored.

Fields:
- `name` (required): 1-64 chars of [a-zA-Z0-9_-]. Becomes the tool's schema name.
- `description` (required): one line; newlines are collapsed; capped at 200
  chars in the schema. Rides in every request, so keep it short and put long
  usage docs in a README the description points at.
- `params` (optional): a JSON-schema object, written as TOML tables;
  `params.type = "object"` is required. Omitted means "no parameters". List
  required properties as `required = [...]` directly under `[params]`: after
  a `[params.properties.*]` header the line belongs to that property. The
  serialized schema is capped at 4096 bytes (every request pays for these
  bytes); an oversized schema is rejected, not truncated.
- `command` (required): executable path or name, spawned in the project root.
  `write_file` creates files without the execute bit, so run a script you
  write through its interpreter: `command = "sh"` (or `"python3"`) with the
  script path in `args`, as the example does.
- `args` (optional): fixed argv strings appended to `command`.
- `timeout_secs` (optional): default 60, clamped between 1 and 300, inclusive.
- `mutating` (optional, default false): routes calls through the ordinary
  approval_mode gate (snapshots, read-only sessions, prompts). Trusted
  metadata for scheduling and UX, not a sandbox: it never widens or narrows
  the human content approval required outside auto.
- `env` (optional, default none): the environment variable NAMES this tool
  receives from the harness's environment, e.g. `env = ["GITHUB_TOKEN"]`
  (at most 16). Everything not listed is scrubbed: the tool always gets a
  baseline (PATH, HOME, LANG, TERM), and nothing else - API keys included -
  unless named here. The list is manifest bytes, so the credential grant is
  part of what the human approves.

Unknown keys are rejected with the legal field list. At most 64 tools load,
sorted by name; the rest are counted by the prompt trailer and named by
`openmax --check`.

Runtime contract: the harness spawns `command args...` in the project root,
writes the call's JSON arguments to stdin as one newline-terminated line, and
returns stdout as the result.
Nonzero exit makes the result an error carrying `exit code N` plus output.
Output is capped; overflow spills to `~/.openmax/cmd-logs`, pruned after
7 days. The tool runs in its own session and process group, with no
controlling terminal, so a command in it that prompts on the terminal (a
password, an ssh host key) fails at once. When the tool exits, any
process still in that group is terminated (`&`, `nohup` and `disown` leave a
process there), and the result carries a note saying so. Cleanup reaches only
that group: a process that moved itself to a new session or group is neither
stopped nor reported. A helper that must outlive the call, such as a
long-lived server, belongs in a named tmux session. The process is a native
host process with the network and filesystem authority of Open Max; its
environment is the scrubbed baseline plus the manifest's `env` list.

Execution policy: in auto, valid tools run without confirmation or content
grants, including after edits. Deny rules and hook gates still apply. In ask,
the first call of any unapproved tool file, mutating or not, requires a human
content approval, even under a permission allow rule. Later calls of the same
bytes need no content approval, but the mutating/permission gate still applies.
Readonly refuses mutating calls and calls requiring confirmation.

Outside auto (ask, readonly), how a human keeps a mode, what a content approval
binds, and how an example runs: `openmax --spec tools.approval`.

Example (`.openmax/tools/todo_scan.toml`):

```toml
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

Activation: automatic when extension bytes change, checked between
iterations after every executed mutating call (a failed call that wrote
the file still activates it) and at turn start; `/reload`
forces it now. Verify the file parses with `openmax --check`. Test the
script itself before first use:
`echo '{"path":"src"}' | sh ./scripts/todo-scan.sh`.

The tools array is the one the session began with, so a write never moves
the cached prompt prefix. A tool file written or changed after that is a
line of the note stored in your history when it changes, `- name: description
<params as JSON>; bash: printf '%s\n' '<JSON arguments>' | command args`
(command and args shell-quoted): run it with that bash command, the JSON
arguments filled in (a `'` in them written `'\''`), from your next step on.
A tool whose `timeout_secs` is longer than a bash call's default shows it
after `bash` (`bash, timeout_secs 300:`): give that call the same
`timeout_secs`. A call by the tool's own name runs it too, on an endpoint
that accepts a tool name the request does not declare. It joins the tools
array at `/reload` or in a new session.

## Proof of life

An optional `[example]` table declares one runnable call:

```toml
[example]
expect_regex = "TODO"      # optional; output must match when set
[example.args]
path = "src"               # the JSON arguments for the example call
```

`openmax --check --run-examples` executes each declared example through the
real spawn path (stdin JSON, timeout, output caps): the call must exit 0 and
match `expect_regex` when present. `expect_regex` is matched against the same
capped rendering a tool call returns (the tail, once output exceeds the cap),
so a token printed early by a noisy command can scroll out of the window.
Trailing whitespace, the final newline included, is removed before matching:
`^[0-9]+$` matches a command that runs `echo 63`.
Plain `--check` runs no command.

In auto, examples run the real host command without content approval, behind
hook gates and permission denies. Permission ask rules do not prompt or block
in auto. Validation, output limits, and execution reports still apply.
"#;

const TOOLS_APPROVAL: &str = r#"# External tools: content approval outside auto (ask, readonly)

Select /permissions or openmax --permissions auto|ask|readonly as a human.
The choice persists for this exact trusted project across launches, including
headless/stdio. A subdirectory, including a worktree placed under the project,
without its own choice follows the nearest enclosing project's. A worktree
outside the root (git worktree add ../x) needs its own trust and choice. Other
projects retain their own choice or settings default.
Running in auto does not grant hashes: switching back to ask restores content
requirements. Approve specific bytes with openmax --approve <manifest> or the
content card in ask. Approving a file write approves only that write.

The following content binding applies when content approval is required.
What "the exact bytes" covers is the whole definition: the `.toml` *and* the
project-local file its `command` (or a path in `args`) names, because that file
is the code that actually runs and the agent can rewrite it after the fact.
Editing the manifest or that script makes the next call ask again. A `command`
outside the project root (an absolute path, a name on PATH) is covered by the
manifest approval alone - that path is what the human read - while a command
resolving to no file at all is covered by nothing, so the tool asks until it
exists. `openmax --approve <tool.toml>` approves the pair up front and prints
every path and hash it blessed.

Binding reaches the files a manifest *names*. A command handed a program on
its own command line (`python3 -c "..."`, `sh -c "..."`) has that program text
bound - it is part of the manifest - but anything the program opens while it
runs is chosen at runtime and is not. Put the program in a project file and
name it in `args`, and its bytes are covered too; `openmax --check` warns when
inline text reads a project file.

Outside auto, an example's execution depends on whether a human has approved
the tool's exact bytes (manifest plus the project-local code it names):

- UNAPPROVED (the common case while you are still writing it): the example
  runs as a SANDBOXED PROBE - no network, writes confined to a scratch dir
  (which is also its HOME and TMPDIR), scrubbed environment - with zero host
  authority granted, so it needs no approval, no `ask`-mode person, and you
  may run it mid-turn as often as you like. The verdict is labeled
  `[sandboxed probe: ...]`, and a passing probe leaves evidence that the
  approval card later shows the human ("probe: example passed in sandbox").
  A passing probe approves NOTHING: in-session calls still stop for the card
  until a human approves the bytes. On a host with no sandbox backend the
  probe is refused (never run unsandboxed) and the refusal says so.
  Because the probe denies the network and any write outside that scratch dir,
  a tool that needs either (a web or API tool, a tool that writes a real file)
  CANNOT pass a sandboxed probe: the probe reports `warn` and does NOT fail
  `--check`, because a failure under those restrictions is inconclusive, not
  proof the tool is broken (a passing probe approves nothing, so a failing one
  condemns nothing). Approve the bytes (`openmax --approve`) and re-run
  `openmax --check --run-examples` to exercise the real command with host
  authority, or write an example that avoids the network for a sandbox-provable
  proof of life.
- APPROVED: the example is the tool's real command with the harness's host
  authority, run in the project root with no sandbox and no snapshot, behind
  the same gates a turn applies: `pre_tool_use` hooks allow it; permission
  rules admit it (`deny` refuses, and so does `ask`, because nothing here can
  prompt - write `effect = "allow"` for a tool whose example should run
  unattended); and `approval_mode` is not `readonly` for a `mutating` tool
  (a `mutating` example under `approval_mode = "ask"` needs a human to start
  the run, so it is refused when the agent loop spawned the process).

Both need the project trusted (`openmax --trust-project`). Each refusal names
what to fix. An example must not itself run `openmax --check --run-examples`:
that is refused rather than recursed into.
"#;

const SKILLS: &str = r#"# Skills

One directory per skill with a `SKILL.md` inside: `.agents/skills/<name>/SKILL.md`
(project) or `~/.openmax/skills/<name>/SKILL.md` (global). Project wins on
name collision.

`SKILL.md` starts with a `---`-delimited frontmatter block; only two scalar
keys are read, and only at the block's top level (no leading indentation), so
an indented key inside a nested map like `metadata:` never overrides them:
- `name:` (required): the skill's index name, a bare, single-quoted, or
  double-quoted value on one line.
- `description:` (required in practice): one line saying what the skill does
  and when to use it; capped at 200 chars. Bare, single-quoted, or
  double-quoted, or a `>`/`|` block scalar folded to one line (the spelling
  many packaged skills ship).
  This is the only text that enters the prompt (~15 tokens per skill), so it
  must carry the "when".

The body after the frontmatter is free-form markdown of any length: it loads
only when the skill is used. A skill directory may bundle scripts and
reference files next to SKILL.md; run them with bash.

At most 50 skills are indexed, sorted by name, and the index is byte-capped at
3000 bytes, first-fit in name order: a line that does not fit the remaining
budget is omitted (and counted by a trailer), while a later, shorter line may
still land. Shortening descriptions (this skill's or an earlier one's) frees
budget for the lines after them, and renaming changes who competes for the
budget first. More skills or longer descriptions can push a skill out of the
prompt entirely (`openmax --check` names each one it drops). The prompt
shows each indexed skill as `- name: description — path/to/SKILL.md`.
A skill written or changed after the prompt was built shows the same line
in the note stored in your history when it changes, until `/reload` or a
new session puts it in the prompt.

Example (`.agents/skills/release/SKILL.md`):

```markdown
---
name: release
description: How to cut a release of this project
---
Full instructions, checklists, and commands, read on demand.
```

Activation: automatic when extension bytes change, checked between
iterations after every executed mutating call (a failed call that wrote
the file still activates it) and at turn start; `/reload`
forces it now. Verify with `openmax --check`.
"#;

const PROMPTS: &str = r#"# Prompt templates

One markdown file per template: `.agents/prompts/<name>.md` (project) or
`~/.openmax/prompts/<name>.md` (global). Project wins. The file stem becomes
the user's slash command `/<name>` and must be 1-64 chars of [a-zA-Z0-9_-].

Structure: an optional `---` frontmatter block with a one-line `description:`
(shown in the completion popup, capped at 200 chars), then the body. An empty
body is invalid, and so is a block that opens with `---` and never closes with
`---` (the fence and its keys would otherwise expand as message text).

Substitution when the user runs `/<name> args...`:
- `$ARGUMENTS` expands to the raw argument string.
- `$1`..`$9` expand to whitespace-split positionals; missing ones become
  empty; `$12` stays literal (only single digits exist).
- `$$` escapes a literal dollar (`$$5` survives as `$5`).
- A body with no placeholders gets the arguments appended after a blank line.

Templates are message content: re-read on every invocation, never frozen,
zero prompt tax. They are user-invoked; the model does not call them (read
the file directly if its content is needed).

Every front end expands the same line: the TUI composer, `openmax -p
"/<name> args"`, and a stdio `{"cmd":"user","text":"/<name> args"}`. So a
delegated child process can invoke them too. Expansion is single-pass (a body
starting with `/` is text, not another invocation), and in the TUI a built-in
slash command with the same name wins.

Example (`.agents/prompts/fix-issue.md`):

```markdown
---
description: Fix a GitHub issue by number
---
Fetch issue $1 with `gh issue view $1`, reproduce it, fix it, and add a test.
```

Activation: next invocation (no freeze involved). Verify with `openmax --check`.
"#;

const HOOKS: &str = r#"# Hooks

One TOML file per hook: `.openmax/hooks/<name>.toml` (project) or
`~/.openmax/hooks/<name>.toml` (global). A project file shadows a global file
with the same stem. Unknown keys are rejected.

Fields:
- `event` (required): one of `pre_tool_use`, `post_tool_use`,
  `user_prompt_submit`, `session_start`, `compaction`, `turn_end`.
- `command` (required): executable, spawned in the project root. A script
  written with `write_file` is not executable: run it through its interpreter
  (`command = "sh"`, script path in `args`), as the example does.
- `args` (optional): fixed argv strings.
- `timeout_secs` (optional): default 10, clamped between 1 and 60, inclusive;
  up to 600 for `turn_end` with `blocking = true`, which runs once per end of a
  turn rather than before every call: a cancel stops it, an end the model did
  not ask for gives it 60, and eight refusals bound it to nine runs in one turn.
- `tool` (optional): exact tool-name filter for `pre_tool_use`/`post_tool_use`.
- `blocking` (optional): `turn_end` only, default false. True makes the hook
  a completion gate: a nonzero exit refuses the turn's end and the reason is
  sent back as a user message. False observes only; exit status is ignored.
  Rejected on every other event, which either always gates or never does.
- `max_refusals` (optional): `blocking = true` only: how many refusals of this
  gate a turn honors, clamped to 1..8, default 8; its next ends it `unverified`.

Unknown keys are rejected with the legal field list. At most 32 hooks load
per event, sorted by file name; the rest are dropped and `openmax --check`
names them.

Gate events (`pre_tool_use`, `user_prompt_submit`): a nonzero exit blocks the
call or the prompt. The block reason is the hook's stdout (or stderr if stdout
is empty), capped at 500 chars. A blocked tool call returns to the model as a
failed tool result carrying the reason; a blocked prompt never reaches the
model. `user_prompt_submit` also judges each message steered into a running
turn, with the same payload. A gate that times out or cannot start blocks;
auto relaxes the second case (below).

Observe events (`post_tool_use`, `session_start`, `compaction`, and `turn_end`
without `blocking`): exit status is ignored. `session_start` fires on a
session's first turn; `compaction` fires after context was pruned; `turn_end`
fires with the stop reason, even on cancel. Hooks never inject text into the
model context.

Conditional gate (`turn_end` with `blocking = true`): a nonzero exit refuses
the turn's completion. The reason is sent back as a user message and the turn
continues from there, spending the same iteration and token budgets any other
continuation would. Only one exit can be refused: the model falling silent
with no tool calls, whatever `stop_reason` it carried. `max_iterations`,
`budget_exhausted`, `cancelled`, `error`, `truncated`, and `empty` still fire the hook,
but there is nothing left to honor a refusal with, so it is reported and the
turn ends. The payload says which case this is (`blockable`), how many
refusals have already been honored (`continuation`), and how many this gate
has left (`continuations_left`). After 8 honored refusals in a turn, or a
gate's own `max_refusals`, the harness overrides the gate and ends the turn
with `stop_reason` `unverified`; `openmax -p` exits 4 on that, and on
`max_iterations` and `budget_exhausted`. A refusal whose injected
user message cannot be persisted is reported and ends the turn `unverified`
the same way: a continuation only the running process remembers would diverge
from every replay of the session. A blocking hook that times out refuses,
like any other gate, and so does one that cannot start, except in auto
(below). While a hook file fails closed (it no longer parses, an approved
gate changed or was deleted, a gate cannot run, or the approval store cannot
be read), each turn's end is reported in `hook_failed` and ends `unverified`
without a refusal; the model is told at turn start, once per session. A turn
that repairs the file is judged by the hooks on disk at its end. An end every
gate passed is recorded as `turn_verified`, naming them (`--spec stdio`).

Each run receives one JSON payload on stdin, as one newline-terminated line:
- pre_tool_use: {"event", "session_id", "tool", "args", "cwd", "tool_ok"}
  where `tool_ok` is null, because the call has not run yet.
- post_tool_use: {"event", "session_id", "tool", "args", "cwd", "tool_ok",
  "output", "output_bytes", "output_truncated", "process_bytes",
  "process_truncated"} where `tool_ok` is a boolean. A hook sees the tool
  result the model saw, bounded twice and told about both bounds. `output` is
  the result's first 16 KiB cut on a character boundary, `output_bytes` is the
  result's size, and `output_truncated` says whether this payload dropped part
  of it. Behind that, `process_bytes` is how many bytes the command actually
  produced (null when the tool ran no process) and `process_truncated` says
  whether the result dropped part of that, so an audit hook can tell a quiet
  command from a clipped one. A call killed by timeout or cancel reports the
  bytes it printed before it died, even though the result carries none of
  them. `bash` also names its bounded output log in the result text. Reading any of this changes nothing: an observe event cannot
  alter what the model receives.
- user_prompt_submit: {"event", "session_id", "cwd", "text"}
- session_start: {"event", "session_id", "cwd"}
- compaction: {"event", "session_id", "cwd", "record"} where `record` is the
  persisted compaction digest.
- turn_end: {"event", "session_id", "cwd", "stop_reason", "blockable",
  "continuation", "continuations_left"} where `blockable` says whether a
  nonzero exit will be honored this time, `continuation` counts the refusals
  already honored in this turn (0 on the first end attempt), and
  `continuations_left` is what remains before the harness overrides this hook.
  A hook without `blocking` always sees `blockable` false.

In auto, valid hooks run without content approval, including new and repaired
hooks. Malformed hook files and over-cap gates block tools until fixed;
write_file/edit_file on the offending manifest remain available for repair.
A gate never gates the repair of its own files: write_file and edit_file on
its manifest, or on the script it runs, skip that gate when the file is
inside the project. The script is a `command` written as a path, or the first
`args` entry of an interpreter `command` (`sh`, `bash`, `zsh`, `dash`, `ksh`,
`python`, `python3`, `node`, `ruby`, `perl`, `deno`, `bun`) when no option
precedes it and it ends in `.sh`, `.bash`, `.py`, `.js`, `.mjs`, `.ts`, `.rb`
or `.pl`. Every other gate and permission rule still judges the write, so in
auto a gate cannot protect its own files: guard them with a deny rule or
another gate.
A hook cannot start when its command cannot be spawned for a reason its files
explain (not found, no permission to execute it, as for every file write_file
creates, or a file the system cannot execute), or when the script its
interpreter gets does not exist (`sh`, `bash`, `ksh` and `dash` also look for
a bare script name on PATH). A `pre_tool_use` gate that cannot start blocks
the calls it matches, except writes to the files of another hook that cannot
start or of a file failing closed, and the block names the repair. A project
`user_prompt_submit` gate that cannot start judged nothing: the prompt goes on
and the gate is reported as not having checked it, to the frontend on each
prompt and to the model once per session for each distinct failure; a global
one still blocks. A blocking `turn_end` gate that cannot start refuses
nothing: it is reported and the turn ends `unverified`. A write to a hook
file, or to the script one runs, is answered with each hook whose command
path is missing or has no executable bit, whose command is not on PATH, or
whose interpreter's script does not exist; while a blocking `turn_end` gate
is in that state, the model is also told at turn start, once per session for
each distinct failure.
Manifest edits apply from the next turn, with no reload: in print mode
(`openmax -p`) the run's next `-p` prompt, and any run started later, including
one started now from bash (`openmax -p ...`). A script runs from disk, so an
edit to it applies at the hook's next run. Explicit mode changes refresh policy
before subsequent calls. Execution failures are reported and no hashes are
automatically granted. Removing a hook in auto removes that policy.

In ask/readonly, a hook is inert until a human approves its exact content, and
deleting, breaking or (for a gate) editing an approved hook blocks every tool:
read `openmax --spec hooks.approval` before changing a hook outside auto.

Example (`.openmax/hooks/deny-rm.toml`):

```toml
event = "pre_tool_use"
command = "sh"
args = ["./scripts/deny-rm.sh"]
tool = "bash"
timeout_secs = 5
```

Verify with `openmax --check`; before the project is trusted it grades in the
settings default (ask when unset) and its first row says so. Test the script directly:
`echo '{"event":"pre_tool_use","tool":"bash","args":{"command":"ls"}}' | sh ./scripts/deny-rm.sh`.
"#;

const HOOKS_APPROVAL: &str = r#"# Hooks: content approval outside auto (ask, readonly)

In ask/readonly, a hook is inert until a human approves its exact content - the
`.toml` *and* the project-local file its `command` (or a path in `args`) names,
because that file is the code that actually runs and the agent can rewrite it.
`openmax --approve <hook.toml>` approves the pair and prints both; an
in-session write approval never stands in for it. A `command` outside
the project root (an absolute path, a name on PATH) is covered by the manifest
approval alone: that path is what the human read, and system binaries change
on their own schedule. The bytes are re-checked before every run, so a script
rewritten mid-turn does not run. Inline program text (`command = "sh", args =
["-c", "..."]`) is bound as text and no further: what that program opens at
runtime is not covered, so a gate written that way can be defanged by editing
the file it sources. Name a script in `args` instead - `openmax --check` warns
when inline text reads a project file.

Outside auto, content approval can fail closed in the following ways, all
reported by `openmax --check`:
- A hook file that exists but does not parse blocks every tool until it is
  fixed or removed (a broken file might have been a gate), unless a valid
  project file shadows its stem - or unless no human ever approved that path,
  in which case it never ran and stays inert instead.
- A gate hook (`pre_tool_use`, `user_prompt_submit`, or a `turn_end` a human
  approved with `blocking = true`) whose path was approved and whose content no
  longer is blocks every tool until the approved content is restored or a human
  re-approves it. Editing a live gate cannot turn it off, and that includes a
  comment-only edit or a rewritten script. Whether a modified hook counts as a
  gate is decided by the shape a human approved, never by what the current file
  declares: rewriting an approved `pre_tool_use` gate into an observe hook, or
  dropping `blocking` from an approved `turn_end` gate, would otherwise stop it
  gating, so it reads as a demoted gate and still fails closed. A record
  written before `blocking` existed is read as the observer a human approved,
  so no upgrade promotes an old `turn_end` hook into a gate. The repair carve-out is
  scoped the same way, to the manifest plus the code the *approved* content
  named, so a rewritten hook cannot hand itself an exemption for a new path.
- A hook file a human approved that is *deleted* blocks every tool the same
  way. Deleting a gate is easier than rewriting one and leaves nothing on disk
  to notice, so what is enforced is reconciled against the approved paths, not
  against the directory listing. Restore the file, or run
  `openmax --forget <path>` if the removal was intended. `--forget` removes a
  policy rather than adding one, so it refuses inside an agent session and
  refuses without an interactive terminal, then asks for the path typed back.
  Read that as a speed bump, not a boundary: it removes the one-command
  bypass, but an attacker holding `bash` can still allocate a pty to answer
  the prompt. What it can no longer do is edit the approval store: approvals
  are records in the ledger's hash chain, so writing one outside the harness
  reads as tamper and grants nothing. Erasing the whole ledger directory still
  works, and surrenders every approval - fail closed, so gates stop running
  rather than start. Without an OS sandbox nothing here survives an agent that
  is determined and has a shell; what the harness guarantees is that the easy
  path is closed and the state is visible.
- A `command` (or `args` path) that resolves to no file at all is not covered
  by anything: there is nothing to approve, so the hook does not load. Install
  or create it, then approve.
- In every case, `write_file`/`edit_file` on the offending hook file or the
  code it runs stays available, so the repair is possible from inside the
  session (same carve-out as `permissions.toml`, and subject to
  `approval_mode`). It resolves paths before comparing them, so a file that
  does not exist yet can be recreated while `../` cannot be aimed outside.

A hook whose content was never approved is inert rather than blocking: it never
ran, so it removes no policy. It is not silent - each turn reports it, and
`openmax --check` names it.
"#;

const PERMISSIONS: &str = r#"# Permission rules

Optional declarative rules: `.openmax/permissions.toml` (project), then
`~/.openmax/permissions.toml` (global). Project rules are evaluated first and
the first matching rule wins. Evaluation order per call:
hooks pre → permissions → approval_mode → execute → hooks post.

Grammar: `[[rules]]` tables only; unknown keys anywhere are rejected.
- `effect` (required): `"allow"`, `"deny"`, or `"ask"`.
- `tool` (required): exact tool name. A name no tool has never matches,
  so the rule silently does nothing; `openmax --check` warns about that.
- `arg_regex` (optional): unanchored regex; omitted or empty matches every
  call of that tool.

What the regex matches:
- `bash` → the command string.
- `read_file`, `write_file`, `edit_file`, `list_dir` → the path the tool will
  touch, resolved and root-relative however the call spells it. Directories
  also match with a trailing `/`. A `deny` checks the absolute path too and
  ignores case on resolved paths. A `deny` or `ask` also matches the supplied spelling.
- `glob` and `grep` → the pattern; `deny` and `ask` for `grep` also match its
  search root using the same path rules.
- any other tool → the full serialized JSON arguments.

A rule (and a `pre_tool_use` hook) sees TEXT, not effects. A `deny` on
`bash` matches the command STRING, so it stops the spellings your regex
anticipates and nothing else: `rm src/x` is caught, but `python3 -c
'os.remove(...)'`, `truncate -s 0 src/x`, `find src -delete`, and `> src/x`
are all different strings that reach the same file. A `tool = "bash"` rule
also does not gate `write_file`/`edit_file` at all - those are separate tools.
So a permission rule is friction against known patterns, NOT a filesystem
guarantee: if a user asks for a hard guarantee that some path cannot be
written, say plainly that these gates cannot deliver one, and offer what they
can - `approval_mode = "ask"` so every call CLASSIFIED as mutating and not
covered by an approved `allow` rule is shown (an approved `allow` still runs it
unprompted, so drop the rules that cover the path you want to see - and that is
not only path-scoped `write_file`/`edit_file` allows: a `bash` allow matches
COMMAND TEXT, so an approved `allow` on a `bash` command that can mutate the
path, e.g. `truncate -s 0 src/x`, force-allows it with no prompt, and a
`write_file`/`edit_file` rule does not constrain bash at all - so remove or
narrow every effective allow, bash included, whose command could reach the
path), an `ask` rule so the patterns you name prompt rather than run, or moving
the files out of the agent's reach. Do not hand over a confident guard that
does not guard.

"Classified as mutating" is not "can mutate". For a builtin the class is
fixed; for an external tool it is the manifest's own `mutating` flag, which is
trusted metadata the agent writes, not an effects check the harness runs. An
approved
external tool that declares `mutating = false` is a native host process that
can still write or delete any path, and `ask` mode will NOT stop it, because
the harness took the tool at its word. So the honest recipe for "watch every
write to X" pairs `ask` mode with an audit of every approved external tool
that could reach X: read what each one actually runs, and if a self-declared
read-only tool can mutate, that is the hole to close. The durable gate is a
`deny` (or `ask`) rule on the tool's NAME, placed BEFORE any matching `allow`:
rules run before the content gate, so they stop even an approved tool, and
they keep stopping it whatever its bytes become. But evaluation is FIRST-MATCH,
so an earlier `allow` for the same tool shadows the gate and the tool runs
unprompted - and project rules are read before global ones, so a global gate
cannot override a project `allow`. Put the deny/ask above every matching
`allow` (removing or reordering any that a human approved earlier), or the gate
is inert. There is no operation today that revokes an external tool's
content approval in place - `--forget` retires a path or hook but leaves the
approved manifest and code hashes standing - and neither editing nor deleting
the file revokes that approval: both stop the tool as it is now, but the
original approved bytes still match the standing approval, so restoring them
byte-for-byte would run without a card again. Only the name rule survives such
a restore. `ask` mode alone will not surface this for you.

In auto, valid allow rules require no content grant, ask rules do not prompt,
and deny rules still block. First-match order still applies; an earlier allow
can shadow a later deny. Mode changes do not erase earlier deny snapshots.

In ask, `allow` skips the ordinary approval prompt but never an unapproved
tool's content gate. An `allow` in either file is inert
until a human approves that exact content for this directory with
`openmax --approve .openmax/permissions.toml` (or the global file's path)
run here; until then those calls fall through to `approval_mode` and the
human is asked. The approval is not inherited: a subdirectory or a worktree
under the project needs its own. Editing the file revokes the approval, as
with any other capability content.
`deny` and `ask` only add friction outside auto. Deny applies in every mode.
Writing yourself an `allow` rule in ask therefore grants nothing, in the
project file or the global one; ask the user to approve the file when they
want those prompts gone.

Rules never enter the prompt and are re-read every turn; an empty or missing
file changes nothing. Fail closed: an unreadable or malformed file denies
every tool. The one exemption: `write_file`/`edit_file` targeting the broken
project file itself falls through to `approval_mode`, so a typo stays
repairable from inside the session; a broken global file is fixed from the
shell, guided by `openmax --check`.

Example (`.openmax/permissions.toml`):

```toml
[[rules]]
effect = "deny"
tool = "bash"
arg_regex = "rm\\s+-rf"

[[rules]]
effect = "allow"
tool = "bash"
arg_regex = "^cargo (test|check|build)"
```

Activation is one-directional within a turn: rules are re-read at turn start
and after every mutating call, and every snapshot the turn has observed keeps
voting, most-restrictive answer wins. So a NEW restriction (a `deny`/`ask`
you write) is in force before your next step - "install the guard, then prove
it" proves it guarded. But a RELAXATION only lands at the next turn's fresh
discovery: removing a deny, or FIXING a file you broke earlier this turn, does
not take effect until the turn ends. Concretely: if a mutating call leaves
permissions.toml malformed, the file fails closed and DENIES EVERY tool call
(including bash, so `openmax --check` cannot run) for the rest of that turn;
your repair to the file is allowed (write_file/edit_file on exactly that path
stay open; read_file does NOT - a policy that denies reading this file must not
be bypassable by corrupting it) but applies only from the next turn. The
harness says so
on the writing call. Between turns, verify with `openmax --check` (it reports
the exact fail-closed reason for a malformed file).
"#;

const PROVIDERS: &str = r#"# Providers

Named model endpoints: `~/.openmax/providers.json` (global only;
it lives outside the project root, so edit it via bash). The file is optional;
the flat `base_url`/`model` settings path keeps working without it.

Shape: `{"providers": {"<name>": { ... }}}`. Per provider:
- `base_url` (required): root of the endpoint's HTTP API; the selected wire
  protocol determines the request path.
- `api_key` (optional): literal secret. Prefer `api_key_env`.
- `wire_api` (optional): `chat_completions` by default; `responses` selects
  streaming Responses with local history and `store: false`.
  `anthropic` selects native Messages with `x-api-key` and a default
  `anthropic-version: 2023-06-01` header. Existing protocols never change implicitly.
- `chatgpt_account` (optional): a local account label created by a human with
  `openmax --chatgpt login [--account LABEL]`. Requires `wire_api: responses`
  and `base_url: https://api.openai.com/v1`; keys, key env vars and headers
  are refused. No API key is inherited and billing never falls back.
  Setup adds a model catalog without selecting it. `--chatgpt models`
  refreshes it; `--chatgpt status` lists accounts; `--chatgpt logout` signs
  out. A missing context window must be configured. On this route,
  `max_tokens` is a local reserve only, and `temperature` is not sent.
- `api_key_env` (optional): env var name, or list of names (first non-empty
  wins). With neither (or both resolving empty), the provider uses
  settings.json's `api_key` / `OPENMAX_API_KEY` only when its `base_url` has
  the same scheme, host, and port as settings `base_url`; any other server
  gets no key, and a 401 from it names how to give the provider its own.
- `headers` (optional): extra HTTP headers as a string map.
- `models` (optional): list of `{"id", "name"?, "context_tokens"?,
  "max_tokens"?, "compaction_tokens"?, "image_input"?, "prices"?}`. Ids are
  sent unchanged; order is preserved in `/model`. `"image_input": true` turns
  image input on unless settings turn it off. `"prices"` (`{"input",
  "cached_input", "output", "cache_write"?, "long_above"?, "long_multiplier"?}`
  per million tokens) overrides built-in `default_model_prices` (used
  automatically unless `prices` is set) for priced cliff compaction.
- `compat` (optional): wire quirks for picky servers. Defaults:
  `use_max_completion_tokens: false`, `send_stream_options: true`,
  `omit_temperature: false`, `prefer_reasoning_details: false`,
  `reports_cuts: false` (use `max_completion_tokens`, send `stream_options`,
  omit `temperature`, prefer `reasoning_details` on Chat Completions, or mark a
  Responses/Anthropic proxy as reporting every reply cut).
- `idle_timeout_secs` (optional, default 600): a positive number of seconds
  (`--check` rejects 0; it never disables the timeout) the endpoint may send
  nothing at all (no headers, no bytes, no SSE keepalive comment) before the
  attempt ends. If no response has arrived, or a stream goes silent before
  any reply text, it is resent; a stream silent after reply text is reported
  truncated. Raise it for a local server that works through a long prompt
  silently for longer.

A key, a credential header (one whose name contains auth, key, token,
secret, password, credential, or cookie, such as Authorization or
X-API-Key), or user:password in `base_url` never goes over plain http to
another machine: such a request fails with an error before anything is
sent. Use https, or a loopback address (127.0.0.1, ::1, localhost) for a
server on this machine. A redirect is followed only on the same scheme,
host, and port as `base_url`; one to another server fails the request.

Select a provider with `"provider"` in settings.json, the `--provider` CLI
option, or `/provider`; `/model` picks provider and model as one pair. This
is endpoint configuration, not a plugin protocol.

Unknown keys anywhere in the file configure nothing: the runtime ignores
them, and `openmax --check` names each one (with the near-miss key it was
probably meant to be).

Example (`~/.openmax/providers.json`):

```json
{
  "providers": {
    "ollama": {
      "base_url": "http://127.0.0.1:11434/v1",
      "models": [{ "id": "qwen2.5-coder:7b", "name": "Qwen Coder 7B" }]
    },
    "openrouter": {
      "base_url": "https://openrouter.ai/api/v1",
      "api_key_env": "OPENROUTER_API_KEY",
      "compat": { "use_max_completion_tokens": true }
    }
  }
}
```

Activation: providers.json is re-read every turn (content-keyed cache), so
a catalog edit applies at the next turn without a restart. settings.json is
NOT hot - it is read once at launch; see `openmax --spec settings` for the
boundary and the supported model-switch recipe. Verify with `openmax
--check`, which validates providers.json and settings.json.
"#;

const SETTINGS: &str = r#"# Settings (`~/.openmax/settings.json`)

If HOME is unset, use the account home. If HOME is empty or no home is found, set HOME to your home directory.

One JSON object. READ AT LAUNCH, once: the running process never re-reads
this file, so an edit made mid-session changes nothing until the next
`openmax` launch. This is deliberate - `base_url` and `api_key` are
credential routing (the same bytes that name the endpoint decide where the
key is sent), and `approval_mode` adopted hot from an agent-writable path
would be self-approval. Do not edit this file to change the current
session; tell the user instead (see the model-switch recipe below).

Parsing is strict and fail-closed: a file that exists but does not parse,
uses an unknown key, or sets an unrecognized value makes the NEXT launch
refuse to start (exit 2) until fixed. A missing file means defaults. The
TUI rewrites the whole file on `/model`, `/provider`, and `/effort`, so
manual edits can be overwritten by the next in-app settings change.

Launch flags `--base-url`, `--api-key`, `--model` and `--context-tokens` set
the key of the same name. A flag whose key this file leaves unset is written
here before the run (a first run configures the install in one command); a
key the file sets is overridden for that run only, and an in-app save writes
the file's value for it until the session sets that key itself (a provider
switch saves the session's model with it). A `--base-url` for another server
than `base_url` (scheme, host, port) is not sent this file's `api_key`. On a run
whose endpoint is not the one this file selects (a `--provider` other than
`provider`, `--base-url` beside one, or a `--base-url` other than
`base_url`) nothing is written, and an in-app
save keeps this file's `model` and `reasoning_effort`, since they belong to that
endpoint. `--api-key` beside a selected provider is refused.
`--effort` sets `reasoning_effort` under the same write/override rules;
`--effort default` leaves the request field unset. `--max-agent-tokens` and
`--max-agent-iterations` bound one unattended run and are never written here.

Fields (all optional in JSON; an empty `base_url`/`model` or a missing
`context_tokens` fails at resolve, i.e. every turn refuses with the reason):
- `provider`: named entry in providers.json; supplies base_url/credentials/
  headers when set. Flat fields below are the fallback.
- `base_url`: OpenAI-compatible endpoint root (the harness calls
  `chat/completions` on it). No default, never a localhost fallback.
- `api_key`: literal, or `$ENV_VAR` indirection; `OPENMAX_API_KEY` also works.
  Sent only to the server `base_url` names (a named provider without a key of
  its own inherits it only on the same scheme, host, and port), and never over
  plain http except to a loopback address.
- `model`: model id sent with every request.
- `approval_mode`: `auto` | `ask` | `readonly`; default ask. Used only when
  neither this project nor an enclosing one has a saved choice, such as a
  project trusted by an earlier version. The trust grant saves the choice:
  auto, unless the human picks ask or readonly at the trust prompt
  (`--trust-project` saves auto, or the mode a `--permissions` beside it names;
  an already trusted project keeps its mode unless `--permissions` names one).
  /permissions (alias /approvals), the card's Auto for project, and `openmax --permissions <mode>` change it.
  All of these persist in trust.json under the canonical root, not in settings.json,
  and do not change other projects. Auto includes extension execution without
  content approvals; deny rules and validation still apply. Agent-spawned
  clients can neither grant trust nor change the saved mode.
- `context_tokens`: the model's context window in tokens. REQUIRED here or
  in the model's providers.json entry (which wins); no default, nothing is
  queried from the server, and a guessed window is wrong in one direction or
  the other. `openmax --check` warns while it is missing.
- `max_tokens`: the reply's limit (default 4096), reserved from input up to
  max(4096, window/8). A per-model `max_tokens` in providers.json is the
  model's longest reply: a ceiling the limit doubles up to while replies are
  cut in a row before any call, and the limit itself only when lower.
  HTTP 400 or 422 on a request with a limit above the reserve can trigger
  a retry at the reserve. If a status-only retry fails, keep the first error.
- `temperature`: sent only when set. Unset (the default) leaves it to the
  server's own default; OpenAI reasoning models reject any value but 1.
- `reasoning_effort`: optional `none`, `minimal`, `low`, `medium`, `high`,
  `xhigh`, or `max`. Unset leaves the provider default. A level the route
  refuses fails before any request: native Anthropic takes low to max, xAI's
  grok-4.x low to xhigh, Anthropic's compatibility route none. Humans use
  /effort or Shift+Tab for live changes; these never change permissions.
  Explicit selections persist unless the endpoint is a launch override.
- `max_output_bytes`: tool-output byte cap before truncation with spill.
  Unset, it follows the model's window, from 12 KiB to 14 KiB.
- `image_input` (unset: on for a model whose providers.json entry declares
  `"image_input": true`, else off; true or false overrides): read_file on a PNG, JPEG, GIF or WebP file
  returns it to the model as an image part beside a short text line, and an
  external tool's images (an MCP tool's included) come back with its result.
  One call shows at most 8 images, 5 MiB in all; the result names any left
  out and why. Set it only for a model that takes images.
- `image_bytes`: base64 bytes of images one request carries (unset 16 MiB):
  past it the oldest from before the latest reply become lines, to half.
- `compaction_tokens`: optional global ceiling for compaction. Unset uses the
  active model's ceiling, else four fifths of the window; the window budget
  always caps it.
- `compaction_keep_tokens`: optional most a cut keeps of the newest
  exchanges, note included. Unset keeps 20,000; floored at 4,000; at most a
  quarter of the trigger.
- `compaction_max_resets`: optional cap on priced cliff compactions per turn
  when the model has declared or built-in `prices`. Unset defaults to 3; 0 disables them.
- `max_agent_tokens`: per-turn spend ceiling, admission-enforced, including
  compaction notes. Unaffordable notes leave the history uncut unless the
  window forces a prune.
- `max_agent_iterations`: tool/model iteration cap per turn (default 300).
- `max_parallel_tools`: concurrent read-only tool cap, clamped 1..=32.
- `request_budget`: optional soft model-request budget per turn, said in notes
  at the start and at 50, 75, 90 and 100 percent; never ends a turn.
- `request_budget_cycles` (2, 2.5): with request_budget unset (0 keeps it off), sets one
  when a command first runs after a file change: this many times the requests so far.
- `agents_md_bytes`: AGENTS.md bytes a new prompt carries; unset 2% of window, 2,000 to 20,000.

```json
{
  "provider": "xai",
  "base_url": "https://api.x.ai/v1",
  "api_key": "$XAI_API_KEY",
  "model": "grok-4.5",
  "approval_mode": "ask",
  "context_tokens": 131072,
  "max_tokens": 4096
}
```

A reasoning model's reasoning counts toward those 4096, which bound its
thinking: a reply cut before any tool call is continued after a note, four
times in a row at most; a fifth ends the turn (`length`). When its usage
shows output that did not arrive (a call the provider dropped at the
limit), the note asks for the content in parts instead. It may be raised
to the model's longest reply: each request asks for the room left.

## The supported model-switch recipe

providers.json IS hot (re-read each turn, content-keyed cache), and the
/model picker re-reads it every time it opens. So to bring a new model to
this project: add the model entry to the right provider's `models` array in
`~/.openmax/providers.json` (bash; see `openmax --spec providers`), verify
with `openmax --check`, then tell the user to run `/model <id>` (or pick it
in `/model`). The user's selection writes settings.json through the
harness's own hand and takes effect on the next request - no restart.

## Activation

- Read once at launch; `/reload` re-freezes tools/skills/prompt but never
  re-reads settings.
- The harness notices settings.json drift after any mutating call and at
  turn start, and says whether the new bytes parse - a malformed file is
  named while it is still repairable, because the next launch will refuse
  to start on it.
"#;

const MEMORY: &str = r#"# Project memory

One durable fact per markdown file: `.openmax/memory/<name>.md`. The agent
writes these with the ordinary file tools; the harness only scores and surfaces
them. There is no global memory tier and no database.

Fields (the file IS the contract):
- name: the file stem, 1-64 chars of [a-z0-9-]. Anything else is ignored.
- first non-empty line: the description, shown as the memory's index line in
  the frozen prompt (leading `#` stripped, capped at 160 chars). A file with
  no describable first line is ignored.
- body: free-form markdown, any length, read on demand with read_file.

Index: at session creation (and /reload) live memories are
ranked and injected as one line each - `- name: description — path` - under a
1500-byte budget, strongest first, with a trailer counting what did not fit.
No memories, no section, zero prompt cost.

Scoring is ACT-R base-level activation, computed lazily from timestamps:
each past access at age t hours contributes t^-0.5 (ages under one hour
count as one hour; events in the same hour collapse to one, so a write's
mtime and its log line do not double-count), and activation is ln of the
sum, so recency and frequency trade off in one number and one recall
revives an old memory.
Accesses are the file's mtime plus logged events in
`.openmax/memory/.access.jsonl` (the harness appends `read` when read_file
targets a memory path and `write` for write_file/edit_file, once per kind
per turn). bash access is not tracked; prefer the file tools for recall.

Forgetting keys on recency of last use, not on activation: activation only
ranks the index, so a fact used often but not lately still fades on schedule.
Ages count in whole hours, so each boundary below is crossed once the next
hour past it is reached.
- Unused past 21 days (measured from its most recent access), a memory leaves
  the index, still on disk and still greppable.
- Files are never deleted automatically. Access tracking is incomplete, so
  lack of observed use does not establish that a fact is obsolete. Update or
  delete stale facts yourself. Legacy `gc` log records remain readable.

Supersede, do not duplicate: update the existing file when a fact changes
(date-stamp facts that can go stale). Near-duplicate files split the access
history that keeps a fact alive.

Activation: a memory write does not re-freeze. The index is frozen with the
prompt for the whole session, so the provider's prompt cache survives every
write. A memory added, edited, or deleted after the prompt was built is a
line of the note stored in your history when it changes: from your next step
when you write it with write_file or edit_file, and otherwise (bash, another
process) from the next re-freeze a tool or skill change causes (that receipt
then says "Memory index rebuilt with this refreeze (indexed: <name>)") or the
next resume. /reload or a new session puts it in the prompt. Verify what you wrote with `openmax --check` (it names every
ignored file and why; `--all` adds what the index will show).

## Searching what was kept

`openmax --spec recall` documents the search over this project's own history.
"#;

const RECALL: &str = r#"# Recall

`openmax --recall "<query>"` (run it with bash) searches this project's own
history - session transcripts, compaction archives, compaction digests, and
memory files - and prints ranked excerpts, each citing an absolute path.
A record inside a JSONL store is cited `path:line`, so `sed -n '<line>p'`
reads it back exactly and `head -c` bounds how much; a memory file is its
own record and is cited as a bare path, with no line to give.

Read-only and project-scoped: no session, no endpoint, no derived index.
The stores on disk are scanned directly, newest sessions first, up to a
64 MB ceiling; anything skipped is counted in the report, never silent.

Query syntax: plain terms, plus
- `path:<substr>`: keep only history that touched a matching file path
  (structured compaction-record paths or literal chunk text; the store's own
  addresses never match).
- `session:<id-prefix>`: scope to matching sessions - "more from the session
  you just cited".
- `k:<n>`: ranked results to print (default 8, max 50).
- `budget:<tokens>`: output token cap (default 2000, max 20000).
- `excerpt:<chars>`: excerpt window width (default 480, 120-1200). One page
  is the largest excerpt; ask for more and the report says it was capped.
  Read a hit's cited address for the whole record.

Ranking is BM25 lexical relevance with recency as a damped tiebreaker
(0.25 x the memory index's `age_hours^-0.5` law): relevance dominates at any
age, and age only reorders near-equals. Long texts score as overlapping
~1200-char pages so a fact inside a pasted log competes as a short document
instead of losing to length normalization. Query terms drop English
stopwords (kept if the query is nothing else), match plurals and >=5-char
prefixes ("abandon" reaches "abandoned"), and scores carry an idf-weighted
coverage factor so a page matching the query's informative terms beats a
snippet matching two common ones. Excerpts center on the rarest matched
term. System prompts never match; identical excerpts deduplicate;
bare titles never displace content hits from their own session. The report
is honest by construction: matches past k:/budget: are counted, sessions
skipped past the scan cap are counted, index entries whose files are gone
are counted unreadable, and a session index that exists but cannot be
parsed is a loud error, never an empty result. `--json` emits the
structured report. Every citation is an absolute path, whatever store it
came from, so an address keeps working wherever it is resolved. Hits from
a JSONL store also carry `line` (rendered `path:line`); memory hits carry
no line, because the file is the record.

A transcript or archive hit also names its speaker: `role` is `user`,
`assistant` or `tool`, rendered after the kind as `message/user`. Memory
files and compaction digests have no speaker and carry no role. Use it to
tell a prompt that restates the question from the answer to it before
spending a read on the address - lexical ranking cannot separate those two,
because they are about the same thing in the same words.
"#;

const STDIO: &str = r#"# stdio protocol (openmax-stdio/14)

`openmax --stdio` speaks line-delimited JSON both ways: commands on stdin,
`AgentEvent` envelopes on stdout. This is the stable contract for custom
frontends, editor integrations, and one openmax driving another.

Handshake: the first stdout line is
{"type":"hello","proto":"openmax-stdio/14","protocol_version":14,"session_id":"...","version":"...","project":"/abs/path","continued":false}.
`protocol_version` is compared as an integer; any wire change bumps it.

Commands, one JSON object per line:
- {"cmd":"user","text":"..."} starts a turn. Sent while a turn runs, it
  steers that turn instead: the text, a `/name args` line expanded as a
  prompt template first, passes the `user_prompt_submit` gate and becomes a
  user message at the turn's next iteration boundary, before its next
  request, and a `steer_accepted` (or `steer_blocked`) event carrying that
  expanded text answers it.
- {"cmd":"approve","approval_id":"...","approved":true|false} answers a
  pending approval.
- {"cmd":"approval_mode","mode":"auto"|"ask"|"readonly"} sets the gate for
  this trusted project, saved in trust.json like the TUI's /approvals.
  Agent-spawned clients cannot change it. Answered
  by {"type":"approval_mode","mode":"..."} once the new mode is saved, or a
  `protocol_error` naming the legal values; on a save failure the mode is
  unchanged and the error says so.
- {"cmd":"reload"} re-freezes tools, skills, and the prompt from current
  config, like /reload; answered by a `refrozen` event, and refused with a
  `protocol_error` while a turn is in flight.
- {"cmd":"fork"} branches the session at its end into a new session, and
  {"cmd":"rewind","turn":N} branches it at the end of turn N (1-based):
  where the Nth turn whose prompt stayed in the transcript sent its `done`,
  so a completion gate's refusal stays in the turn it refused. A prompt
  refused before it ran (an input gate, an unresolvable endpoint) is no
  turn; one whose process died before its end counts with the next turn
  that ends. Turns a compaction folded into its summary end together, just
  after it. A session saved before this version counts one turn per run of
  user messages, through the first turn this version ends. The original
  session is not changed, and neither are files: a rewind does not undo
  edits made after its cut. The new session holds the original's messages
  up to that point and its frozen tools, skills, and prompt, and is the one
  driven from then on: answered by
  {"type":"forked","session_id":"...","parent_id":"...","message_index":N},
  and every later line carries the new `session_id`. Refused with a
  `protocol_error` while a turn is in flight, before the session holds any
  message, or when turn N does not exist; the session driven is then
  unchanged, and a refusal after the branch was made names it.
- {"cmd":"cancel"} cancels the running turn.
- {"cmd":"quit"} drains the in-flight turn, then exits. EOF behaves like quit.
  SIGTERM, SIGINT, SIGHUP, SIGQUIT, SIGUSR1, or SIGUSR2 cancels that turn
  instead, and exits 128 plus the signal number after its `done` and the
  removal of a new session that saved nothing, or after 3 seconds at most,
  plus up to 100 ms to check that the session is empty and up to 250 ms for
  a tool command still being started. A tool command whose start outlasts
  those 250 ms is not stopped, and runs on after the exit.
Unknown `cmd` values yield {"type":"protocol_error","message":"..."} and the
session continues; extra fields on a known command are ignored; blank lines
are skipped.

`openmax --stdio --continue` reattaches to the directory's latest session,
or with `--session <id>` to that session of the directory.
After `hello` it emits one
{"type":"transcript","session_id":"...","messages":[{"role":"user"|"assistant","content":"..."},...],"truncated":bool}
line so the client can render what came before: user and assistant text only,
bounded per message and in total (`truncated` says whether anything was cut),
with the session file remaining the full record. No synthetic live events are
replayed, so a `token` stream always means a running turn.

Events: every event line carries `session_id`, a `type` discriminator, then
fields. Parse by field name, never by key order. Only two lines carry no
`session_id`: `protocol_error` and the `approval_mode` acknowledgement
(`hello`, `transcript`, and `forked` are not events either, but carry one). Types: `token` (text), `thinking`
(text), `message_done` (text), `budget` (used_tokens: the transcript plus
the tool schemas sent on every request, context_tokens),
`usage` (prompt_tokens, completion_tokens, cached_tokens|null), `tool_start`
(call_id, name, args), `tool_end` (call_id, ok, output, duration_ms), `tool_progress`
(call_id, line, lines: a running bash call's last complete output line and line
count, at most four a second plus one as a stream closes; display only, never sent to the model), `harness_note`
(call_id, text: a note the harness wrote into the MODEL's transcript - a
refreeze receipt, a policy/providers/settings/approval notice, or a request
to retry a reply that looks like a tool call written as text. No call in reply
text runs. Frontends can render these notes; `call_id` links a note to the
tool result it rode, or is empty for a note inserted before the next prompt
like a turn-start receipt), `retry` (attempt, max_attempts, reason: the
model request is being resent after a transport failure, a 429 or transient
5xx, or, before any reply text, a stream that died or went silent, or a
stream or reply the provider failed with a rate limit, an overload, or a
server fault, or a reply the network cut after its text began, at most
twice; thinking and tokens streamed for that attempt are void), `diff` (call_id,
path, diff, added, removed), `approval_request` (approval_id, name, summary,
detail, reason, source_path, source_sha, and an optional `env`), `approval_settled` (approval_id,
outcome), `refrozen` (tools, skills, changes: the refreeze receipt, one line
per tool or skill file added, modified, or removed), `schemas_over_budget`
(schema_tokens, budget_tokens: the tool schemas take
most of what the window can spend, so compaction runs early and stops
entirely once they reach it; advisory, at most once per session), `compacted` (tokens_before,
tokens_after, compacted_messages: a cut a turn made, or the receipt of a forced
compaction, where compacted_messages of 0 means the transcript was already at
or under the prune target), `compaction_skipped` (reason: the notes a cut asked
for did not arrive; a cut that can wait is not made and the history stays
whole, and any other is made on the digest, with `compacted` after it),
`hook_failed` (hook, event, detail: a hook did not run - an observe-only hook
failed or a hook file on disk is not loaded, and the turn proceeded; or, in
auto, a `user_prompt_submit` gate could not start and did not check the
prompt, or a blocking `turn_end` gate could not start and the turn ends
`unverified`; or a hook file fails closed and the turn ends `unverified`),
`turn_refused` (hook, reason, continuation, continuations_left: a blocking
`turn_end` hook refused the model's completion and the harness honored it;
`reason` is already in the transcript as a user message - on disk before this
event goes out - and the turn continues, so render it, or the live view shows
the model finishing and then starting again with no visible cause while a
replay of the same session from disk shows the injected message; the two
counters are the numbers the hook's payload carried for this attempt),
`turn_verified` (hooks: the model's end stands and every blocking `turn_end`
gate that judged it passed, named in the order they ran, before `done`;
no line when no gate judged the end or it ends any other way),
`steer_accepted` (text: a `user` line sent while the turn ran entered the
transcript as a user message here, after the output above it and before the
next request, which carries it; `text` is the line's text after template
expansion, so match answers to steers by it, since a `steer_blocked` can go
out ahead of the `steer_accepted` of a steer sent before it. This event
follows the save that records the message, or that save's own `error` when
it fails, and the steer still goes to the model then. A turn that ends
before the model answers it, even before the request carrying it goes out (a
cancel, `budget_exhausted` at admission, a failed compaction), leaves it
saved for the next turn's first request to carry; a model that stopped while
it waited is sent round again for it, except on the turn's last iteration. A
steer that gets neither answer before the turn's `done` never reached the
model and may be sent again after that `done`: one waiting when the turn is
cancelled, fails, runs out of budget, or reaches its last iteration, and one
sent after the turn took the model's final answer, while a `turn_end` hook
judges an answer it lets stand or as the turn saves and settles),
`steer_blocked` (text, reason: a `user_prompt_submit` gate refused a steer,
which entered nothing and sends no request; the text comes back so a
frontend can hand it to the user to edit instead of sending it again), `done`
(stop_reason), `error` (message).

`approval_request.reason` is `gate` (approval_mode or a permission rule) or
`unapproved_source`: a call of an external tool whose exact bytes - the
manifest, or the project-local code it runs - no human has approved.
Only ask mode emits approval requests. Auto dispatches valid extensions
without content grants; readonly refuses calls requiring approval. A pending
ask request still needs an answer or cancellation after a mode change.
Unattended clients must decline `unapproved_source` requests; it carries `source_path` (project-relative where possible) and
`source_sha` (first 12 hex chars), so a client that cannot prompt can print
`openmax --approve <source_path>`. Both are empty on `gate`. `env` is the list
of environment variable NAMES the approved tool will receive (its manifest's
`env` allowlist): a credential grant. It is omitted from the wire when empty,
so a `gate` and a tool that forwards nothing carry no `env` key. When present,
render it on its OWN line the card never clips - approving secrets a narrow
terminal hid behind other detail is the failure the field exists to prevent;
do not fold it into `detail`.

For an admitted turn, `done` follows cleanup of running state and the cancellation
token; the client may immediately submit another turn. A continued session is
claimed before the handshake and stays owned between turns. An unreadable or
damaged session index or transcript, or a competing owner, causes a nonzero
exit before hello.

Every `user` command sent while no turn runs is answered by exactly one
`done`, and `done` is the only guaranteed terminator. A command that starts
no turn (empty text, an untrusted project) still gets one, with stop_reason
`refused`, after the `protocol_error` that says why. A turn that dies
unexpectedly reports `error` and then `done` with stop_reason `error`; a
provider stream that ends mid-answer with no completion signal is resent
(each resend announced by a `retry`) while no reply text has streamed, or
twice more if the connection dropped after it, and otherwise reports its
partial `message_done`, then `error`, then `done` with stop_reason
`truncated`, and no tool call it carried is run. A `user` sent
while a turn is in flight steers the running turn, which owns the next
`done`, so it gets none of its own (one with empty text, one that would make
the steers still waiting for the turn pass 8 MiB together, or one that
arrives as the turn settles, after it stopped taking steers, gets a
`protocol_error` instead).

A command line over 8 MiB, or one that is not valid UTF-8, is refused with a
`protocol_error` and skipped; the session keeps reading.

While a client is live, approvals are forwarded and openmax waits for an
`approve`; after quit or EOF, pending and later approvals are declined so
shutdown drains promptly.

Validate a stream against the contract: `openmax --check --stdio` reads JSONL
on stdin, reports each line, and exits nonzero on any violation.
"#;

const MCP: &str = r#"# MCP servers

The agent loop hosts no MCP client. A server joins through two files the loop
already loads: one proxy tool, and one skill whose body lists the server's
tools. Every request pays only for the proxy's small schema and the skill's
index line; the server's own tool schemas are read when the skill is. This
binary is the bridge between them, so the host needs nothing installed
besides the server itself.

Each call starts the server, makes one request, and stops it, so the bridge
serves stateless use. A server that needs a persistent session (state kept
between calls, a login done once per process) is not supported yet.

## Commands

- `openmax --mcp-list -- <server command...>` prints the server's tools as a
  skill body: a header, the server's instructions (when it gives any) as a
  quoted block, then one line per tool,
  `- name(arg: type, opt?: type): description`, required arguments first and
  `?` marking an optional one. With `--json` it prints the full tool
  definitions instead.
- `openmax --mcp-call -- <server command...>` reads
  {"tool": "<name>", "arguments": {...}} on stdin, calls that tool, and prints
  the result's text. With `image_input` on, an image in the result is shown to
  you with the call's result; otherwise a line only describes it. A result the tool marks as an error, an error reply, a
  malformed reply, and a server that exits or stops answering all exit 1 with
  the reason on stderr. Input it cannot read exits 2 before the server starts.

Everything after `--` is the server's argv, run without a shell. Each wait for
a reply is bounded by `--mcp-timeout <secs>` (default 30, at most 3600); raise
it for a server that is slow to start, such as a first `npx` download. The
server's stderr passes through. When the run ends, the server's stdin is
closed; a server still running 2 seconds later gets SIGTERM, then SIGKILL.
The wire is JSON-RPC 2.0 over stdio with the initialize handshake, protocol
revisions 2024-11-05 through 2025-11-25. A server that speaks only a later,
handshake-free revision refuses initialize, and its error is reported.

## Recipe

For a server started as `notes-server --stdio` that reads `NOTES_TOKEN`:

1. Generate the skill with bash, so its tool list costs no tokens to write:

```sh
tools=$(openmax --mcp-list -- notes-server --stdio) && mkdir -p .agents/skills/notes &&
printf '%s\n' '---' 'name: notes' 'description: Tools of the notes MCP server; call them with the notes tool' '---' "$tools" > .agents/skills/notes/SKILL.md
```

2. Write the proxy tool, `.openmax/tools/notes.toml`:

```toml
name = "notes"
description = "Call a notes MCP server tool; the notes skill lists names and arguments"
command = "sh"
args = ["-c", "exec \"$OPENMAX_BIN\" --mcp-call -- \"$@\"", "mcp", "notes-server", "--stdio"]
env = ["NOTES_TOKEN"]
timeout_secs = 120
mutating = true

[params]
type = "object"
required = ["tool", "arguments"]
[params.properties.tool]
type = "string"
[params.properties.arguments]
type = "object"
```

The words after `"mcp"` are the server command. `$OPENMAX_BIN` names the
binary hosting the session (see `openmax --spec tools`), and the call's JSON
reaches it on stdin. A tool's environment is scrubbed and the server inherits
exactly what the tool receives, so name every credential the server reads in
`env`. Keep `mutating = true` unless every tool the server offers is
read-only. `timeout_secs` must cover starting the server and the call.

3. Verify both files with `openmax --check`. They activate like any other tool
and skill (`openmax --spec tools`, `openmax --spec skills`).
"#;

const SUBAGENT: &str = r#"# Sub-agents

A sub-agent is a second session that takes one task off this one. Start it
from bash in one of two ways:

- `openmax --subagent "<task>" --worktree` runs the task in a new git worktree
  of this repository, so the child's edits stay out of this tree, and keeps
  them on a branch of their own.
- `openmax -p "<task>"` runs it as a print-mode turn in this tree.

One command runs one child; nothing queues or schedules them. A bash call
that outlives its `timeout_secs` (120 unless set, at most 600) is stopped with
signals to its whole process group, which end a sub-agent in it before its
cleanup (see `kill -9` below). Give the call a timeout that covers the task, or
start the sub-agent in a tmux session of its own, which is also how several run
in parallel, and read its output from a file:

```sh
tmux new-session -d -s flaky 'openmax --subagent "make the flaky retry test deterministic" --worktree > /tmp/flaky.log 2>&1'
tail -n 1 /tmp/flaky.log
```

## --subagent "<task>" --worktree

- Refused, leaving nothing behind: an untrusted project (exit 3); an endpoint
  that does not resolve, a directory outside a git repository, a repository
  with no commit yet, and a directory HEAD does not have or holds as a link
  out of the worktree (exit 2); and a worktree git cannot make, as when a
  `post-checkout` hook fails (exit 1). A signal while git makes the worktree
  stops git and its hooks, and leaves nothing either. `--subagent` without
  `--worktree` is a usage error. Git's variables that name a repository, a
  working tree or an index (`GIT_DIR` and the rest of
  `git rev-parse --local-env-vars`) are cleared for the run's git commands
  and the child's tools.
- The worktree is a checkout of HEAD at `.worktrees/<name>` under this
  directory, on a new branch `subagent/<name>`, where `<name>` is the task's
  first words and a suffix; the run names both on stderr. Uncommitted changes
  in this tree (staged, unstaged or untracked) are not in it, and the run says
  so when there are any: commit what the child needs first. Once the worktree
  is made and checked, the run adds `.worktrees/` to the repository's
  `.git/info/exclude` when it is not there, which keeps the worktrees out of
  this tree's `git status`, glob and grep, and removes `.worktrees` once it
  is empty.
- The child starts at this directory's place in the worktree and runs the task
  as one print-mode turn: its events print as they arrive, as `openmax -p`
  prints them: text on stdout and tool progress on stderr, or with `--json`
  one event line per event on stdout. Warnings and errors go to stderr in
  either mode.
- Trust and mode: the worktree lies inside this project, so the trust a human
  granted the project covers it, as it covers any subdirectory; the flag
  grants nothing itself. The child runs in this project's approval mode, or in
  a stricter one saved for a path inside `.worktrees`, never in a looser one.
  A print-mode turn declines every approval, so in `ask` its mutating calls
  are declined and the run exits 3.
- When the child ends, finished, failed, or stopped by SIGINT, SIGTERM, SIGHUP
  or SIGQUIT, its tool processes are stopped, everything it changed is
  committed to its branch (`git add --all`, then a commit with signing off,
  never on a branch of yours the child switched to; the run's git commands,
  but `git worktree add`, run no repository hook, and one still running 3
  seconds after a stop is stopped, keeping the worktree; files the
  repository ignores are not kept), the worktree is removed, and the last
  line on stderr names the branch and its diffstat:
  `openmax: the sub-agent's changes are on branch subagent/<name>: 1 file changed, 2 insertions(+)`.
  A child that changed nothing leaves no branch. Take the work with
  `git merge` or `git cherry-pick`, or delete the branch.
- Exit status: 128 plus the signal's number after a signal; otherwise the
  turn's, as print mode's (0, 1, 3, 4), except that a finished turn exits 1 when
  its work cannot all be put on its branch (changes inside a nested
  repository or a submodule included, and commits there that no
  remote-tracking branch holds, which a commit here records only by their
  id) or its worktree cannot be removed. The worktree then stays, with the
  work, and stderr names it.

A second signal exits at once, as in print mode, and can leave the worktree in
place, as does a turn still running when the stop's deadline passes, whose
worktree stays as it is and is named on stderr. `kill -9` runs no cleanup: the
next openmax launch stops the child's tool processes, which this process
recorded as its own, but the worktree, its uncommitted changes and its branch
stay. `git worktree list` names the worktree; save what it holds, then remove
it with `git worktree remove --force <path>`.

```sh
openmax --subagent "make the flaky retry test deterministic" --worktree
git log --stat -1 subagent/make-the-flaky-retry-test-1a2b3c4d
```
"#;

#[cfg(test)]
mod tests {
    use super::*;

    /// The frozen prompt sends an agent to `openmax --spec <surface>` in
    /// bash before it writes a capability, so a contract the bash cap cut
    /// would lose its middle on exactly the read that needs all of it. The
    /// cap bounds what one result adds to every later request, and every
    /// contract must still fit under it whole.
    #[test]
    fn every_contract_fits_one_bash_result_whole() {
        let cap = crate::tools::OutputCaps::default().command_bytes;
        for surface in SURFACES {
            let Some(text) = render(surface) else { continue };
            assert!(text.len() < cap, "--spec {surface} is {} bytes, over the {cap}-byte bash cap", text.len());
        }
    }

    /// Every `openmax --spec <name>` a contract sends its reader to prints,
    /// and fits one bash result whole like the contract that named it: a
    /// pointer to a part that does not render is a dead end mid-task.
    #[test]
    fn every_spec_a_contract_names_renders() {
        let cap = crate::tools::OutputCaps::default().command_bytes;
        let mut named = Vec::new();
        for surface in SURFACES {
            let Some(text) = render(surface) else { continue };
            for (_, rest) in text.match_indices("openmax --spec ").map(|(at, m)| text.split_at(at + m.len())) {
                let end = rest.find(|c: char| !(c.is_ascii_alphanumeric() || c == '.')).unwrap_or(rest.len());
                let name = rest[..end].trim_end_matches('.');
                if !name.is_empty() && name != "usage" {
                    named.push(name.to_string());
                }
            }
        }
        assert!(named.iter().any(|n| n == "tools.approval") && named.iter().any(|n| n == "hooks.approval"));
        for name in named {
            let text = render(&name).unwrap_or_else(|| panic!("a contract names `openmax --spec {name}`, which renders nothing"));
            assert!(text.len() < cap, "--spec {name} is {} bytes, over the {cap}-byte bash cap", text.len());
        }
    }

    /// Content approval detail that applies only outside auto is one command
    /// away instead of in the contract every authoring session re-sends on
    /// each later request: in auto none of it applies. The contract still
    /// states each mode's rule and names the command, and nothing is lost:
    /// the part prints the moved text.
    #[test]
    fn outside_auto_approval_detail_is_one_command_away() {
        for (surface, part, detail) in [
            ("tools", "tools.approval", "The following content binding applies"),
            ("tools", "tools.approval", "SANDBOXED PROBE"),
            ("hooks", "hooks.approval", "Editing a live gate cannot turn it off"),
            ("hooks", "hooks.approval", "openmax --forget <path>"),
        ] {
            let contract = render(surface).unwrap();
            assert!(contract.contains(&format!("`openmax --spec {part}`")), "--spec {surface} names {part}");
            assert!(!contract.contains(detail), "--spec {surface} leaves {detail:?} to {part}");
            assert!(render(part).is_some_and(|t| t.contains(detail)), "--spec {part} prints {detail:?}");
        }
    }

    /// No authoring surface claims the refreeze needs a SUCCESSFUL call:
    /// #242 activates on any executed mutating call (a failed writer
    /// included), and the permissions/settings/memory surfaces already said
    /// so, which left tools and skills contradicting them about one event.
    /// The phrase is banned outright so a new surface cannot reintroduce it.
    #[test]
    fn no_spec_surface_requires_a_successful_mutating_call() {
        for surface in SURFACES {
            // "usage" is assembled at runtime, not a static text.
            let Some(text) = render(surface) else { continue };
            assert!(
                !text.contains("successful mutating call"),
                "--spec {surface} claims a success requirement the code dropped in #242"
            );
        }
    }
    use std::path::PathBuf;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omx-spec-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The first fenced code block of a spec: the canonical example.
    fn example(spec: &str) -> String {
        let start = spec.find("```").expect("spec has a fenced example");
        let after_fence = &spec[start + 3..];
        let body_start = after_fence.find('\n').expect("fence has a language line") + 1;
        let body = &after_fence[body_start..];
        let end = body.find("```").expect("fence closes");
        body[..end].to_string()
    }

    #[test]
    fn every_surface_renders_and_unknown_does_not() {
        for name in SURFACES {
            // `usage` is dynamic (joined with the project's usage record) and
            // rendered by the CLI, not this static table.
            if name == "usage" {
                continue;
            }
            let text = render(name).unwrap_or_else(|| panic!("no spec for {name}"));
            assert!(!text.trim().is_empty(), "{name} spec is empty");
        }
        assert!(render("nope").is_none());
        assert!(render("").is_none());
    }

    /// The required set a missing-key message prints is the set the printed
    /// contract marks required, in the same order, or one of the two is
    /// lying to whoever is fixing the file.
    #[test]
    fn required_field_lists_match_the_printed_contracts() {
        for (surface, required) in REQUIRED_FIELDS {
            let text = render(surface).unwrap_or_else(|| panic!("no spec for {surface}"));
            let marked = text
                .lines()
                .filter(|line| line.contains("(required)"))
                .filter_map(|line| line.split('`').nth(1))
                .collect::<Vec<_>>()
                .join(", ");
            assert_eq!(marked, required, "{surface}");
        }
    }

    /// The skills spec must name the byte budget the binary enforces, not only
    /// the count cap. `--check` names each skill the budget drops; a spec that
    /// mentions only "50 skills" sends an author hunting for a limit they have
    /// not hit while the real one silently ate their skill.
    #[test]
    fn spec_tools_names_the_caps_that_drop_or_reject() {
        // The principle the skills spec already enforces: a spec that omits
        // the real limit sends an author hunting for one they have not hit
        // while the real one silently ate their file.
        assert!(
            TOOLS.contains(&format!("At most {} tools", crate::registry::MAX_EXTERNAL_TOOLS)),
            "--spec tools names the load cap"
        );
        assert!(
            TOOLS.contains(&format!(
                "capped at {} bytes",
                crate::registry::MAX_EXTERNAL_PARAMS_BYTES
            )),
            "--spec tools names the params byte cap"
        );
        assert!(
            TOOLS.contains("params.type = \"object\"` is required"),
            "--spec tools states the required schema root"
        );
    }

    #[test]
    fn spec_hooks_names_the_per_event_cap() {
        assert!(
            HOOKS.contains(&format!("At most {} hooks", crate::hooks::MAX_HOOKS_PER_EVENT)),
            "--spec hooks names the least visible cap: hooks have no prompt trailer"
        );
    }

    /// Hooks are discovered at turn start and print mode runs only the turns
    /// its command line names, so a hook written in a one-prompt run has no
    /// next turn there: the contract names the runs that apply it.
    #[test]
    fn spec_hooks_names_the_runs_that_apply_a_new_hook() {
        for run in ["(`openmax -p`) the run's next `-p` prompt", "one started now from bash (`openmax -p ...`)"] {
            assert!(HOOKS.contains(run), "--spec hooks must name {run}");
        }
    }

    #[test]
    fn spec_memory_shows_the_emitted_index_line() {
        // The template quotes the binary's own separator (memory::index_line
        // renders an em dash); an ASCII lookalike teaches authors to grep for
        // a line the prompt never contains.
        assert!(MEMORY.contains("`- name: description — path`"));
    }

    #[test]
    fn spec_skills_states_first_fit_omission() {
        // The byte cap is first-fit in name order, not a suffix cut, and the
        // remediation must not overclaim either way: a minimal skill can
        // still lose to earlier entries, where renaming is what helps,
        // and shortening any earlier line frees
        // budget for the ones after it.
        assert!(SKILLS.contains("first-fit in name order"));
        assert!(SKILLS.contains("a later, shorter line may"));
        assert!(SKILLS.contains("this skill's or an earlier one's"));
        assert!(SKILLS.contains("renaming changes who competes"));
    }

    #[test]
    fn spec_skills_names_the_index_byte_budget() {
        assert!(
            SKILLS.contains(&crate::prompt::MAX_SKILLS_BYTES.to_string()),
            "the skills spec must state the {}-byte index budget",
            crate::prompt::MAX_SKILLS_BYTES
        );
    }

    /// The frontmatter reader folds `>`/`|` block scalars, the spelling
    /// packaged skills most often ship; a spec that lists only bare and quoted
    /// values steers an author away from the one that works.
    #[test]
    fn spec_skills_names_the_block_scalar_frontmatter() {
        assert!(
            SKILLS.contains("block scalar"),
            "the skills spec must name the `>`/`|` block-scalar frontmatter form"
        );
    }

    /// The memory floors gate on recency of last use, not on activation
    /// (activation only ranks). The spec once described the pre-#173 activation
    /// floors, the opposite behavior for a fact used often but not lately.
    #[test]
    fn spec_memory_floors_are_recency_of_last_use_not_activation() {
        assert!(
            !MEMORY.contains("activation of one access"),
            "the memory spec must not describe the retired activation floors"
        );
        assert!(
            MEMORY.contains("recency of last use"),
            "the memory spec must say the floor is recency of last use"
        );
        let days = crate::memory::INDEX_FLOOR_DAYS as u32;
        assert!(MEMORY.contains(&format!("{days} days")), "the memory spec must state the index floor");
    }

    /// The printed contract cannot drift from the parsers: each example is
    /// written to the exact path its spec names and must pass the same
    /// validation `openmax --check` runs.
    #[test]
    fn examples_round_trip_through_check() {
        let root = temp_dir("roundtrip");
        let write = |rel: &str, body: &str| {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, body).unwrap();
        };
        // The examples run scripts relative to the project root; create them
        // the way `write_file` does (a plain write, so no execute bit) so the
        // command check sees what an agent following the spec would have. An
        // example whose `command` is the script itself fails here until a
        // chmod nobody told the agent to run.
        for script in ["scripts/todo-scan.sh", "scripts/deny-rm.sh"] {
            write(script, "#!/bin/sh\nexit 0\n");
        }
        write(".openmax/tools/todo_scan.toml", &example(TOOLS));
        write(".agents/skills/release/SKILL.md", &example(SKILLS));
        write(".agents/prompts/fix-issue.md", &example(PROMPTS));
        write(".openmax/hooks/deny-rm.toml", &example(HOOKS));
        write(".openmax/permissions.toml", &example(PERMISSIONS));

        // Hooks are inert until a human approves the exact content - the file
        // and the script it runs; the test stands in for the human, against a
        // scoped data dir.
        let data = root.join("test-data");
        let hook = root.join(".openmax/hooks/deny-rm.toml");
        let mut shas = vec![crate::ledger::sha256_hex(&std::fs::read(&hook).unwrap())];
        shas.extend(
            crate::ledger::manifest_code_source(&hook, &std::fs::read_to_string(&hook).unwrap(), &root)
                .into_iter()
                .filter_map(|c| c.sha256),
        );
        crate::ledger::approve_capability(&data, &root, &hook, &shas, None).unwrap();
        // The permissions example grants an `allow`, which is inert in a
        // project file until a human approves it; the human stands in here
        // too, so what --check sees is the installed example, not a half of it.
        let perms = root.join(".openmax/permissions.toml");
        let perms_sha = crate::ledger::sha256_hex(&std::fs::read(&perms).unwrap());
        crate::ledger::approve_capability(&data, &root, &perms, &[perms_sha], None).unwrap();
        // The tool example too: an unapproved tool loads but --check says
        // its first call stops for approval (a Warn, not Ok), so the human
        // stands in here as well; what this test asserts is that the spec's
        // examples PARSE and LOAD, not the ledger's state.
        let tool = root.join(".openmax/tools/todo_scan.toml");
        let mut tool_shas = vec![crate::ledger::sha256_hex(&std::fs::read(&tool).unwrap())];
        tool_shas.extend(
            crate::ledger::manifest_code_source(&tool, &std::fs::read_to_string(&tool).unwrap(), &root)
                .into_iter()
                .filter_map(|c| c.sha256),
        );
        crate::ledger::approve_capability(&data, &root, &tool, &tool_shas, None).unwrap();

        let findings: Vec<_> = crate::doctor::check_at(&root, &data)
            .into_iter()
            .filter(|f| f.path.starts_with(&root))
            .collect();
        assert_eq!(findings.len(), 5, "one finding per example: {findings:?}");
        for finding in &findings {
            assert!(
                matches!(finding.status, crate::doctor::Status::Ok(_)),
                "spec example failed its own parser: {} → {:?}",
                finding.path.display(),
                finding.status
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    /// The tool example is what a first manifest copies. Without `required`
    /// in it, authors invent `[params.required]` (a table, which the parser
    /// rejects) or append the line after the property tables, where TOML
    /// assigns it to the last property.
    #[test]
    fn the_tools_example_declares_required_at_the_schema_root() {
        let spec = crate::registry::parse_tool_file_from_text_for_tests(&example(TOOLS))
            .expect("the tools example parses");
        assert_eq!(spec.parameters["required"], serde_json::json!(["path"]));
    }

    /// The settings example must survive the strict, fail-closed parser: a
    /// spec whose own example bricks the next launch is worse than none.
    #[test]
    fn settings_example_round_trips_through_strict_load() {
        let dir = temp_dir("settings");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), example(SETTINGS)).unwrap();
        let settings = crate::config::load(&dir)
            .expect("the spec's own settings example must parse strictly");
        assert_eq!(settings.provider.as_deref(), Some("xai"));
        assert_eq!(settings.model, "grok-4.5");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn providers_example_round_trips_through_check_file() {
        let dir = temp_dir("providers");
        let path = dir.join("providers.json");
        std::fs::write(&path, example(PROVIDERS)).unwrap();
        match crate::providers::check_file(&path) {
            Some(Ok((count, unknown_keys))) => {
                assert_eq!(count, 2, "example defines two providers");
                assert!(unknown_keys.is_empty(), "the spec example draws warnings: {unknown_keys:?}");
            }
            other => panic!("providers example must parse: {other:?}"),
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn providers_spec_documents_default_model_prices_and_all_compat_flags() {
        let text = render("providers").unwrap();
        for needle in [
            "default_model_prices",
            "use_max_completion_tokens",
            "send_stream_options",
            "omit_temperature",
            "prefer_reasoning_details",
            "reports_cuts",
        ] {
            assert!(text.contains(needle), "--spec providers missing {needle}");
        }
    }

    /// The MCP recipe's proxy tool is a tool manifest like any other, so it
    /// must load through the real parser, and its schema must be the
    /// documented `{tool, arguments}` pair: the model sees nothing else of
    /// the server until it reads the skill. The pass-through is the binary
    /// itself, named by `$OPENMAX_BIN`, and credentials reach the server only
    /// through the manifest's `env` grant.
    #[test]
    fn the_mcp_recipe_tool_loads_as_a_tool_and_arguments_proxy() {
        let text = render("mcp").expect("--spec mcp renders");
        let start = text.find("```toml\n").expect("the recipe shows the proxy tool") + "```toml\n".len();
        let end = text[start..].find("```").expect("the block closes") + start;
        let spec = crate::registry::parse_tool_file_from_text_for_tests(&text[start..end])
            .expect("the recipe's proxy tool parses");
        assert_eq!(
            spec.parameters,
            serde_json::json!({
                "type": "object",
                "required": ["tool", "arguments"],
                "properties": {"tool": {"type": "string"}, "arguments": {"type": "object"}},
            })
        );
        assert!(spec.mutating, "a server's tools may write, so the proxy is gated as mutating");
        let crate::registry::ToolKind::External(tool) = spec.kind else { panic!("external") };
        assert_eq!(tool.env, ["NOTES_TOKEN"], "the server's credential is granted through env");
        assert_eq!(tool.command, "sh");
        assert_eq!(tool.args[1], "exec \"$OPENMAX_BIN\" --mcp-call -- \"$@\"");
        // The words after $0 are the server command, run as its own argv.
        assert_eq!(tool.args[3..], ["notes-server", "--stdio"]);
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(flat.contains("Each call starts the server"), "the spec says calls are stateless");
        assert!(flat.contains("needs a persistent session"), "the spec names what is unsupported");
        assert!(flat.contains("is not supported yet"), "the spec names what is unsupported");
    }

    /// Every file surface tells the agent how to verify what it wrote, and
    /// every spec states when the file takes effect.
    #[test]
    fn specs_name_verification_and_activation() {
        for name in ["tools", "skills", "prompts", "hooks", "permissions", "providers", "memory", "mcp"] {
            let text = render(name).unwrap();
            assert!(text.contains("openmax --check"), "{name} spec must point at --check");
        }
        for name in ["tools", "skills"] {
            assert!(
                render(name).unwrap().contains("/reload"),
                "{name} freezes per session, so its spec must name /reload"
            );
        }
        assert!(render("stdio").unwrap().contains("openmax --check --stdio"));
    }

    /// The execution policy note names a mode and its limits and leaves
    /// content approval detail to the contracts, and docs/configuration.md
    /// says that detail is in `openmax --spec tools`, `hooks`, and
    /// `permissions` (and the `.approval` parts the first two name outside
    /// auto). Each of those contracts must keep stating its own
    /// content approval rule, or that sentence sends the reader to a contract
    /// that no longer says it. Line wrapping is collapsed so the check does
    /// not depend on where a phrase breaks across lines.
    #[test]
    fn specs_state_content_approval_for_tools_hooks_and_permissions() {
        for (surface, rule) in [
            ("tools", "requires a human content approval"),
            ("hooks", "inert until a human approves its exact content"),
            ("permissions", "inert until a human approves that exact content"),
        ] {
            let text = render(surface).unwrap();
            let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(
                flat.contains(rule),
                "--spec {surface} must state its content approval rule: {rule}"
            );
        }
    }

    /// `ask` mode prompts only on calls the harness CLASSIFIES as mutating,
    /// and for an external tool that class is the manifest's self-declared
    /// `mutating` flag - trusted metadata, not an effects check. A tool that
    /// declares `mutating = false` runs unprompted even though it is host code
    /// that can write anything, so the permissions spec must not promise `ask`
    /// mode shows "every mutating call" without that caveat and the audit it
    /// implies: a reader who trusts the unqualified promise builds
    /// a guard with a hole in it.
    #[test]
    fn permissions_spec_qualifies_ask_mode_with_the_classification_caveat() {
        let text = render("permissions").unwrap();
        assert!(
            text.contains("CLASSIFIED as mutating"),
            "ask-mode guidance must say it prompts on CLASSIFIED-mutating calls"
        );
        assert!(
            text.contains("trusted metadata") && text.contains("not an effects check"),
            "the spec must say the classification is trusted metadata, not an effects check"
        );
        assert!(
            text.contains("audit") && text.contains("mutating = false"),
            "the spec must advise auditing approved external tools that declare mutating = false"
        );
        // The mitigation must be real: there is no in-place approval revoke,
        // so the spec must say so and name what actually closes the hole -
        // advising "revoke the approval" would send the reader to --forget,
        // which leaves the tool's hashes standing. Collapse the
        // doc's line wrapping so the check does not depend on where a phrase
        // breaks across lines.
        let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(
            flat.contains("no operation today that revokes an external tool's content approval"),
            "the spec must state that an external-tool approval cannot be revoked in place"
        );
        // The durable mitigation is a name rule; the spec must say editing or
        // deleting the file does NOT revoke the standing approval (a
        // byte-identical restore runs cardless), or a reader would trust a
        // control that a restore defeats.
        assert!(
            flat.contains("neither editing nor deleting the file revokes that approval"),
            "the spec must say edit/delete do not revoke the standing approval"
        );
        assert!(
            flat.contains("Only the name rule survives such a restore"),
            "the spec must name the mitigation that survives a byte-identical restore"
        );
        // Protecting a path from ask-mode bypass also means dropping bash
        // allows: a bash allow matches command text, so an approved bash allow
        // whose command mutates the path force-allows it, and path-scoped
        // write/edit rules do not constrain bash.
        assert!(
            flat.contains("a `bash` allow matches COMMAND TEXT")
                && flat.contains("does not constrain bash"),
            "the spec must warn that a bash allow can bypass ask mode for the path"
        );
        // Evaluation is first-match, so the gate is inert behind an earlier
        // allow: the spec must state the ordering requirement, or a reader adds
        // a deny below an approved allow and it never fires.
        assert!(
            flat.contains("evaluation is FIRST-MATCH") && flat.contains("earlier `allow`"),
            "the spec must say a name gate is shadowed by an earlier allow"
        );
        assert!(
            flat.contains("Put the deny/ask above every matching `allow`"),
            "the spec must tell the reader to place the gate before any matching allow"
        );
    }

    /// A frontend author reads `--spec stdio` and is then judged by
    /// `openmax --check --stdio`, which parses events with the real
    /// `AgentEvent`. Anything the wire carries but the printed contract omits
    /// is a recipe for failing the harness's own conformance check, so every
    /// event type and every field of it must appear here.
    #[test]
    fn stdio_spec_names_every_event_and_field_on_the_wire() {
        use crate::types::AgentEvent;
        let text = render("stdio").unwrap();
        let samples = [
            AgentEvent::Token { text: String::new() },
            AgentEvent::Thinking { text: String::new() },
            AgentEvent::MessageDone { text: String::new() },
            AgentEvent::Budget { used_tokens: 0, context_tokens: 0 },
            AgentEvent::Usage { prompt_tokens: 0, completion_tokens: 0, cached_tokens: None },
            AgentEvent::ToolStart {
                call_id: String::new(),
                name: String::new(),
                args: serde_json::Value::Null,
            },
            AgentEvent::ToolEnd { call_id: String::new(), ok: true, output: String::new(), duration_ms: None },
            AgentEvent::ToolProgress { call_id: String::new(), line: String::new(), lines: 0 },
            AgentEvent::HarnessNote { call_id: String::new(), text: String::new() },
            AgentEvent::Retry { attempt: 0, max_attempts: 0, reason: String::new() },
            AgentEvent::Diff {
                call_id: String::new(),
                path: String::new(),
                diff: String::new(),
                added: 0,
                removed: 0,
            },
            AgentEvent::ApprovalRequest {
                approval_id: String::new(),
                name: String::new(),
                summary: String::new(),
                detail: String::new(),
                reason: String::new(),
                source_path: String::new(),
                source_sha: String::new(),
                // A non-empty env: `skip_serializing_if` drops the key when it
                // is empty, so an empty sample never puts `env` in the object's
                // keys and the loop below could not enforce that the spec names
                // this field. It carries a credential grant, so a frontend that
                // is not told to render it is the exact failure it guards.
                env: vec!["TOKEN".into()],
            },
            AgentEvent::ApprovalSettled { approval_id: String::new(), outcome: String::new() },
            AgentEvent::Refrozen { tools: 0, skills: 0, changes: Vec::new(), runs: Vec::new() },
            AgentEvent::SchemasOverBudget { schema_tokens: 0, budget_tokens: 0 },
            AgentEvent::Compacted { tokens_before: 0, tokens_after: 0, compacted_messages: 0 },
            AgentEvent::CompactionSkipped { reason: String::new() },
            AgentEvent::HookFailed {
                hook: String::new(),
                event: String::new(),
                detail: String::new(),
            },
            AgentEvent::TurnRefused {
                hook: String::new(),
                reason: String::new(),
                continuation: 0,
                continuations_left: 0,
            },
            AgentEvent::TurnVerified { hooks: Vec::new() },
            AgentEvent::SteerAccepted { text: String::new() },
            AgentEvent::SteerBlocked { text: String::new(), reason: String::new() },
            AgentEvent::Done { stop_reason: String::new() },
            AgentEvent::Error { message: String::new() },
        ];
        for event in samples {
            let value = serde_json::to_value(&event).expect("events serialize");
            let obj = value.as_object().expect("an event is an object");
            let ty = obj["type"].as_str().expect("events are tagged");
            assert!(text.contains(&format!("`{ty}`")), "stdio spec never names `{ty}`");
            for field in obj.keys().filter(|k| *k != "type") {
                assert!(text.contains(field.as_str()), "stdio spec omits `{ty}.{field}`");
            }
        }
    }


    /// Payload documentation must track the real hook payloads per event:
    /// each event's spec entry must name exactly the keys `hooks.rs`
    /// serializes for that event, checked inside that entry's own braces so a
    /// field cannot drift to the wrong event while the test stays green.
    #[test]
    fn hook_spec_names_every_payload_field_per_event() {
        let text = render("hooks").unwrap();
        // The braced field list of one event's payload entry: from the
        // `- <marker>:` bullet to its closing brace.
        let payload_of = |marker: &str| -> String {
            let bullet = format!("- {marker}:");
            let start = text
                .find(&bullet)
                .unwrap_or_else(|| panic!("hooks spec has no payload entry for {marker}"));
            let entry = &text[start..];
            let open = entry.find('{').expect("payload entry opens a brace");
            let close = entry[open..].find('}').expect("payload entry closes its brace") + open;
            entry[open..=close].to_string()
        };
        let cases = [
            ("pre_tool_use", vec!["event", "session_id", "tool", "args", "cwd", "tool_ok"]),
            (
                "post_tool_use",
                vec![
                    "event", "session_id", "tool", "args", "cwd", "tool_ok", "output",
                    "output_bytes", "output_truncated", "process_bytes", "process_truncated",
                ],
            ),
            ("user_prompt_submit", vec!["event", "session_id", "cwd", "text"]),
            ("session_start", vec!["event", "session_id", "cwd"]),
            ("compaction", vec!["event", "session_id", "cwd", "record"]),
            (
                "turn_end",
                vec![
                    "event", "session_id", "cwd", "stop_reason", "blockable", "continuation",
                    "continuations_left",
                ],
            ),
        ];
        for (marker, fields) in cases {
            let payload = payload_of(marker);
            let named: Vec<&str> = payload
                .split('"')
                .skip(1)
                .step_by(2)
                .collect();
            assert_eq!(
                named, fields,
                "payload fields documented for `{marker}` must match hooks.rs exactly"
            );
        }
    }
}
