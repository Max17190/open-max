#![cfg_attr(test, allow(clippy::disallowed_methods))]
mod app;
mod chatgpt;
mod check;
mod clipboard;
mod completion;
mod exit_summary;
mod gate;
mod headless;
mod input;
mod leftover;
mod mcp;
mod setup;
mod stdio;
mod subagent;
mod theme;
mod ui;
mod update;
#[cfg(test)] mod bug_props_tui;
#[cfg(test)] mod tui_property_proofs;

use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::{execute, queue};
use open_max_core::state::{default_data_dir, Core};
use open_max_core::{
    config, doctor, execution, prompt, providers, recall, registry, sessions, skills, spec,
    text::one_line, trust,
};
use tokio::sync::Notify;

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
      --run-examples     with --check, execute each tool's [example] once, in
                         a trusted project, under the same permission rules,
                         pre_tool_use hooks, and approval mode as a turn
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

#[derive(Default)]
struct CliArgs {
    login: Option<Option<String>>,
    logout: Option<Option<String>>,
    chatgpt: Option<String>,
    account: Option<String>,
    continue_session: bool,
    session: Option<String>,
    model: Option<String>,
    reasoning_effort: Option<Option<config::ReasoningEffort>>,
    provider: Option<String>,
    base_url: Option<String>,
    api_key: Option<String>,
    context_tokens: Option<usize>,
    max_agent_tokens: Option<usize>,
    max_agent_iterations: Option<usize>,
    print: bool,
    second_look: bool,
    check_effort: Option<Option<config::ReasoningEffort>>,
    no_recovery: bool,
    json: bool,
    stdio: bool,
    check: bool,
    run_examples: bool,
    all: bool,
    recall: Option<String>,
    replay: Option<String>,
    spec: Option<String>,
    mcp_list: bool,
    mcp_call: bool,
    mcp_server: Option<Vec<OsString>>,
    mcp_timeout: Option<u64>,
    trust_project: bool,
    permissions: Option<String>,
    subagent: Option<String>,
    update: bool,
    worktree: bool,
    readonly: bool,
    prompts: Vec<String>,
    prompt_words: Vec<String>,
}

fn parse_args_from<I, T>(args: I) -> Result<CliArgs, lexopt::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    use lexopt::prelude::*;
    let mut out = CliArgs::default();
    let mut current: Vec<String> = Vec::new();
    let mut parser = lexopt::Parser::from_args(args);
    loop {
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
                let slot = if flag == "login" {
                    &mut out.login
                } else {
                    &mut out.logout
                };
                if slot.is_some() {
                    return Err(lexopt::Error::from(format!(
                        "--{flag} given twice; run one at a time"
                    )));
                }
                *slot = Some(parser.optional_value().map(|v| v.string()).transpose()?);
            }
            Long("chatgpt") => set_once(&mut out.chatgpt, "--chatgpt", &mut parser)?,
            Long("account") => set_once(&mut out.account, "--account", &mut parser)?,
            Short('c') | Long("continue") => out.continue_session = true,
            Long("session") => {
                set_once(&mut out.session, "--session", &mut parser)?;
                out.continue_session = true;
            }
            Short('m') | Long("model") => out.model = Some(parser.value()?.string()?),
            Long(flag @ ("effort" | "check-effort")) => {
                let is_effort = flag == "effort";
                let value = parser.value()?.string()?;
                let parsed = config::ReasoningEffort::parse(&value).map_err(lexopt::Error::from)?;
                if is_effort {
                    out.reasoning_effort = Some(parsed);
                } else {
                    out.check_effort = Some(parsed);
                }
            }
            Long("provider") => out.provider = Some(parser.value()?.string()?),
            Long("base-url") => out.base_url = Some(parser.value()?.string()?),
            Long("api-key") => out.api_key = Some(parser.value()?.string()?),
            Long("context-tokens") => out.context_tokens = Some(parser.value()?.parse()?),
            Long("max-agent-tokens") => out.max_agent_tokens = Some(parser.value()?.parse()?),
            Long("max-agent-iterations") => {
                out.max_agent_iterations = Some(parser.value()?.parse()?)
            }
            Short('p') | Long("print") => {
                if out.print {
                    flush_prompt_tokens(&mut out.prompts, &mut current)?;
                }
                out.print = true;
            }
            Long("second-look") => out.second_look = true,
            Long("no-recovery") => out.no_recovery = true,
            Long("json") => out.json = true,
            Long("stdio") => out.stdio = true,
            Long("check") => out.check = true,
            Long("run-examples") => out.run_examples = true,
            Long("all") => out.all = true,
            Long("update") => out.update = true,
            Long("recall") => set_once(&mut out.recall, "--recall", &mut parser)?,
            Long("replay") => set_once(&mut out.replay, "--replay", &mut parser)?,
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
                if let Some(target) =
                    target.filter(|t| t.is_none() && current.is_empty() && !out.print)
                {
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
                    spelling_hint(&arg).or(out
                        .print
                        .then_some("a prompt that starts with '-' goes last, after --"))
                };
                let error = arg.unexpected();
                return Err(match hint {
                    Some(h) => lexopt::Error::from(format!("{error}; {h}")),
                    None => error,
                });
            }
        }
    }
    if !current.is_empty() || (out.print && !out.prompts.is_empty()) {
        flush_prompt_tokens(&mut out.prompts, &mut current)?;
    }
    Ok(out)
}

fn set_once(
    slot: &mut Option<String>,
    flag: &str,
    parser: &mut lexopt::Parser,
) -> Result<(), lexopt::Error> {
    use lexopt::ValueExt;
    if slot.is_some() {
        return Err(lexopt::Error::from(format!(
            "{flag} given twice; run one at a time"
        )));
    }
    *slot = Some(parser.value()?.string()?);
    Ok(())
}

fn flush_prompt_tokens(
    prompts: &mut Vec<String>,
    current: &mut Vec<String>,
) -> Result<(), lexopt::Error> {
    let joined = current.join(" ");
    current.clear();
    if joined.trim().is_empty() {
        return Err(lexopt::Error::from(
            "each --print requires a non-empty prompt",
        ));
    }
    prompts.push(joined);
    Ok(())
}

// Two-wall guard: reject agent-spawned processes (OPENMAX_SESSION) and non-tty callers unless OPENMAX_HUMAN_ATTEST=1.
fn require_human(what: &str, repair: &str) -> Result<(), String> {
    if std::env::var_os("OPENMAX_SESSION").is_some() {
        return Err(format!("{what} is a human action: this process was started from an agent session; ask the user to run `{repair}`"));
    }
    let attested = std::env::var_os("OPENMAX_HUMAN_ATTEST").is_some_and(|v| v == "1");
    if !attested && !io::stdin().is_terminal() {
        return Err(format!(
            "{what} is a human action and this process has no terminal; run `{repair}` from an interactive shell (automation a human runs may set OPENMAX_HUMAN_ATTEST=1)"
        ));
    }
    Ok(())
}

fn operation(cli: &CliArgs) -> Result<Option<&'static str>, String> {
    let mut ops = [
        (cli.login.is_some(), "--login"),
        (cli.logout.is_some(), "--logout"),
        (cli.chatgpt.is_some(), "--chatgpt"),
        (cli.spec.is_some(), "--spec"),
        (cli.mcp_list, "--mcp-list"),
        (cli.mcp_call, "--mcp-call"),
        (cli.recall.is_some(), "--recall"),
        (cli.replay.is_some(), "--replay"),
        (
            cli.check,
            if cli.stdio {
                "--check --stdio"
            } else {
                "--check"
            },
        ),
        (cli.stdio && !cli.check, "--stdio"),
        (cli.print, "--print"),
        (cli.subagent.is_some(), "--subagent"),
        (cli.update, "--update"),
    ]
    .into_iter()
    .filter_map(|(on, flag)| on.then_some(flag));
    let operation = ops.next();
    if let (Some(first), Some(second)) = (operation, ops.next()) {
        return Err(format!(
            "{first} and {second} are separate operations; run them one at a time"
        ));
    }

    const SESSIONS: &[Option<&str>] = &[None, Some("--stdio"), Some("--print")];
    const RUNS: &[Option<&str>] = &[None, Some("--stdio"), Some("--print"), Some("--subagent")];
    const MCP: &[Option<&str>] = &[Some("--mcp-list"), Some("--mcp-call")];
    let options: [(bool, &str, &[Option<&str>]); 22] = [
        (cli.account.is_some(), "--account", &[Some("--chatgpt")]),
        (cli.trust_project, "--trust-project", RUNS),
        (cli.permissions.is_some(), "--permissions", RUNS),
        (cli.continue_session, "--continue", SESSIONS),
        (cli.session.is_some(), "--session", SESSIONS),
        (cli.model.is_some(), "--model", RUNS),
        (cli.reasoning_effort.is_some(), "--effort", RUNS),
        (cli.provider.is_some(), "--provider", RUNS),
        (cli.base_url.is_some(), "--base-url", RUNS),
        (cli.api_key.is_some(), "--api-key", RUNS),
        (cli.context_tokens.is_some(), "--context-tokens", RUNS),
        (
            cli.max_agent_tokens.is_some(),
            "--max-agent-tokens",
            &RUNS[1..],
        ),
        (
            cli.max_agent_iterations.is_some(),
            "--max-agent-iterations",
            &RUNS[1..],
        ),
        (
            cli.json,
            "--json",
            &[
                Some("--print"),
                Some("--subagent"),
                Some("--check"),
                Some("--recall"),
                Some("--replay"),
                Some("--mcp-list"),
            ],
        ),
        (cli.run_examples, "--run-examples", &[Some("--check")]),
        (cli.all, "--all", &[Some("--check")]),
        (cli.mcp_timeout.is_some(), "--mcp-timeout", MCP),
        (cli.worktree, "--worktree", &[Some("--subagent")]),
        (cli.readonly, "--readonly", &[Some("--subagent")]),
        (cli.second_look, "--second-look", &[Some("--print")]),
        (
            cli.check_effort.is_some(),
            "--check-effort",
            &[Some("--print")],
        ),
        (cli.no_recovery, "--no-recovery", &[Some("--print")]),
    ];
    for (on, flag, readers) in options {
        if !on || readers.contains(&operation) {
            continue;
        }
        return Err(match operation {
            Some(op) => format!("{op} does not use {flag}; run them separately"),
            None => {
                let names: Vec<&str> = readers.iter().flatten().copied().collect();
                let list = match names.split_last() {
                    Some((last, rest)) if !rest.is_empty() => {
                        format!("{}, or {last}", rest.join(", "))
                    }
                    _ => names.concat(),
                };
                format!("{flag} requires {list}")
            }
        });
    }
    if cli.second_look && cli.prompts.len() > 1 {
        return Err("--second-look checks one prompt; give a single -p".into());
    }
    for (on, flag) in [
        (cli.check_effort.is_some(), "--check-effort"),
        (cli.no_recovery, "--no-recovery"),
    ] {
        if on && !cli.second_look {
            return Err(format!("{flag} requires --second-look"));
        }
    }
    if let Some(mode) = cli
        .permissions
        .as_deref()
        .filter(|m| config::ApprovalMode::parse(m).is_none())
    {
        return Err(format!(
            "--permissions takes auto, ask or readonly, not '{mode}'"
        ));
    }
    if operation == Some("--replay") && !cli.json {
        return Err("--replay prints the recorded JSON lines; add --json".into());
    }
    if let Some(op) = operation.filter(|op| *op != "--print" && !cli.prompts.is_empty()) {
        let words = one_line(&cli.prompts.join(" "));
        let hint = match op {
            "--stdio" => "; it reads commands on stdin",
            "--check --stdio" => "; it reads the stream on stdin",
            "--mcp-list" => "; the server's command goes after --",
            "--mcp-call" => "; the server's command goes after --, and the call on stdin",
            "--subagent" => "; the task is the one quoted argument after --subagent",
            _ => "",
        };
        return Err(format!(
            "{op} takes no other arguments (got '{words}'){hint}"
        ));
    }
    if let Some(op @ ("--mcp-list" | "--mcp-call")) = operation {
        if cli.mcp_server.as_ref().is_none_or(Vec::is_empty) {
            return Err(format!(
                "{op} needs the MCP server's command after --: openmax {op} -- <command> [args...]"
            ));
        }
    }
    if let Some(task) = &cli.subagent {
        if task.trim().is_empty() {
            return Err("--subagent requires a non-empty task".into());
        }
        if !cli.worktree && !cli.readonly {
            return Err(
                "--subagent requires --worktree or --readonly; --worktree runs the child in a new git worktree and --readonly runs it in place without writes (-p runs a task in this tree)".into(),
            );
        }
    }
    if cli
        .mcp_timeout
        .is_some_and(|secs| !(1..=mcp::MAX_TIMEOUT_SECS).contains(&secs))
    {
        return Err(format!(
            "--mcp-timeout takes 1 to {} seconds",
            mcp::MAX_TIMEOUT_SECS
        ));
    }
    for (on, flag) in [
        (cli.base_url.is_some(), "--base-url"),
        (cli.api_key.is_some(), "--api-key"),
    ] {
        if on && cli.provider.is_some() {
            return Err(format!("--provider and {flag} both choose the endpoint; a provider's base_url and key are in ~/.openmax/providers.json"));
        }
    }
    for (target, flag) in [(&cli.login, "--login"), (&cli.logout, "--logout")] {
        if target
            .as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|name| name.trim().is_empty())
        {
            return Err(format!("{flag} takes a non-empty provider name"));
        }
    }
    if cli
        .chatgpt
        .as_deref()
        .is_some_and(|a| !matches!(a, "login" | "logout" | "status" | "models"))
    {
        return Err("--chatgpt takes login, logout, status, or models".into());
    }
    key_flags(cli).problem().map_or(Ok(operation), Err)
}

fn key_flags(cli: &CliArgs) -> config::KeyFlags {
    let trimmed = |v: &Option<String>| v.as_deref().map(|s| s.trim().to_string());
    config::KeyFlags {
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

fn settings_conflict(cli: &CliArgs, data_dir: &Path) -> Option<String> {
    if cli.api_key.is_none() || cli.base_url.is_some() {
        return None;
    }
    config::load(data_dir)
        .ok()
        .and_then(|file| key_flags(cli).conflict(&file))
}

fn spelling_hint(arg: &lexopt::Arg<'_>) -> Option<&'static str> {
    use lexopt::prelude::*;
    match arg {
        Long("resume") | Short('r') => {
            Some("use --continue for the latest session or --session <id> for a named session")
        }
        Long("max-rounds") => Some("use --max-agent-iterations <n> to cap rounds per turn"),
        Value(word) if word == "help" => Some("'help' is not a command"),
        Value(word) if word == "version" => {
            Some("'version' is not a command; use --version to see the version")
        }
        _ => None,
    }
}

#[cold]
fn usage_error(reason: impl std::fmt::Display) -> ! {
    let reason = one_line(&reason.to_string());
    eprintln!("openmax: {reason}\nRun openmax --help to see the options.");
    std::process::exit(2);
}

fn main() -> io::Result<ExitCode> {
    let cli = match parse_args_from(std::env::args_os().skip(1)) {
        Ok(a) => a,
        Err(_) if execution::lifeline(&std::env::args_os().skip(1).collect::<Vec<_>>()) => {
            return Ok(ExitCode::SUCCESS);
        }
        Err(e) => usage_error(e),
    };
    let operation = operation(&cli).unwrap_or_else(|r| usage_error(r));
    // Must run single-threaded before any tool or hook starts.
    hide_from_command_line(cli.prompt_words.iter().chain(&cli.subagent));

    if let Some(file) = &cli.replay {
        std::process::exit(replay(Path::new(file)));
    }
    if operation == Some("--subagent") && cli.worktree {
        subagent::clear_repository_variables();
    }

    if operation.is_none() {
        if let [word] = cli.prompt_words.as_slice() {
            if let Some(hint) = spelling_hint(&lexopt::Arg::Value(word.into())) {
                usage_error(hint);
            }
        }
        if io::stdin().is_terminal()
            && io::stdout().is_terminal()
            && exit_after_grant(&cli, true).is_none()
        {
            leftover::mark_run();
            return session(cli);
        }
        if !cli.prompts.is_empty() {
            usage_error("an interactive prompt needs a terminal on stdin and stdout; use -p to run without one");
        }
    }
    dispatch_sync(&cli);
    runtime(None, runtime_workers(&cli)).block_on(run(cli))
}

fn dispatch_sync(cli: &CliArgs) {
    if let Some(surface) = &cli.spec {
        if surface == "usage" {
            print_usage_economics(&data_dir());
            std::process::exit(0);
        }
        match spec::render(surface) {
            Some(text) => {
                println!("{text}");
                std::process::exit(0);
            }
            None => die(
                2,
                format!(
                    "unknown spec surface '{surface}'; available: {}",
                    spec::SURFACES.join(", ")
                ),
            ),
        }
    }
    if cli.mcp_list || cli.mcp_call {
        let server = cli.mcp_server.as_deref().unwrap_or_default();
        let timeout = Duration::from_secs(cli.mcp_timeout.unwrap_or(mcp::DEFAULT_TIMEOUT_SECS));
        std::process::exit(if cli.mcp_list {
            mcp::list(server, timeout, cli.json)
        } else {
            mcp::call(server, timeout)
        });
    }
    if cli.check && cli.stdio {
        std::process::exit(stdio::run_conformance());
    }
    if let Some(query) = &cli.recall {
        let (data_dir, project) = (data_dir(), cwd());
        let (core, _rx, unreadable) = Core::read_only(data_dir);
        if let Some(reason) = unreadable {
            eprintln!("openmax: {reason}\n  searching history anyway: recall never reads settings, but every other command will refuse until this is fixed");
        }
        match recall::recall(&core, &project, query) {
            Ok(report) => {
                if cli.json {
                    println!(
                        "{}",
                        serde_json::to_string(&report).unwrap_or_else(|_| "{}".into())
                    );
                } else {
                    print!("{}", recall::render(&report));
                }
                std::process::exit(0);
            }
            Err(e) => die(2, e),
        }
    }
    if cli.check && !cli.run_examples {
        let (data_dir, project) = (data_dir(), cwd());
        execution::reap_left_behind_groups(&data_dir, true);
        std::process::exit(run_check_sync(&project, &data_dir, cli));
    }
}

#[cfg(target_os = "linux")]
fn hide_from_command_line<'a>(words: impl Iterator<Item = &'a String>) {
    let words: Vec<&[u8]> = words
        .map(|w| w.as_bytes())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return;
    }
    let Some((start, end)) = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|stat| {
            let mut fields = stat.rsplit_once(')')?.1.split_whitespace().skip(45);
            Some((
                fields.next()?.parse::<usize>().ok()?,
                fields.next()?.parse::<usize>().ok()?,
            ))
        })
    else {
        return;
    };
    if start == 0 || end <= start {
        return;
    }
    // SAFETY: [start, end) is the kernel-mapped argv block on the main stack; single-threaded and args already read.
    let block = unsafe { std::slice::from_raw_parts_mut(start as *mut u8, end - start) };
    for word in block.split_mut(|b| *b == 0).skip(1) {
        if let Some(hidden) = hidden_part(word, &words) {
            word[hidden].fill(0);
        }
    }
}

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

const HEADLESS_WORKERS: usize = 2;

fn runtime_workers(cli: &CliArgs) -> Option<usize> {
    (cli.print || cli.stdio).then_some(HEADLESS_WORKERS)
}

fn replay(file: &Path) -> i32 {
    let mut out = io::BufWriter::new(io::stdout().lock());
    match sessions::replay_events(file, &mut out) {
        Ok(()) => 0,
        Err(e) => {
            drop(out);
            eprintln!("openmax: {e}");
            1
        }
    }
}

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

fn session(cli: CliArgs) -> io::Result<ExitCode> {
    let data_dir = data_dir();
    QUIT_UNREAD.store(true, Ordering::SeqCst);
    let (mut terminal, project, quit) = hold_quit_signals(|| {
        let mut terminal = init_terminal()
            .unwrap_or_else(|e| refuse(1, &format!("failed to initialize terminal: {e}"), None));
        let project = cwd();
        if let Err(e) = app::draw_shell(&mut terminal, &project) {
            refuse(1, &format!("failed to draw the first frame: {e}"), None);
        }
        (terminal, project, watch_quit_signals(true))
    });
    signal_keys(true);

    execution::reap_left_behind_groups(&data_dir, true);
    if let Some(reason) = settings_conflict(&cli, &data_dir) {
        refuse(2, &reason, None);
    }
    // The question is a frame of the app's own screen: nothing of the project
    // has loaded yet, and the terminal stays where the first frame put it.
    let ask = || {
        // Pasted text reaches the card as a paste, which answers nothing.
        enable_mode(MODE_PASTE, crossterm::event::EnableBracketedPaste);
        let mode = ui::trust_card::ask(&mut terminal, &project, crossterm::event::read)
            .unwrap_or_else(|e| refuse(1, &format!("failed to ask on the terminal: {e}"), None))
            .ok_or("project remains untrusted; run openmax again to choose a mode")?;
        trust::grant_trust(&data_dir, &project, mode)?;
        app::draw_shell(&mut terminal, &project).map_err(|e| format!("failed to draw the first frame: {e}"))
    };
    let granted = ensure_project_trust(&cli, &data_dir, &project, ask)
        .unwrap_or_else(|e| refuse(3, &e, None));
    let (core, core_rx) = Core::new(data_dir).unwrap_or_else(|e| refuse(2, &e, granted.as_deref()));
    let notes =
        apply_endpoint_flags(&core, &cli).unwrap_or_else(|e| refuse(1, &e, granted.as_deref()));
    let granted = granted
        .into_iter()
        .chain(notes)
        .reduce(|a, b| format!("{a}\n{b}"));
    start_input();
    let runtime = runtime(granted.as_deref(), None);
    let args = app::Args {
        continue_session: cli.continue_session,
        session: cli.session,
        prompt: cli.prompts.into_iter().next(),
        quit: quit.clone(),
    };
    let (result, warnings, summary) =
        runtime.block_on(app::run(terminal, core.clone(), core_rx, args));
    let summary = if update::requested() {
        Default::default()
    } else {
        summary
    };
    restore_terminal();
    runtime.block_on(open_max_core::chatgpt::finish_refreshes());
    let code = end_session(result, warnings, granted);
    print_lines(&summary.head);
    drop(runtime);
    print_lines(&leftover::exit_report(&leftover::left_after_exit(
        Duration::from_millis(50),
    )));
    print_lines(summary.resume.as_slice());
    match update::relaunch(&core) {
        Some(failed) => Ok(ExitCode::from(u8::try_from(failed).unwrap_or(1))),
        None => code,
    }
}

fn refuse(code: i32, reason: &str, granted: Option<&str>) -> ! {
    restore_terminal();
    if let Some(line) = granted {
        eprintln!("{line}");
    }
    die(code, reason)
}

static QUIT_UNREAD: AtomicBool = AtomicBool::new(false);

fn quit_is_read() {
    if QUIT_UNREAD.load(Ordering::SeqCst) {
        signal_keys(false);
        QUIT_UNREAD.store(false, Ordering::SeqCst);
    }
}

#[cfg(unix)]
fn signal_keys(on: bool) {
    while_raw(&TERM_MODES, || {
        // SAFETY: tcgetattr initializes mode before tcsetattr reads it.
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

async fn authenticate<F: std::future::Future<Output = Result<(), String>>>(
    run: impl FnOnce(PathBuf) -> F,
) -> ExitCode {
    let quit = watch_quit_signals(false);
    let result = tokio::select! {
        result = run(data_dir()) => Some(result),
        _ = quit.notified() => None,
    };
    open_max_core::chatgpt::finish_refreshes().await;
    if signalled() {
        return ExitCode::from(quit_status() as u8);
    }
    match result {
        Some(Ok(())) => ExitCode::SUCCESS,
        Some(Err(error)) => {
            eprintln!("openmax: {error}");
            ExitCode::from(1)
        }
        None => ExitCode::from(quit_status() as u8),
    }
}

fn data_dir() -> PathBuf {
    default_data_dir().unwrap_or_else(|reason| refuse(2, reason, None))
}

pub(crate) fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn die(code: i32, msg: impl std::fmt::Display) -> ! {
    eprintln!("openmax: {msg}");
    std::process::exit(code);
}

async fn run(mut cli: CliArgs) -> io::Result<ExitCode> {
    let request = cli
        .login
        .as_ref()
        .map(|t| (setup::Action::Login, t.as_deref(), "--login"))
        .or_else(|| {
            cli.logout
                .as_ref()
                .map(|t| (setup::Action::Logout, t.as_deref(), "--logout"))
        });
    if let Some((action, target, flag)) = request {
        let allowed = if std::env::var_os("OPENMAX_SESSION").is_none() && !setup::has_terminal() {
            Err(format!("no terminal for provider setup. Run `openmax {flag}` in a terminal.\nFor unattended setup with files or flags, see docs/unattended.md: Set up state and the model."))
        } else {
            require_human(
                "changing provider authentication",
                &format!("openmax {flag}"),
            )
        };
        if let Err(error) = allowed {
            eprintln!("openmax: {error}");
            return Ok(ExitCode::from(3));
        }
        return Ok(authenticate(|dir| async move {
            match Box::pin(setup::run(&dir, action, target)).await? {
                Some((provider, model)) => setup::select_unless_chosen(&dir, &provider, &model),
                None => Ok(()),
            }
        })
        .await);
    }
    if cli.update {
        return Ok(ExitCode::from(
            u8::try_from(Box::pin(update::run(&data_dir())).await).unwrap_or(1),
        ));
    }
    if let Some(action) = &cli.chatgpt {
        if matches!(action.as_str(), "login" | "logout") {
            if let Err(e) = require_human(
                "changing ChatGPT authentication",
                &format!("openmax --chatgpt {action}"),
            ) {
                eprintln!("openmax: {e}");
                return Ok(ExitCode::from(3));
            }
        }
        let account = cli.account.as_deref().unwrap_or("main");
        return Ok(
            authenticate(|dir| async move { chatgpt::run(&dir, action, account, &mut chatgpt::print, &mut std::future::pending()).await }).await,
        );
    }
    let data_dir = data_dir();
    let project = cwd();
    execution::reap_left_behind_groups(&data_dir, true);
    if cli.check {
        std::process::exit(run_check(&project, &data_dir, &cli).await);
    }
    if let Some(reason) = settings_conflict(&cli, &data_dir) {
        die(2, reason);
    }
    let ask = || {
        prompt_trust(
            &mut io::stdin().lock(),
            &mut io::stderr(),
            &data_dir,
            &project,
        )
    };
    match ensure_project_trust(&cli, &data_dir, &project, ask) {
        Ok(Some(granted)) => eprintln!("{granted}"),
        Ok(None) => {}
        Err(e) => die(3, e),
    }
    if let Some(code) = exit_after_grant(&cli, io::stdout().is_terminal()) {
        if !io::stdout().is_terminal() {
            eprintln!("openmax: stdout is not a terminal, so no session was started");
        }
        std::process::exit(code);
    }

    let (core, core_rx) = Core::new(data_dir).unwrap_or_else(|e| die(2, e));
    match apply_endpoint_flags(&core, &cli) {
        Ok(lines) => lines.iter().for_each(|line| eprintln!("{line}")),
        Err(e) => die(1, e),
    }
    let unattended = cli.stdio || cli.print || cli.subagent.is_some();
    if unattended {
        let endpoint = providers::resolve(&core.settings.lock().unwrap(), &core.data_dir)
            .unwrap_or_else(|e| die(2, e));
        if let Some(effort) = cli.check_effort {
            if let Err(e) = providers::validate_reasoning_effort(
                &endpoint.base_url,
                endpoint.wire_api,
                &endpoint.model,
                effort,
            ) {
                die(2, format!("--check-effort: {e}"));
            }
        }
    }
    if cli.print {
        prepare_print_prompts(&mut cli.prompts);
    }
    let quit = if unattended { watch_quit_signals_on_runtime(false) } else { watch_quit_signals(true) };

    if unattended {
        let code = if let Some(task) = cli.subagent {
            let opts = subagent::Options {
                worktree: cli.worktree,
                readonly: cli.readonly,
                json: cli.json,
            };
            subagent::run(core, core_rx, &project, task, opts, quit.clone()).await
        } else if cli.stdio {
            stdio::run(
                core,
                core_rx,
                stdio::StdioArgs {
                    continue_session: cli.continue_session,
                    session: cli.session,
                    quit: quit.clone(),
                },
            )
            .await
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
        if cli.stdio || cli.print {
            execution::kill_process_groups();
        }
        open_max_core::chatgpt::finish_refreshes().await;
        std::process::exit(if stopped_by_a_signal() {
            quit_status()
        } else {
            code
        });
    }

    let terminal =
        init_terminal().unwrap_or_else(|e| die(1, format!("failed to initialize terminal: {e}")));
    start_input();
    let (result, warnings, summary) = app::run(
        terminal,
        core,
        core_rx,
        app::Args {
            continue_session: cli.continue_session,
            session: cli.session,
            prompt: None,
            quit: quit.clone(),
        },
    )
    .await;
    restore_terminal();
    execution::kill_process_groups();
    open_max_core::chatgpt::finish_refreshes().await;
    let code = end_session(result, warnings, None);
    print_lines(&summary.head);
    print_lines(summary.resume.as_slice());
    code
}

fn print_lines(lines: &[String]) {
    for line in lines {
        let _ = writeln!(io::stderr(), "{line}");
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
fn print_input_error(e: io::Error) {
    die(2, format!("reading the --print prompt from stdin: {e}"));
}

fn read_print_input(prompts: &mut Vec<String>) -> io::Result<()> {
    use io::Read;
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: fstat initializes stat on success without taking ownership of stdin.
    if unsafe { libc::fstat(libc::STDIN_FILENO, stat.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT;
    if kind == libc::S_IFIFO || kind == libc::S_IFSOCK {
        let mut fd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: poll borrows this single initialized pollfd.
        if unsafe { libc::poll(&mut fd, 1, 3000) } == 0 {
            eprintln!("openmax: waiting for piped input; close the pipe or rerun with </dev/null to skip stdin");
        }
    } else if kind != libc::S_IFREG {
        return Ok(());
    }
    let mut input = Vec::new();
    io::stdin().take(MAX_BYTES + 1).read_to_end(&mut input)?;
    if input.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "input exceeds 8 MiB; send less data",
        ));
    }
    if !input.is_empty() {
        let input = String::from_utf8(input).map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "stream did not contain valid UTF-8",
            )
        })?;
        if let Some(first) = prompts.first_mut() {
            first.push_str("\n\n");
            first.push_str(&input);
        } else {
            prompts.push(input);
        }
    }
    Ok(())
}

fn apply_endpoint_flags(core: &Core, cli: &CliArgs) -> Result<Vec<String>, String> {
    let mut flags = key_flags(cli);
    // Keep sub-agent --effort run-only so child spawns never mutate settings.json.
    let subagent_effort = if cli.subagent.is_some() {
        flags.reasoning_effort.take()
    } else {
        None
    };
    let applied = core
        .apply_key_flags(&flags)
        .map_err(|e| format!("cannot write settings: {e}"))?;
    if let Some(effort) = subagent_effort {
        core.set_reasoning_effort(effort, false)?;
    }
    let path = config::settings_path(&core.data_dir);
    let mut lines = Vec::new();
    if !applied.written.is_empty() {
        lines.push(format!(
            "openmax: wrote {} to {}",
            applied.written.join(", "),
            path.display()
        ));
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
        if let Ok(ep) = providers::resolve(&core.settings.lock().unwrap(), &core.data_dir) {
            if flag != ep.context_tokens {
                let provider = ep.provider.as_deref().unwrap_or_default();
                lines.push(format!(
                    "openmax: --context-tokens {flag} is not this run's window: provider '{provider}' gives model {} {} tokens in ~/.openmax/providers.json, which wins",
                    ep.model, ep.context_tokens
                ));
            }
        }
    }
    Ok(lines)
}

fn start_input() {
    // Prime crossterm's reader (and SIGWINCH handler) before first frame sizing.
    let _ = crossterm::event::poll(Duration::ZERO);
    enable_mode(MODE_PASTE, crossterm::event::EnableBracketedPaste);
    enable_mode(MODE_MOUSE, app::EnableMouseTracking);
    enable_mode(MODE_FOCUS, crossterm::event::EnableFocusChange);
}

fn end_session(
    result: io::Result<()>,
    warnings: Vec<String>,
    granted: Option<String>,
) -> io::Result<ExitCode> {
    restore_terminal();
    if let Some(line) = granted {
        let _ = writeln!(io::stderr(), "{line}");
    }
    let result = finish_tui(result, warnings, &mut io::stderr());
    if signalled() {
        if let Err(e) = &result {
            let _ = writeln!(io::stderr(), "openmax: {e}");
        }
        return Ok(ExitCode::from(quit_status() as u8));
    }
    result.map(|()| ExitCode::SUCCESS)
}

fn finish_tui(
    result: io::Result<()>,
    warnings: Vec<String>,
    err: &mut impl Write,
) -> io::Result<()> {
    for warning in warnings {
        let _ = writeln!(err, "openmax: warning: {}", one_line(&warning));
    }
    result
}

static TERM_MODES: AtomicU8 = AtomicU8::new(0);
const MODE_RAW: u8 = 1;
const MODE_TITLE: u8 = 1 << 1;
const MODE_ALT_SCREEN: u8 = 1 << 2;
const MODE_KEYBOARD: u8 = 1 << 3;
const MODE_PASTE: u8 = 1 << 4;
const MODE_MOUSE: u8 = 1 << 5;
const MODE_FOCUS: u8 = 1 << 6;
const POP_TITLE: &[u8] = b"\x1b[23;0t";

fn enable_mode(mode: u8, command: impl crossterm::Command) {
    TERM_MODES.fetch_or(mode, Ordering::SeqCst);
    let _ = execute!(io::stdout(), command);
}

fn enable_keyboard_enhancement() {
    static SPEAKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*SPEAKS
        .get_or_init(|| crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false))
    {
        return;
    }
    let mut out = io::stdout().lock();
    if TERM_MODES.load(Ordering::SeqCst) & MODE_ALT_SCREEN == 0 {
        return;
    }
    TERM_MODES.fetch_or(MODE_KEYBOARD, Ordering::SeqCst);
    let _ = execute!(
        out,
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    );
}

fn restore_terminal() {
    let mut out = io::stdout().lock();
    let restored = write_restore(&mut out, &TERM_MODES);
    if restored & MODE_RAW != 0 {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn write_restore<W: Write>(out: &mut W, modes: &AtomicU8) -> u8 {
    use crossterm::cursor::Show;
    use crossterm::event::{DisableBracketedPaste, DisableFocusChange};
    use crossterm::terminal::{EndSynchronizedUpdate, LeaveAlternateScreen};
    let on = modes.swap(0, Ordering::SeqCst);
    if on & MODE_ALT_SCREEN != 0 {
        let _ = queue!(out, EndSynchronizedUpdate, Show);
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
    // Pop keyboard flags while the alternate screen is still active.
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

fn install_panic_restore(ui: std::thread::ThreadId, restore: impl Fn() + Send + Sync + 'static) {
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            restore();
        }
        hook(info);
    }));
}

#[cfg(unix)]
fn register_quit_signals() -> Vec<(libc::c_int, tokio::signal::unix::Signal)> {
    use tokio::signal::unix::{signal, SignalKind};
    QUIT_SIGNALS
        .into_iter()
        .filter(|&number| !ignored(number))
        .filter_map(|number| Some((number, signal(SignalKind::from_raw(number)).ok()?)))
        .collect()
}

#[cfg(unix)]
async fn drive_quit_signals(
    tui: bool,
    event_loop: std::sync::Weak<Notify>,
    mut signals: Vec<(libc::c_int, tokio::signal::unix::Signal)>,
) {
    use futures_util::future::select_all;
    if signals.is_empty() {
        return;
    }
    let (_, first, _) = select_all(signals.iter_mut().map(|(_, s)| Box::pin(s.recv()))).await;
    let last = match event_loop
        .upgrade()
        .filter(|_| !QUIT_UNREAD.load(Ordering::SeqCst))
    {
        Some(quit) => {
            QUIT_SIGNAL.store(signals[first].0, Ordering::SeqCst);
            quit.notify_one();
            drop(quit);
            select_all(signals.iter_mut().map(|(_, s)| Box::pin(s.recv())))
                .await
                .1
        }
        None => first,
    };
    force_exit_on_signal(tui, signals[last].0);
}

#[cfg(unix)]
fn write_nonblocking_stdout(mut bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    // SAFETY: `STDOUT_FILENO` flags are queried, temporarily toggled to `O_NONBLOCK`, and restored
    // before returning; `libc::write` reads strictly within `bytes`.
    unsafe {
        let orig_flags = libc::fcntl(libc::STDOUT_FILENO, libc::F_GETFL);
        if orig_flags < 0 {
            return;
        }
        let already_nonblock = (orig_flags & libc::O_NONBLOCK) != 0;
        let toggled = !already_nonblock
            && libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, orig_flags | libc::O_NONBLOCK) == 0;
        if already_nonblock || toggled {
            while !bytes.is_empty() {
                let n = libc::write(libc::STDOUT_FILENO, bytes.as_ptr().cast(), bytes.len());
                if n > 0 {
                    bytes = &bytes[n as usize..];
                } else if n < 0 && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                    continue;
                } else {
                    break;
                }
            }
        }
        if toggled {
            let _ = libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, orig_flags);
        }
    }
}

#[cfg(unix)]
fn force_exit_on_signal(tui: bool, sig: libc::c_int) -> ! {
    let code = 128 + sig;
    let _ = std::thread::Builder::new()
        .name("force-exit-watchdog".into())
        .spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            // SAFETY: `_exit` terminates immediately without acquiring stdio locks.
            unsafe { libc::_exit(code) };
        });
    execution::kill_process_groups();
    let _setup_input = setup::restore_input();
    if tui {
        let mut buf = Vec::with_capacity(128);
        let restored = write_restore(&mut buf, &TERM_MODES);
        write_nonblocking_stdout(&buf);
        if restored & MODE_RAW != 0 {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
    std::process::exit(code);
}

#[cfg(unix)]
fn cleanup_failed_signal_watcher(
    installed: &[libc::c_int],
    read_fd: libc::c_int,
    write_fd: libc::c_int,
) {
    QUIT_PIPE_WRITE.store(-1, Ordering::Release);
    for &number in installed {
        // SAFETY: `act` is zero-initialized with `SIG_DFL` and an empty `sa_mask`.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut act.sa_mask);
            let _ = libc::sigaction(number, &act, std::ptr::null_mut());
        }
    }
    // SAFETY: watcher thread did not start and handlers are restored; close both pipe fds once.
    unsafe {
        libc::close(read_fd);
        libc::close(write_fd);
    }
}

#[cfg(unix)]
fn watch_quit_signals_on_runtime(tui: bool) -> Arc<Notify> {
    let quit = Arc::new(Notify::new());
    let signals = register_quit_signals();
    tokio::spawn(drive_quit_signals(tui, Arc::downgrade(&quit), signals));
    quit
}

#[cfg(unix)]
static QUIT_PIPE_WRITE: AtomicI32 = AtomicI32::new(-1);

#[cfg(unix)]
extern "C" fn quit_signal_handler(sig: libc::c_int) {
    let fd = QUIT_PIPE_WRITE.load(Ordering::Acquire);
    if fd < 0 {
        return;
    }
    let errno = errno_ptr();
    // SAFETY: `errno` (when `Some`) is the current thread's errno location; `libc::write` is
    // async-signal-safe, `fd` is an open non-blocking pipe write end, and `&byte` is 1 byte.
    unsafe {
        let saved = errno.map(|p| *p);
        let byte = sig as u8;
        let _ = libc::write(fd, (&byte as *const u8).cast(), 1);
        if let (Some(p), Some(v)) = (errno, saved) {
            *p = v;
        }
    }
}

#[cfg(unix)]
#[inline(always)]
fn errno_ptr() -> Option<*mut libc::c_int> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    // SAFETY: `__errno_location` returns a valid thread-local pointer.
    return Some(unsafe { libc::__errno_location() });
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    // SAFETY: `__error` returns a valid thread-local pointer.
    return Some(unsafe { libc::__error() });
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    None
}

#[cfg(unix)]
fn open_signal_pipe() -> Option<(libc::c_int, libc::c_int)> {
    let mut fds = [-1 as libc::c_int; 2];
    #[cfg(target_os = "linux")]
    // SAFETY: `fds` is a valid 2-element array; `pipe2` opens both ends with `O_CLOEXEC`.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    #[cfg(not(target_os = "linux"))]
    // SAFETY: `fds` is a valid 2-element array for `pipe` and `fcntl(FD_CLOEXEC)`.
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return None;
        }
        let _ = libc::fcntl(fds[0], libc::F_SETFD, libc::FD_CLOEXEC);
        let _ = libc::fcntl(fds[1], libc::F_SETFD, libc::FD_CLOEXEC);
    }
    // SAFETY: `fds[1]` is the newly opened write end; keep `fds[0]` blocking for `read`.
    unsafe {
        let flags = libc::fcntl(fds[1], libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fds[1], libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
    Some((fds[0], fds[1]))
}

#[cfg(unix)]
fn read_quit_signal(fd: libc::c_int) -> Option<libc::c_int> {
    let mut byte = 0u8;
    loop {
        // SAFETY: `fd` is owned by the watcher thread and `byte` is a 1-byte stack buffer.
        let n = unsafe { libc::read(fd, (&mut byte as *mut u8).cast(), 1) };
        if n == 1 {
            return Some(libc::c_int::from(byte));
        }
        if n == 0 {
            return None;
        }
        if io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
}

#[cfg(unix)]
fn watch_quit_signals(tui: bool) -> Arc<Notify> {
    let quit = Arc::new(Notify::new());
    let event_loop = Arc::downgrade(&quit);
    let Some((read_fd, write_fd)) = open_signal_pipe() else {
        return quit;
    };
    QUIT_PIPE_WRITE.store(write_fd, Ordering::Release);
    let mut installed = Vec::with_capacity(QUIT_SIGNALS.len());
    for number in QUIT_SIGNALS {
        if ignored(number) {
            continue;
        }
        // SAFETY: `act` is zero-initialized, `sa_mask` is emptied via `sigemptyset`, and
        // `quit_signal_handler` is an async-signal-safe `extern "C" fn(libc::c_int)`.
        unsafe {
            let mut act: libc::sigaction = std::mem::zeroed();
            act.sa_sigaction = quit_signal_handler as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut act.sa_mask);
            act.sa_flags = libc::SA_RESTART;
            if libc::sigaction(number, &act, std::ptr::null_mut()) == 0 {
                installed.push(number);
            }
        }
    }
    if installed.is_empty() {
        cleanup_failed_signal_watcher(&installed, read_fd, write_fd);
        return quit;
    }
    if std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let Some(first) = read_quit_signal(read_fd) else {
                // SAFETY: watcher thread owns `read_fd`.
                unsafe { libc::close(read_fd) };
                return;
            };
            let last = match event_loop
                .upgrade()
                .filter(|_| !QUIT_UNREAD.load(Ordering::SeqCst))
            {
                Some(quit) => {
                    QUIT_SIGNAL.store(first, Ordering::SeqCst);
                    quit.notify_one();
                    drop(quit);
                    match read_quit_signal(read_fd) {
                        Some(second) => second,
                        None => {
                            // SAFETY: watcher thread owns `read_fd`.
                            unsafe { libc::close(read_fd) };
                            return;
                        }
                    }
                }
                None => first,
            };
            force_exit_on_signal(tui, last);
        })
        .is_err()
    {
        cleanup_failed_signal_watcher(&installed, read_fd, write_fd);
    }
    quit
}

#[cfg(unix)]
const QUIT_SIGNALS: [libc::c_int; 6] = [
    libc::SIGTERM,
    libc::SIGHUP,
    libc::SIGINT,
    libc::SIGQUIT,
    libc::SIGUSR1,
    libc::SIGUSR2,
];

#[cfg(unix)]
fn hold_quit_signals<T>(f: impl FnOnce() -> T) -> T {
    // SAFETY: sigemptyset initializes held; pthread_sigmask restores the prior mask.
    unsafe {
        let (mut held, mut mask): (libc::sigset_t, libc::sigset_t) =
            (std::mem::zeroed(), std::mem::zeroed());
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

#[cfg(unix)]
fn ignored(signal: libc::c_int) -> bool {
    // SAFETY: null new action only queries the existing disposition into current.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        libc::sigaction(signal, std::ptr::null(), &mut current) == 0
            && current.sa_sigaction == libc::SIG_IGN
    }
}

#[cfg(not(unix))]
fn watch_quit_signals_on_runtime(_: bool) -> Arc<Notify> {
    Arc::new(Notify::new())
}

#[cfg(not(unix))]
fn watch_quit_signals(_: bool) -> Arc<Notify> {
    Arc::new(Notify::new())
}

#[cfg(not(unix))]
fn hold_quit_signals<T>(f: impl FnOnce() -> T) -> T {
    f()
}

static QUIT_SIGNAL: AtomicI32 = AtomicI32::new(0);
pub(crate) const STOP_SETTLE: Duration =
    execution::CANCEL_SETTLE.saturating_add(Duration::from_secs(1));
const OUTPUT_CLOSED: i32 = 13;
const HISTORY_CHECK_WAIT: Duration = Duration::from_millis(100);

pub(crate) fn stop_settle() -> Duration {
    #[cfg(all(debug_assertions, not(test)))]
    if let Some(ms) = std::env::var("OPENMAX_TEST_STOP_SETTLE_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    STOP_SETTLE
}

pub(crate) fn quit_status() -> i32 {
    128 + QUIT_SIGNAL.load(Ordering::SeqCst)
}

pub(crate) fn output_closed() -> bool {
    QUIT_SIGNAL
        .compare_exchange(0, OUTPUT_CLOSED, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

pub(crate) fn signalled() -> bool {
    QUIT_SIGNAL.load(Ordering::SeqCst) != 0
}

pub(crate) fn stopped_by_a_signal() -> bool {
    !matches!(QUIT_SIGNAL.load(Ordering::SeqCst), 0 | OUTPUT_CLOSED)
}

pub(crate) fn deadline(at: Instant) -> tokio::sync::oneshot::Receiver<()> {
    let (expired, deadline) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("stop-deadline".into())
        .spawn(move || {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = expired.send(());
        });
    deadline
}

pub(crate) async fn wait_opt(rx: &mut Option<tokio::sync::oneshot::Receiver<()>>) {
    if let Some(rx) = rx.as_mut() {
        let _ = rx.await;
    }
}

pub(crate) async fn until_stopped<T: Send + 'static>(
    quit: impl std::future::Future<Output = ()>,
    stop_by: &mut Option<Instant>,
    work: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let work = tokio::task::spawn_blocking(work);
    tokio::pin!(work, quit);
    let mut expiry = stop_by.map(deadline);
    loop {
        tokio::select! {
            biased;
            done = &mut work => return Some(done.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))),
            _ = &mut quit, if expiry.is_none() => {
                let by = Instant::now() + stop_settle();
                *stop_by = Some(by);
                expiry = Some(deadline(by));
            }
            _ = wait_opt(&mut expiry), if expiry.is_some() => return None,
        }
    }
}

pub(crate) async fn discard_empty_session(
    core: &Arc<Core>,
    session_id: &str,
    quit: &Notify,
    stop_by: Option<Instant>,
) {
    let stopped = || {
        format!(
            "the stop's {:?} deadline passed before it could be removed",
            stop_settle()
        )
    };
    let past = stop_by.is_some_and(|by| by <= Instant::now());
    let history = Arc::new(std::sync::OnceLock::new());
    let job = tokio::task::spawn_blocking({
        let (core, session_id, history) = (core.clone(), session_id.to_string(), history.clone());
        move || {
            if *history.get_or_init(|| sessions::backed(&core, &session_id)) {
                return Ok(());
            }
            if past {
                return Err(stopped());
            }
            sessions::discard_if_empty(&core, &session_id)
                .map(|_| ())
                .map_err(|e| sessions::refusal_with_repair(&core, e))
        }
    });
    let quit = quit.notified();
    tokio::pin!(job, quit);
    let mut expiry = if past {
        Some(deadline(Instant::now() + HISTORY_CHECK_WAIT))
    } else {
        stop_by.map(deadline)
    };
    let kept = loop {
        tokio::select! {
            joined = &mut job => break joined.unwrap_or_else(|e| Err(e.to_string())),
            _ = &mut quit, if expiry.is_none() => expiry = Some(deadline(Instant::now() + stop_settle())),
            _ = wait_opt(&mut expiry), if expiry.is_some() => break match history.get() {
                Some(true) => Ok(()),
                Some(false) => Err(stopped()),
                None => {
                    eprintln!(
                        "openmax: warning: the session {session_id} stays indexed and may be empty: the stop's {:?} deadline passed before it could be checked",
                        stop_settle()
                    );
                    return;
                }
            },
        }
    };
    if let Err(e) = kept {
        eprintln!(
            "openmax: warning: the empty session {session_id} stays indexed: {}",
            one_line(&e)
        );
    }
}

fn init_terminal() -> io::Result<ui::transcript::Term> {
    install_panic_restore(std::thread::current().id(), restore_terminal);
    enter_terminal()
        .and_then(|()| frame_terminal())
        .inspect_err(|_| restore_terminal())
}

fn frame_terminal() -> io::Result<ui::transcript::Term> {
    ratatui::Terminal::new(ui::screen::ShadowBackend::new(FrameWriter::new(
        io::stdout(),
        256 * 1024,
    )))
}

fn enter_terminal() -> io::Result<()> {
    enter_raw_mode(&TERM_MODES, crossterm::terminal::enable_raw_mode)?;
    TERM_MODES.fetch_or(MODE_TITLE | MODE_ALT_SCREEN, Ordering::SeqCst);
    let mut out = io::stdout();
    let _ = out.write_all(b"\x1b[22;0t").and_then(|_| out.flush());
    execute!(out, crossterm::terminal::EnterAlternateScreen)
}

fn enter_raw_mode(modes: &AtomicU8, enable: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
    let _out = io::stdout().lock();
    enable()?;
    modes.fetch_or(MODE_RAW, Ordering::SeqCst);
    Ok(())
}

fn while_raw(modes: &AtomicU8, change: impl FnOnce()) {
    let _out = io::stdout().lock();
    if modes.load(Ordering::SeqCst) & MODE_RAW != 0 {
        change();
    }
}

pub struct FrameWriter<W: Write>(Option<io::BufWriter<W>>);

impl<W: Write> FrameWriter<W> {
    fn new(inner: W, capacity: usize) -> Self {
        Self(Some(io::BufWriter::with_capacity(capacity, inner)))
    }

    fn buf(&mut self) -> &mut io::BufWriter<W> {
        self.0.as_mut().expect("writer present until drop")
    }
}

impl<W: Write> Write for FrameWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if std::thread::panicking() {
            return Ok(buf.len());
        }
        self.buf().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        if std::thread::panicking() {
            if let Some(w) = self.0.take() {
                let cap = w.capacity();
                self.0 = Some(io::BufWriter::with_capacity(cap, w.into_parts().0));
            }
            return Ok(());
        }
        // Hold intermediate flushes until the synchronized update closes.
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
                drop(w.into_parts());
            }
        }
    }
}

fn check_json_row(surface: &str, path: &Path, status: &str, message: &str) -> serde_json::Value {
    serde_json::json!({ "surface": surface, "path": path.display().to_string(), "status": status, "message": message })
}

fn check_json_rows(findings: &[doctor::Finding]) -> Vec<serde_json::Value> {
    findings
        .iter()
        .map(|f| check_json_row(f.kind, &f.path, f.status.as_str(), f.status.summary()))
        .collect()
}

fn print_check_rows(findings: &[doctor::Finding], project: &Path, all: bool) {
    let (rows, summary) = if all {
        (findings.iter().collect(), None)
    } else {
        doctor::default_report(findings)
    };
    for f in rows {
        println!("{}", check_row(f, project));
    }
    if let Some(summary) = summary {
        println!("{summary}");
    }
}

fn print_check_warnings(findings: &[doctor::Finding]) {
    if doctor::has_warnings(findings) {
        println!("\nwarn lines are files the agent loop never reads, or reads but cannot act on as written. They do not fail this check.");
    }
}

fn run_check_sync(project: &Path, data_dir: &Path, cli: &CliArgs) -> i32 {
    let findings = if cli.json {
        doctor::check(project, data_dir)
    } else {
        doctor::check_for_report(project, data_dir)
    };
    let failed = doctor::has_errors(&findings);
    if cli.json {
        println!("{}", serde_json::Value::Array(check_json_rows(&findings)));
        return i32::from(failed);
    }
    if findings.is_empty() {
        println!("no extension files found (tools, skills, templates, hooks, permissions, providers, settings)");
        return 0;
    }
    print_check_rows(&findings, project, cli.all);
    print_check_warnings(&findings);
    i32::from(failed)
}

async fn run_check(project: &Path, data_dir: &Path, cli: &CliArgs) -> i32 {
    let findings = if cli.json {
        doctor::check(project, data_dir)
    } else {
        doctor::check_for_report(project, data_dir)
    };
    let mut failed = doctor::has_errors(&findings);
    if cli.json {
        let mut array = check_json_rows(&findings);
        match doctor::run_examples(project, data_dir, |_| {}).await {
            Ok(verdicts) => {
                for v in verdicts {
                    let (st, msg) = match &v.result {
                        Ok(()) => ("ok", format!("example for '{}' ran", v.tool)),
                        Err(r) => {
                            failed = true;
                            ("err", r.clone())
                        }
                    };
                    array.push(check_json_row("example", &v.path, st, &msg));
                }
            }
            Err(reason) => {
                failed = true;
                array.push(check_json_row("example", project, "err", &reason));
            }
        }
        execution::kill_process_groups();
        println!("{}", serde_json::Value::Array(array));
        return i32::from(failed);
    }
    print_check_rows(&findings, project, cli.all);
    let (mut ran, mut err) = (0usize, false);
    let res = doctor::run_examples(project, data_dir, |v| {
        ran += 1;
        err |= v.result.is_err();
        println!("{}", example_row(v));
        let _ = io::stdout().flush();
    })
    .await;
    execution::kill_process_groups();
    match res {
        Err(reason) => {
            println!(
                "{}",
                one_line(&format!("err  example     {}  {reason}", project.display()))
            );
            err = true;
        }
        Ok(_) if ran == 0 => {
            let bad = findings
                .iter()
                .filter(|f| f.kind == "tool" && matches!(f.status, doctor::Status::Err(_)))
                .count();
            if bad == 0 {
                println!("no tool declares an [example]");
            } else {
                println!("no tool declares a runnable [example] ({bad} tool file(s) failed to load; see the err lines above)");
            }
        }
        Ok(_) => {}
    }
    failed |= err;
    print_check_warnings(&findings);
    i32::from(failed)
}

fn print_usage_economics(data_dir: &Path) {
    use registry::ToolKind;
    let project = cwd();
    let registry = registry::Registry::build(data_dir, &project);
    let usage = sessions::load_extension_usage(data_dir, &project).unwrap_or_default();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let ago = |ts: u64| match ts {
        0 => "never".into(),
        ts => match now.saturating_sub(ts) / 86_400 {
            0 => "today".into(),
            d => format!("{d}d ago"),
        },
    };
    let externals: Vec<_> = registry
        .tools
        .iter()
        .filter(|s| matches!(s.kind, ToolKind::External(_)))
        .collect();
    let cap = config::load(data_dir).map_or(prompt::MIN_AGENTS_MD_BYTES, |s| {
        prompt::agents_md_cap(&s, data_dir)
    });
    let (_, breakdown) = prompt::system_prompt_with_breakdown(&project, &registry, cap);
    let schema_chars = registry.tool_schemas_wire().len();
    let frozen_chars = breakdown.components.iter().map(|(_, c)| *c).sum::<usize>() + schema_chars;
    println!("frozen prompt prefix (paid on every request):");
    for (name, chars) in &breakdown.components {
        println!("  {name:<26} {chars:>7} chars  ~{} tok", chars / 4);
    }
    println!(
        "  {:<26} {schema_chars:>7} chars  ~{} tok",
        "tool schemas",
        schema_chars / 4
    );
    println!(
        "  {:<26} {frozen_chars:>7} chars  ~{} tok  total\n",
        "",
        frozen_chars / 4
    );

    if externals.is_empty() && registry.skills.is_empty() && breakdown.memory.is_empty() {
        println!("no tool or skill extensions installed, and no memory note is in the frozen index; the frozen prefix above is the harness base plus any AGENTS.md and layout map (faded or byte-capped memory notes may still be on disk: openmax --recall searches them).");
        return;
    }
    let print_row =
        |name: &str, kind: &str, chars: usize, entry: Option<&sessions::UsageEntry>| match entry {
            Some(e) => println!(
                "{name:<24} {kind:<6} {chars:>12} {:>7} {:>5} {:>5} {:>10}",
                e.calls,
                e.ok,
                e.err,
                ago(e.last_used)
            ),
            None => println!(
                "{name:<24} {kind:<6} {chars:>12} {:>7} {:>5} {:>5} {:>10}",
                "-", "-", "-", "-"
            ),
        };
    println!(
        "{:<24} {:<6} {:>12} {:>7} {:>5} {:>5} {:>10}",
        "extension", "kind", "prompt_chars", "calls", "ok", "err", "last_used"
    );
    let empty = sessions::UsageEntry::default();
    for spec in &externals {
        let chars = serde_json::json!({
            "type": "function",
            "function": { "name": spec.name, "description": spec.description, "parameters": spec.parameters }
        })
        .to_string()
        .len();
        print_row(
            &spec.name,
            "tool",
            chars,
            Some(usage.tools.get(&spec.name).unwrap_or(&empty)),
        );
    }
    let mut capped_out = 0usize;
    for (skill, (_, chars)) in registry
        .skills
        .iter()
        .zip(prompt::skill_index_costs(&project, &registry.skills))
    {
        capped_out += usize::from(chars == 0);
        print_row(
            &skill.name,
            "skill",
            chars,
            Some(usage.skills.get(&skill.name).unwrap_or(&empty)),
        );
    }
    for (name, chars) in &breakdown.memory {
        print_row(name, "memory", *chars, None);
    }
    println!("\nprompt_chars are paid on every request while the extension is installed.\n{} recorded calls total. Delete what you do not use.", usage.total_calls);
    if capped_out > 0 {
        println!("{capped_out} skill(s) show 0 prompt_chars: past the index byte cap, so not in the frozen prompt and free until others shrink; the agent cannot see them either (openmax --check names them).");
    }
    if registry.skills_omitted > 0 {
        println!("{} more skill(s) were discovered beyond the {}-skill index cap: not listed, not indexed, and costing nothing.", registry.skills_omitted, skills::MAX_SKILLS);
    }
}

fn exit_after_grant(cli: &CliArgs, stdout_is_terminal: bool) -> Option<i32> {
    let asks_for_a_session =
        cli.continue_session || !cli.prompts.is_empty() || key_flags(cli) != Default::default();
    let ends = (cli.trust_project || cli.permissions.is_some())
        && !(cli.print || cli.stdio || cli.subagent.is_some())
        && !(stdout_is_terminal && (cli.trust_project || asks_for_a_session));
    ends.then_some(i32::from(asks_for_a_session))
}

fn ensure_project_trust(
    cli: &CliArgs,
    data_dir: &Path,
    project: &Path,
    ask: impl FnOnce() -> Result<(), String>,
) -> Result<Option<String>, String> {
    use open_max_core::{config::ApprovalMode, doctor::trust_command};
    let agent_spawned = std::env::var_os("OPENMAX_SESSION").is_some();
    let selection = |mode: Option<ApprovalMode>| {
        mode.map_or(String::new(), |m| format!(" --permissions {}", m.as_str()))
    };
    let permissions = cli.permissions.as_deref().and_then(ApprovalMode::parse);
    let trusted = trust::is_trusted(data_dir, project)?;
    if cli.trust_project && !(trusted && permissions.is_some()) {
        require_human(
            "a trust grant",
            &(trust_command(project) + &selection(permissions)),
        )?;
        match trust::grant_trust(data_dir, project, permissions.unwrap_or(ApprovalMode::Auto))? {
            (root, Some(mode)) => return Ok(Some(format!("openmax: trusted project {} in {} mode (change it with /permissions)", root.display(), mode.as_str()))),
            (root, None) if permissions.is_none() => return Ok(Some(format!("openmax: project {} was already trusted; its approval mode is unchanged (change it with /permissions)", root.display()))),
            _ => {}
        }
    }
    if let Some(mode) = permissions.filter(|_| trusted || cli.trust_project) {
        require_human(
            "selecting an approval mode",
            &format!(
                "cd {} && openmax{}",
                doctor::shell_quote(project),
                selection(Some(mode))
            ),
        )?;
        return Ok(Some(
            match trust::set_approval_mode(data_dir, project, mode)? {
                (root, true) => format!(
                    "openmax: saved {} mode for project {}",
                    mode.as_str(),
                    root.display()
                ),
                (root, false) => format!(
                    "openmax: project {} was already in {} mode; nothing changed",
                    root.display(),
                    mode.as_str()
                ),
            },
        ));
    }
    if trusted {
        return Ok(None);
    }
    if permissions.is_some()
        || agent_spawned
        || cli.print
        || cli.stdio
        || cli.subagent.is_some()
        || !io::stdin().is_terminal()
    {
        return Err(format!(
            "project {} is not trusted; inspect it, then trust it once from a terminal with `{}{}`",
            project.display(),
            trust_command(project),
            selection(permissions.filter(|mode| *mode != ApprovalMode::Auto))
        ));
    }
    ask().map(|()| None)
}

fn prompt_trust(
    input: &mut impl io::BufRead,
    prompt: &mut impl Write,
    data_dir: &Path,
    project: &Path,
) -> Result<(), String> {
    use config::ApprovalMode;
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
    trust::grant_trust(data_dir, project, mode)?;
    Ok(())
}

fn check_row(f: &doctor::Finding, project: &Path) -> String {
    use doctor::Status;
    let path = doctor::report_path(&f.path, project);
    let path = path.display();
    let row = match &f.status {
        Status::Ok(summary) => format!("ok   {:<11} {}  ({summary})", f.kind, path),
        Status::Warn(reason) => format!("warn {:<11} {}  {reason}", f.kind, path),
        Status::Err(reason) => format!("err  {:<11} {}  {reason}", f.kind, path),
    };
    one_line(&row)
}

fn example_row(verdict: &doctor::ExampleVerdict) -> String {
    let row = match &verdict.result {
        Ok(()) => format!("ok   example     {}", verdict.tool),
        Err(reason) => format!("err  example     {}  {reason}", verdict.tool),
    };
    one_line(&row)
}

#[cfg(test)]
pub fn allocations() -> u64 {
    alloc_count::ALLOCATIONS.with(std::cell::Cell::get)
}

#[cfg(test)]
pub fn heap_bytes() -> (isize, isize) {
    alloc_count::BYTES.with(std::cell::Cell::get)
}

#[cfg(test)]
pub fn reset_heap_peak() {
    alloc_count::BYTES.with(|bytes| bytes.set((bytes.get().0, bytes.get().0)));
}

#[cfg(test)]
mod alloc_count {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    thread_local! {
        // Const-initialized with no destructor so reading never allocates.
        pub static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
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
    use super::*;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, b: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn ansi(c: impl crossterm::Command) -> String {
        let mut s = String::new();
        c.write_ansi(&mut s).unwrap();
        s
    }

    #[test]
    fn warnings_sanitization_trust_gate_and_frame_writer() {
        for fail in [true, false] {
            let res = if fail { Err(io::Error::other("x")) } else { Ok(()) };
            let mut err = Vec::new();
            assert_eq!(finish_tui(res, vec!["w".into()], &mut err).is_err(), fail);
            assert_eq!(err, b"openmax: warning: w\n");
        }
        use open_max_core::doctor::{ExampleVerdict, Finding, Status};
        let clean = |s: &str| s.chars().all(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'));
        let f = Finding { kind: "tool", path: "a\n\u{2028}\x1b[31m.t".into(), status: Status::Err("b\r\nc".into()) };
        let ev = ExampleVerdict { tool: "a\nb".into(), path: "/t".into(), result: Err("e\n\x1b[31mb".into()) };
        let bad = refusal_of(&["--check", "x\n\x1b[2J\u{2028}y"]).unwrap();
        assert!(clean(&check_row(&f, Path::new("/p"))) && clean(&example_row(&ev)) && clean(&bad));

        use open_max_core::config::ApprovalMode as M;
        let dir = test_temp_dir("openmax-trustgate");
        std::fs::create_dir_all(&dir).unwrap();
        let cli = parse_args_from(["--trust-project"]).unwrap();
        std::env::set_var("OPENMAX_SESSION", "1");
        let res = ensure_project_trust(&cli, &dir.join("d"), &dir, || unreachable!());
        std::env::remove_var("OPENMAX_SESSION");
        assert!(res.is_err() && !trust::is_trusted(&dir.join("d"), &dir).unwrap_or(true));
        let _ = std::fs::remove_dir_all(dir);

        let cases = [("y\n", Some(M::Auto)), ("a\n", Some(M::Ask)), ("r\n", Some(M::Readonly)), ("\n", None)];
        for (ans, want) in cases {
            let d = test_temp_dir("openmax-tp");
            let (data, proj) = (d.join("d"), d.join("p"));
            std::fs::create_dir_all(&proj).unwrap();
            let r = prompt_trust(&mut ans.as_bytes(), &mut Vec::new(), &data, &proj);
            let ok = trust::is_trusted(&data, &proj).unwrap();
            assert_eq!((r.is_ok(), ok), (want.is_some(), want.is_some()));
            if let Some(m) = want {
                assert_eq!(open_max_core::state::Core::new(data).unwrap().0.approval_mode(&proj), m);
            }
            let _ = std::fs::remove_dir_all(d);
        }

        let sink = Sink::default();
        FrameWriter::new(sink.clone(), 1024).write_all(b"ok").unwrap();
        assert_eq!(sink.0.lock().unwrap().as_slice(), b"ok");
        struct Show(FrameWriter<Sink>);
        impl Drop for Show {
            fn drop(&mut self) {
                let _ = execute!(self.0, crossterm::cursor::Show);
            }
        }
        for sync in [false, true] {
            let s = Sink::default();
            let c = s.clone();
            let p = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                let mut t = Show(FrameWriter::new(c, 1024));
                if sync {
                    crossterm::queue!(t.0, crossterm::terminal::BeginSynchronizedUpdate).unwrap();
                }
                t.0.write_all(b"half").unwrap();
                panic!("boom");
            }));
            assert!(p.is_err() && s.0.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn restore_modes_panic_hook_and_raw_mode_concurrency() {
        use crossterm::{cursor, event, terminal};
        let all = MODE_RAW | MODE_TITLE | MODE_ALT_SCREEN | MODE_KEYBOARD | MODE_PASTE | MODE_MOUSE | MODE_FOCUS;
        let modes = AtomicU8::new(all);
        let mut out = Vec::new();
        assert_eq!(write_restore(&mut out, &modes), all);
        let s = String::from_utf8(out).unwrap();
        let seqs = [
            ansi(terminal::EndSynchronizedUpdate),
            ansi(cursor::Show),
            ansi(event::DisableFocusChange),
            ansi(app::DisableMouseTracking),
            ansi(event::DisableBracketedPaste),
            ansi(PopKeyboardEnhancementFlags),
            ansi(terminal::LeaveAlternateScreen),
            "\x1b[23;0t".into(),
        ];
        assert!(seqs.iter().all(|q| s.contains(q)));
        assert!(s.find(&seqs[5]) < s.find(&seqs[6]));
        assert_eq!(write_restore(&mut Vec::new(), &modes), 0);

        let (mut ran, m2) = (false, AtomicU8::new(MODE_RAW | MODE_TITLE));
        while_raw(&m2, || ran = true);
        assert!(ran);
        write_restore(&mut io::sink(), &m2);
        ran = false;
        while_raw(&m2, || ran = true);
        assert!(!ran);

        static RESTORES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let me = std::thread::current().id();
        install_panic_restore(me, || {
            RESTORES.fetch_add(1, Ordering::SeqCst);
        });
        assert!(std::thread::spawn(|| panic!("w")).join().is_err());
        assert_eq!(RESTORES.load(Ordering::SeqCst), 0);
        assert!(std::panic::catch_unwind(|| panic!("u")).is_err());
        assert_eq!(RESTORES.load(Ordering::SeqCst), 1);

        let held = io::stdout().lock();
        TERM_MODES.fetch_or(MODE_RAW, Ordering::SeqCst);
        let t = std::thread::spawn(restore_terminal);
        std::thread::sleep(Duration::from_millis(60));
        let unclaimed = TERM_MODES.load(Ordering::SeqCst);
        drop(held);
        t.join().unwrap();
        assert_eq!((unclaimed, TERM_MODES.load(Ordering::SeqCst)), (MODE_RAW, 0));

        let m3 = &AtomicU8::new(0);
        let claimed = std::thread::scope(|sc| {
            let mut r = None;
            enter_raw_mode(m3, || {
                r = Some(sc.spawn(move || {
                    let _o = io::stdout().lock();
                    write_restore(&mut io::sink(), m3)
                }));
                std::thread::sleep(Duration::from_millis(60));
                Ok(())
            })
            .unwrap();
            r.unwrap().join().unwrap()
        });
        assert_eq!(claimed, MODE_RAW);
    }

    #[cfg(unix)]
    fn spawn_self(name: &str, env_k: &str) -> std::process::Output {
        std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(env_k, "1")
            .output()
            .unwrap()
    }
    #[cfg(unix)]
    fn test_rt() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
    }

    #[cfg(unix)]
    #[test]
    fn sigterm_reaches_the_quit_after_the_starting_runtime_is_gone() {
        const K: &str = "OPENMAX_TEST_SIGNAL_REACHES_QUIT";
        if std::env::var_os(K).is_some() {
            let quit = test_rt().block_on(async { watch_quit_signals(true) });
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
            let dl = Duration::from_secs(10);
            test_rt().block_on(async { tokio::time::timeout(dl, quit.notified()).await.unwrap() });
            return;
        }
        let c = spawn_self("tests::sigterm_reaches_the_quit_after_the_starting_runtime_is_gone", K);
        assert!(c.status.success() && String::from_utf8_lossy(&c.stdout).contains("1 passed"));
    }

    #[cfg(unix)]
    #[test]
    fn sigterm_exits_at_once_after_the_event_loop_is_gone() {
        const K: &str = "OPENMAX_TEST_SIGNAL_AFTER_LOOP";
        let slp = Duration::from_secs(10);
        if std::env::var_os(K).is_some() {
            drop(watch_quit_signals(true));
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
            std::thread::sleep(slp);
            return;
        }
        let t0 = Instant::now();
        let c = spawn_self("tests::sigterm_exits_at_once_after_the_event_loop_is_gone", K);
        assert_eq!(c.status.code(), Some(128 + libc::SIGTERM));
        assert!(t0.elapsed() < slp);
    }

    #[cfg(unix)]
    #[test]
    fn a_signal_held_back_until_its_watcher_starts_reaches_the_quit() {
        const K: &str = "OPENMAX_TEST_SIGNAL_HELD_BACK";
        if std::env::var_os(K).is_some() {
            let empty = || unsafe {
                let mut s: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut s);
                s
            };
            let mut st = empty();
            unsafe {
                libc::sigaddset(&mut st, libc::SIGTERM);
                assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &st, std::ptr::null_mut()), 0);
            }
            let quit = hold_quit_signals(|| {
                let mut pend = empty();
                unsafe {
                    assert_eq!(libc::raise(libc::SIGUSR2), 0);
                    assert_eq!(libc::sigpending(&mut pend), 0);
                    assert_eq!(libc::sigismember(&pend, libc::SIGUSR2), 1);
                }
                watch_quit_signals(false)
            });
            let dl = Duration::from_secs(10);
            test_rt().block_on(async { tokio::time::timeout(dl, quit.notified()).await.unwrap() });
            assert_eq!(QUIT_SIGNAL.load(Ordering::SeqCst), libc::SIGUSR2);
            let mut m = empty();
            unsafe {
                assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut m), 0);
                let pair = (libc::sigismember(&m, libc::SIGTERM), libc::sigismember(&m, libc::SIGUSR2));
                assert_eq!(pair, (1, 0));
            }
            return;
        }
        let c = spawn_self("tests::a_signal_held_back_until_its_watcher_starts_reaches_the_quit", K);
        assert!(c.status.success() && String::from_utf8_lossy(&c.stdout).contains("1 passed"));
    }

    #[cfg(unix)]
    #[test]
    fn second_quit_signal_never_deadlocks_on_locked_or_full_stdout() {
        const K: &str = "OPENMAX_TEST_SECOND_SIGNAL_WEDGED_STDOUT";
        let slp = Duration::from_secs(10);
        if std::env::var_os(K).is_some() {
            let quit = watch_quit_signals(true);
            TERM_MODES.store(MODE_ALT_SCREEN | MODE_TITLE, Ordering::SeqCst);
            // 1st signal triggers graceful notify.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
            test_rt().block_on(async {
                tokio::time::timeout(Duration::from_secs(5), quit.notified())
                    .await
                    .unwrap();
            });
            // Wedge stdout: hold Rust's stdout lock AND replace fd 1 with a completely full pipe.
            let (rfd, wfd) = open_signal_pipe().unwrap();
            let fill = [b'x'; 4096];
            loop {
                let n = unsafe { libc::write(wfd, fill.as_ptr().cast(), fill.len()) };
                if n <= 0 {
                    break;
                }
            }
            unsafe {
                let flags = libc::fcntl(wfd, libc::F_GETFL);
                let _ = libc::fcntl(wfd, libc::F_SETFL, flags & !libc::O_NONBLOCK);
                assert_eq!(libc::dup2(wfd, libc::STDOUT_FILENO), libc::STDOUT_FILENO);
            }
            let _held = io::stdout().lock();
            // 2nd signal MUST force-exit without deadlocking on stdout lock or wedged fd 1.
            assert_eq!(unsafe { libc::kill(libc::getpid(), libc::SIGTERM) }, 0);
            std::thread::sleep(slp);
            unsafe {
                libc::close(rfd);
                libc::close(wfd);
            }
            return;
        }
        let t0 = Instant::now();
        let c = spawn_self("tests::second_quit_signal_never_deadlocks_on_locked_or_full_stdout", K);
        assert_eq!(c.status.code(), Some(128 + libc::SIGTERM));
        assert!(t0.elapsed() < Duration::from_secs(3), "force exit hung: {:?}", t0.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn failed_signal_watcher_cleanup_restores_sig_dfl_and_closes_fds() {
        const K: &str = "OPENMAX_TEST_CLEANUP_FAILED_WATCHER";
        if std::env::var_os(K).is_some() {
            let (rfd, wfd) = open_signal_pipe().unwrap();
            QUIT_PIPE_WRITE.store(wfd, Ordering::Release);
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = quit_signal_handler as *const () as libc::sighandler_t;
                libc::sigemptyset(&mut act.sa_mask);
                assert_eq!(libc::sigaction(libc::SIGUSR1, &act, std::ptr::null_mut()), 0);
            }
            cleanup_failed_signal_watcher(&[libc::SIGUSR1], rfd, wfd);
            assert_eq!(QUIT_PIPE_WRITE.load(Ordering::Acquire), -1);
            unsafe {
                let mut cur: libc::sigaction = std::mem::zeroed();
                assert_eq!(libc::sigaction(libc::SIGUSR1, std::ptr::null(), &mut cur), 0);
                assert_eq!(cur.sa_sigaction, libc::SIG_DFL);
                assert_eq!(libc::fcntl(rfd, libc::F_GETFD), -1);
                assert_eq!(libc::fcntl(wfd, libc::F_GETFD), -1);
            }
            return;
        }
        let c = spawn_self("tests::failed_signal_watcher_cleanup_restores_sig_dfl_and_closes_fds", K);
        assert!(c.status.success() && String::from_utf8_lossy(&c.stdout).contains("1 passed"));
    }

    fn cli_of(args: &[&str]) -> CliArgs {
        let mcp = args.iter().any(|a| a.starts_with("--mcp-") && *a != "--mcp-timeout");
        let tail = if mcp { &["--", "srv"][..] } else { &[] };
        parse_args_from(args.iter().chain(tail).copied()).unwrap()
    }
    fn refusal_of(args: &[&str]) -> Option<String> {
        operation(&cli_of(args)).err()
    }

    #[test]
    fn cli_parsing_operations_exclusivity_and_flags() {
        let ps = parse_args_from(["-p", "a", "b", "-p", "--", "- c"]).unwrap().prompts;
        assert_eq!(ps, ["a b", "- c"]);
        assert!(parse_args_from(["-p", "-p", "x"]).is_err() && parse_args_from(["-p", ""]).is_err());
        assert!(parse_args_from(["--spec"]).is_err());
        assert!(parse_args_from(["--spec", "a", "--spec", "b"]).is_err());
        let mr = parse_args_from(["--max-rounds=10", "-p", "x"]).err().unwrap().to_string();
        assert!(mr.contains("--max-agent-iterations"));

        let ex = |a: &[&str], tty| exit_after_grant(&parse_args_from(a.iter().copied()).unwrap(), tty);
        assert_eq!((ex(&["--trust-project"], false), ex(&["--trust-project"], true)), (Some(0), None));
        assert_eq!(ex(&["--permissions", "ask"], true), Some(0));
        assert_eq!(ex(&["--permissions", "ask", "--continue"], false), Some(1));
        assert_eq!(ex(&["--trust-project", "-m", "m"], false), Some(1));

        assert!(refusal_of(&["--subagent", "fix"]).unwrap().contains("--worktree"));
        assert_eq!(operation(&cli_of(&["--subagent", "x", "--readonly"])), Ok(Some("--subagent")));
        assert!(refusal_of(&["--readonly", "-p", "x"]).is_some());
        assert!(refusal_of(&["--check-effort", "medium", "-p", "x"]).is_some());
        assert_eq!(refusal_of(&["--second-look", "--check-effort", "medium", "--no-recovery", "-p", "x"]), None);

        let att = b"--subagent=stop job";
        assert_eq!(hidden_part(att, &[b"stop job"]), Some(11..att.len()));
        assert_eq!(hidden_part(b"--model=stop", &[b"stop job"]), None);
        assert!(operation(&parse_args_from(["--mcp-list"]).unwrap()).is_err());
        let mt0 = parse_args_from(["--mcp-timeout", "0", "--mcp-list", "--", "s"]).unwrap();
        assert!(operation(&mt0).is_err());

        const OPS_SPEC: &str = "\
            =|--login=--login|--logout=--logout|--chatgpt status=--chatgpt|\
            --spec tools=--spec|--recall q=--recall|--replay f --json=--replay|\
            --check=--check|--check --stdio=--check --stdio|--stdio=--stdio|\
            -p x=--print|--mcp-list=--mcp-list|--mcp-call=--mcp-call|\
            --subagent x --worktree=--subagent|--update=--update";
        let all_ops: Vec<(Vec<&str>, &str)> = OPS_SPEC
            .split('|')
            .map(|e| {
                let (a, n) = e.split_once('=').unwrap();
                (a.split_whitespace().collect(), n)
            })
            .collect();
        for (args, name) in &all_ops {
            let cli = cli_of(args);
            assert_eq!(operation(&cli), Ok((!name.is_empty()).then_some(*name)));
            assert_eq!(runtime_workers(&cli), (*name == "--print" || name.contains("--stdio")).then_some(HEADLESS_WORKERS));
        }
        let ops: Vec<_> = all_ops.iter().filter(|(_, n)| !n.is_empty() && *n != "--check --stdio").collect();
        for (i, (a, an)) in ops.iter().enumerate() {
            for (b, bn) in &ops[i + 1..] {
                let args: Vec<&str> = a.iter().chain(b.iter()).copied().collect();
                let r = refusal_of(&args);
                if (*an, *bn) == ("--check", "--stdio") {
                    assert_eq!(r, None);
                    continue;
                }
                let reason = r.unwrap();
                assert!(reason.contains(an) && reason.contains(bn), "{args:?}: {reason}");
            }
        }
        const OPT_SPEC: &str = "\
            --trust-project=, --stdio, --print, --subagent|\
            --continue=, --stdio, --print|\
            -m m=, --stdio, --print, --subagent|\
            --json=--print, --subagent, --check, --recall, --replay, --mcp-list|\
            --run-examples=--check|\
            --mcp-timeout 5=--mcp-list, --mcp-call|\
            --worktree=--subagent|\
            extra=, --print";
        for row in OPT_SPEC.split('|') {
            let (opt, rd) = row.split_once('=').unwrap();
            let oargs: Vec<&str> = opt.split_whitespace().collect();
            let readers: Vec<&str> = rd.split(", ").collect();
            for (op, name) in &all_ops {
                let args: Vec<&str> = oargs.iter().chain(op.iter()).copied().collect();
                assert_eq!(refusal_of(&args).is_none(), readers.contains(name), "{args:?}");
            }
        }
        assert!(refusal_of(&["--provider", "p", "--base-url", "http://h/v1", "-p", "x"]).is_some());
        assert!(refusal_of(&["--context-tokens", "0", "-p", "x"]).is_some());
        assert!(refusal_of(&["--replay", "f"]).is_some());
        let raw = ["--base-url", " http://h/v1 ", "--api-key", " $K ", "--context-tokens", "8", "-m", "m "];
        let kf = key_flags(&parse_args_from(raw).unwrap());
        assert_eq!(kf.base_url.as_deref(), Some("http://h/v1"));
        assert_eq!((kf.api_key.as_deref(), kf.model.as_deref(), kf.context_tokens), (Some("$K"), Some("m"), Some(8)));
    }
}
