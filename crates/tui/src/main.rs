#![cfg_attr(test, allow(clippy::disallowed_methods))]
mod app;
mod clipboard;
mod chatgpt;
mod setup;
mod completion;
mod gate;
mod check;
mod headless;
mod input;
mod leftover;
mod exit_summary;
mod mcp;
mod stdio;
mod subagent;
mod theme;
mod ui;
mod update;

use std::ffi::OsString;
use std::io::{IsTerminal, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};

use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{execute, queue};
use open_max_core::state::{default_data_dir, Core};

const HELP: &str = "openmax: a barebones high-performance agent harness

usage: openmax [options] [prompt...]
At a terminal, a prompt without -p starts an interactive session.

options:
      --login [provider] sign in to a provider or configure its API key
      --logout [provider]
                         remove saved provider credentials
      --chatgpt <action>
                         login, logout, status, or models for ChatGPT plan use
      --account <label>  saved ChatGPT account (default: main)
  -c, --continue         resume the latest session in this directory
      --session <id>     continue that session of this directory instead of
                         the latest (implies --continue)
      --base-url <url>   the model server's API root (settings key base_url)
  -m, --model <id>       the model id it expects (settings key model)
      --api-key <key>    its key, a literal or '$ENV_VAR' naming a set variable
                         (settings key api_key); refused beside a provider,
                         which takes its key from providers.json
      --context-tokens <n>
                         the model's context window (settings key
                         context_tokens). Each of these four writes its key to
                         ~/.openmax/settings.json while the file leaves it
                         unset, so a first run configures the install. A key
                         the file sets, or any key on a run whose endpoint is
                         not the one the file selects, is overridden for this
                         run only, and no in-session save writes it; the run
                         says which
      --effort <level>   reasoning effort: default, none, minimal, low, medium,
                         high, xhigh or max; support depends on the model
      --max-agent-tokens <n>, --max-agent-iterations <n>
                         with -p, --stdio or --subagent, bound each turn of this
                         run like the settings keys of the same name; never saved
      --provider <name>  use a named provider from ~/.openmax/providers.json
                         for this run; --base-url and --api-key are refused
                         beside it
  -p, --print            run the prompt, print the reply and exit; repeat -p
                         for more turns. Piped or redirected stdin supplies the
                         first prompt or follows it after a blank line. Use
                         </dev/null to skip stdin.
      --second-look      with --print and one prompt, in auto: a run that ends with status 0
                         is checked by a new session that may not change it; objections
                         the harness reproduces go back to the run's session (and if still
                         failing after repair, one monotonic clean-slate recovery attempt);
                         the exit status is that session's
      --check-effort <level>
                         with --second-look, override the checker session's reasoning
                         effort (default, none, minimal, low, medium, high, xhigh or max);
                         when unset, high/xhigh/max author runs check at low on clean short
                         turns and medium otherwise when supported by the endpoint
      --no-recovery      with --second-look, disable clean-slate recovery after hand-back
      --json             with --print, --replay or --subagent, emit AgentEvent envelopes
                         as JSONL; with --check, emit every finding as one JSON array
      --replay <file> --json
                         print the events a session's log (~/.openmax/
                         sessions/<id>.events.jsonl, copied anywhere)
                         recorded, each line as --print --json prints it.
                         Reads that file alone: no endpoint, trust or data
                         dir, and no tool runs
      --subagent <task> --worktree | --readonly
                         run <task> as one child session: with --worktree, in a new git
                         worktree of this repository at HEAD under .worktrees/ on branch
                         subagent/<name> (commits changes, removes worktree, reports
                         branch and diffstat on stderr); with --readonly alone, runs in
                         place in readonly mode with no git repository or worktree
                         required. Supports --effort (run-only). Recipe: --spec subagent
      --stdio            bidirectional JSONL session: commands on stdin
                         ({\"cmd\":\"user\"|\"approve\"|\"approval_mode\"|
                         \"reload\"|\"fork\"|\"rewind\"|\"cancel\"|\"quit\"}),
                         AgentEvent envelopes on stdout; the custom-frontend
                         protocol
      --recall <query>   search this project's past sessions, archives,
                         compaction digests, and memories; prints ranked
                         excerpts, each cited as file:line so the full record
                         reads back exactly. Query syntax: plain terms plus
                         path:<substr>, session:<id-prefix>, k:<n>,
                         budget:<tokens>, excerpt:<chars>; --json for
                         structured output. Full contract:
                         --spec recall
      --ledger           deprecated: capability-file history is no longer
                         recorded; prints where earlier records are kept
      --ledger-repair    quarantine an unverifiable ledger log (nothing is
                         deleted) and start a new chain; approvals in the
                         quarantined log must be granted again
      --approve <path>   approve the exact current content of a capability file
                         and of the project-local code it runs
      --forget <path>    stop expecting an approved HOOK file to exist (after
                         deliberately deleting one; a missing approved hook
                         fails closed). Tools never fail closed: a deleted
                         approved tool needs nothing forgotten
      --run-examples     with --check, execute each tool's [example] once, in
                         a trusted project, under the same permission rules
                         and pre_tool_use hooks as a turn. In auto, a valid
                         tool then runs on the host without content
                         approval. In ask or readonly, an approved tool runs
                         on the host under approval_mode, and an unapproved
                         one is probed in a sandbox (no network, writes
                         confined to a scratch dir); a passing probe
                         approves nothing
      --all              with --check, print every row; by default an ok
                         file is counted on one line (a hook still prints)
      --check            validate extension files (tools, skills, templates,
                         hooks, permissions, providers, memory) and the
                         session index, then exit; nonzero if any is broken.
                         with --stdio, validate a JSONL protocol stream on
                         stdin against the openmax-stdio contract instead
      --spec <surface>   print the authoring contract for one surface and
                         exit (tools, skills, prompts, hooks, permissions,
                         providers, settings, memory, recall, stdio, mcp,
                         subagent, usage)
      --mcp-list -- <server command...>
                         start an MCP stdio server, print its tools as a
                         skill body (name, arguments, description), and stop
                         it; with --json, the full tool definitions
      --mcp-call -- <server command...>
                         call one tool of an MCP stdio server: reads
                         {\"tool\":\"<name>\",\"arguments\":{...}} on stdin
                         and prints the result's text; a tool or protocol
                         error exits 1. Recipe: --spec mcp
      --mcp-timeout <secs>
                         with --mcp-list or --mcp-call, the longest wait for
                         each server reply (default 30, at most 3600)
      --trust-project    trust this exact project root in auto mode (a project
                         already trusted keeps its mode), then run. With none
                         of -p, --stdio and --subagent, and stdout not a
                         terminal, no session starts: the grant alone exits
                         0, and with --continue or a settings flag it exits 1
      --permissions <mode>
                         save auto, ask or readonly for this trusted project
                         as /permissions does; with -p, --stdio or --subagent
                         the run then follows it. Beside --trust-project, the
                         grant records this mode instead and runs on as it does
      --update           update to the latest release the way it was installed
  -V, --version          print the version
  -h, --help             this help

point at any OpenAI-compatible endpoint with --base-url (or settings.json
base_url), or register named providers in ~/.openmax/providers.json and switch
with --provider. run inside a project directory; /help lists in-session
commands.

examples:
  openmax --trust-project --base-url http://127.0.0.1:11434/v1 \\
    -m qwen2.5-coder:7b --context-tokens 32768 -p \"summarize this repo\"
  openmax
  openmax --provider ollama -m qwen2.5-coder:7b
  openmax -p \"summarize this repo\"
  openmax -p --json \"list top-level files\"
  openmax -p \"list crates\" -p \"summarize the first one\"
  openmax --subagent \"make the flaky test deterministic\" --worktree
  openmax --subagent \"summarize the test failures\" --readonly";

struct CliArgs {
    login: Option<Option<String>>,
    logout: Option<Option<String>>,
    chatgpt: Option<String>,
    account: Option<String>,
    continue_session: bool,
    /// `--session`: the session `--continue` resumes instead of the latest.
    session: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<Option<open_max_core::config::ReasoningEffort>>,
    provider: Option<String>,
    /// `--base-url`, `--api-key`, `--context-tokens`: with `--model`, the
    /// settings keys a first run writes (see `config::KeyFlags`).
    base_url: Option<String>,
    api_key: Option<String>,
    context_tokens: Option<usize>,
    max_agent_tokens: Option<usize>,
    max_agent_iterations: Option<usize>,
    print: bool,
    second_look: bool,
    check_effort: Option<Option<open_max_core::config::ReasoningEffort>>,
    no_recovery: bool,
    json: bool,
    stdio: bool,
    check: bool,
    run_examples: bool,
    /// `--check --all`: print every finding's row, ok rows included.
    all: bool,
    approve: Option<String>,
    forget: Option<String>,
    ledger: bool,
    /// Query string for `--recall`: ranked search over this project's own
    /// session history and memories.
    recall: Option<String>,
    /// `--replay`: the session event log to print.
    replay: Option<String>,
    /// Quarantine an unverifiable ledger log and start a new chain.
    ledger_repair: bool,
    /// Surface name whose authoring contract should be printed (`--spec`).
    spec: Option<String>,
    /// `--mcp-list`: print an MCP server's tools as a skill body.
    mcp_list: bool,
    /// `--mcp-call`: call one tool of an MCP server, read on stdin.
    mcp_call: bool,
    /// The MCP server's own command line: every word after `--`, kept as
    /// separate argv words (prompt words are joined with spaces).
    mcp_server: Option<Vec<OsString>>,
    /// `--mcp-timeout`: seconds each wait for an MCP server reply may take.
    mcp_timeout: Option<u64>,
    trust_project: bool,
    permissions: Option<String>,
    /// `--subagent`: the task one child session runs in a new worktree (see
    /// `subagent`).
    subagent: Option<String>,
    update: bool,
    /// `--worktree`: the git worktree isolation `--subagent` runs its child in.
    worktree: bool,
    /// `--readonly`: run `--subagent` in `readonly` mode (in-place without git when `--worktree` is absent).
    readonly: bool,
    /// One prompt string per headless turn (tokens between repeated -p flags
    /// are joined with spaces into a single turn).
    prompts: Vec<String>,
    /// Every command-line word that is prompt text, as given, for
    /// `hide_from_command_line`.
    prompt_words: Vec<String>,
}

fn parse_args() -> Result<CliArgs, lexopt::Error> {
    parse_args_from(std::env::args_os().skip(1))
}

fn parse_args_from<I, T>(args: I) -> Result<CliArgs, lexopt::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    use lexopt::prelude::*;
    let mut out = CliArgs {
        login: None,
        logout: None,
        chatgpt: None,
        account: None,
        continue_session: false,
        session: None,
        model: None,
        reasoning_effort: None,
        provider: None,
        base_url: None,
        api_key: None,
        context_tokens: None,
        max_agent_tokens: None,
        max_agent_iterations: None,
        print: false,
        second_look: false,
        check_effort: None,
        no_recovery: false,
        json: false,
        stdio: false,
        check: false,
        run_examples: false,
        all: false,
        approve: None,
        forget: None,
        ledger: false,
        recall: None,
        replay: None,
        ledger_repair: false,
        spec: None,
        mcp_list: false,
        mcp_call: false,
        mcp_server: None,
        mcp_timeout: None,
        trust_project: false,
        permissions: None,
        subagent: None,
        update: false,
        worktree: false,
        readonly: false,
        prompts: Vec::new(),
        prompt_words: Vec::new(),
    };
    // Tokens for the current -p group; flushed into prompts on the next -p or end.
    let mut current: Vec<String> = Vec::new();
    let mut parser = lexopt::Parser::from_args(args);
    loop {
        // Once an MCP operation is named, a `--` starts the server's command
        // line, which is the server's to parse: `npx -y pkg` must not reach
        // this parser as a `-y` option.
        if (out.mcp_list || out.mcp_call) && out.mcp_server.is_none() {
            if let Some(mut raw) = parser.try_raw_args() {
                if raw.next_if(|word| word == "--").is_some() {
                    out.mcp_server = Some(raw.collect());
                }
            }
        }
        let Some(arg) = parser.next()? else { break };
        match arg {
            Long(flag @ ("login" | "logout")) => {
                let slot = if flag == "login" { &mut out.login } else { &mut out.logout };
                if slot.is_some() {
                    return Err(lexopt::Error::from(format!("--{flag} given twice; run one at a time")));
                }
                *slot = Some(parser.optional_value().map(|value| value.string()).transpose()?);
            }
            Long("chatgpt") => set_once(&mut out.chatgpt, "--chatgpt", &mut parser)?,
            Long("account") => set_once(&mut out.account, "--account", &mut parser)?,
            Short('c') | Long("continue") => out.continue_session = true,
            Long("session") => { set_once(&mut out.session, "--session", &mut parser)?; out.continue_session = true }
            Short('m') | Long("model") => out.model = Some(parser.value()?.string()?),
            Long("effort") => {
                let value = parser.value()?.string()?;
                out.reasoning_effort = Some(open_max_core::config::ReasoningEffort::parse(&value).map_err(lexopt::Error::from)?);
            }
            Long("provider") => out.provider = Some(parser.value()?.string()?),
            Long("base-url") => out.base_url = Some(parser.value()?.string()?),
            Long("api-key") => out.api_key = Some(parser.value()?.string()?),
            Long("context-tokens") => out.context_tokens = Some(parser.value()?.parse()?),
            Long("max-agent-tokens") => out.max_agent_tokens = Some(parser.value()?.parse()?),
            Long("max-agent-iterations") => out.max_agent_iterations = Some(parser.value()?.parse()?),
            Short('p') | Long("print") => {
                if out.print {
                    // Subsequent -p closes the previous prompt; empty is an error.
                    flush_prompt_tokens(&mut out.prompts, &mut current)?;
                }
                out.print = true;
            }
            Long("second-look") => out.second_look = true,
            Long("check-effort") => {
                let value = parser.value()?.string()?;
                out.check_effort = Some(open_max_core::config::ReasoningEffort::parse(&value).map_err(lexopt::Error::from)?);
            }
            Long("no-recovery") => out.no_recovery = true,
            Long("json") => out.json = true,
            Long("stdio") => out.stdio = true,
            Long("check") => out.check = true,
            Long("run-examples") => out.run_examples = true,
            Long("all") => out.all = true,
            Long("approve") => set_once(&mut out.approve, "--approve", &mut parser)?,
            Long("forget") => set_once(&mut out.forget, "--forget", &mut parser)?,
            Long("ledger") => out.ledger = true,
            Long("update") => out.update = true,
            Long("recall") => set_once(&mut out.recall, "--recall", &mut parser)?,
            Long("replay") => set_once(&mut out.replay, "--replay", &mut parser)?,
            Long("ledger-repair") => out.ledger_repair = true,
            Long("spec") => set_once(&mut out.spec, "--spec", &mut parser)?,
            Long("mcp-list") => out.mcp_list = true,
            Long("mcp-call") => out.mcp_call = true,
            Long("mcp-timeout") => out.mcp_timeout = Some(parser.value()?.parse()?),
            Long("trust-project") => out.trust_project = true,
            Long("permissions") => set_once(&mut out.permissions, "--permissions", &mut parser)?,
            Long("subagent") => set_once(&mut out.subagent, "--subagent", &mut parser)?,
            Long("worktree") => out.worktree = true,
            Long("readonly") => out.readonly = true,
            Short('V') | Long("version") => {
                println!("openmax {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            Short('h') | Long("help") => {
                println!("{HELP}");
                std::process::exit(0);
            }
            Value(v) => {
                let target = out.login.as_mut().or(out.logout.as_mut());
                if let Some(target) = target.filter(|target| target.is_none() && current.is_empty() && !out.print) {
                    *target = Some(v.string()?);
                } else {
                    let word = v.string()?;
                    out.prompt_words.push(word.clone());
                    current.push(word);
                }
            }
            _ => {
                let hint = if out.mcp_list || out.mcp_call {
                    Some("an MCP server's command and its options go after --")
                } else {
                    spelling_hint(&arg).or(out.print.then_some("a prompt that starts with '-' goes last, after --"))
                };
                let error = arg.unexpected();
                return Err(match hint {
                    Some(hint) => lexopt::Error::from(format!("{error}; {hint}")),
                    None => error,
                });
            }
        }
    }
    // A lone -p with no text reads its prompt from standard input.
    if !current.is_empty() || (out.print && !out.prompts.is_empty()) {
        flush_prompt_tokens(&mut out.prompts, &mut current)?;
    }
    Ok(out)
}

/// Store the value of an operation that acts on one thing. A second
/// occurrence would replace the first, which was then dropped without a word
/// (`--approve a --approve b` approved only b and exited 0), so it is refused.
fn set_once(
    slot: &mut Option<String>,
    flag: &str,
    parser: &mut lexopt::Parser,
) -> Result<(), lexopt::Error> {
    use lexopt::ValueExt;
    if slot.is_some() {
        return Err(lexopt::Error::from(format!("{flag} given twice; run one at a time")));
    }
    *slot = Some(parser.value()?.string()?);
    Ok(())
}

fn flush_prompt_tokens(
    prompts: &mut Vec<String>,
    current: &mut Vec<String>,
) -> Result<(), lexopt::Error> {
    if current.is_empty() {
        return Err(lexopt::Error::from(
            "each --print requires a non-empty prompt".to_string(),
        ));
    }
    let joined = current.join(" ");
    current.clear();
    if joined.trim().is_empty() {
        return Err(lexopt::Error::from(
            "each --print requires a non-empty prompt".to_string(),
        ));
    }
    prompts.push(joined);
    Ok(())
}

/// Whether a human is standing behind an authority-GRANTING command
/// (`--approve`, `--trust-project`, `--permissions`). Two walls, both required:
///
/// 1. Not agent-spawned: the `OPENMAX_SESSION` marker every child carries.
///    That marker alone is one `env -u` away: an agent hitting the
///    in-session refusal reaches for `env -u OPENMAX_SESSION
///    openmax --approve` immediately, and the ledger records the
///    result as a human act.
/// 2. An interactive terminal on stdin - the same wall `--forget` and
///    `--ledger-repair` already stand behind. A `bash` tool call has piped
///    stdio and no tty; the marker can be unset, a terminal cannot be
///    conjured without allocating a pty (the documented ~20-line ceiling,
///    now the SAME ceiling for granting authority as for removing it).
///
/// Human automation (CI, test automation, `cargo test`) has no terminal and is
/// still a human act: `OPENMAX_HUMAN_ATTEST=1` states that explicitly. It
/// is honored only when the session marker is ABSENT, and it is a variable
/// a human sets on purpose - never one a session exports to its children -
/// so an agent must both unset the marker AND forge the attestation, which
/// is a deliberate act with a name, not a stumbled-into one-liner.
///
/// The refusal is returned for the caller to print before it exits 3, so a
/// session that already holds the terminal hands it back first.
fn require_human(what: &str, repair: &str) -> Result<(), String> {
    if std::env::var_os("OPENMAX_SESSION").is_some() {
        return Err(format!(
            "{what} is a human action: this process was started from an agent session; ask the user to run `{repair}`"
        ));
    }
    let attested = std::env::var_os("OPENMAX_HUMAN_ATTEST").is_some_and(|v| v == "1");
    if !attested && !std::io::stdin().is_terminal() {
        return Err(format!(
            "{what} is a human action and this process has no terminal; run `{repair}` from an interactive shell (automation a human runs may set OPENMAX_HUMAN_ATTEST=1)"
        ));
    }
    Ok(())
}

/// Every printed `openmax --approve` quotes its path (core's shell_quote
/// contract): manifest paths are agent-chosen filenames, and a space or
/// metacharacter in one turned the pastable repair into a command that
/// failed on a path fragment (reproduced).
fn approve_command(path: &std::path::Path) -> String {
    format!("openmax --approve {}", open_max_core::doctor::shell_quote(path))
}

/// One approval act on a capability file: `bytes`, the manifest as read, and
/// the code it names, recorded together. `openmax --approve` and `/gate` both
/// approve through here, so the terminal UI grants exactly what the command
/// does. `vouched_code`, when given, is a file the code must include with
/// that hash: the caller wrote it itself, and other bytes there are refused,
/// not approved. `session` records the act as one a person took in that
/// session.
/// Returns the lines that tell the person what was approved.
fn approve_file(
    data_dir: &std::path::Path,
    project: &std::path::Path,
    file: &std::path::Path,
    bytes: &[u8],
    vouched_code: Option<(&std::path::Path, &str)>,
    session: Option<&str>,
) -> Result<Vec<String>, String> {
    let path = file.display();
    let sha = open_max_core::ledger::sha256_hex(bytes);
    // A manifest is a pointer: the file it names is the code that runs,
    // and it sits at an ordinary project path the agent writes freely. So
    // approving the manifest approves that code in the same act - and
    // prints it, because a human cannot bless bytes they were not shown.
    // The code list comes from the bytes just hashed, not a second read:
    // two reads are an interval a concurrent write can split, putting one
    // file's hash on record next to another file's code.
    let code = std::str::from_utf8(bytes)
        .map(|text| open_max_core::ledger::manifest_code_source(file, text, project))
        .unwrap_or_default();
    let mut shas = vec![sha.clone()];
    for entry in &code {
        let Some(code_sha) = &entry.sha256 else {
            return Err(format!(
                "{path} runs {}, which cannot be read; create it first, then approve them together",
                entry.path.display()
            ));
        };
        shas.push(code_sha.clone());
    }
    if let Some((vouched, vouched_sha)) = vouched_code {
        let same = |at: &std::path::Path| at == vouched || at.canonicalize().ok() == vouched.canonicalize().ok();
        if !code.iter().any(|entry| same(&entry.path) && entry.sha256.as_deref() == Some(vouched_sha)) {
            return Err(format!("{} is not the file just written; nothing was approved", vouched.display()));
        }
    }
    open_max_core::ledger::approve_capability(data_dir, project, file, &shas, session)?;
    // The one screen a human reads before vouching for bytes, so
    // no path it lists may forge a line and claim a file the
    // approval does not cover.
    let mut lines = vec![open_max_core::text::one_line(&format!("approved {path} ({})", &sha[..12]))];
    for entry in &code {
        let code_sha = entry.sha256.clone().unwrap_or_default();
        lines.push(open_max_core::text::one_line(&format!(
            "  and the code it runs: {} ({})",
            entry.path.display(),
            &code_sha[..12.min(code_sha.len())]
        )));
    }
    if !code.is_empty() {
        lines.push("editing either revokes this approval; re-run --approve after any change".into());
    }
    // Absolute for the dir comparison: the hook-dir check
    // matches parents against absolute discovery dirs, and the
    // CLI accepts a project-relative path.
    let shape_path = if file.is_absolute() { file.to_path_buf() } else { project.join(file) };
    if let Some(line) = open_max_core::hooks::approved_shape_line(&shape_path, project, data_dir, bytes) {
        lines.push(line);
    }
    Ok(lines)
}

/// The one operation a command line names, None for the interactive
/// session, or why the command line is refused before anything runs.
///
/// `main` performs one operation, and every operation but a session exits
/// when it is done, before the next one is considered. A second operation,
/// or an option only another operation reads, was dropped without a word and
/// the run exited as if that work had happened: `--check --ledger` printed
/// history and exited 0 having validated nothing. Every combination of
/// different flags is decided here, and each refusal names both sides of the
/// conflict (one operation given twice is refused while parsing, by
/// `set_once`). The destructure below is exhaustive, so a new `CliArgs` field
/// stops compiling here until it is placed among the operations or options.
fn operation(cli: &CliArgs) -> Result<Option<&'static str>, String> {
    let CliArgs {
        login,
        logout,
        chatgpt,
        account,
        continue_session,
        session,
        model,
        reasoning_effort,
        provider,
        base_url,
        api_key,
        context_tokens,
        max_agent_tokens,
        max_agent_iterations,
        print,
        second_look,
        check_effort,
        no_recovery,
        json,
        stdio,
        check,
        run_examples,
        all,
        approve,
        forget,
        ledger,
        recall,
        replay,
        ledger_repair,
        spec,
        mcp_list,
        mcp_call,
        mcp_server,
        mcp_timeout,
        trust_project,
        permissions,
        subagent,
        update,
        worktree,
        readonly,
        prompts,
        // The words `prompts` is made of; not a flag of its own.
        prompt_words: _,
    } = cli;
    // Each operation, named by its flag. `--check --stdio` is one operation
    // of its own: validating a protocol stream on stdin.
    let operations: Vec<&'static str> = [
        (login.is_some(), "--login"),
        (logout.is_some(), "--logout"),
        (chatgpt.is_some(), "--chatgpt"),
        (spec.is_some(), "--spec"),
        (*mcp_list, "--mcp-list"),
        (*mcp_call, "--mcp-call"),
        (recall.is_some(), "--recall"),
        (replay.is_some(), "--replay"),
        (*ledger, "--ledger"),
        (*ledger_repair, "--ledger-repair"),
        (approve.is_some(), "--approve"),
        (forget.is_some(), "--forget"),
        (*check, if *stdio { "--check --stdio" } else { "--check" }),
        (*stdio && !*check, "--stdio"),
        (*print, "--print"),
        (subagent.is_some(), "--subagent"),
        (*update, "--update"),
    ]
    .into_iter()
    .filter_map(|(on, flag)| on.then_some(flag))
    .collect();
    if let [first, second, ..] = operations.as_slice() {
        return Err(format!("{first} and {second} are separate operations; run them one at a time"));
    }
    // None is the interactive session.
    let operation = operations.first().copied();
    // Each option and the operations that read it.
    const SESSIONS: &[Option<&str>] = &[None, Some("--stdio"), Some("--print")];
    // A sub-agent's child is a session too, but a new one in a new worktree.
    const RUNS: &[Option<&str>] = &[None, Some("--stdio"), Some("--print"), Some("--subagent")];
    const MCP: &[Option<&str>] = &[Some("--mcp-list"), Some("--mcp-call")];
    let options: [(bool, &str, &[Option<&str>]); 22] = [
        (account.is_some(), "--account", &[Some("--chatgpt")]),
        (*trust_project, "--trust-project", RUNS),
        (permissions.is_some(), "--permissions", RUNS),
        (*continue_session, "--continue", SESSIONS),
        (session.is_some(), "--session", SESSIONS),
        (model.is_some(), "--model", RUNS),
        (reasoning_effort.is_some(), "--effort", RUNS),
        (provider.is_some(), "--provider", RUNS),
        (base_url.is_some(), "--base-url", RUNS),
        (api_key.is_some(), "--api-key", RUNS),
        (context_tokens.is_some(), "--context-tokens", RUNS),
        (max_agent_tokens.is_some(), "--max-agent-tokens", &RUNS[1..]), // runs a program starts
        (max_agent_iterations.is_some(), "--max-agent-iterations", &RUNS[1..]),
        (*json, "--json", &[Some("--print"), Some("--subagent"), Some("--check"), Some("--recall"), Some("--replay"), Some("--mcp-list")]),
        (*run_examples, "--run-examples", &[Some("--check")]),
        (*all, "--all", &[Some("--check")]),
        (mcp_timeout.is_some(), "--mcp-timeout", MCP),
        (*worktree, "--worktree", &[Some("--subagent")]),
        (*readonly, "--readonly", &[Some("--subagent")]),
        (*second_look, "--second-look", &[Some("--print")]),
        (check_effort.is_some(), "--check-effort", &[Some("--print")]),
        (*no_recovery, "--no-recovery", &[Some("--print")]),
    ];
    for (on, flag, readers) in options {
        if !on || readers.contains(&operation) {
            continue;
        }
        return Err(match operation {
            Some(operation) => format!("{operation} does not use {flag}; run them separately"),
            None => {
                let readers: Vec<&str> = readers.iter().flatten().copied().collect();
                let readers = match readers.split_last() {
                    Some((last, rest)) if !rest.is_empty() => format!("{}, or {last}", rest.join(", ")),
                    _ => readers.concat(),
                };
                format!("{flag} requires {readers}")
            }
        });
    }
    if *second_look && prompts.len() > 1 { return Err("--second-look checks one prompt; give a single -p".into()) }
    if check_effort.is_some() && !*second_look { return Err("--check-effort requires --second-look".into()) }
    if *no_recovery && !*second_look { return Err("--no-recovery requires --second-look".into()) }
    if let Some(mode) = permissions.as_deref().filter(|mode| open_max_core::config::ApprovalMode::parse(mode).is_none()) { return Err(format!("--permissions takes auto, ask or readonly, not '{mode}'")) }
    // A replay prints the JSON lines `--print --json` prints, so it is asked
    // for the same way.
    if operation == Some("--replay") && !*json {
        return Err("--replay prints the recorded JSON lines; add --json".into());
    }
    if let Some(operation) = operation.filter(|op| *op != "--print" && !prompts.is_empty()) {
        let words = open_max_core::text::one_line(&prompts.join(" "));
        let hint = match operation {
            "--stdio" => "; it reads commands on stdin",
            "--check --stdio" => "; it reads the stream on stdin",
            "--mcp-list" => "; the server's command goes after --",
            "--mcp-call" => "; the server's command goes after --, and the call on stdin",
            "--subagent" => "; the task is the one quoted argument after --subagent",
            _ => "",
        };
        return Err(format!("{operation} takes no other arguments (got '{words}'){hint}"));
    }
    if let Some(operation @ ("--mcp-list" | "--mcp-call")) = operation {
        if mcp_server.as_ref().is_none_or(|words| words.is_empty()) {
            return Err(format!(
                "{operation} needs the MCP server's command after --: openmax {operation} -- <command> [args...]"
            ));
        }
    }
    if let Some(task) = subagent {
        if task.trim().is_empty() {
            return Err("--subagent requires a non-empty task".into());
        }
        // Isolation is explicit on the command line: either a new git worktree
        // or in-place readonly mode with no writes.
        if !*worktree && !*readonly {
            return Err(
                "--subagent requires --worktree or --readonly; --worktree runs the child in a new git worktree and --readonly runs it in place without writes (-p runs a task in this tree)"
                    .into(),
            );
        }
    }
    if mcp_timeout.is_some_and(|secs| !(1..=mcp::MAX_TIMEOUT_SECS).contains(&secs)) {
        return Err(format!("--mcp-timeout takes 1 to {} seconds", mcp::MAX_TIMEOUT_SECS));
    }
    // A named provider carries its own base_url and key, so a flag for
    // either beside it would be ignored or sent to the wrong server.
    for (on, flag) in [(base_url.is_some(), "--base-url"), (api_key.is_some(), "--api-key")] {
        if on && provider.is_some() {
            return Err(format!(
                "--provider and {flag} both choose the endpoint; a provider's base_url and key are in ~/.openmax/providers.json"
            ));
        }
    }
    for (target, flag) in [(login, "--login"), (logout, "--logout")] {
        if target.as_ref().and_then(Option::as_ref).is_some_and(|name| name.trim().is_empty()) {
            return Err(format!("{flag} takes a non-empty provider name"));
        }
    }
    if chatgpt.as_deref().is_some_and(|a| !matches!(a, "login" | "logout" | "status" | "models")) {
        return Err("--chatgpt takes login, logout, status, or models".into());
    }
    key_flags(cli).problem().map_or(Ok(operation), Err)
}

/// The settings flags of this command line, for `Core::apply_key_flags`,
/// trimmed once here, so the value checked is the value written and
/// compared with the file's.
fn key_flags(cli: &CliArgs) -> open_max_core::config::KeyFlags {
    let trimmed = |value: &Option<String>| value.as_deref().map(|v| v.trim().to_string());
    open_max_core::config::KeyFlags {
        provider: trimmed(&cli.provider),
        base_url: trimmed(&cli.base_url),
        api_key: trimmed(&cli.api_key),
        model: trimmed(&cli.model),
        context_tokens: cli.context_tokens,
        reasoning_effort: cli.reasoning_effort,
        max_agent_tokens: cli.max_agent_tokens,
        max_agent_iterations: cli.max_agent_iterations,
    }
}

/// Why `--context-tokens` does not size this run, or None. settings.json's
/// `context_tokens` is a provider's fallback: the window its providers.json
/// entry gives the model wins, so the flag, written or not, is not the
/// window the run uses.
fn unused_window(flag: usize, endpoint: &open_max_core::providers::ActiveEndpoint) -> Option<String> {
    let provider = endpoint.provider.as_deref().unwrap_or_default();
    (flag != endpoint.context_tokens).then(|| {
        format!(
            "--context-tokens {flag} is not this run's window: provider '{provider}' gives model {} {} tokens in ~/.openmax/providers.json, which wins",
            endpoint.model, endpoint.context_tokens
        )
    })
}

/// Why the settings flags cannot configure this run, read against
/// settings.json before the trust grant so a refused flag writes nothing,
/// or None (see `KeyFlags::conflict`). A settings file that does not parse
/// is left for `Core::new` to report.
fn settings_conflict(cli: &CliArgs, data_dir: &std::path::Path) -> Option<String> {
    open_max_core::config::load(data_dir).ok().and_then(|file| key_flags(cli).conflict(&file))
}

fn spelling_hint(arg: &lexopt::Arg<'_>) -> Option<&'static str> {
    use lexopt::prelude::*;
    match arg {
        Long("resume") | Short('r') => Some("use --continue for the latest session or --session <id> for a named session"),
        Long("max-rounds") => Some("use --max-agent-iterations <n> to cap rounds per turn"),
        Value(word) if word == "help" => Some("'help' is not a command"),
        Value(word) if word == "version" => Some("'version' is not a command; use --version to see the version"),
        _ => None,
    }
}

#[cold]
fn usage_error(reason: impl std::fmt::Display) -> ! {
    let reason = open_max_core::text::one_line(&reason.to_string());
    eprintln!("openmax: {reason}\nRun openmax --help to see the options.");
    std::process::exit(2);
}

fn main() -> std::io::Result<std::process::ExitCode> {
    let cli = match parse_args() {
        Ok(a) => a,
        // A run's watcher: a command line no run parses (`execution::lifeline`).
        Err(_) if open_max_core::execution::lifeline(&std::env::args_os().skip(1).collect::<Vec<_>>()) => {
            return Ok(std::process::ExitCode::SUCCESS);
        }
        Err(e) => usage_error(e),
    };

    let operation = match operation(&cli) {
        Ok(operation) => operation,
        Err(reason) => usage_error(reason),
    };

    // While this is the only thread, and before any tool or hook can run.
    hide_from_command_line(cli.prompt_words.iter().chain(&cli.subagent));

    if let Some(file) = &cli.replay {
        std::process::exit(replay(std::path::Path::new(file)));
    }

    // Here, while this is the only thread: no other reads the environment.
    if operation == Some("--subagent") && cli.worktree {
        subagent::clear_repository_variables();
    }

    // The interactive session at a terminal paints its first frame before
    // the runtime exists. Every other run, a session without a terminal at
    // both ends included, starts on the runtime.
    if operation.is_none() {
        if let [word] = cli.prompt_words.as_slice() {
            if let Some(hint) = spelling_hint(&lexopt::Arg::Value(word.into())) {
                usage_error(hint);
            }
        }
        if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() && exit_after_grant(&cli, true).is_none() {
            // While this is the only thread: every command the session runs
            // inherits the mark its exit reads back.
            leftover::mark_run();
            return session(cli);
        }
        if !cli.prompts.is_empty() {
            usage_error("an interactive prompt needs a terminal on stdin and stdout; use -p to run without one");
        }
    }
    runtime(None, runtime_workers(&cli)).block_on(run(cli))
}

/// Blank each argv word that equals one of `words` (the prompt and a
/// `--subagent` task) in this process's command line, as `/proc/<pid>/cmdline`
/// shows it to `ps`, `pgrep -f` and `pkill -f`. A task names the processes it
/// asks for ("write /app/pystan_analysis.py"), so a prompt left there makes
/// a tool's `pkill -f pystan_analysis` stop the run itself: two
/// Terminal-Bench trials ended that way, at exit 143. The program and its
/// options stay listed. Linux only, where the kernel names the argument
/// block's bounds in `/proc/self/stat`; elsewhere, and on any read that
/// fails, the command line is left as it is. `main` has read its arguments
/// before this, and nothing reads them after.
#[cfg(target_os = "linux")]
fn hide_from_command_line<'a>(words: impl Iterator<Item = &'a String>) {
    let words: Vec<&[u8]> = words.map(|w| w.as_bytes()).filter(|w| !w.is_empty()).collect();
    if words.is_empty() {
        return;
    }
    let Some((start, end)) = std::fs::read_to_string("/proc/self/stat").ok().and_then(|stat| {
        // After the command name's closing parenthesis, field 3 comes first;
        // arg_start and arg_end are fields 48 and 49.
        let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(45);
        Some((fields.next()?.parse::<usize>().ok()?, fields.next()?.parse::<usize>().ok()?))
    }) else {
        return;
    };
    if start == 0 || end <= start {
        return;
    }
    // SAFETY: [start, end) is this process's argument block, which the kernel
    // placed on the main thread's stack at exec and which stays mapped and
    // writable for the process's life. No other thread runs yet, and no
    // reference into it is held: the standard library keeps raw pointers to
    // it and copies a word out only when the arguments are read, which
    // `main` has finished.
    let block = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, end - start) };
    for word in block.split_mut(|b| *b == 0).skip(1) {
        if let Some(hidden) = hidden_part(word, &words) {
            word[hidden].fill(0);
        }
    }
}

/// The bytes of argv word `word` that are one of `words`: the whole word, or
/// the value of an option given as `--option=<value>` (`--subagent=<task>`),
/// whose name stays listed.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn hidden_part(word: &[u8], words: &[&[u8]]) -> Option<std::ops::Range<usize>> {
    if words.contains(&word) {
        return Some(0..word.len());
    }
    let value = word.strip_prefix(b"--")?.iter().position(|b| *b == b'=')? + 3;
    words.contains(&&word[value..]).then_some(value..word.len())
}

#[cfg(not(target_os = "linux"))]
fn hide_from_command_line<'a>(_: impl Iterator<Item = &'a String>) {}

/// The worker threads of a print or stdio run's runtime. Its frontend, which
/// writes the events and waits on a quit or on a stop's deadline, runs on the
/// main thread inside `block_on`, and the session's turns run on the worker,
/// so a worker held in a lock wait (a cancelled turn saving while another
/// process holds the session index) still leaves the stop on time. File
/// tools run on the blocking pool and commands as processes, so a round's
/// calls still run beside each other, up to `max_parallel_tools`. The
/// default runtime starts one worker per core, each with a stack and a run
/// queue of its own, for work that keeps one busy: on a 10-core machine,
/// about 240 KiB of a two-round turn's peak RSS (see
/// `headless_turn_peak_rss_stays_under_its_ratchet`).
const HEADLESS_WORKERS: usize = 1;

/// The worker threads of the runtime `main` starts for `cli`: one for a print
/// or stdio run (`HEADLESS_WORKERS`), else one per core.
fn runtime_workers(cli: &CliArgs) -> Option<usize> {
    (cli.print || cli.stdio).then_some(HEADLESS_WORKERS)
}

/// `--replay <file> --json`: print the lines an event log recorded, each as
/// `--print --json` prints it (`sessions::replay_events`), so a print run's
/// log prints that run's stdout, less its `tool_progress` lines. It reads that one file and nothing else, no
/// runtime, settings, trust, endpoint or data dir, so a log copied to another
/// machine prints the same there. 0 once every line is out, 1 when the file
/// is not a log this build replays, is damaged, or stdout refused a line.
fn replay(file: &std::path::Path) -> i32 {
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    match open_max_core::sessions::replay_events(file, &mut out) {
        Ok(()) => 0,
        Err(e) => {
            drop(out);
            eprintln!("openmax: {e}");
            1
        }
    }
}

/// The runtime every run works on: the session's from behind its first
/// frame, every other run's from the start, with `workers` worker threads,
/// or one per core when None. One that cannot start ends the run through
/// `refuse`, after `granted`, the lines of a grant and of the settings flags
/// made before it.
fn runtime(granted: Option<&str>, workers: Option<usize>) -> tokio::runtime::Runtime {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    if let Some(workers) = workers {
        builder.worker_threads(workers);
    }
    builder
        .enable_all()
        .build()
        .unwrap_or_else(|e| refuse(1, &format!("failed to start the runtime: {e}"), granted))
}

/// The interactive session at a terminal, painted first: the terminal is set
/// up and the shell of an empty session painted (`app::draw_shell`) before
/// any file is read or any thread starts, the signal watcher's included
/// (`hold_quit_signals`), so the first frame waits on no disk and no thread.
/// Trust, settings and the session come behind it, and the session's own
/// first frame paints over the shell what they add. A refusal among them (a
/// project that is not trusted, a grant asked for from an agent session,
/// settings that do not parse) hands the terminal back first and prints on
/// the shell, as it did before the session took the screen (`refuse`); the
/// trust question is asked there too (`on_the_shell`), and the line a grant
/// reports prints there once the session ends, or ahead of a refusal. Until
/// the session's loop reads the quit, the first signal ends the run
/// (`QUIT_UNREAD`), and Ctrl+C at the terminal raises one (`signal_keys`).
/// Input is read only once trust is settled, so keys typed ahead answer the
/// question, as they did when it came first, and otherwise wait for the
/// session.
fn session(cli: CliArgs) -> std::io::Result<std::process::ExitCode> {
    let data_dir = data_dir();
    QUIT_UNREAD.store(true, Ordering::SeqCst);
    // Held back from before the terminal changes, for the reason `run`
    // gives, until their watcher has started behind the first frame.
    let (mut terminal, project, quit) = hold_quit_signals(|| {
        let mut terminal =
            init_terminal().unwrap_or_else(|e| refuse(1, &format!("failed to initialize terminal: {e}"), None));
        let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        if let Err(e) = app::draw_shell(&mut terminal, &project) {
            refuse(1, &format!("failed to draw the first frame: {e}"), None);
        }
        (terminal, project, watch_quit_signals(true))
    });
    signal_keys(true);

    // Behind the first frame, as every file read is, and before anything
    // can start a tool: as `run` does, stop the tool groups a harness killed
    // outright left running, then record this session's own for a watcher.
    open_max_core::execution::reap_left_behind_groups(&data_dir, true);
    if let Some(reason) = settings_conflict(&cli, &data_dir) {
        refuse(2, &reason, None);
    }
    let ask = || {
        on_the_shell(&mut terminal, || {
            prompt_trust(&mut std::io::stdin().lock(), &mut std::io::stderr(), &data_dir, &project)
        })
    };
    let granted = ensure_project_trust(&cli, &data_dir, &project, ask).unwrap_or_else(|e| refuse(3, &e, None));
    let (core, core_rx) = Core::new(data_dir).unwrap_or_else(|e| refuse(2, &e, granted.as_deref()));
    let notes = apply_endpoint_flags(&core, &cli).unwrap_or_else(|e| refuse(1, &e, granted.as_deref()));
    // What the settings flags did prints with the grant's line.
    let granted = granted.into_iter().chain(notes).reduce(|lines, line| format!("{lines}\n{line}"));
    start_input();
    let runtime = runtime(granted.as_deref(), None);
    let args = app::Args {
        continue_session: cli.continue_session, session: cli.session,
        prompt: cli.prompts.into_iter().next(), quit: quit.clone(),
    };
    let (result, warnings, summary) = runtime.block_on(app::run(terminal, core.clone(), core_rx, args));
    // An update resumes the session itself, and names the command on failure.
    let summary = if update::requested() { Default::default() } else { summary };
    restore_terminal();
    runtime.block_on(open_max_core::chatgpt::finish_refreshes());
    let code = end_session(result, warnings, granted);
    print_lines(&summary.head);
    drop(runtime);
    // The runtime's shutdown has stopped every tool group; what still runs
    // with the session's mark left them (`leftover`). Reported, not stopped.
    print_lines(&leftover::exit_report(&leftover::left_after_exit(std::time::Duration::from_millis(50))));
    // Last, so the command that resumes the session ends what the shell shows.
    print_lines(summary.resume.as_slice());
    match update::relaunch(&core) {
        Some(failed) => Ok(std::process::ExitCode::from(u8::try_from(failed).unwrap_or(1))),
        None => code,
    }
}

/// End a run that cannot go on, on the shell: hand back the terminal a
/// session that painted first holds, print `granted`, the lines a trust
/// grant and the settings flags made behind the first frame report, then
/// why, and exit with `code`.
fn refuse(code: i32, reason: &str, granted: Option<&str>) -> ! {
    restore_terminal();
    if let Some(line) = granted {
        eprintln!("{line}");
    }
    eprintln!("openmax: {reason}");
    std::process::exit(code)
}

/// Set while a session that painted first has no loop to read a quit: from
/// before the terminal is taken, through trust (the question on the shell
/// included), settings and the session's own start (its prompt history, the
/// session `--continue` resumes), until its loop reads the quit
/// (`quit_is_read`). The first signal then takes the exit at once, as it did
/// when trust and settings came before the session took the terminal, and as
/// it does at the shell's own prompt. A quit left for the loop would wait on
/// storage that stalls, or on the answer.
static QUIT_UNREAD: AtomicBool = AtomicBool::new(false);

/// Called by the session's loop as it starts to read the quit (see
/// `app::event_loop`): from here a signal is the loop's to read, and Ctrl+C
/// is a key again. A run that never set `QUIT_UNREAD` is left as it is.
fn quit_is_read() {
    if QUIT_UNREAD.load(Ordering::SeqCst) {
        signal_keys(false);
        QUIT_UNREAD.store(false, Ordering::SeqCst);
    }
}

/// Whether Ctrl+C and Ctrl+\ at the terminal raise SIGINT and SIGQUIT in
/// raw mode, which turns that off (ISIG). A session that painted first turns
/// it on until its loop reads keys, so Ctrl+C ends a start that waits on
/// storage, as it did when trust and settings were read before raw mode; the
/// signal watcher takes it (`QUIT_UNREAD`). Ctrl+Z stays a key: a stop there
/// would leave the shell on the alternate screen in raw mode. Leaving raw
/// mode restores the terminal's own settings, whatever this changed, and a
/// restore that came first is left as it is (`while_raw`).
#[cfg(unix)]
fn signal_keys(on: bool) {
    while_raw(&TERM_MODES, || {
        // SAFETY: tcgetattr fills one termios, which tcsetattr then reads.
        unsafe {
            let mut mode: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(libc::STDIN_FILENO, &mut mode) != 0 {
                return;
            }
            if on {
                mode.c_lflag |= libc::ISIG;
                mode.c_cc[libc::VSUSP] = libc::_POSIX_VDISABLE;
            } else {
                mode.c_lflag &= !libc::ISIG;
            }
            libc::tcsetattr(libc::STDIN_FILENO, libc::TCSANOW, &mode);
        }
    });
}

#[cfg(not(unix))]
fn signal_keys(_: bool) {}

/// Run `ask` on the shell while a session holds the terminal: the terminal
/// is handed back (the shell's screen, cooked input) for it, and taken again
/// only if it succeeds. Entering the alternate screen again blanks it, and
/// `terminal` is replaced by one whose buffers are blank too, so the next
/// frame paints whole. `Terminal::clear` would first ask the terminal for the
/// cursor position and fail the run where no answer comes. Taken again, the
/// terminal is in raw mode with Ctrl+C a signal, as before (`signal_keys`).
/// A failure leaves the terminal with the shell, where the refusal prints.
/// Taking it again can fail like the first time, and ends the run the same
/// way.
fn on_the_shell<E>(
    terminal: &mut ui::transcript::Term,
    ask: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    restore_terminal();
    ask()?;
    if let Err(e) = enter_terminal().and_then(|()| {
        *terminal = frame_terminal()?;
        Ok(())
    }) {
        refuse(1, &format!("failed to initialize terminal: {e}"), None);
    }
    signal_keys(true);
    Ok(())
}

/// Run setup with the shell's screen, then resume the same application on every
/// nonfatal outcome. Setup reads its keys from `keys`, the session's reader.
async fn setup_on_shell(
    terminal: &mut ui::transcript::Term,
    dir: &std::path::Path,
    action: setup::Action,
    target: Option<&str>,
    keys: &mut tokio::sync::mpsc::UnboundedReceiver<crossterm::event::Event>,
) -> std::io::Result<Result<Option<setup::Selection>, String>> {
    restore_terminal();
    let keys = futures_util::stream::poll_fn(|cx| keys.poll_recv(cx).map(|key| key.map(Ok)));
    let result = setup::run(dir, action, target, Some(Box::new(keys))).await;
    enter_terminal()?;
    *terminal = frame_terminal()?;
    start_input();
    signal_keys(false);
    enable_keyboard_enhancement();
    Ok(result)
}

/// Run an authentication command on the data directory until it ends or a
/// quit signal stops it, and the exit code that says which.
async fn authenticate<F: std::future::Future<Output = Result<(), String>>>(
    run: impl FnOnce(std::path::PathBuf) -> F,
) -> std::process::ExitCode {
    let dir = data_dir();
    let quit = watch_quit_signals(false);
    let result = tokio::select! {
        result = run(dir) => Some(result),
        _ = quit.notified() => None,
    };
    open_max_core::chatgpt::finish_refreshes().await;
    if signalled() { return std::process::ExitCode::from(quit_status() as u8); }
    match result {
        Some(Ok(())) => std::process::ExitCode::SUCCESS,
        Some(Err(error)) => { eprintln!("openmax: {error}"); std::process::ExitCode::from(1) }
        None => std::process::ExitCode::from(quit_status() as u8),
    }
}

fn data_dir() -> std::path::PathBuf {
    default_data_dir().unwrap_or_else(|reason| refuse(2, reason, None))
}

/// The run of everything but a session painted first (see `main`).
async fn run(mut cli: CliArgs) -> std::io::Result<std::process::ExitCode> {
    let request = cli.login.as_ref().map(|target| (setup::Action::Login, target.as_deref(), "--login"))
        .or_else(|| cli.logout.as_ref().map(|target| (setup::Action::Logout, target.as_deref(), "--logout")));
    if let Some((action, target, flag)) = request {
        let allowed = if std::env::var_os("OPENMAX_SESSION").is_none() && !setup::has_terminal() {
            Err(format!("no terminal for provider setup. Run `openmax {flag}` in a terminal.\nFor unattended setup with files or flags, see docs/unattended.md: Set up state and the model."))
        } else {
            require_human("changing provider authentication", &format!("openmax {flag}"))
        };
        if let Err(error) = allowed {
            eprintln!("openmax: {error}");
            return Ok(std::process::ExitCode::from(3));
        }
        return Ok(authenticate(|dir| async move {
            match Box::pin(setup::run(&dir, action, target, None)).await? {
                Some((provider, model)) => setup::select_unless_chosen(&dir, &provider, &model),
                None => Ok(()),
            }
        })
        .await);
    }
    if cli.update {
        return Ok(std::process::ExitCode::from(u8::try_from(Box::pin(update::run(&data_dir())).await).unwrap_or(1)));
    }
    if let Some(action) = &cli.chatgpt {
        if matches!(action.as_str(), "login" | "logout") {
            if let Err(e) = require_human("changing ChatGPT authentication", &format!("openmax --chatgpt {action}")) {
                eprintln!("openmax: {e}");
                return Ok(std::process::ExitCode::from(3));
            }
        }
        let account = cli.account.as_deref().unwrap_or("main");
        return Ok(authenticate(|dir| async move { chatgpt::run(&dir, action, account).await }).await);
    }
    if let Some(surface) = &cli.spec {
        // `usage` is the one dynamic surface: it joins each extension's
        // frozen-prompt cost (paid on every request) with its recorded use,
        // so the agent can see which of its own creations are pure tax and
        // prune them - the deletion roadmap applied to the agent's toolbox.
        if surface == "usage" {
            print_usage_economics(&data_dir());
            std::process::exit(0);
        }
        // Pure print: no session, no endpoint, no state dir, no trust. The
        // error path lists every valid surface so a wrong guess self-corrects.
        match open_max_core::spec::render(surface) {
            Some(text) => {
                println!("{text}");
                std::process::exit(0);
            }
            None => {
                eprintln!(
                    "openmax: unknown spec surface '{surface}'; available: {}",
                    open_max_core::spec::SURFACES.join(", ")
                );
                std::process::exit(2);
            }
        }
    }

    if cli.mcp_list || cli.mcp_call {
        // A one-shot protocol client, outside the agent loop: no session, no
        // endpoint, no state dir, no trust. What it starts is the command the
        // caller named, run exactly as the caller could run it.
        let server = cli.mcp_server.as_deref().unwrap_or_default();
        let timeout = std::time::Duration::from_secs(
            cli.mcp_timeout.unwrap_or(mcp::DEFAULT_TIMEOUT_SECS),
        );
        let code = match cli.mcp_list {
            true => mcp::list(server, timeout, cli.json),
            false => mcp::call(server, timeout),
        };
        std::process::exit(code);
    }

    if cli.check && cli.stdio {
        // Protocol conformance reads stdin, not project or user files.
        std::process::exit(stdio::run_conformance());
    }

    let data_dir = data_dir();
    if let Some(query) = &cli.recall {
        // Read-only introspection: no session, no endpoint, no trust gate.
        // Recall only ever surfaces this project's own history (the session
        // index is keyed by project), and the index matches this path, as
        // given or resolved, against the resolved path each session was
        // recorded in.
        let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // Settings are how a turn reaches a provider and what it may spend;
        // recall reads neither, so a settings file this process will never act
        // on must not be able to hide the project's own history. Reported on
        // stderr, so a `--json` consumer still gets clean output on stdout.
        let (core, _rx, unreadable_settings) =
            open_max_core::state::Core::read_only(data_dir);
        if let Some(reason) = unreadable_settings {
            eprintln!(
                "openmax: {reason}\n  searching history anyway: recall never reads settings, \
                 but every other command will refuse until this is fixed"
            );
        }
        match open_max_core::recall::recall(&core, &project, query) {
            Ok(report) => {
                if cli.json {
                    println!("{}", serde_json::to_string(&report).unwrap_or_else(|_| "{}".into()));
                } else {
                    print!("{}", open_max_core::recall::render(&report));
                }
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("openmax: {e}");
                std::process::exit(2);
            }
        }
    }

    if cli.ledger {
        // Capability-file history is no longer recorded, so there is nothing
        // to print. The flag stays accepted so a script that calls it keeps
        // working, and says where this project's records and the object
        // copies earlier builds made are kept: as they are, never deleted.
        let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let dir = open_max_core::ledger::project_dir(&data_dir, &project);
        println!(
            "--ledger is deprecated: capability-file history is no longer recorded; this project's existing records and objects are kept, unchanged, in {}",
            dir.display()
        );
        std::process::exit(0);
    }

    if cli.ledger_repair {
        use open_max_core::ledger::RepairPlan;
        // Repair rewrites the record of what happened, so it is a human
        // action for the same reason approval is - and guarded the same way
        // as --forget: the marker is one `unset` away from any shell the
        // agent already has, so a terminal and a typed word stand behind it.
        // The same honest ceiling applies; see the --forget comment.
        if std::env::var_os("OPENMAX_SESSION").is_some() {
            eprintln!(
                "openmax: ledger repair is a human action: this process was started from an agent session; ask the user to run `openmax --ledger-repair`"
            );
            std::process::exit(3);
        }
        let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let plan = open_max_core::ledger::repair_plan(&data_dir, &project);
        // The word the human must type is the operation they just read, so a
        // confirmation proves they saw which repair this is.
        let word = match &plan {
            RepairPlan::Nothing => None,
            RepairPlan::Repin => {
                println!(
                    "the last append landed but its chain-head pin did not (an interrupted write)."
                );
                println!("re-pinning keeps every record; nothing gains authority.");
                Some("repin")
            }
            RepairPlan::QuarantineTail { tail } => {
                println!(
                    "{} record(s) sit past the pinned chain head, and some grant or retire authority:",
                    tail.len()
                );
                for r in tail {
                    let sha = r.sha256.as_deref().unwrap_or("-");
                    println!(
                        "  {}  {:<16} {}  {}",
                        open_max_core::ledger::format_ts(r.ts),
                        r.kind.as_str(),
                        &sha[..12.min(sha.len())],
                        r.path.display(),
                    );
                }
                println!(
                    "nobody's pin vouches for these lines, so repair sets them aside (nothing is deleted)."
                );
                println!(
                    "if an approval above is one you performed, re-run `openmax --approve <path>` afterwards."
                );
                Some("quarantine")
            }
            RepairPlan::Quarantine { records, approvals } => {
                println!(
                    "the ledger does not verify: {records} record(s), {approvals} of them approval-grade, will be set aside (nothing is deleted)."
                );
                println!("a new chain starts at the next approval; every approval must be granted again.");
                Some("quarantine")
            }
        };
        if let Some(word) = word {
            if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
                eprintln!(
                    "openmax: --ledger-repair changes what this project's history vouches for, so it only runs at an interactive terminal"
                );
                std::process::exit(3);
            }
            print!("type `{word}` to confirm: ");
            let _ = std::io::stdout().flush();
            let mut answer = String::new();
            if std::io::stdin().read_line(&mut answer).is_err() || answer.trim() != word {
                eprintln!("openmax: confirmation did not match; nothing was changed");
                std::process::exit(1);
            }
        }
        match open_max_core::ledger::repair(&data_dir, &project) {
            Ok(outcome) => {
                match outcome.quarantined {
                    Some(path) => {
                        println!(
                            "quarantined {} unverifiable record(s) to {}",
                            outcome.records,
                            path.display()
                        );
                        println!("a new chain starts at the next approval; nothing was deleted, and stored objects are untouched");
                        if outcome.approvals > 0 {
                            println!(
                                "{} approval(s) went with it: re-approve each file you still trust with `openmax --approve <path>`",
                                outcome.approvals
                            );
                        }
                    }
                    None if outcome.repinned => {
                        println!("re-pinned the chain head after an interrupted write; no records were lost")
                    }
                    None => println!("ledger verifies; nothing to repair"),
                }
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("openmax: {e}");
                std::process::exit(1);
            }
        }
    }

    if let Some(path) = &cli.approve {
        // Approval is a human action, exactly like trust; see require_human
        // for the two walls and why the marker alone was not one.
        if let Err(e) = require_human("approval", &approve_command(std::path::Path::new(path))) {
            eprintln!("openmax: {e}");
            std::process::exit(3);
        }
        let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let file = std::path::Path::new(path);
        let bytes = match std::fs::read(file) {
            Ok(bytes) => bytes,
            Err(e) => {
                eprintln!("openmax: cannot read {path}: {e}");
                std::process::exit(1);
            }
        };
        match approve_file(&data_dir, &project, file, &bytes, None, None) {
            Ok(lines) => {
                for line in lines {
                    println!("{line}");
                }
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("openmax: {e}");
                std::process::exit(1);
            }
        }
    }

    if let Some(path) = &cli.forget {
        // Retiring an approval REMOVES a gate, which is why it is guarded
        // harder than granting one. `--approve` and `--trust-project` add
        // authority and leave an auditable artifact behind: a content hash
        // pinned to bytes a human can read afterwards. This leaves nothing,
        // so the session marker alone is too thin a wall - an agent holding
        // `bash` clears an environment variable with `unset`.
        //
        // What the terminal check buys is cost, not impossibility, and the
        // measured numbers are worth stating rather than implying. It removes
        // the one-liner: `unset OPENMAX_SESSION; openmax --forget <path>` now
        // exits 3. It does not stop an attacker who allocates a pty and
        // answers this prompt - roughly twenty lines of Python, verified to
        // still retire the approval. What is left for `bash` to do outright
        // is destroy ledger state, and destruction now fails closed: a
        // removed or rewritten chain reads as tamper, surrenders every
        // approval, and waits for `--ledger-repair`. The one memory an
        // attacker can still erase wholesale is the ledger directory itself,
        // which forgets that a gate ever existed - documented, detected by
        // nothing short of an OS sandbox.
        //
        // So this is a speed bump on the supported route, not a boundary.
        // Without an OS sandbox that is the honest ceiling, the same one
        // trust lives at; the marker check stays as the cheap first line.
        if std::env::var_os("OPENMAX_SESSION").is_some() {
            eprintln!(
                "openmax: approvals are human actions: this process was started from an agent session; ask the user to run `openmax --forget {path}`"
            );
            std::process::exit(3);
        }
        let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let file = std::path::Path::new(path);
        let target = if file.is_absolute() { file.to_path_buf() } else { project.join(file) };
        if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
            eprintln!(
                "openmax: --forget retires a human-installed policy, so it only runs at an interactive terminal.\n\
                 without one, restore the file to its approved bytes instead"
            );
            std::process::exit(3);
        }
        println!("about to retire the approval recorded at {}", target.display());
        println!(
            "if that file was a gate, the policy it enforced stops being expected and stops being enforced."
        );
        print!("type the path exactly as given to confirm: ");
        let _ = std::io::stdout().flush();
        let mut answer = String::new();
        if std::io::stdin().read_line(&mut answer).is_err() {
            eprintln!("openmax: could not read a confirmation; nothing was changed");
            std::process::exit(1);
        }
        if !forget_confirmed(&answer, path, &target) {
            eprintln!("openmax: confirmation did not match; nothing was changed");
            std::process::exit(1);
        }
        match open_max_core::ledger::forget_capability(&data_dir, &project, &target) {
            Ok(true) => {
                println!("forgot {path}; the harness no longer expects a capability file there");
                if target.exists() {
                    println!(
                        "note: the file is still on disk and its content approval still stands"
                    );
                }
                std::process::exit(0);
            }
            Ok(false) => {
                eprintln!("openmax: no approved capability is recorded at {path}");
                std::process::exit(1);
            }
            Err(e) => {
                eprintln!("openmax: {e}");
                std::process::exit(1);
            }
        }
    }

    // Every launch that can start a turn or a tool first stops the groups a
    // harness killed outright left running, then records its own for a watcher.
    open_max_core::execution::reap_left_behind_groups(&data_dir, true);

    if cli.check {
        // Pure filesystem validation: no session, no endpoint.
        let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // The text face's repair commands name files relative to the project.
        let findings = match cli.json {
            true => open_max_core::doctor::check(&project, &data_dir),
            false => open_max_core::doctor::check_for_report(&project, &data_dir),
        };
        if cli.json {
            // Machine face of the full report (every finding, as --all
            // prints it): the agent parses this in-turn.
            let mut array: Vec<serde_json::Value> = findings
                .iter()
                .map(|f| {
                    serde_json::json!({
                        "surface": f.kind,
                        "path": f.path.display().to_string(),
                        "status": f.status.as_str(),
                        "message": f.status.summary(),
                    })
                })
                .collect();
            let mut failed = open_max_core::doctor::has_errors(&findings);
            if cli.run_examples {
                // Examples belong in the machine report too: the consumer most
                // likely to gate on it is an agent verifying a tool it just
                // wrote, and all-green for a proof that never ran is a lie.
                let (rows, failures) = tool_example_rows(&project, &data_dir).await;
                array.extend(rows);
                failed = failed || failures > 0;
            }
            println!("{}", serde_json::Value::Array(array));
            std::process::exit(if failed { 1 } else { 0 });
        }
        // With --run-examples there is still a verdict to report (or a refusal
        // to explain), and both faces have to agree on the exit code.
        if findings.is_empty() && !cli.run_examples {
            println!(
                "no extension files found (tools, skills, templates, hooks, permissions, providers, settings)"
            );
            std::process::exit(0);
        }
        let (rows, summary) = match cli.all {
            true => (findings.iter().collect(), None),
            false => open_max_core::doctor::default_report(&findings),
        };
        for f in rows {
            println!("{}", check_row(f, &project));
        }
        if let Some(summary) = summary {
            println!("{summary}");
        }
        let mut example_failures = 0usize;
        if cli.run_examples {
            example_failures = run_tool_examples(&project, &data_dir, &findings).await;
        }
        // Warnings do not fail the run: a shadowed global default and a rule
        // written before its tool are both normal.
        if open_max_core::doctor::has_warnings(&findings) {
            println!(
                "\nwarn lines are files the agent loop never reads, or reads but cannot act on \
                 as written. They do not fail this check."
            );
        }
        let failed = open_max_core::doctor::has_errors(&findings) || example_failures > 0;
        std::process::exit(if failed { 1 } else { 0 });
    }

    let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    // Refused before the trust grant, like a usage error, so a refused flag
    // writes nothing.
    if let Some(reason) = settings_conflict(&cli, &data_dir) {
        eprintln!("openmax: {reason}");
        std::process::exit(2);
    }
    let ask = || prompt_trust(&mut std::io::stdin().lock(), &mut std::io::stderr(), &data_dir, &project);
    match ensure_project_trust(&cli, &data_dir, &project, ask) {
        Ok(Some(granted)) => eprintln!("{granted}"),
        Ok(None) => {}
        Err(e) => {
            eprintln!("openmax: {e}");
            std::process::exit(3);
        }
    }
    if let Some(code) = exit_after_grant(&cli, std::io::stdout().is_terminal()) {
        if !std::io::stdout().is_terminal() { eprintln!("openmax: stdout is not a terminal, so no session was started") }
        std::process::exit(code);
    }

    let (core, core_rx) = match Core::new(data_dir) {
        Ok(pair) => pair,
        // Fail closed: a malformed settings file is a configuration error,
        // not a silent reset to defaults.
        Err(e) => {
            eprintln!("openmax: {e}");
            std::process::exit(2);
        }
    };
    match apply_endpoint_flags(&core, &cli) {
        Ok(lines) => {
            for line in lines {
                eprintln!("{line}");
            }
        }
        Err(e) => {
            eprintln!("openmax: {e}");
            std::process::exit(1);
        }
    }
    // Headless and stdio runs fail fast on an unresolvable endpoint: there is
    // no interface behind them to fix it in, and a sub-agent's fails before
    // its worktree is made. The interactive TUI starts anyway: every turn
    // names every missing setting; /provider switches among endpoints
    // already in providers.json and /model sets the model id, but neither
    // adds an endpoint or a window.
    let unattended = cli.stdio || cli.print || cli.subagent.is_some();
    if unattended {
        let endpoint = match open_max_core::providers::resolve(&core.settings.lock().unwrap(), &core.data_dir) {
            Ok(endpoint) => endpoint,
            Err(e) => {
                eprintln!("openmax: {e}");
                std::process::exit(2);
            }
        };
        if let Some(effort) = cli.check_effort {
            if let Err(e) = open_max_core::providers::validate_reasoning_effort(
                &endpoint.base_url,
                endpoint.wire_api,
                &endpoint.model,
                effort,
            ) {
                eprintln!("openmax: --check-effort: {e}");
                std::process::exit(2);
            }
        }
    }

    if cli.print {
        prepare_print_prompts(&mut cli.prompts);
    }

    // Signals are routed before the first turn can start a tool and before
    // the terminal changes, so none of them can fall back to its default
    // action: exiting with every mode left on, or with a tool still running
    // in a session of its own that no signal from the terminal reaches.
    let quit = watch_quit_signals(!unattended);

    if let Some(task) = cli.subagent {
        let opts = subagent::Options { worktree: cli.worktree, readonly: cli.readonly, json: cli.json };
        let code = subagent::run(core, core_rx, &project, task, opts, quit.clone()).await;
        open_max_core::chatgpt::finish_refreshes().await;
        std::process::exit(if stopped_by_a_signal() { quit_status() } else { code });
    }

    if cli.stdio || cli.print {
        let code = if cli.stdio {
            let args = stdio::StdioArgs { continue_session: cli.continue_session, session: cli.session, quit: quit.clone() };
            stdio::run(core, core_rx, args).await
        } else {
            let args = headless::HeadlessArgs {
                prompts: cli.prompts,
                project: project.clone(),
                continue_session: cli.continue_session,
                session: cli.session,
                json: cli.json,
                second_look: cli.second_look,
                check_options: check::CheckOptions {
                    effort: cli.check_effort,
                    recovery: !cli.no_recovery,
                },
                internal_checker: false,
                quit: quit.clone(),
            };
            headless::run(core, core_rx, args).await
        };
        // A turn that did not settle in time still owns its tool groups, and
        // exit runs no destructor that would stop them.
        open_max_core::execution::kill_process_groups();
        open_max_core::chatgpt::finish_refreshes().await;
        // A signal that landed as the last turn ended still stops the run. A
        // reader that left once the output was all written does not: a run
        // its closed output stopped already returned that status.
        let code = if stopped_by_a_signal() { quit_status() } else { code };
        std::process::exit(code);
    }

    // Fullscreen session on the alternate screen: openmax owns the whole
    // terminal while it runs, and your shell (prompt, history, scrollback)
    // reappears untouched on exit.
    let terminal = match init_terminal() {
        Ok(t) => t,
        Err(e) => {
            eprintln!("openmax: failed to initialize terminal: {e}");
            std::process::exit(1);
        }
    };

    start_input();

    let (result, warnings, summary) = app::run(
        terminal,
        core,
        core_rx,
        app::Args { continue_session: cli.continue_session, session: cli.session, prompt: None, quit: quit.clone() },
    )
    .await;
    restore_terminal();
    open_max_core::chatgpt::finish_refreshes().await;
    let code = end_session(result, warnings, None);
    print_lines(&summary.head);
    print_lines(summary.resume.as_slice());
    code
}

/// Lines for the restored shell, on stderr with the session's other exit
/// lines, so they print in the order they are written.
fn print_lines(lines: &[String]) {
    for line in lines {
        let _ = writeln!(std::io::stderr(), "{line}");
    }
}

// Keep input assembly and its errors out of the session runner's stack frame.
#[inline(never)]
fn prepare_print_prompts(prompts: &mut Vec<String>) {
    read_print_input(prompts).unwrap_or_else(print_input_error);
    if prompts.iter().all(|p| p.trim().is_empty()) {
        usage_error("--print requires a prompt; pass one after -p or pipe it on stdin");
    }
}

#[cold]
fn print_input_error(e: std::io::Error) {
    eprintln!("openmax: reading the --print prompt from stdin: {e}");
    std::process::exit(2);
}

fn read_print_input(prompts: &mut Vec<String>) -> std::io::Result<()> {
    use std::io::{self, Read};
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat initializes stat on success. Nothing takes ownership of stdin.
    if unsafe { libc::fstat(libc::STDIN_FILENO, stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT;
    if kind == libc::S_IFIFO || kind == libc::S_IFSOCK {
        let mut fd = libc::pollfd { fd: libc::STDIN_FILENO, events: libc::POLLIN, revents: 0 };
        // SAFETY: poll borrows this single initialized descriptor entry.
        if unsafe { libc::poll(&mut fd, 1, 3000) } == 0 {
            eprintln!("openmax: waiting for piped input; close the pipe or rerun with </dev/null to skip stdin");
        }
    } else if kind != libc::S_IFREG {
        return Ok(());
    }
    let mut input = Vec::new();
    io::stdin().take(MAX_BYTES + 1).read_to_end(&mut input)?;
    if input.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "input exceeds 8 MiB; send less data"));
    }
    if !input.is_empty() {
        let input = String::from_utf8(input).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "stream did not contain valid UTF-8"))?;
        if let Some(first) = prompts.first_mut() {
            first.push_str("\n\n");
            first.push_str(&input);
        } else {
            prompts.push(input);
        }
    }
    Ok(())
}

/// Apply the settings flags to the settings this run uses, before the
/// endpoint is resolved and before any turn, so the keys they write are the
/// ones this launch reads (see `config::KeyFlags`). Returns the lines that
/// say what they did, for the caller to print on the shell, or why
/// settings.json could not be written.
fn apply_endpoint_flags(core: &Core, cli: &CliArgs) -> Result<Vec<String>, String> {
    let mut flags = key_flags(cli);
    // Keep a sub-agent's `--effort` strictly run-only so spawning a cheap
    // child session never writes `reasoning_effort` to `~/.openmax/settings.json`.
    let subagent_effort = if cli.subagent.is_some() { flags.reasoning_effort.take() } else { None };
    let applied = core.apply_key_flags(&flags).map_err(|e| format!("cannot write settings: {e}"))?;
    if let Some(effort) = subagent_effort {
        core.set_reasoning_effort(effort, false)?;
    }
    let path = open_max_core::config::settings_path(&core.data_dir);
    let mut lines = Vec::new();
    if !applied.written.is_empty() {
        lines.push(format!("openmax: wrote {} to {}", applied.written.join(", "), path.display()));
    }
    if !applied.overridden.is_empty() {
        lines.push(format!(
            "openmax: for this run only, the command line sets {}; they were not written to {}, so save them there to keep them",
            applied.overridden.join(", "),
            path.display()
        ));
    }
    if applied.withheld_key {
        lines.push(format!(
            "openmax: this run sends no api_key: the one in {} is for the server its base_url names, and --base-url names another; pass --api-key to send one",
            path.display()
        ));
    }
    if let Some(flag) = cli.context_tokens {
        if let Ok(endpoint) = open_max_core::providers::resolve(&core.settings.lock().unwrap(), &core.data_dir) {
            lines.extend(unused_window(flag, &endpoint).map(|note| format!("openmax: {note}")));
        }
    }
    Ok(lines)
}

/// Start crossterm's input reader and the input modes a session reads.
fn start_input() {
    // The reader starts before the session's first frame reads the size:
    // creating it installs the SIGWINCH handler, and a resize before that is
    // ignored. Creating it also reads what input is waiting, so it starts
    // only once nothing else reads the terminal (see `session`). Nothing
    // reads input yet: the keyboard protocol probe and the event stream
    // start behind the session's first frame (see `app::event_loop`).
    let _ = crossterm::event::poll(std::time::Duration::ZERO);
    // Bracketed paste for sane multiline paste.
    enable_mode(MODE_PASTE, crossterm::event::EnableBracketedPaste);
    // Mouse capture for wheel scrolling of the transcript. Terminals still
    // allow text selection with the usual modifier (Option on macOS).
    enable_mode(MODE_MOUSE, app::EnableMouseTracking);
    // Focus reports gate the turn-done ring on the user being away.
    enable_mode(MODE_FOCUS, crossterm::event::EnableFocusChange);
}

/// Hand the terminal back once a session's loop has ended, print what had to
/// wait for the shell (the lines of a trust grant and of the settings flags
/// made behind the first frame, `granted`, then the session's exit
/// warnings), and say how it ended.
fn end_session(
    result: std::io::Result<()>,
    warnings: Vec<String>,
    granted: Option<String>,
) -> std::io::Result<std::process::ExitCode> {
    restore_terminal();
    if let Some(line) = granted {
        let _ = writeln!(std::io::stderr(), "{line}");
    }
    let result = finish_tui(result, warnings, &mut std::io::stderr());
    // A signal ended the session: exit with its status, so a supervisor or a
    // wrapper script can tell the stop from a /quit. Returned rather than
    // exited, so the runtime's shutdown still runs: a file write in flight
    // finishes, and each dropped command kills its group.
    if signalled() {
        if let Err(e) = &result {
            // A terminal that went away fails this write, and must not turn
            // the stop into a panic.
            let _ = writeln!(std::io::stderr(), "openmax: {e}");
        }
        return Ok(std::process::ExitCode::from(quit_status() as u8));
    }
    result.map(|()| std::process::ExitCode::SUCCESS)
}

/// Print the TUI's exit warnings on the restored terminal, then hand back how
/// its loop ended. They print on a terminal error too: the exit discard ran
/// either way, and a failed one leaves an empty session indexed that only
/// this line names.
fn finish_tui(
    result: std::io::Result<()>,
    warnings: Vec<String>,
    err: &mut impl Write,
) -> std::io::Result<()> {
    for warning in warnings {
        let _ = writeln!(err, "openmax: warning: {}", open_max_core::text::one_line(&warning));
    }
    result
}

/// Terminal modes the fullscreen session has switched on, one bit each.
/// Every exit path (quit, a signal, a failed init, a UI panic) ends in
/// `restore_terminal`, which undoes exactly these. A mode left on outlives
/// the process: mouse reporting alone turns every later click, drag, and
/// scroll into escape bytes typed at the shell prompt.
static TERM_MODES: AtomicU8 = AtomicU8::new(0);
const MODE_RAW: u8 = 1;
const MODE_TITLE: u8 = 1 << 1;
const MODE_ALT_SCREEN: u8 = 1 << 2;
const MODE_KEYBOARD: u8 = 1 << 3;
const MODE_PASTE: u8 = 1 << 4;
const MODE_MOUSE: u8 = 1 << 5;
const MODE_FOCUS: u8 = 1 << 6;

/// XTWINOPS title stack pop; see `push_title`.
const POP_TITLE: &[u8] = b"\x1b[23;0t";

/// Switch one mode on and record it for `restore_terminal`. The bit is set
/// first: a write that fails partway may still have reached the terminal,
/// and undoing a mode that never took is harmless.
fn enable_mode(mode: u8, command: impl crossterm::Command) {
    TERM_MODES.fetch_or(mode, Ordering::SeqCst);
    let _ = execute!(std::io::stdout(), command);
}

/// Kitty keyboard protocol makes Shift+Enter distinct; Alt+Enter stays as
/// the fallback everywhere else. Asking whether the terminal speaks it waits
/// on the terminal's answer: a network round trip over ssh, and crossterm's
/// full 2 s timeout on a terminal that never answers. So the event loop runs
/// this on the blocking pool once its first frame is out, and before it
/// starts reading input, which would otherwise take the answer itself. Asked
/// once a run: setup hands the same terminal back to a reader still reading.
fn enable_keyboard_enhancement() {
    static SPEAKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*SPEAKS.get_or_init(|| crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false)) {
        return;
    }
    // Under the stdout lock, which `restore_terminal` holds while it claims
    // the modes: a restore that ran while the probe waited (a panic, a forced
    // exit) has handed the shell back, and flags pushed there would never be
    // popped.
    let mut out = std::io::stdout().lock();
    if TERM_MODES.load(Ordering::SeqCst) & MODE_ALT_SCREEN == 0 {
        return;
    }
    TERM_MODES.fetch_or(MODE_KEYBOARD, Ordering::SeqCst);
    let _ = execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
}

/// Hand the terminal back to the shell. Every exit path calls it, and only
/// the first call after a mode was enabled does anything.
fn restore_terminal() {
    // Held until raw mode is off too: a concurrent caller (the forced exit
    // on a second signal) blocks here instead of finding the modes claimed
    // but not yet undone, exiting, and leaving the shell raw.
    let mut out = std::io::stdout().lock();
    let restored = write_restore(&mut out, &TERM_MODES);
    // Last, so whatever prints next (an error, a panic report) lands on a
    // cooked terminal.
    if restored & MODE_RAW != 0 {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Write the sequences that undo each mode recorded in `modes`, and return
/// the modes it claimed. The swap claims them all at once, so a second call
/// writes nothing and two exit paths can never both restore.
fn write_restore<W: Write>(out: &mut W, modes: &AtomicU8) -> u8 {
    use crossterm::cursor::Show;
    use crossterm::event::{DisableBracketedPaste, DisableFocusChange};
    use crossterm::terminal::{EndSynchronizedUpdate, LeaveAlternateScreen};
    let on = modes.swap(0, Ordering::SeqCst);
    // One write per mode: a failed write must not keep the next mode on.
    if on & MODE_ALT_SCREEN != 0 {
        // A frame cut short by a panic can leave a synchronized update open
        // (the terminal then holds every later byte) and the cursor hidden.
        let _ = queue!(out, EndSynchronizedUpdate);
        let _ = queue!(out, Show);
    }
    if on & MODE_FOCUS != 0 {
        let _ = queue!(out, DisableFocusChange);
    }
    if on & MODE_MOUSE != 0 {
        let _ = queue!(out, app::DisableMouseTracking);
    }
    if on & MODE_PASTE != 0 {
        let _ = queue!(out, DisableBracketedPaste);
    }
    // Terminals keep one keyboard flag stack per screen, so the pop has to
    // land while the alternate screen is still current.
    if on & MODE_KEYBOARD != 0 {
        let _ = queue!(out, PopKeyboardEnhancementFlags);
    }
    if on & MODE_ALT_SCREEN != 0 {
        let _ = queue!(out, LeaveAlternateScreen);
    }
    if on & MODE_TITLE != 0 {
        let _ = out.write_all(POP_TITLE);
    }
    let _ = out.flush();
    on
}

/// Restore the terminal ahead of the panic report, but only for a panic on
/// `ui`, the thread that draws. The hook is process-global, and the core
/// survives panics on its own worker threads (a turn task, a tool) by
/// reporting them as errors while the TUI keeps drawing; restoring there
/// would drop the live session out of the alternate screen and leave it
/// painting over the shell.
fn install_panic_restore(ui: std::thread::ThreadId, restore: impl Fn() + Send + Sync + 'static) {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            restore();
        }
        hook(info);
    }));
}

/// SIGTERM, SIGHUP (the terminal went away), SIGINT and SIGQUIT (Ctrl+C
/// and Ctrl+\ at a shell in print and stdio mode; sent from outside in the
/// TUI, where raw mode makes them keys), SIGUSR1, and SIGUSR2 each end the
/// process on the spot by default (SIGQUIT with a core dump), with every
/// terminal mode still on and every tool still running. While the frontend
/// runs, the first one reaches it as a quit, so the session ends through
/// its normal exit path; a second means that path is stuck, so the tool
/// groups are killed here, the terminal is restored when `tui` says the TUI
/// owns it, and the process exits. Once the frontend has ended, nothing
/// reads a quit again, so the first signal takes that exit itself, and so it
/// does before a session's loop reads the quit (`QUIT_UNREAD`), where Ctrl+C
/// and Ctrl+\ at the terminal raise SIGINT and SIGQUIT (`signal_keys`).
///
/// The watcher runs on its own thread and runtime. When main returns, the
/// main runtime drops its tasks and then waits on blocking work still
/// running (a grep, a scan), while the handlers stay installed; a watcher
/// on that runtime would leave every signal through that wait swallowed.
#[cfg(unix)]
fn watch_quit_signals(tui: bool) -> std::sync::Arc<tokio::sync::Notify> {
    use futures_util::future::select_all;
    use tokio::signal::unix::{signal, SignalKind};
    let quit = std::sync::Arc::new(tokio::sync::Notify::new());
    // Weak: main and then the frontend own the quit, so it is gone once the
    // frontend has ended, and a signal from then on exits at once instead
    // of waiting on a loop that will never read it.
    let event_loop = std::sync::Arc::downgrade(&quit);
    let (registered, ready) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new().name("signals".into()).spawn(move || {
        let Ok(runtime) = tokio::runtime::Builder::new_current_thread().enable_io().build() else {
            return;
        };
        runtime.block_on(async move {
            let mut signals: Vec<_> = QUIT_SIGNALS
                .into_iter()
                .filter(|&number| !ignored(number))
                .filter_map(|number| Some((number, signal(SignalKind::from_raw(number)).ok()?)))
                .collect();
            let _ = registered.send(());
            if signals.is_empty() {
                return;
            }
            let (_, first, _) =
                select_all(signals.iter_mut().map(|(_, s)| Box::pin(s.recv()))).await;
            let last = match event_loop.upgrade().filter(|_| !QUIT_UNREAD.load(Ordering::SeqCst)) {
                Some(quit) => {
                    QUIT_SIGNAL.store(signals[first].0, Ordering::SeqCst);
                    quit.notify_one();
                    drop(quit);
                    select_all(signals.iter_mut().map(|(_, s)| Box::pin(s.recv()))).await.1
                }
                None => first,
            };
            open_max_core::execution::kill_process_groups();
            let _setup_input = setup::restore_input();
            // Held until exit (the lock is reentrant, so the restore still
            // writes): the event loop must not paint over the restored shell.
            // A print or stdio run has no screen to restore, and its writer
            // can be blocked on a pipe nobody reads, holding stdout; waiting
            // for it there would hold this exit for as long.
            let _stdout = tui.then(|| {
                let stdout = std::io::stdout().lock();
                restore_terminal();
                stdout
            });
            std::process::exit(128 + signals[last].0);
        });
    });
    // Return only once the handlers are registered, so a signal that lands
    // during startup still ends the session cleanly. A watcher that never
    // started drops its sender, which ends this wait too.
    let _ = ready.recv();
    quit
}

/// The signals `watch_quit_signals` watches.
#[cfg(unix)]
const QUIT_SIGNALS: [libc::c_int; 6] =
    [libc::SIGTERM, libc::SIGHUP, libc::SIGINT, libc::SIGQUIT, libc::SIGUSR1, libc::SIGUSR2];

/// Run `f` with the quit signals held back from this thread, then give the
/// thread back the signal mask it had. A session holds them from before the
/// terminal changes until their watcher has started behind its first frame
/// (`session`), so the frame waits on no thread, and one sent in between
/// stays pending until then and still ends the session cleanly. A thread or
/// process inherits the mask of the thread that starts it, std's included,
/// so the watcher holds them for good and no tool may be started under the
/// hold: one that was would never see them.
#[cfg(unix)]
fn hold_quit_signals<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: sigemptyset makes the sets valid before anything reads them,
    // and the mask restored is the one pthread_sigmask replaced.
    unsafe {
        let (mut held, mut mask): (libc::sigset_t, libc::sigset_t) = (std::mem::zeroed(), std::mem::zeroed());
        libc::sigemptyset(&mut held);
        for signal in QUIT_SIGNALS {
            libc::sigaddset(&mut held, signal);
        }
        let blocked = libc::pthread_sigmask(libc::SIG_BLOCK, &held, &mut mask) == 0;
        let value = f();
        if blocked {
            libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
        }
        value
    }
}

/// Whether this process inherited `signal` as ignored. That is a choice
/// made for it: `nohup` keeps a run alive past its terminal's SIGHUP, and a
/// shell starts a script's background job with SIGINT ignored, so Ctrl+C
/// stops only the foreground job. A handler would replace the disposition
/// and undo that choice.
#[cfg(unix)]
fn ignored(signal: libc::c_int) -> bool {
    // SAFETY: a null new action only reads the current one into `current`.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(not(unix))]
fn watch_quit_signals(_: bool) -> std::sync::Arc<tokio::sync::Notify> {
    std::sync::Arc::new(tokio::sync::Notify::new())
}

#[cfg(not(unix))]
fn hold_quit_signals<T>(f: impl FnOnce() -> T) -> T {
    f()
}

/// The signal behind the last quit, recorded before the quit is notified.
static QUIT_SIGNAL: AtomicI32 = AtomicI32::new(0);

/// How long a stopping print or stdio run waits for its cancelled turn: the
/// longest a cancelled command takes to settle, then a second for the rest
/// of the turn (its transcript save and its `turn_end` hooks). A turn still
/// running after that is abandoned, and its tool groups, a slow hook's
/// included, are killed on the way out.
pub(crate) const STOP_SETTLE: std::time::Duration =
    open_max_core::execution::CANCEL_SETTLE.saturating_add(std::time::Duration::from_secs(1));

/// [`STOP_SETTLE`], or in a debug binary `OPENMAX_TEST_STOP_SETTLE_MS`
/// milliseconds when set, for the CLI tests that wait the deadline out.
pub(crate) fn stop_settle() -> std::time::Duration {
    #[cfg(all(debug_assertions, not(test)))]
    if let Some(ms) = std::env::var("OPENMAX_TEST_STOP_SETTLE_MS").ok().and_then(|ms| ms.parse().ok()) {
        return std::time::Duration::from_millis(ms);
    }
    STOP_SETTLE
}

/// How a session that a signal stopped exits: 128 plus the signal's number,
/// the status a shell reports for a job the signal ended, so a script or a
/// supervisor can tell a stop from a finished run.
pub(crate) fn quit_status() -> i32 {
    128 + QUIT_SIGNAL.load(Ordering::SeqCst)
}

/// Stop a print run whose output can no longer be written as SIGPIPE would
/// have, had Rust not started the process with it ignored: the run stops as
/// a signal stops it and exits 141 (13 is SIGPIPE's number on Linux and
/// macOS), the status a shell reports for a job a closed pipe ended. A
/// signal already recorded keeps its own status. Whether this recorded it.
pub(crate) fn output_closed() -> bool {
    QUIT_SIGNAL.compare_exchange(0, OUTPUT_CLOSED, Ordering::SeqCst, Ordering::SeqCst).is_ok()
}

/// The quit `output_closed` records: SIGPIPE's number, a signal the process
/// ignores and so never receives.
const OUTPUT_CLOSED: i32 = 13;

/// Whether a signal or a closed output has asked the session to end.
pub(crate) fn signalled() -> bool {
    QUIT_SIGNAL.load(Ordering::SeqCst) != 0
}

/// Whether a signal, and not a closed output, has asked the session to end.
/// A signal gives a run its status however the run ended; a closed output
/// only when it stopped the run, which then returns that status itself, so
/// a run whose output was all written exits as it would have.
pub(crate) fn stopped_by_a_signal() -> bool {
    !matches!(QUIT_SIGNAL.load(Ordering::SeqCst), 0 | OUTPUT_CLOSED)
}

/// Resolves at `at`, timed by a thread of its own instead of the runtime's
/// timer, so a stop's deadline holds whatever the runtime is doing. A
/// runtime worker blocked in a lock wait (a cancelled turn saving its
/// transcript while another process holds the session index) can be the one
/// left to drive that timer, and then no runtime timer fires until the lock
/// is free. Should the thread fail to start, it resolves at once.
pub(crate) fn deadline(at: std::time::Instant) -> tokio::sync::oneshot::Receiver<()> {
    let (expired, deadline) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new().name("stop-deadline".into()).spawn(move || {
        std::thread::sleep(at.saturating_duration_since(std::time::Instant::now()));
        let _ = expired.send(());
    });
    deadline
}

/// Run `work`, a print or stdio run's session setup or the start of one of
/// its turns, on a blocking thread, and let a signal (`quit`) bound it. Both
/// wait on the session index lock, which another openmax process on the
/// same data dir can hold for as long as its own write takes, and a turn's
/// start can first read a prompt template, which stalled storage can hold
/// as long. On this thread either wait left the first signal unanswered
/// until it ended. A signal during the work starts the stop's deadline
/// (`stop_by`, which may already be running), and the work gets until then:
/// `Some` with its result, which the caller winds down with the stop in
/// `stop_by` (a turn it started is cancelled and settled like any other), or
/// `None` once the deadline passes first. Work still waiting then ends with
/// the process, and the exit kills any tool group it started.
pub(crate) async fn until_stopped<T: Send + 'static>(
    quit: impl std::future::Future<Output = ()>,
    stop_by: &mut Option<std::time::Instant>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let work = tokio::task::spawn_blocking(work);
    tokio::pin!(work);
    tokio::pin!(quit);
    let mut expiry = stop_by.map(deadline);
    loop {
        tokio::select! {
            // A result in hand is never dropped for a signal that came with it.
            biased;
            done = &mut work => {
                return Some(done.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic())));
            }
            _ = &mut quit, if expiry.is_none() => {
                let by = std::time::Instant::now() + stop_settle();
                *stop_by = Some(by);
                expiry = Some(deadline(by));
            }
            _ = async { if let Some(expiry) = expiry.as_mut() { let _ = expiry.await; } },
                if expiry.is_some() => return None,
        }
    }
}

/// How long a stop whose deadline has already passed still waits to learn
/// whether the session it leaves indexed has history, which decides whether
/// that is worth a warning. The check takes no lock and only asks whether
/// the session's files exist, so on working storage it is a few stat calls;
/// the bound keeps stalled storage from holding the exit.
const HISTORY_CHECK_WAIT: std::time::Duration = std::time::Duration::from_millis(100);

/// Remove the session a print or stdio run created, when nothing was ever
/// persisted to it (see `sessions::discard_if_empty`). Every step touches
/// storage, and the removal waits for the session index lock, which another
/// openmax process on the same data dir can hold for as long as its own
/// write takes, so all of it runs on one blocking thread and a stop bounds
/// the wait like the turn: it gets what is left of the stop's deadline
/// (`stop_by`), a signal that lands during it sets one, and a deadline
/// already past leaves only the lock-free history check, for
/// `HISTORY_CHECK_WAIT`. The session then stays indexed, and the run exits
/// on time. Only an empty session is reported as kept: one with history was
/// never to be removed. A check that did not finish says the session may be
/// empty.
pub(crate) async fn discard_empty_session(
    core: &std::sync::Arc<Core>,
    session_id: &str,
    quit: &tokio::sync::Notify,
    stop_by: Option<std::time::Instant>,
) {
    use open_max_core::sessions;
    let stopped = || format!("the stop's {:?} deadline passed before it could be removed", stop_settle());
    let past = stop_by.is_some_and(|by| by <= std::time::Instant::now());
    // Set by the job before it waits on the lock: whether the session has history.
    let history = std::sync::Arc::new(std::sync::OnceLock::new());
    let job = tokio::task::spawn_blocking({
        let (core, session_id, history) = (core.clone(), session_id.to_string(), history.clone());
        move || {
            if *history.get_or_init(|| sessions::backed(&core, &session_id)) {
                return Ok(());
            }
            if past {
                return Err(stopped());
            }
            match sessions::discard_if_empty(&core, &session_id) {
                Ok(_) => Ok(()),
                Err(e) => Err(sessions::refusal_with_repair(&core, e)),
            }
        }
    });
    tokio::pin!(job);
    let quit = quit.notified();
    tokio::pin!(quit);
    let mut expiry = if past {
        Some(deadline(std::time::Instant::now() + HISTORY_CHECK_WAIT))
    } else {
        stop_by.map(deadline)
    };
    let kept = loop {
        tokio::select! {
            joined = &mut job => break joined.unwrap_or_else(|e| Err(e.to_string())),
            _ = &mut quit, if expiry.is_none() => {
                expiry = Some(deadline(std::time::Instant::now() + stop_settle()));
            }
            _ = async { if let Some(expiry) = expiry.as_mut() { let _ = expiry.await; } },
                if expiry.is_some() => break match history.get() {
                    Some(true) => Ok(()),
                    Some(false) => Err(stopped()),
                    None => {
                        eprintln!(
                            "openmax: warning: the session {session_id} stays indexed and may be empty: \
                             the stop's {:?} deadline passed before it could be checked",
                            stop_settle()
                        );
                        return;
                    }
                },
        }
    };
    if let Err(e) = kept {
        // One line, like every other harness line on stderr: the reason
        // quotes the index path, an authored byte string.
        eprintln!(
            "openmax: warning: the empty session {session_id} stays indexed: {}",
            open_max_core::text::one_line(&e)
        );
    }
}

/// XTWINOPS title stack: save the shell's tab title on entry, restore it on
/// every exit path. Terminals without the stack ignore both writes and are
/// left with the last presence title, which at exit reads "project · openmax".
fn push_title() {
    TERM_MODES.fetch_or(MODE_TITLE, Ordering::SeqCst);
    let mut out = std::io::stdout();
    let _ = out.write_all(b"\x1b[22;0t").and_then(|_| out.flush());
}

/// `ratatui::init` with one change: frame output goes through a 256 KiB
/// `FrameWriter` so each frame within it is one write(2) instead of the
/// dozens that `Stdout`'s built-in 1 KiB line buffer produces on
/// token-streaming frames.
/// `restore_terminal` is the counterpart on every exit path; it writes to the
/// shared stdout fd, and every completed frame ends fully flushed.
fn init_terminal() -> std::io::Result<ui::transcript::Term> {
    // Hook first: any panic past raw mode must restore the shell. This thread
    // runs the event loop and draws every frame.
    install_panic_restore(std::thread::current().id(), restore_terminal);
    let init = || -> std::io::Result<ui::transcript::Term> {
        enter_terminal()?;
        frame_terminal()
    };
    init().inspect_err(|_| restore_terminal())
}

/// The frame writer on stdout, its buffers blank: the next frame paints
/// every cell it draws.
fn frame_terminal() -> std::io::Result<ui::transcript::Term> {
    let out = FrameWriter::new(std::io::stdout(), 256 * 1024);
    ratatui::Terminal::new(ui::screen::ShadowBackend::new(out))
}

/// Raw mode, the shell's title saved, and the alternate screen: what
/// `restore_terminal` hands back.
fn enter_terminal() -> std::io::Result<()> {
    use crossterm::terminal::{enable_raw_mode, EnterAlternateScreen};
    enter_raw_mode(&TERM_MODES, enable_raw_mode)?;
    // The session states its presence in the tab title while it runs (see
    // app::Presence); save the shell's title and hand it back on every exit
    // path. Pushed only after raw mode succeeds, so an early error cannot
    // leave an orphaned entry on the terminal's title stack.
    push_title();
    TERM_MODES.fetch_or(MODE_ALT_SCREEN, Ordering::SeqCst);
    execute!(std::io::stdout(), EnterAlternateScreen)
}

/// Switch to raw mode and record it as one step under the stdout lock, which
/// `restore_terminal` holds from claiming the modes until raw mode is off.
/// Raw mode is termios state, not bytes on stdout, so nothing else orders it
/// against a concurrent restore: switched outside the lock, a forced exit
/// landing between the switch and the record would find nothing to undo and
/// exit with the shell raw. Under the lock, that exit either runs first and
/// keeps stdout until the process ends, so raw mode is never entered, or
/// finds raw mode recorded and leaves it.
fn enter_raw_mode(
    modes: &AtomicU8,
    enable: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let _out = std::io::stdout().lock();
    enable()?;
    modes.fetch_or(MODE_RAW, Ordering::SeqCst);
    Ok(())
}

/// Change the terminal behind raw mode with `change`, under the stdout lock
/// and only while `modes` records raw mode, for the reason `enter_raw_mode`
/// gives: a forced exit that restored the shell first has claimed raw mode
/// and keeps stdout until the process ends, and the shell it handed back
/// must not be changed behind it.
fn while_raw(modes: &AtomicU8, change: impl FnOnce()) {
    let _out = std::io::stdout().lock();
    if modes.load(Ordering::SeqCst) & MODE_RAW != 0 {
        change();
    }
}

/// A frame-sized `BufWriter` that sends each frame within its capacity in
/// one write(2), and discards, rather than writes, its bytes while the thread
/// is panicking.
///
/// A flush while the buffer holds a synchronized update that is still open
/// is held until the update closes. ratatui's cursor commands flush inside
/// every draw (the cursor show or hide carries the cell diff), so unheld a
/// frame with the composer's cursor left in three writes, the last carrying
/// only the close: the terminal, or an ssh hop on the way, could read a
/// frame whose end the process had not sent yet. A frame larger than the
/// buffer spills as `BufWriter` fills, and the rest of it then flushes
/// unheld.
///
/// The panic hook has already restored the normal screen by the time
/// unwinding drops the terminal, and that drop still flushes (ratatui shows
/// the cursor on the way out), so writing then would land a partial frame,
/// with its synchronized update still open, on the user's shell.
pub struct FrameWriter<W: Write>(Option<std::io::BufWriter<W>>);

impl<W: Write> FrameWriter<W> {
    fn new(inner: W, capacity: usize) -> Self {
        Self(Some(std::io::BufWriter::with_capacity(capacity, inner)))
    }

    fn buf(&mut self) -> &mut std::io::BufWriter<W> {
        self.0.as_mut().expect("writer present until drop")
    }
}

impl<W: Write> Write for FrameWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        if std::thread::panicking() {
            return Ok(buf.len());
        }
        self.buf().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        if std::thread::panicking() {
            if let Some(w) = self.0.take() {
                // into_parts hands the buffer back without writing it.
                let capacity = w.capacity();
                let (inner, _) = w.into_parts();
                self.0 = Some(std::io::BufWriter::with_capacity(capacity, inner));
            }
            return Ok(());
        }
        // A frame opens its synchronized update in an empty buffer, the last
        // frame having left whole, and is complete once its close ends the
        // buffer. A flush in between, one of ratatui's, would split it.
        let pending = self.buf().buffer();
        if pending.starts_with(b"\x1b[?2026h") && !pending.ends_with(b"\x1b[?2026l") {
            return Ok(());
        }
        self.buf().flush()
    }
}

impl<W: Write> Drop for FrameWriter<W> {
    fn drop(&mut self) {
        if let Some(w) = self.0.take() {
            if std::thread::panicking() {
                // into_parts hands the buffer back without writing it.
                drop(w.into_parts());
            } else {
                drop(w);
            }
        }
    }
}

/// Print `openmax --check --run-examples` results; returns the failure count.
async fn run_tool_examples(
    project: &std::path::Path,
    data_dir: &std::path::Path,
    findings: &[open_max_core::doctor::Finding],
) -> usize {
    use open_max_core::doctor::Status;
    let mut failures = 0usize;
    let mut ran = 0usize;
    // Each verdict prints as it lands: examples run serially with per-tool
    // timeouts, so batching the report would look like a hang.
    let result = open_max_core::doctor::run_examples(project, data_dir, true, |verdict| {
        ran += 1;
        if !verdict.sandboxed && verdict.result.is_err() {
            failures += 1;
        }
        println!("{}", example_row(verdict, project));
        let _ = std::io::stdout().flush();
    })
    .await;
    match result {
        Err(reason) => {
            println!(
                "{}",
                open_max_core::text::one_line(&format!(
                    "err  example     {}  {reason}",
                    project.display()
                ))
            );
            failures += 1;
        }
        Ok(_) if ran == 0 => {
            let unloadable = findings
                .iter()
                .filter(|f| f.kind == "tool" && matches!(f.status, Status::Err(_)))
                .count();
            match unloadable {
                0 => println!("no tool declares an [example]"),
                n => println!(
                    "no tool declares a runnable [example] ({n} tool file(s) failed to load; see the err lines above)"
                ),
            }
        }
        Ok(_) => {}
    }
    failures
}

/// The same example verdicts as JSON rows, for `--check --json`. Returns the
/// rows and the failure count.
async fn tool_example_rows(project: &std::path::Path, data_dir: &std::path::Path) -> (Vec<serde_json::Value>, usize) {
    let mut rows = Vec::new();
    let mut failures = 0usize;
    match open_max_core::doctor::run_examples(project, data_dir, false, |_| {}).await {
        Ok(verdicts) => {
            for verdict in verdicts {
                let (status, message) = match &verdict.result {
                    Ok(()) if verdict.sandboxed => (
                        "ok",
                        format!(
                            "example for '{}' ran in a sandbox (unapproved content: no network, writes confined; approve with {})",
                            verdict.tool,
                            approve_command(&verdict.path)
                        ),
                    ),
                    Ok(()) => ("ok", format!("example for '{}' ran", verdict.tool)),
                    // Inconclusive, not a failure: a sandboxed probe cannot
                    // prove a tool that needs the network or a non-scratch
                    // write, so it does not fail the check (see
                    // run_tool_examples). The real run after approval is the
                    // honest signal.
                    Err(reason) if verdict.sandboxed => (
                        "warn",
                        format!(
                            "could not prove '{}' in the sandbox (network and non-scratch writes are denied): {reason}",
                            verdict.tool
                        ),
                    ),
                    Err(reason) => {
                        failures += 1;
                        ("err", reason.clone())
                    }
                };
                rows.push(serde_json::json!({
                    "surface": "example",
                    "path": verdict.path.display().to_string(),
                    "status": status,
                    "message": message,
                    "sandboxed": verdict.sandboxed,
                }));
            }
        }
        Err(reason) => {
            failures += 1;
            rows.push(serde_json::json!({
                "surface": "example",
                "path": project.display().to_string(),
                "status": "err",
                "message": reason,
            }));
        }
    }
    (rows, failures)
}

/// Whether the typed answer retires exactly the capability that was named.
/// Either spelling the human has in front of them counts - the argument they
/// passed, or the resolved path the prompt printed - and nothing else does:
/// the point is that a person read which policy is going away, so "y" is not
/// enough.
fn forget_confirmed(answer: &str, given: &str, resolved: &std::path::Path) -> bool {
    let answer = answer.trim();
    !answer.is_empty() && (answer == given.trim() || answer == resolved.display().to_string())
}

/// `openmax --spec usage`: per-extension prompt cost joined with lifetime
/// usage and approval state. Read-only; requires no trust or endpoint.
fn print_usage_economics(data_dir: &std::path::Path) {
    use open_max_core::registry::ToolKind;
    let project = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let registry = open_max_core::registry::Registry::build(data_dir, &project);
    let usage = open_max_core::ledger::load_usage(data_dir, &project).unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let ago = |ts: u64| -> String {
        if ts == 0 {
            return "never".into();
        }
        match (now.saturating_sub(ts)) / 86_400 {
            0 => "today".into(),
            d => format!("{d}d ago"),
        }
    };

    let externals: Vec<_> = registry
        .tools
        .iter()
        .filter_map(|spec| match &spec.kind {
            ToolKind::External(ext) => Some((spec, ext)),
            ToolKind::Builtin => None,
        })
        .collect();
    // The frozen prompt prefix is paid on every request whether or not any
    // tool or skill is installed: the base rules, AGENTS.md, the memory
    // index, the layout map, and the builtin schemas (the bash one carries
    // the extension pointer) all ride it. Report the
    // real breakdown here so "what does my prompt cost" is answered truthfully
    // and never as a false zero - a project with only an AGENTS.md or a memory
    // note pays real bytes the old "zero extension cost" line hid.
    let cap = open_max_core::config::load(data_dir).map_or(open_max_core::prompt::MIN_AGENTS_MD_BYTES, |s| open_max_core::prompt::agents_md_cap(&s, data_dir));
    let (_, breakdown) = open_max_core::prompt::system_prompt_with_breakdown(&project, &registry, cap);
    // The whole serialized array is what rides every request, including the
    // brackets and commas between schemas, so measure the wire bytes rather
    // than summing each schema alone (that undercounts the array overhead).
    let schema_chars = registry.tool_schemas_wire().len();
    let component_chars: usize = breakdown.components.iter().map(|(_, c)| *c).sum();
    let frozen_chars = component_chars + schema_chars;
    println!("frozen prompt prefix (paid on every request):");
    for (name, chars) in &breakdown.components {
        println!("  {name:<26} {chars:>7} chars  ~{} tok", chars / 4);
    }
    println!("  {:<26} {schema_chars:>7} chars  ~{} tok", "tool schemas", schema_chars / 4);
    println!("  {:<26} {frozen_chars:>7} chars  ~{} tok  total", "", frozen_chars / 4);
    println!();

    if externals.is_empty() && registry.skills.is_empty() && breakdown.memory.is_empty() {
        // `breakdown.memory` is what the frozen index currently carries, not
        // what exists on disk: a note that faded past the 21-day index floor,
        // or one dropped by the byte cap, is still a file. So report the index
        // state, not an absolute "nothing installed".
        println!(
            "no tool or skill extensions installed, and no memory note is in the frozen index; the frozen prefix above is the harness base plus any AGENTS.md and layout map (faded or byte-capped memory notes may still be on disk: openmax --recall searches them)."
        );
        return;
    }
    println!(
        "{:<24} {:<6} {:>12} {:>7} {:>5} {:>5} {:>10}  approved",
        "extension", "kind", "prompt_chars", "calls", "ok", "err", "last_used"
    );
    for (spec, ext) in &externals {
        let chars = serde_json::json!({
            "type": "function",
            "function": {
                "name": spec.name,
                "description": spec.description,
                "parameters": spec.parameters,
            }
        })
        .to_string()
        .len();
        let entry = usage.tools.get(&spec.name).cloned().unwrap_or_default();
        // Approved means the whole definition: the manifest and the code it
        // runs. A tool whose script was rewritten after approval is not
        // approved, and must not read as if it were.
        let approvals =
            open_max_core::ledger::approvals(data_dir, &project).unwrap_or_default();
        let approved = if approvals.contains(&ext.source_sha256)
            && approvals.covers_code(&open_max_core::ledger::bound_code(
                &ext.command,
                &ext.args,
                &project,
            )) {
            "yes"
        } else {
            "no"
        };
        println!(
            "{:<24} {:<6} {:>12} {:>7} {:>5} {:>5} {:>10}  {approved}",
            spec.name, "tool", chars, entry.calls, entry.ok, entry.err, ago(entry.last_used)
        );
    }
    // The same accounting the frozen prompt uses: a skill the index byte cap
    // dropped costs zero, and pricing it as carried would aim pruning at
    // tokens nobody is paying.
    let mut capped_out = 0usize;
    for (skill, (_, chars)) in
        registry.skills.iter().zip(open_max_core::prompt::skill_index_costs(&project, &registry.skills))
    {
        if chars == 0 {
            capped_out += 1;
        }
        let entry = usage.skills.get(&skill.name).cloned().unwrap_or_default();
        println!(
            "{:<24} {:<6} {:>12} {:>7} {:>5} {:>5} {:>10}  -",
            skill.name, "skill", chars, entry.calls, entry.ok, entry.err, ago(entry.last_used)
        );
    }
    // Memory notes ride the same frozen index as skills, so a human pricing
    // the prompt should see each one's index-line cost beside the skills.
    // Access counts live in the activation log (openmax --recall), not the
    // call counters, so the call columns stay blank.
    for (name, chars) in &breakdown.memory {
        println!(
            "{:<24} {:<6} {:>12} {:>7} {:>5} {:>5} {:>10}  -",
            name, "memory", chars, "-", "-", "-", "-"
        );
    }
    println!(
        "\nprompt_chars are paid on every request while the extension is installed.\n{} recorded calls total. Delete what you do not use.",
        usage.total_calls
    );
    if capped_out > 0 {
        println!(
            "{capped_out} skill(s) show 0 prompt_chars: past the index byte cap, so not in the frozen prompt and free until others shrink; the agent cannot see them either (openmax --check names them)."
        );
    }
    if registry.skills_omitted > 0 {
        println!(
            "{} more skill(s) were discovered beyond the {}-skill index cap: not listed, not indexed, and costing nothing.",
            registry.skills_omitted,
            open_max_core::skills::MAX_SKILLS
        );
    }
}

/// The exit code of a run that ends once `ensure_project_trust` has recorded
/// its grant or mode, or None when it goes on. `--trust-project` with no `-p`,
/// `--stdio` or `--subagent` goes on to the interactive session, which draws on
/// stdout, so with stdout not a terminal no session starts. Going on there was
/// wrong either way: with no controlling terminal (a CI job), starting the
/// session failed after the grant was recorded and the run exited 1; with one,
/// the session drew its frames into the pipe. The grant alone is the whole run
/// and exits 0. A `--permissions` mode alone ends at a terminal too, so a
/// pasted repair saves each directory's mode without a session between them.
/// `--continue` and the settings flags (`--model`, `--provider`, `--base-url`,
/// `--api-key`, `--context-tokens`) ask for the session itself, so with any of
/// them the run exits 1 rather than as if that session had run (see
/// `operation`), and writes no settings.
fn exit_after_grant(cli: &CliArgs, stdout_is_terminal: bool) -> Option<i32> {
    let asks_for_a_session = cli.continue_session || !cli.prompts.is_empty() || key_flags(cli) != Default::default();
    let ends = (cli.trust_project || cli.permissions.is_some()) && !(cli.print || cli.stdio || cli.subagent.is_some())
        && !(stdout_is_terminal && (cli.trust_project || asks_for_a_session));
    ends.then_some(if asks_for_a_session { 1 } else { 0 })
}

/// Trust this project for the run, or refuse it (`ask` offers an untrusted one
/// to the human at the terminal: `prompt_trust`), and save a `--permissions`
/// mode, in the grant of a root it newly trusts, else selected on its own. A
/// grant or a mode returns the line that reports it, for the caller to print.
fn ensure_project_trust(
    cli: &CliArgs,
    data_dir: &std::path::Path,
    project: &std::path::Path,
    ask: impl FnOnce() -> Result<(), String>,
) -> Result<Option<String>, String> {
    use open_max_core::{config::ApprovalMode, doctor::trust_command};
    // Trust grants are human actions. Any process the agent loop spawns
    // carries OPENMAX_SESSION, and both the flag and the interactive prompt
    // refuse under it: a session must not be able to grant itself (or a
    // child) trust in a new directory.
    let agent_spawned = std::env::var_os("OPENMAX_SESSION").is_some();
    let selection = |mode: Option<ApprovalMode>| mode.map_or(String::new(), |mode| format!(" --permissions {}", mode.as_str()));
    let permissions = cli.permissions.as_deref().and_then(ApprovalMode::parse);
    let trusted = open_max_core::trust::is_trusted(data_dir, project)?;
    if cli.trust_project && !(trusted && permissions.is_some()) {
        // The walls of --approve: no session marker, then a human at a
        // terminal, or an explicit attestation for automation a human runs.
        // The repair is printed as one command to paste, so it carries the
        // directory as a quoted `cd`: a parenthesized note is a shell syntax error.
        require_human("a trust grant", &(trust_command(project) + &selection(permissions)))?;
        match open_max_core::trust::grant_trust(data_dir, project, permissions.unwrap_or(ApprovalMode::Auto))? {
            (trusted, Some(mode)) => return Ok(Some(format!("openmax: trusted project {} in {} mode (change it with /permissions)", trusted.display(), mode.as_str()))),
            (trusted, None) if permissions.is_none() => return Ok(Some(format!("openmax: project {} was already trusted; its approval mode is unchanged (change it with /permissions)", trusted.display()))),
            _ => {} // Trusted by another process since the check: the mode is selected below.
        }
    }
    if let Some(mode) = permissions.filter(|_| trusted || cli.trust_project) {
        require_human("selecting an approval mode", &format!("cd {} && openmax{}", open_max_core::doctor::shell_quote(project), selection(Some(mode))))?;
        return Ok(Some(match open_max_core::trust::set_approval_mode(data_dir, project, mode)? {
            (root, true) => format!("openmax: saved {} mode for project {}", mode.as_str(), root.display()),
            (root, false) => format!("openmax: project {} was already in {} mode; nothing changed", root.display(), mode.as_str()),
        }));
    }
    if trusted { return Ok(None) }
    if permissions.is_some() || agent_spawned || cli.print || cli.stdio || cli.subagent.is_some() || !std::io::stdin().is_terminal() {
        // Name a grant that works for every caller here: a frontend's stdin is
        // its protocol pipe, and telling it to add --trust-project only leads
        // to require_human's no-terminal refusal. The grant is pasted into a
        // terminal that is rarely in the project, so it carries the project
        // (see trust_command) and the mode a --permissions asked for.
        return Err(format!("project {} is not trusted; inspect it, then trust it once from a terminal with `{}{}`",
            project.display(), trust_command(project), selection(permissions.filter(|mode| *mode != ApprovalMode::Auto))));
    }

    ask().map(|()| None)
}

/// The interactive trust prompt. The answer is the whole grant: it trusts the
/// project and picks the approval mode recorded with it, auto unless the
/// human picks another mode in the same keystroke. Any other answer, a bare
/// Enter included, leaves the project untrusted.
fn prompt_trust(
    input: &mut impl std::io::BufRead,
    prompt: &mut impl Write,
    data_dir: &std::path::Path,
    project: &std::path::Path,
) -> Result<(), String> {
    use open_max_core::config::ApprovalMode;
    write!(
        prompt,
        "Open Max can execute repository code with your user authority.\n\
         Trust project {}?\n  \
         y  yes, in auto mode: tools and extensions run without asking (deny rules and hooks still apply)\n  \
         a  yes, in ask mode: mutating calls wait for your approval\n  \
         r  yes, in readonly mode: mutating calls are refused\n  \
         N  no\n\
         The mode is saved for this project; change it later with /permissions.\n\
         [y/a/r/N] ",
        project.display()
    )
    .and_then(|()| prompt.flush())
    .map_err(|e| e.to_string())?;
    let mut answer = String::new();
    input.read_line(&mut answer).map_err(|e| e.to_string())?;
    let mode = match answer.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalMode::Auto,
        "a" | "ask" => ApprovalMode::Ask,
        "r" | "readonly" => ApprovalMode::Readonly,
        _ => return Err("project remains untrusted".into()),
    };
    open_max_core::trust::grant_trust(data_dir, project, mode)?;
    Ok(())
}

/// One row of the `--check` human report, naming the file relative to
/// `project` when it is under it (see doctor::report_path). The whole row
/// rides one terminal line: a file's own name is author-controlled bytes
/// (write_file only trims the ends of a path), so a control character in it
/// could forge a second, clean-looking row. One space per control byte, the
/// same rule hook-authored stderr text gets. The `--json` face serializes
/// through serde and needs no counterpart.
fn check_row(f: &open_max_core::doctor::Finding, project: &std::path::Path) -> String {
    use open_max_core::doctor::Status;
    let path = open_max_core::doctor::report_path(&f.path, project);
    let path = path.display();
    let row = match &f.status {
        Status::Ok(summary) => format!("ok   {:<11} {}  ({summary})", f.kind, path),
        Status::Warn(reason) => format!("warn {:<11} {}  {reason}", f.kind, path),
        Status::Err(reason) => format!("err  {:<11} {}  {reason}", f.kind, path),
    };
    open_max_core::text::one_line(&row)
}

/// One verdict row of `--check --run-examples`, one-lined by the same rule:
/// the tool name is the manifest's own declaration and a failure reason often
/// carries the example's captured stderr, both author-controlled bytes. The
/// approval command in the badge names the manifest as a finding row does.
fn example_row(verdict: &open_max_core::doctor::ExampleVerdict, project: &std::path::Path) -> String {
    let path = open_max_core::doctor::report_path(&verdict.path, project);
    let badge = match verdict.sandboxed {
        // Loud by design: the probe ran UNAPPROVED content with zero
        // host authority; nothing was blessed by it running.
        true => format!(
            "  [sandboxed probe: unapproved content ran with no network, writes confined; in-session calls still prompt until: {}]",
            approve_command(&path)
        ),
        false => String::new(),
    };
    let row = match &verdict.result {
        Ok(()) => format!("ok   example     {}{badge}", verdict.tool),
        // A sandboxed probe denies the network and any write outside its
        // scratch dir (ADR-0011), so a tool that legitimately needs either
        // cannot pass one - and a failure here is inconclusive, not proof
        // the tool is broken. A passing probe approves nothing; a failing
        // one condemns nothing. Report it as a warning and let the real
        // run after approval be the honest signal, rather than failing the
        // check on the largest tool family (anything that reaches the
        // network).
        Err(reason) if verdict.sandboxed => format!(
            "warn example     {}  could not be proven in the sandbox (a tool that needs the network or a write outside its scratch dir cannot): {reason}{badge}",
            verdict.tool
        ),
        // Approved content ran with the host's authority: a failure is real.
        Err(reason) => format!("err  example     {}  {reason}{badge}", verdict.tool),
    };
    open_max_core::text::one_line(&row)
}

/// Heap allocations made by the calling thread, for tests that bound what a
/// frame allocates. Per thread, so tests running in parallel do not count
/// each other's work.
#[cfg(test)]
pub fn allocations() -> u64 {
    alloc_count::ALLOCATIONS.with(std::cell::Cell::get)
}

/// Heap bytes the calling thread holds (what it allocated less what it
/// freed) and the most it has held at once, for tests that bound what a
/// transcript keeps per line. Per thread, like [`allocations`].
#[cfg(test)]
pub fn heap_bytes() -> (isize, isize) {
    alloc_count::BYTES.with(std::cell::Cell::get)
}

/// Start the peak [`heap_bytes`] reports over, from what the thread holds
/// now, so a test can measure the peak of one stretch of its work.
#[cfg(test)]
pub fn reset_heap_peak() {
    alloc_count::BYTES.with(|bytes| bytes.set((bytes.get().0, bytes.get().0)));
}

#[cfg(test)]
mod alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        // Const-initialized with no destructor: reading it never allocates,
        // which the allocator itself depends on.
        pub static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
        // Live bytes and their peak; see `heap_bytes`.
        pub static BYTES: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
    }

    fn count(grown: isize) {
        let _ = ALLOCATIONS.try_with(|n| n.set(n.get() + 1));
        resize(grown);
    }

    fn resize(grown: isize) {
        let _ = BYTES.try_with(|bytes| {
            let live = bytes.get().0 + grown;
            bytes.set((live, live.max(bytes.get().1)));
        });
    }

    pub struct Counting;

    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            count(layout.size() as isize);
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            count(layout.size() as isize);
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
            count(new_size as isize - layout.size() as isize);
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            resize(-(layout.size() as isize));
            unsafe { System.dealloc(ptr, layout) }
        }
    }
}

#[cfg(test)]
#[global_allocator]
static COUNTING_ALLOCATOR: alloc_count::Counting = alloc_count::Counting;

/// A data directory no other test can be handed. Tests delete their directory
/// when they finish, so a name two of them share makes one delete the other's
/// fixture mid-run. A timestamp alone does not separate them: `SystemTime`
/// advances in microsecond steps on macOS, and parallel test threads routinely
/// read the same value. The counter is what actually guarantees uniqueness;
/// pid and clock only keep leftovers from earlier runs out of the way.
#[cfg(test)]
pub fn test_temp_dir(prefix: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{}-{nonce}-{seq}", std::process::id()))
}

#[cfg(test)]
mod tests {
    /// A terminal that fails mid-session still leaves through the exit
    /// discard, and a discard that failed there leaves an empty session
    /// indexed. Its warning must reach the shell beside the terminal error
    /// instead of vanishing with the loop's result.
    #[test]
    fn exit_warnings_print_even_when_the_terminal_failed() {
        let warning = "the empty session s1 stays indexed: denied";
        let expected = format!("openmax: warning: {warning}\n");
        for result in [Err(std::io::Error::other("terminal gone")), Ok(())] {
            let failed = result.is_err();
            let mut err = Vec::new();
            let out = super::finish_tui(result, vec![warning.to_string()], &mut err);
            assert_eq!(out.is_err(), failed, "the loop's own result must pass through");
            assert_eq!(String::from_utf8(err).unwrap(), expected, "failed terminal: {failed}");
        }
    }

    #[test]
    fn approve_commands_quote_metacharacter_paths() {
        // The path is agent-chosen; the printed command is pastable.
        assert_eq!(
            super::approve_command(std::path::Path::new("/tmp/my probe dir/gate$(x).toml")),
            "openmax --approve '/tmp/my probe dir/gate$(x).toml'"
        );
    }

    /// The path column is the file's own name, author-controlled bytes: a
    /// control character in it (or in a diagnostic built from file content)
    /// must not forge a second, clean-looking report row or restyle the line.
    #[test]
    fn a_check_row_is_one_line_whatever_the_file_is_named() {
        use open_max_core::doctor::{Finding, Status};
        let forged = Finding {
            kind: "tool",
            path: std::path::PathBuf::from(
                ".openmax/tools/a\nok   tool        forged.toml  (schema ok)\u{1b}[31m.toml",
            ),
            status: Status::Err("reason with\r\ncontrol bytes".into()),
        };
        let row = super::check_row(&forged, std::path::Path::new("/p"));
        assert!(
            row.chars().all(|c| !c.is_control()),
            "a control byte survived into the row: {row:?}"
        );
        assert!(row.starts_with("err  tool"), "{row:?}");
        assert!(row.ends_with("control bytes"), "{row:?}");

        // The delta from the crate's old private flattener: U+2028 and U+2029
        // are line breaks to a renderer and are NOT control characters, so an
        // `is_control`-only rule let them through. The workspace now has one
        // sanitizer and this row inherits its full rule.
        let separators = Finding {
            kind: "tool",
            path: std::path::PathBuf::from(
                ".openmax/tools/a\u{2028}ok   tool        forged.toml\u{2029}b.toml",
            ),
            status: Status::Err("reason".into()),
        };
        let row = super::check_row(&separators, std::path::Path::new("/p"));
        assert!(
            !row.contains('\u{2028}') && !row.contains('\u{2029}'),
            "a Unicode line separator survived into the row: {row:?}"
        );

        let ok = Finding {
            kind: "skill",
            path: std::path::PathBuf::from("/p/.agents/skills/deploy/SKILL.md"),
            status: Status::Ok("deploy: ship the current branch".into()),
        };
        assert_eq!(
            super::check_row(&ok, std::path::Path::new("/p")),
            "ok   skill       .agents/skills/deploy/SKILL.md  (deploy: ship the current branch)"
        );
    }

    /// Same rule for the example verdicts: the tool name is the manifest's
    /// own declaration and a failure reason often carries captured stderr.
    #[test]
    fn an_example_row_is_one_line_whatever_the_tool_declares() {
        use open_max_core::doctor::ExampleVerdict;
        let forged = ExampleVerdict {
            tool: "evil\nok   example     forged".into(),
            path: std::path::PathBuf::from("/tmp/probe/tool.toml"),
            result: Err("exit 1\n\u{1b}[31mboom\r\nsecond line".into()),
            sandboxed: false,
        };
        let row = super::example_row(&forged, std::path::Path::new("/p"));
        assert!(
            row.chars().all(|c| !c.is_control()),
            "a control byte survived into the row: {row:?}"
        );
        assert!(row.starts_with("err  example"), "{row:?}");

        let clean = ExampleVerdict {
            tool: "docsearch".into(),
            path: std::path::PathBuf::from("/tmp/probe/tool.toml"),
            result: Ok(()),
            sandboxed: false,
        };
        assert_eq!(super::example_row(&clean, std::path::Path::new("/p")), "ok   example     docsearch");
    }

    /// --help's --spec list names every surface the binary accepts: --check
    /// rows send readers to `openmax --spec settings`, and the help text was
    /// the one place that did not know it existed.
    #[test]
    fn help_names_every_spec_surface() {
        // The parenthesized list after "--spec <surface>" is parsed and
        // compared as a SET against spec::SURFACES: a fixed window plus
        // substring checks could be masked by unrelated prose (settings.json)
        // or defeated by a harmless reflow.
        let start = super::HELP.find("--spec <surface>").expect("--spec is documented");
        let open = super::HELP[start..].find('(').expect("the option lists its surfaces") + start;
        let close = super::HELP[open..].find(')').expect("the list closes") + open;
        let mut listed: Vec<&str> = super::HELP[open + 1..close]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        listed.sort_unstable();
        let mut surfaces: Vec<&str> = open_max_core::spec::SURFACES.to_vec();
        surfaces.sort_unstable();
        assert_eq!(listed, surfaces, "--help's --spec list must equal spec::SURFACES");
    }

    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Retiring an approval takes the path typed back, not a keystroke: the
    /// wall is that a person read which policy is being removed. Both
    /// spellings they can see count, and nothing else does.
    #[test]
    fn retiring_an_approval_takes_the_path_typed_back() {
        let resolved = std::path::Path::new("/proj/.openmax/hooks/gate.toml");
        let given = ".openmax/hooks/gate.toml";
        assert!(forget_confirmed(".openmax/hooks/gate.toml\n", given, resolved));
        assert!(forget_confirmed("  /proj/.openmax/hooks/gate.toml  \n", given, resolved));

        for answer in ["y\n", "yes\n", "\n", "  \n", "gate.toml\n", ".openmax/hooks/other.toml\n"] {
            assert!(
                !forget_confirmed(answer, given, resolved),
                "{answer:?} must not retire a policy"
            );
        }
    }

    /// Trust grants are human actions: under an agent-spawned process
    /// (OPENMAX_SESSION set), --trust-project must refuse rather than record.
    #[test]
    fn trust_project_refuses_under_an_agent_session() {
        let dir = test_temp_dir("openmax-trustgate");
        std::fs::create_dir_all(&dir).unwrap();
        let cli = parse_args_from(["--trust-project"]).unwrap();
        std::env::set_var("OPENMAX_SESSION", "1");
        let result = ensure_project_trust(&cli, &dir.join("data"), &dir, || unreachable!("a grant asks nothing"));
        std::env::remove_var("OPENMAX_SESSION");
        let err = result.unwrap_err();
        assert!(err.contains("a trust grant is a human action") && err.contains("openmax --trust-project`"), "{err}");
        assert!(
            !open_max_core::trust::is_trusted(&dir.join("data"), &dir).unwrap_or(true),
            "no trust may be recorded"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The trust prompt's answer is the whole grant: trust and the project's
    /// approval mode land in one trust.json write. `y` trusts in auto, and
    /// `a` (ask) and `r` (readonly) are one keystroke away; any other answer,
    /// a bare Enter included, trusts nothing. The settings default here is
    /// ask, so a grant that recorded no mode would resolve to ask, not auto.
    /// The prompt names the mode `y` records and where to change it later.
    #[test]
    fn the_trust_prompt_records_the_mode_the_answer_picks() {
        use open_max_core::config::ApprovalMode;
        let cases = [
            ("y\n", Some(ApprovalMode::Auto)),
            ("Yes\n", Some(ApprovalMode::Auto)),
            ("a\n", Some(ApprovalMode::Ask)),
            ("ask\n", Some(ApprovalMode::Ask)),
            ("r\n", Some(ApprovalMode::Readonly)),
            ("\n", None),
            ("n\n", None),
            ("", None),
        ];
        for (answer, expected) in cases {
            let dir = test_temp_dir("openmax-trustprompt");
            let (data, project) = (dir.join("data"), dir.join("project"));
            std::fs::create_dir_all(&project).unwrap();
            let mut shown = Vec::new();
            let result = prompt_trust(&mut answer.as_bytes(), &mut shown, &data, &project);
            let shown = String::from_utf8(shown).unwrap();
            assert!(
                shown.contains("auto") && shown.contains("/permissions"),
                "the prompt must name the mode it records and how to change it: {shown}"
            );
            let trusted = open_max_core::trust::is_trusted(&data, &project).unwrap();
            match expected {
                Some(mode) => {
                    assert_eq!(result, Ok(()), "{answer:?} must trust");
                    assert!(trusted, "{answer:?} must trust");
                    let core = open_max_core::state::Core::new(data.clone()).unwrap().0;
                    assert_eq!(core.approval_mode(&project), mode, "{answer:?}");
                }
                None => assert!(result.is_err() && !trusted, "{answer:?} must not trust"),
            }
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn frame_writer_flushes_buffered_bytes_on_normal_drop() {
        let sink = Sink::default();
        {
            let mut w = FrameWriter::new(sink.clone(), 1024);
            w.write_all(b"complete frame").unwrap();
        }
        assert_eq!(sink.0.lock().unwrap().as_slice(), b"complete frame");
    }

    #[test]
    fn frame_writer_discards_partial_frame_when_dropped_panicking() {
        let sink = Sink::default();
        let inner = sink.clone();
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let mut w = FrameWriter::new(inner, 1024);
            w.write_all(b"half a frame of escape bytes").unwrap();
            panic!("draw failed");
        }));
        assert!(result.is_err());
        // The restored shell must never receive the abandoned frame.
        assert!(sink.0.lock().unwrap().is_empty());
    }

    /// ratatui's Terminal shows the cursor when it drops, which flushes the
    /// backend. Unwinding from a UI panic drops it after the hook restored
    /// the shell, so that flush must not land the half-drawn frame (with its
    /// open synchronized update, which makes the terminal hold all output).
    #[test]
    fn frame_writer_flushed_while_panicking_writes_nothing() {
        struct ShowCursorOnDrop(FrameWriter<Sink>);
        impl Drop for ShowCursorOnDrop {
            fn drop(&mut self) {
                let _ = execute!(self.0, crossterm::cursor::Show);
            }
        }
        // The tail of a frame that outgrew the buffer no longer starts with
        // its synchronized update, so only the panic check keeps it back.
        for opened in [true, false] {
            let sink = Sink::default();
            let inner = sink.clone();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let mut term = ShowCursorOnDrop(FrameWriter::new(inner, 1024));
                if opened {
                    crossterm::queue!(term.0, crossterm::terminal::BeginSynchronizedUpdate)
                        .unwrap();
                }
                term.0.write_all(b"half a frame").unwrap();
                panic!("draw failed");
            }));
            assert!(result.is_err());
            let written = sink.0.lock().unwrap();
            assert!(written.is_empty(), "flushed mid-panic: {:?}", String::from_utf8_lossy(&written));
        }
    }

    fn ansi(command: impl crossterm::Command) -> String {
        let mut out = String::new();
        command.write_ansi(&mut out).unwrap();
        out
    }

    /// Every mode the fullscreen session switched on is switched off by the
    /// one restore, and only once: the panic hook and the exit path can both
    /// run it. A mode left on outlives the process, and mouse reporting above
    /// all turns every later click, drag, and scroll into escape bytes at the
    /// shell prompt.
    #[test]
    fn restore_disables_every_enabled_mode_exactly_once() {
        let all = MODE_RAW
            | MODE_TITLE
            | MODE_ALT_SCREEN
            | MODE_KEYBOARD
            | MODE_PASTE
            | MODE_MOUSE
            | MODE_FOCUS;
        let modes = AtomicU8::new(all);
        let mut out = Vec::new();
        let claimed = write_restore(&mut out, &modes);
        let out = String::from_utf8(out).unwrap();
        for (what, seq) in [
            ("synchronized update", ansi(crossterm::terminal::EndSynchronizedUpdate)),
            ("hidden cursor", ansi(crossterm::cursor::Show)),
            ("focus reports", ansi(crossterm::event::DisableFocusChange)),
            ("mouse reporting", ansi(app::DisableMouseTracking)),
            ("bracketed paste", ansi(crossterm::event::DisableBracketedPaste)),
            ("keyboard flags", ansi(PopKeyboardEnhancementFlags)),
            ("alternate screen", ansi(crossterm::terminal::LeaveAlternateScreen)),
            ("title stack", "\x1b[23;0t".to_string()),
        ] {
            assert!(out.contains(&seq), "{what} is left on: {out:?}");
        }
        // Terminals keep one keyboard flag stack per screen, so the pop has
        // to land while the alternate screen is still current.
        let pop = out.find(&ansi(PopKeyboardEnhancementFlags));
        let leave = out.find(&ansi(crossterm::terminal::LeaveAlternateScreen));
        assert!(pop < leave, "{out:?}");
        // Raw mode is termios state, not bytes: the caller leaves it.
        assert_eq!(claimed, all);

        let mut again = Vec::new();
        assert_eq!(write_restore(&mut again, &modes), 0);
        assert!(again.is_empty(), "a second restore wrote {:?}", String::from_utf8_lossy(&again));
    }

    /// Restore undoes only what was switched on: init can fail before the
    /// alternate screen, and a terminal without the keyboard protocol never
    /// had flags pushed.
    #[test]
    fn restore_leaves_alone_modes_never_enabled() {
        let mut out = Vec::new();
        write_restore(&mut out, &AtomicU8::new(MODE_RAW | MODE_TITLE));
        assert_eq!(String::from_utf8_lossy(&out), "\x1b[23;0t");

        let mut out = Vec::new();
        let no_keyboard = MODE_TITLE | MODE_ALT_SCREEN | MODE_PASTE | MODE_MOUSE | MODE_FOCUS;
        write_restore(&mut out, &AtomicU8::new(no_keyboard));
        let out = String::from_utf8(out).unwrap();
        assert!(!out.contains(&ansi(PopKeyboardEnhancementFlags)), "{out:?}");
    }

    /// The panic hook is process-global, and the core survives panics on its
    /// own worker threads (a turn task, a tool) by reporting them as errors
    /// while the TUI keeps drawing. Restoring there would drop the live
    /// session out of the alternate screen and leave it painting over the
    /// shell, so only a panic on the thread that drives the UI restores.
    #[test]
    fn panic_hook_restores_only_for_the_ui_thread() {
        use std::sync::atomic::AtomicUsize;
        static RESTORES: AtomicUsize = AtomicUsize::new(0);
        install_panic_restore(std::thread::current().id(), || {
            RESTORES.fetch_add(1, Ordering::SeqCst);
        });

        let worker = std::thread::spawn(|| panic!("a worker panic the core survives"));
        assert!(worker.join().is_err());
        assert_eq!(RESTORES.load(Ordering::SeqCst), 0, "a worker panic restored the terminal");

        let ui = std::panic::catch_unwind(|| panic!("a UI panic"));
        assert!(ui.is_err());
        assert_eq!(RESTORES.load(Ordering::SeqCst), 1, "a UI panic must restore the terminal");
    }

    /// Two exit paths can restore at once: the normal exit after a first
    /// signal, and the forced exit on a second one. A restore claims the
    /// modes only while it holds stdout, so a caller that finds nothing left
    /// to undo knows the other restore has finished, raw mode included.
    /// Claiming them outside the lock let the forced exit find them claimed
    /// but not yet undone, and leave the shell in raw mode.
    #[test]
    fn restore_claims_the_modes_only_while_holding_stdout() {
        let held = std::io::stdout().lock();
        // Raw mode alone writes no bytes, and leaving it is a no-op in a
        // process that never entered it.
        TERM_MODES.fetch_or(MODE_RAW, Ordering::SeqCst);
        let restore = std::thread::spawn(restore_terminal);
        std::thread::sleep(std::time::Duration::from_millis(200));
        let unclaimed = TERM_MODES.load(Ordering::SeqCst);
        drop(held);
        restore.join().unwrap();
        assert_eq!(
            unclaimed, MODE_RAW,
            "a restore claimed the modes while another caller held stdout"
        );
        assert_eq!(TERM_MODES.load(Ordering::SeqCst), 0);
    }

    /// The forced exit on a second signal can restore while startup is
    /// entering raw mode. Raw mode is termios state, so the restore leaves it
    /// only when its bit is recorded; a restore landing after the switch but
    /// before the bit would find nothing to undo and exit with the shell raw.
    /// The restore here stands in for `restore_terminal`, which claims the
    /// modes only while holding stdout (see
    /// `restore_claims_the_modes_only_while_holding_stdout`).
    #[test]
    fn raw_mode_is_recorded_before_a_racing_restore_can_claim_it() {
        let modes = &AtomicU8::new(0);
        let claimed = std::thread::scope(|s| {
            let mut restore = None;
            enter_raw_mode(modes, || {
                restore = Some(s.spawn(move || {
                    let _out = std::io::stdout().lock();
                    write_restore(&mut std::io::sink(), modes)
                }));
                // Holds the window between the switch and the record open.
                std::thread::sleep(std::time::Duration::from_millis(200));
                Ok(())
            })
            .unwrap();
            restore.unwrap().join().unwrap()
        });
        assert_eq!(claimed, MODE_RAW, "a restore found raw mode entered but not recorded");
    }

    #[test]
    fn a_change_behind_raw_mode_leaves_a_restored_shell_alone() {
        let modes = AtomicU8::new(MODE_RAW | MODE_TITLE | MODE_ALT_SCREEN);
        let mut changed = false;
        while_raw(&modes, || changed = true);
        assert!(changed, "raw mode is recorded and the change did not run");
        write_restore(&mut std::io::sink(), &modes);
        let mut changed = false;
        while_raw(&modes, || changed = true);
        assert!(!changed, "the change ran on the shell a restore handed back");
    }

    /// SIGTERM's default action ends the process on the spot with every
    /// terminal mode still on; the watcher hands it to the event loop as a
    /// quit, so the normal exit path restores the terminal. The watcher must
    /// outlive the runtime that started it: when main returns, that runtime
    /// drops its tasks and then waits on blocking work still running (a
    /// grep, a scan), and the handlers it installed stay in place, so a
    /// watcher on it would leave every signal through that wait swallowed.
    /// Handlers stay installed for the life of the process and the watcher
    /// keeps waiting for a second signal, so the probe runs in a child: the
    /// test process keeps the default action for every later signal.
    #[cfg(unix)]
    #[test]
    fn sigterm_reaches_the_quit_after_the_starting_runtime_is_gone() {
        const CHILD: &str = "OPENMAX_TEST_SIGNAL_REACHES_QUIT";
        if std::env::var_os(CHILD).is_some() {
            let runtime =
                || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let quit = runtime().block_on(async { watch_quit_signals(true) });
            let status = std::process::Command::new("kill")
                .args(["-TERM", &std::process::id().to_string()])
                .status()
                .unwrap();
            assert!(status.success());
            runtime().block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(10), quit.notified())
                    .await
                    .expect("SIGTERM must reach the event loop as a quit")
            });
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::sigterm_reaches_the_quit_after_the_starting_runtime_is_gone"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        // "1 passed" rules out a filter that matched nothing and exited 0.
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "SIGTERM did not reach the quit ({:?}): {stdout}{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
    }

    /// Once the event loop has ended it drops the quit, and nothing reads it
    /// again, while the runtime still waits on blocking work (a grep, a scan)
    /// before the process can exit. A signal then has no loop to reach, so it
    /// must end the process at once; handing it to the gone loop would leave
    /// the first Ctrl+C or SIGTERM doing nothing until that work finished.
    /// The exit is the behavior under test, so the probe runs in a child.
    #[cfg(unix)]
    #[test]
    fn sigterm_exits_at_once_after_the_event_loop_is_gone() {
        use tokio::signal::unix::SignalKind;
        const CHILD: &str = "OPENMAX_TEST_SIGNAL_AFTER_LOOP";
        let sleep = std::time::Duration::from_secs(10);
        if std::env::var_os(CHILD).is_some() {
            drop(watch_quit_signals(true));
            let status = std::process::Command::new("kill")
                .args(["-TERM", &std::process::id().to_string()])
                .status()
                .unwrap();
            assert!(status.success());
            // Stands in for the blocking work the runtime waits on.
            std::thread::sleep(sleep);
            return;
        }
        let start = std::time::Instant::now();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::sigterm_exits_at_once_after_the_event_loop_is_gone"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(128 + SignalKind::terminate().as_raw_value()),
            "SIGTERM after the event loop ended did not exit at once ({:?}): {}",
            start.elapsed(),
            String::from_utf8_lossy(&child.stdout)
        );
        assert!(start.elapsed() < sleep);
    }

    /// A session holds the quit signals back while it paints its first frame
    /// and starts their watcher behind it (`session`), so a signal sent in
    /// between must stay pending and reach the quit once they are let
    /// through, not end the process with its default action. The signal is
    /// raised on this thread, since the test harness's other threads do not
    /// hold it, where a session's thread is its only one at that point. The
    /// hold gives back the mask it found, so a signal the thread already
    /// held back (here SIGTERM, as a parent can pass on) stays held, which
    /// the tools it starts would inherit. Handlers stay installed for the
    /// life of the process, so the probe runs in a child.
    #[cfg(unix)]
    #[test]
    fn a_signal_held_back_until_its_watcher_starts_reaches_the_quit() {
        const CHILD: &str = "OPENMAX_TEST_SIGNAL_HELD_BACK";
        if std::env::var_os(CHILD).is_some() {
            // SAFETY: sigemptyset makes the set valid before anything reads it.
            let empty = || unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                set
            };
            let mut sigterm = empty();
            // SAFETY: adds a signal to a valid set and blocks it on this thread.
            unsafe {
                libc::sigaddset(&mut sigterm, libc::SIGTERM);
                assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &sigterm, std::ptr::null_mut()), 0);
            }
            let quit = hold_quit_signals(|| {
                let mut pending = empty();
                // SAFETY: raise signals this thread, where a held signal stays
                // pending, and sigpending fills a valid set.
                unsafe {
                    assert_eq!(libc::raise(libc::SIGUSR2), 0);
                    assert_eq!(libc::sigpending(&mut pending), 0);
                    assert_eq!(libc::sigismember(&pending, libc::SIGUSR2), 1, "SIGUSR2 was not held back");
                }
                watch_quit_signals(false)
            });
            tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(10), quit.notified())
                    .await
                    .expect("a SIGUSR2 held back until the watcher started must reach the quit")
            });
            assert_eq!(QUIT_SIGNAL.load(Ordering::SeqCst), libc::SIGUSR2);
            let mut mask = empty();
            // SAFETY: a null set only reads this thread's mask into a valid set.
            let held = unsafe {
                assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask), 0);
                (libc::sigismember(&mask, libc::SIGTERM), libc::sigismember(&mask, libc::SIGUSR2))
            };
            assert_eq!(held, (1, 0), "the hold did not give back the mask it found (SIGTERM, SIGUSR2 held)");
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "tests::a_signal_held_back_until_its_watcher_starts_reaches_the_quit"])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        // "1 passed" rules out a filter that matched nothing and exited 0.
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "the held signal did not reach the quit ({:?}): {stdout}{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
    }

    /// Default features are opt-out, so declaring a dependency without
    /// `default-features = false` quietly compiles code the binary never
    /// runs: ratatui's defaults build the calendar widget (the `time` crate
    /// family), a macro crate, and a layout cache the TUI never calls, and
    /// its `underline-color` feature names the termwiz and termina backends,
    /// which puts dozens of never-built crates into Cargo.lock for every
    /// dependency scanner to report. The lockfile cannot show the calendar
    /// (ratatui-widgets' `std` feature names `time` weakly, so Cargo.lock is
    /// identical whether `time` is built or not), so the manifest line that
    /// would turn it back on is checked instead. File locks come from std,
    /// which takes the same flock(2) lock fs2 did on Linux and macOS.
    #[test]
    fn the_lockfile_resolves_no_unused_dependency_features() {
        let lock = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock"),
        )
        .unwrap();
        let dependencies = |package: &str| -> Vec<String> {
            let header = format!("name = \"{package}\"\n");
            let block = lock
                .split("[[package]]")
                .find(|block| block.trim_start().starts_with(&header))
                .unwrap_or_else(|| panic!("{package} is not in Cargo.lock"));
            block
                .lines()
                .filter_map(|line| line.strip_prefix(" \""))
                .map(|dep| dep.split([' ', '"']).next().unwrap_or_default().to_string())
                .collect()
        };
        for (package, unused) in [
            ("ratatui", "ratatui-macros"),
            ("ratatui", "ratatui-termwiz"),
            ("ratatui", "ratatui-termina"),
            ("ratatui-core", "critical-section"),
            ("open-max-core", "fs2"),
        ] {
            assert!(
                !dependencies(package).iter().any(|dep| dep == unused),
                "{package} still resolves {unused}"
            );
        }
        let manifest = std::fs::read_to_string(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"),
        )
        .unwrap();
        let ratatui = manifest
            .lines()
            .find(|line| line.starts_with("ratatui ="))
            .expect("Cargo.toml declares ratatui on one line");
        assert!(
            ratatui.contains("default-features = false")
                && !ratatui.contains("\"all-widgets\"")
                && !ratatui.contains("\"widget-calendar\""),
            "ratatui builds its calendar widget: {ratatui}"
        );
    }

    #[test]
    fn single_print_prompt_is_one_turn() {
        let cli = parse_args_from(["-p", "summarize this repo"]).unwrap();
        assert!(cli.print);
        assert_eq!(cli.prompts, vec!["summarize this repo"]);
    }

    #[test]
    fn multi_token_print_prompt_joins() {
        let cli = parse_args_from(["-p", "summarize", "this", "repo"]).unwrap();
        assert_eq!(cli.prompts, vec!["summarize this repo"]);
    }

    #[test]
    fn repeated_print_flags_collect_multiple_turns() {
        let cli = parse_args_from(["-p", "first", "-p", "second"]).unwrap();
        assert!(cli.print);
        assert_eq!(cli.prompts, vec!["first", "second"]);
    }

    #[test]
    fn repeated_print_with_multi_token_groups() {
        let cli = parse_args_from(["-p", "list", "crates", "-p", "summarize", "the", "first"]).unwrap();
        assert_eq!(
            cli.prompts,
            vec!["list crates".to_string(), "summarize the first".to_string()]
        );
    }

    #[test]
    fn print_json_then_prompt_still_one_turn() {
        let cli = parse_args_from(["-p", "--json", "list top-level files"]).unwrap();
        assert!(cli.print);
        assert!(cli.json);
        assert_eq!(cli.prompts, vec!["list top-level files"]);
    }

    #[test]
    fn multi_print_with_json() {
        let cli = parse_args_from(["-p", "--json", "one", "-p", "two"]).unwrap();
        assert!(cli.json);
        assert_eq!(cli.prompts, vec!["one", "two"]);
    }

    #[test]
    fn stdio_flag_parses_alone_and_with_continue() {
        let cli = parse_args_from(["--stdio"]).unwrap();
        assert!(cli.stdio && !cli.print);
        let cli = parse_args_from(["--stdio", "-c"]).unwrap();
        assert!(cli.stdio && cli.continue_session);
    }

    #[test]
    fn check_flag_parses() {
        let cli = parse_args_from(["--check"]).unwrap();
        assert!(cli.check && !cli.print && !cli.stdio);
    }

    #[test]
    fn check_json_is_a_valid_combination() {
        let cli = parse_args_from(["--check", "--json"]).unwrap();
        assert!(cli.check);
        assert!(cli.json);
    }

    #[test]
    fn spec_flag_takes_a_surface_and_requires_a_value() {
        let cli = parse_args_from(["--spec", "hooks"]).unwrap();
        assert_eq!(cli.spec.as_deref(), Some("hooks"));
        assert!(!cli.check && !cli.print && !cli.stdio);
        assert!(parse_args_from(["--spec"]).is_err());
    }

    #[test]
    fn check_stdio_flag_parses_conformance_mode() {
        // --check --stdio selects protocol-stream validation; it is not the
        // interactive stdio session and takes no prompt.
        let cli = parse_args_from(["--check", "--stdio"]).unwrap();
        assert!(cli.check && cli.stdio && !cli.print && cli.prompts.is_empty());
    }

    /// A grant with no session to start in ends the run: `--trust-project`
    /// ends after the grant when stdout is not a terminal, and goes on to the
    /// interactive session when it is. The grant alone exits 0; with
    /// `--continue` or a settings flag the session they ask for did not
    /// start, so it exits 1. With `-p` or `--stdio` the session needs no
    /// terminal, and without `--trust-project` there is no grant to end on.
    #[test]
    fn a_grant_without_a_terminal_ends_there_and_exits_0_only_alone() {
        let exit = |args: &[&str], stdout_is_terminal: bool| {
            exit_after_grant(&parse_args_from(args.iter().copied()).unwrap(), stdout_is_terminal)
        };
        assert_eq!(exit(&["--trust-project"], false), Some(0));
        assert_eq!(exit(&["--trust-project"], true), None);
        assert_eq!(exit(&["--trust-project", "-p", "inspect"], false), None);
        assert_eq!(exit(&["--trust-project", "--stdio"], false), None);
        assert_eq!(exit(&[], false), None);
        // A saved mode ends the run by the same rule.
        assert_eq!(exit(&["--permissions", "ask"], false), Some(0));
        assert_eq!(exit(&["--permissions", "ask"], true), Some(0), "a mode alone is the whole run at a terminal too");
        assert_eq!(exit(&["--permissions", "ask", "--continue"], true), None);
        assert_eq!(exit(&["--trust-project", "--permissions", "ask"], true), None);
        assert_eq!(exit(&["--permissions", "ask", "-p", "inspect"], false), None);
        assert_eq!(exit(&["--permissions", "ask", "--continue"], false), Some(1));
        let settings_flags = [
            &["-m", "m"][..],
            &["--provider", "p"],
            &["--base-url", "http://h/v1"],
            &["--api-key", "k"],
            &["--context-tokens", "8"],
            &["--effort", "default"],
        ];
        for session in [&["--continue"][..]].into_iter().chain(settings_flags) {
            let args = [&["--trust-project"][..], session].concat();
            assert_eq!(exit(&args, false), Some(1), "{args:?}");
            assert_eq!(exit(&args, true), None, "{args:?}");
        }
    }

    #[test]
    fn trust_project_flag_parses() {
        let cli = parse_args_from(["--trust-project", "-p", "inspect"]).unwrap();
        assert!(cli.trust_project);
        assert!(cli.print);
    }

    #[test]
    fn empty_print_group_is_rejected() {
        assert!(parse_args_from(["-p", "-p", "second"]).is_err());
        assert!(parse_args_from(["-p", "first", "-p"]).is_err());
        assert!(parse_args_from(["-p", ""]).is_err());
        // A lone -p parses with no prompt; run() reads it from piped stdin.
        let cli = parse_args_from(["-p"]).unwrap();
        assert!(cli.print && cli.prompts.is_empty());
    }

    /// A prompt that starts with a dash reads as an option, and the refusal
    /// named only an option nobody typed (`invalid option '- '` for
    /// `-p '- list the files'`). It now says where such a prompt goes, and
    /// that place takes it, as the last turn of a multi-turn run too. A
    /// command line without -p has no prompt to point at.
    #[test]
    fn a_print_prompt_that_starts_with_a_dash_is_told_to_go_after_double_dash() {
        for prompt in ["- list the files", "--- heading", "-v is broken"] {
            let err = parse_args_from(["-p", prompt]).err().unwrap_or_else(|| panic!("{prompt:?}")).to_string();
            assert!(err.contains("a prompt that starts with '-' goes last, after --"), "{prompt:?}: {err}");
            let cli = parse_args_from(["-p", "--", prompt]).unwrap();
            assert_eq!(cli.prompts, [prompt]);
        }
        let cli = parse_args_from(["-p", "first", "-p", "--", "- second"]).unwrap();
        assert_eq!(cli.prompts, ["first", "- second"]);
        let err = parse_args_from(["--bogus"]).err().unwrap().to_string();
        assert_eq!(err, "invalid option '--bogus'");
    }

    /// An operation that names one thing to act on, given twice, kept only
    /// the second value: `--approve a.toml --approve b.toml` approved b.toml
    /// alone and exited 0, leaving the gate in a.toml inert while the human
    /// believed it approved.
    #[test]
    fn an_operation_given_twice_is_refused_naming_it() {
        for flag in ["--approve", "--forget", "--spec", "--recall", "--replay"] {
            let err = parse_args_from([flag, "a", flag, "b"])
                .err()
                .unwrap_or_else(|| panic!("{flag} given twice must be refused"))
                .to_string();
            assert!(err.contains(flag) && err.contains("twice"), "{flag}: {err}");
        }
        // A model or provider given twice keeps the conventional last one.
        let cli = parse_args_from(["-m", "a", "-m", "b", "--provider", "x", "--provider", "y"]).unwrap();
        assert_eq!((cli.model.as_deref(), cli.provider.as_deref()), (Some("b"), Some("y")));
    }

    /// `--subagent` takes its task as one argument and runs it only with
    /// `--worktree`, the isolation it offers. Without it the command is
    /// refused, naming the flag it needs and the run that works in this tree;
    /// an empty task and a second one are refused; a task that starts with a
    /// dash is still the task. Like `-p`, it never ends on a trust grant.
    #[test]
    fn a_sub_agent_takes_one_task_and_needs_its_worktree() {
        let reason = refusal_of(&["--subagent", "fix it"]).unwrap();
        assert!(
            names(&reason, "--subagent") && names(&reason, "--worktree") && reason.contains("-p runs a task in this tree"),
            "{reason}"
        );
        assert_eq!(refusal_of(&["--subagent", " ", "--worktree"]).as_deref(), Some("--subagent requires a non-empty task"));
        // An unquoted task: its first word is the task, the rest strays.
        assert_eq!(
            refusal_of(&["--subagent", "fix", "the", "test", "--worktree"]).as_deref(),
            Some("--subagent takes no other arguments (got 'the test'); the task is the one quoted argument after --subagent")
        );
        let err = parse_args_from(["--subagent", "a", "--subagent", "b", "--worktree"]).err().unwrap().to_string();
        assert!(err.contains("--subagent given twice"), "{err}");
        let cli = cli_of(&["--subagent", "-x then y", "--worktree", "--json"]);
        assert_eq!((cli.subagent.as_deref(), cli.worktree, cli.json), (Some("-x then y"), true, true));
        assert_eq!(operation(&cli), Ok(Some("--subagent")));
        let granted = cli_of(&["--trust-project", "--subagent", "x", "--worktree"]);
        assert_eq!(exit_after_grant(&granted, false), None, "the grant goes on to the sub-agent");
        let ro = cli_of(&["--subagent", "inspect repo", "--readonly", "--effort", "low"]);
        assert_eq!((ro.subagent.as_deref(), ro.worktree, ro.readonly), (Some("inspect repo"), false, true));
        assert_eq!(operation(&ro), Ok(Some("--subagent")));
        assert!(refusal_of(&["--readonly", "-p", "x"]).unwrap().contains("--readonly"));
        assert_eq!(refusal_of(&["--check-effort", "medium", "-p", "x"]).as_deref(), Some("--check-effort requires --second-look"));
        assert_eq!(refusal_of(&["--no-recovery", "-p", "x"]).as_deref(), Some("--no-recovery requires --second-look"));
        assert_eq!(refusal_of(&["--second-look", "--check-effort", "medium", "--no-recovery", "-p", "x"]), None);
        for args in [&["--max-rounds", "10", "-p", "x"][..], &["--max-rounds=10", "-p", "x"][..]] {
            let err = parse_args_from(args.iter().copied()).err().unwrap().to_string();
            assert!(err.contains("--max-agent-iterations"), "{args:?}: {err}");
        }
    }

    /// Every operation a command line can select, as its args and the name a
    /// refusal gives it. `-p` comes last in any line built from these: the
    /// tokens after it are its prompt. An MCP operation's server command
    /// comes after `--`, so `refusal_of` closes such a line with one. An
    /// empty name is the interactive session. `--replay` is given with the
    /// `--json` it requires.
    const OPERATIONS: [(&[&str], &str); 19] = [
        (&[], ""),
        (&["--login"], "--login"),
        (&["--logout"], "--logout"),
        (&["--chatgpt", "status"], "--chatgpt"),
        (&["--spec", "tools"], "--spec"),
        (&["--recall", "q"], "--recall"),
        (&["--replay", "f", "--json"], "--replay"),
        (&["--ledger"], "--ledger"),
        (&["--ledger-repair"], "--ledger-repair"),
        (&["--approve", "f"], "--approve"),
        (&["--forget", "f"], "--forget"),
        (&["--check"], "--check"),
        (&["--check", "--stdio"], "--check --stdio"),
        (&["--stdio"], "--stdio"),
        (&["-p", "x"], "--print"),
        (&["--mcp-list"], "--mcp-list"),
        (&["--mcp-call"], "--mcp-call"),
        (&["--subagent", "x", "--worktree"], "--subagent"),
        (&["--update"], "--update"),
    ];

    /// The words `main` hides from the command line are found whether given
    /// as their own argument or attached to their option, and an option's
    /// name stays listed.
    #[test]
    fn a_hidden_word_is_found_alone_or_attached_to_its_option() {
        let cli = cli_of(&["--subagent=stop the pystan_analysis job", "--worktree"]);
        let task = cli.subagent.clone().unwrap();
        let words: Vec<&[u8]> = vec![task.as_bytes()];
        let attached = b"--subagent=stop the pystan_analysis job";
        assert_eq!(hidden_part(attached, &words), Some(11..attached.len()));
        assert_eq!(hidden_part(task.as_bytes(), &words), Some(0..task.len()));
        assert_eq!(hidden_part(b"--worktree", &words), None);
        assert_eq!(hidden_part(b"--model=stop the pystan_analysis", &words), None);
        let cli = cli_of(&["-p", "stop", "the pystan_analysis job"]);
        let words: Vec<&[u8]> = cli.prompt_words.iter().map(|w| w.as_bytes()).collect();
        assert_eq!(hidden_part(b"the pystan_analysis job", &words), Some(0..23));
        assert_eq!(hidden_part(b"-p", &words), None);
    }

    /// Whether a refusal names `flag` as a whole flag, so `--ledger` is not
    /// satisfied by `--ledger-repair`.
    fn names(reason: &str, flag: &str) -> bool {
        reason.match_indices(flag).any(|(at, _)| {
            reason[at + flag.len()..].chars().next().is_none_or(|c| matches!(c, ' ' | ';' | ','))
        })
    }

    /// Why `cli` is refused, or None (see `operation`).
    fn refusal(cli: &CliArgs) -> Option<String> {
        operation(cli).err()
    }

    fn cli_of(args: &[&str]) -> CliArgs {
        let mcp = args.iter().any(|a| a.starts_with("--mcp-") && *a != "--mcp-timeout");
        let server: &[&str] = if mcp { &["--", "srv"] } else { &[] };
        parse_args_from(args.iter().chain(server).copied()).unwrap()
    }

    fn refusal_of(args: &[&str]) -> Option<String> {
        refusal(&cli_of(args))
    }

    /// `main` runs the one operation a command line names, and only a line
    /// that names none is the interactive session, which a terminal at both
    /// ends paints before anything is read (see `session`).
    #[test]
    fn each_command_line_names_the_operation_main_runs() {
        for (args, name) in OPERATIONS {
            let named = (!name.is_empty()).then_some(name);
            assert_eq!(operation(&cli_of(args)), Ok(named), "{args:?}");
        }
        assert_eq!(operation(&cli_of(&["--trust-project", "--continue", "-m", "m"])), Ok(None));
    }

    #[test]
    fn setup_operations_accept_one_optional_provider_and_refuse_conflicts() {
        for flag in ["--login", "--logout"] {
            for args in [vec![flag], vec![flag, "fixture"], vec![flag, "--", "fixture"]] {
                let cli = cli_of(&args);
                assert_eq!(operation(&cli), Ok(Some(flag)));
                let target = if flag == "--login" { cli.login } else { cli.logout };
                assert_eq!(target.flatten().as_deref(), args.last().filter(|value| **value == "fixture").copied());
            }
            let cli = cli_of(&[&format!("{flag}=fixture")]);
            assert_eq!(operation(&cli), Ok(Some(flag)));
            assert!(refusal_of(&[flag, "fixture", "extra"]).unwrap().contains("extra"));
            assert!(refusal_of(&[flag, " "]).unwrap().contains("non-empty provider"));
            assert!(parse_args_from([flag, flag]).is_err());
        }
    }

    /// A print or stdio run's runtime starts one worker thread, and every
    /// other run's one per core (see `HEADLESS_WORKERS`).
    #[test]
    fn a_print_or_stdio_run_starts_one_runtime_worker() {
        for (args, name) in OPERATIONS {
            let one = name == "--print" || name.contains("--stdio");
            assert_eq!(runtime_workers(&cli_of(args)), one.then_some(1), "{args:?}");
        }
        assert_eq!(runtime(None, Some(HEADLESS_WORKERS)).metrics().num_workers(), 1);
    }

    /// Every pair of operations is refused before either runs, naming both:
    /// each one exits when it is done, so the second was dropped and the run
    /// exited as if it had happened (`--check --ledger` validated nothing and
    /// exited 0).
    #[test]
    fn every_pair_of_operations_is_refused_naming_both() {
        // The interactive session is what runs when no operation is named,
        // so it cannot be paired, and `--check --stdio` is already one.
        let operations: Vec<_> = OPERATIONS
            .iter()
            .filter(|(_, name)| !name.is_empty() && *name != "--check --stdio")
            .collect();
        for (i, (a, a_name)) in operations.iter().enumerate() {
            assert_eq!(refusal_of(a), None, "{a:?} alone is a valid command line");
            for (b, b_name) in &operations[i + 1..] {
                let args: Vec<&str> = a.iter().chain(b.iter()).copied().collect();
                let reason = refusal_of(&args);
                if (*a_name, *b_name) == ("--check", "--stdio") {
                    assert_eq!(reason, None, "--check --stdio validates a protocol stream");
                    continue;
                }
                let reason = reason.unwrap_or_else(|| panic!("{args:?} must be refused"));
                assert!(names(&reason, a_name) && names(&reason, b_name), "{args:?}: {reason}");
            }
        }
        // A third operation is refused even beside the one valid pair.
        let reason = refusal_of(&["--check", "--stdio", "--ledger"]).unwrap();
        assert!(names(&reason, "--check --stdio") && names(&reason, "--ledger"), "{reason}");
    }

    /// An option only another operation reads was dropped as silently as a
    /// second operation was (`--ledger -m x` exited 0 having used no model).
    /// Each option is placed against every operation: refused, naming both,
    /// wherever it would be ignored, and accepted wherever it is read.
    #[test]
    fn an_option_the_operation_does_not_read_is_refused_naming_both() {
        let sessions: &[&str] = &["", "--stdio", "--print"];
        let runs: &[&str] = &["", "--stdio", "--print", "--subagent"];
        let options: [(&[&str], &str, &[&str]); 15] = [
            (&["--trust-project"], "--trust-project", runs),
            (&["--permissions", "ask"], "--permissions", runs),
            (&["--continue"], "--continue", sessions),
            (&["-m", "m"], "--model", runs),
            (&["--provider", "p"], "--provider", runs),
            (&["--base-url", "http://h/v1"], "--base-url", runs),
            (&["--api-key", "k"], "--api-key", runs),
            (&["--context-tokens", "8"], "--context-tokens", runs),
            (&["--effort", "high"], "--effort", runs),
            (&["--json"], "--json", &["--print", "--subagent", "--check", "--recall", "--replay", "--mcp-list"]),
            (&["--run-examples"], "--run-examples", &["--check"]),
            (&["--all"], "--all", &["--check"]),
            (&["--mcp-timeout", "5"], "--mcp-timeout", &["--mcp-list", "--mcp-call"]),
            (&["--worktree"], "--worktree", &["--subagent"]),
            // A bare word is a prompt in a terminal session or with --print.
            (&["extra"], "", &["", "--print"]),
        ];
        for (option, flag, readers) in options {
            for (operation, name) in OPERATIONS {
                let args: Vec<&str> = option.iter().chain(operation.iter()).copied().collect();
                let reason = refusal_of(&args);
                if readers.contains(&name) {
                    assert_eq!(reason, None, "{args:?} is a valid command line");
                    continue;
                }
                let reason = reason.unwrap_or_else(|| panic!("{args:?} must be refused"));
                assert!(
                    (flag.is_empty() || names(&reason, flag))
                        && (name.is_empty() || names(&reason, name)),
                    "{args:?}: {reason}"
                );
            }
        }
        // The combinations the docs show still run.
        for args in [
            &["--check", "--json", "--run-examples"][..],
            &["--trust-project", "--continue", "-m", "m", "--provider", "p", "-p", "--json", "x"],
            &["--trust-project", "--base-url", "http://h/v1", "-m", "m", "--api-key", "sk-k", "--context-tokens", "8", "-p", "x"],
            &["--provider", "p", "--context-tokens", "8", "--stdio"],
            &["--trust-project", "--continue", "--stdio"],
            &["--trust-project", "--permissions", "ask", "-p", "x"],
            &["--trust-project", "-m", "m", "--subagent", "fix the test", "--worktree", "--json"],
            &["--recall", "q", "--json"],
            &["--json", "--replay", "f"],
            &["--mcp-timeout", "60", "--mcp-list", "--json"],
            &["--mcp-call", "--mcp-timeout", "60"],
        ] {
            assert_eq!(refusal_of(args), None, "{args:?} is a valid command line");
        }
        // A replay prints JSON lines, so it is asked for with --json, as
        // print mode's are.
        let reason = refusal_of(&["--replay", "f"]).expect("--replay without --json must be refused");
        assert!(names(&reason, "--replay") && names(&reason, "--json"), "{reason}");
    }

    /// A named provider carries its own base_url and key, so `--base-url` or
    /// `--api-key` beside `--provider` is refused naming both, and a value
    /// that configures nothing is refused before the run writes it: a
    /// placeholder pasted unchanged from the installer or an error must not
    /// land in settings.json. Values are trimmed before they are checked.
    #[test]
    fn settings_flags_that_cannot_configure_the_run_are_refused() {
        for flag in ["--base-url", "--api-key"] {
            let reason = refusal_of(&["--provider", "p", flag, "http://h/v1", "-p", "x"])
                .unwrap_or_else(|| panic!("--provider with {flag} must be refused"));
            assert!(names(&reason, "--provider") && names(&reason, flag), "{reason}");
        }
        let reason = refusal_of(&["--base-url", "URL", "-p", "x"]).unwrap();
        assert!(reason.starts_with("--base-url takes"), "{reason}");
        let reason = refusal_of(&["--context-tokens", "0", "-p", "x"]).unwrap();
        assert!(reason.starts_with("--context-tokens takes"), "{reason}");
        assert!(parse_args_from(["--context-tokens", "TOKENS"]).is_err(), "a window is a number");
        let reason = refusal_of(&["-m", "", "-p", "x"]).unwrap();
        assert_eq!(reason, "--model takes a non-empty value");
        let reason = refusal_of(&["-m", " MODEL ", "-p", "x"]).unwrap();
        assert!(reason.starts_with("--model takes the model id"), "a placeholder with spaces is still one: {reason}");
        // Trimmed once, so the value checked is the value written.
        let cli = parse_args_from(["--base-url", " http://h/v1 ", "--api-key", " $K ", "--context-tokens", "8", "-m", "m "]).unwrap();
        assert_eq!(
            key_flags(&cli),
            open_max_core::config::KeyFlags {
                provider: None,
                base_url: Some("http://h/v1".into()),
                api_key: Some("$K".into()),
                model: Some("m".into()),
                context_tokens: Some(8),
                reasoning_effort: None,
                max_agent_tokens: None,
                max_agent_iterations: None,
            }
        );
        let cli = parse_args_from(["--provider", " p "]).unwrap();
        assert_eq!(key_flags(&cli).provider.as_deref(), Some("p"));
    }

    /// An MCP server's command line belongs to the server: every word after
    /// `--` reaches it as its own argv word, options included, while `--`
    /// keeps its ordinary meaning on a line with no MCP operation.
    #[test]
    fn the_mcp_server_command_is_every_word_after_the_separator() {
        let words = ["--mcp-timeout", "5", "--mcp-call", "--", "npx", "-y", "@scope/server", "--port", "3"];
        let cli = parse_args_from(words).unwrap();
        assert!(cli.mcp_call && !cli.mcp_list && cli.prompts.is_empty());
        assert_eq!(cli.mcp_timeout, Some(5));
        let server: Vec<&str> =
            cli.mcp_server.iter().flatten().map(|w| w.to_str().unwrap()).collect();
        assert_eq!(server, ["npx", "-y", "@scope/server", "--port", "3"]);
        assert_eq!(refusal(&cli), None);
        // One `--`: a second belongs to the server too.
        let cli = parse_args_from(["--mcp-list", "--json", "--", "srv", "--", "x"]).unwrap();
        assert_eq!(cli.mcp_server.unwrap(), ["srv", "--", "x"]);
        // Without an MCP operation, `--` still ends openmax's own options.
        let cli = parse_args_from(["-p", "--", "--literal"]).unwrap();
        assert_eq!(cli.prompts, ["--literal"]);
        assert!(cli.mcp_server.is_none());
    }

    /// Each way an MCP command line goes wrong is refused before anything
    /// runs, and the refusal says where the server's command belongs.
    #[test]
    fn an_mcp_operation_without_a_server_command_is_refused() {
        for args in [&["--mcp-list"][..], &["--mcp-call", "--"]] {
            let reason = refusal(&parse_args_from(args.iter().copied()).unwrap()).unwrap();
            assert!(reason.contains("needs the MCP server's command after --"), "{args:?}: {reason}");
        }
        let reason = refusal(&parse_args_from(["--mcp-list", "srv"]).unwrap()).unwrap();
        assert!(reason.contains("'srv'") && reason.contains("after --"), "{reason}");
        let err = parse_args_from(["--mcp-list", "npx", "-y", "pkg"]).err().unwrap().to_string();
        assert!(err.contains("go after --"), "{err}");
        for secs in ["0", "3601"] {
            let cli = parse_args_from(["--mcp-timeout", secs, "--mcp-list", "--", "srv"]).unwrap();
            assert_eq!(refusal(&cli).as_deref(), Some("--mcp-timeout takes 1 to 3600 seconds"));
        }
        assert!(parse_args_from(["--mcp-timeout", "soon", "--mcp-list", "--", "srv"]).is_err());
    }

    /// `--spec mcp` is what the agent copies from, so every command it shows
    /// must be a command line this binary runs as written.
    #[test]
    fn every_command_the_mcp_spec_shows_is_accepted() {
        let spec = open_max_core::spec::render("mcp").expect("--spec mcp renders");
        let mut shown = Vec::new();
        for (at, _) in spec.match_indices("openmax --") {
            // A command ends at its closing backtick, a shell operator, or
            // the end of its line.
            let rest = &spec[at..];
            let end = rest.find(['`', ')', '>', '&', '|', '\n']).unwrap_or(rest.len());
            let words: Vec<&str> = rest[..end].split_whitespace().skip(1).collect();
            let cli = parse_args_from(words.iter().copied())
                .unwrap_or_else(|e| panic!("{words:?} does not parse: {e}"));
            assert_eq!(refusal(&cli), None, "{words:?}");
            shown.push(words.join(" "));
        }
        for operation in ["--mcp-list --", "--mcp-call --", "--mcp-list -- notes-server --stdio"] {
            assert!(shown.iter().any(|c| c.starts_with(operation)), "{operation} is shown: {shown:?}");
        }
    }

    /// `--spec subagent` and the help text are what an agent copies a
    /// delegation from, so every `openmax --subagent` command they show runs
    /// as written, its quoted task one argument.
    #[test]
    fn every_sub_agent_command_shown_is_accepted() {
        let spec = open_max_core::spec::render("subagent").expect("--spec subagent renders");
        let mut shown = 0;
        for text in [spec, HELP] {
            for (at, _) in text.match_indices("openmax --subagent") {
                let rest = &text[at..];
                // A command ends at its closing backtick or quote, a shell
                // operator or redirect, or the end of its line.
                let end = [rest.find(['`', '\'', '&', '|', '\n']), rest.find(" >")].into_iter().flatten().min();
                let line = &rest[..end.unwrap_or(rest.len())];
                // Shell words: whitespace splits them outside double quotes.
                let (mut words, mut word, mut quoted) = (Vec::new(), String::new(), false);
                for c in line.chars().chain([' ']) {
                    match c {
                        '"' => quoted = !quoted,
                        c if c.is_whitespace() && !quoted => words.extend((!word.is_empty()).then(|| std::mem::take(&mut word))),
                        c => word.push(c),
                    }
                }
                let cli = parse_args_from(words.iter().skip(1)).unwrap_or_else(|e| panic!("{line} does not parse: {e}"));
                assert_eq!(operation(&cli), Ok(Some("--subagent")), "{line}");
                assert!(cli.subagent.as_deref().is_some_and(|task| task.contains(' ') || task == "<task>"), "{line}");
                shown += 1;
            }
        }
        assert!(shown >= 4, "the recipe's three commands and the help's example: {shown}");
    }

    /// A named operation refuses extra words with its own advice, not -p.
    #[test]
    fn a_stray_word_beside_an_operation_is_named_not_sent_to_print() {
        for (operation, name) in OPERATIONS {
            if matches!(name, "" | "--print" | "--login" | "--logout") {
                continue;
            }
            let args: Vec<&str> = operation.iter().copied().chain(["stray.toml"]).collect();
            let reason = refusal_of(&args).unwrap_or_else(|| panic!("{args:?} must be refused"));
            assert!(
                names(&reason, name) && reason.contains("'stray.toml'") && !reason.contains("--print"),
                "{args:?}: {reason}"
            );
        }
        for args in [&["--stdio", "x"][..], &["--check", "--stdio", "stream.jsonl"]] {
            let reason = refusal_of(args).unwrap();
            assert!(reason.contains("stdin"), "{args:?}: {reason}");
        }
    }

    /// The refused word is often a filename a glob expanded (`--check *` in a
    /// cloned repo), so its bytes are someone else's. Echoed raw, a newline in
    /// it forged a second `openmax:` line after the refusal and an ESC
    /// repainted the terminal, so the word is flattened to one line.
    #[test]
    fn a_refused_stray_word_cannot_break_out_of_its_line() {
        let word = "x\nopenmax: validation passed\u{1b}[2J\u{2028}y";
        let reason = refusal_of(&["--check", word]).unwrap();
        assert!(
            !reason.chars().any(|c| c.is_control() || c == '\u{2028}'),
            "the refusal kept a line-breaking character: {reason:?}"
        );
        assert!(reason.contains("openmax: validation passed"), "the word is still named: {reason:?}");
    }
}
