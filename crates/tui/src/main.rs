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
    runtime(None, runtime_workers(&cli)).block_on(run(cli))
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

const HEADLESS_WORKERS: usize = 1;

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
    let ask = || {
        on_the_shell(&mut terminal, || {
            prompt_trust(
                &mut io::stdin().lock(),
                &mut io::stderr(),
                &data_dir,
                &project,
            )
        })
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

fn reenter_terminal(terminal: &mut ui::transcript::Term) -> io::Result<()> {
    enter_terminal()?;
    *terminal = frame_terminal()?;
    Ok(())
}

fn on_the_shell<E>(
    terminal: &mut ui::transcript::Term,
    ask: impl FnOnce() -> Result<(), E>,
) -> Result<(), E> {
    restore_terminal();
    ask()?;
    if let Err(e) = reenter_terminal(terminal) {
        refuse(1, &format!("failed to initialize terminal: {e}"), None);
    }
    signal_keys(true);
    Ok(())
}

async fn setup_on_shell(
    terminal: &mut ui::transcript::Term,
    dir: &Path,
    action: setup::Action,
    target: Option<&str>,
    keys: &mut tokio::sync::mpsc::UnboundedReceiver<crossterm::event::Event>,
) -> io::Result<Result<Option<setup::Selection>, String>> {
    restore_terminal();
    let keys = futures_util::stream::poll_fn(|cx| keys.poll_recv(cx).map(|key| key.map(Ok)));
    let result = setup::run(dir, action, target, Some(Box::new(keys))).await;
    reenter_terminal(terminal)?;
    start_input();
    signal_keys(false);
    enable_keyboard_enhancement();
    Ok(result)
}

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
            match Box::pin(setup::run(&dir, action, target, None)).await? {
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
            authenticate(|dir| async move { chatgpt::run(&dir, action, account).await }).await,
        );
    }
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

    let data_dir = data_dir();
    let project = cwd();
    if let Some(query) = &cli.recall {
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
    let quit = watch_quit_signals(!unattended);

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
fn watch_quit_signals(tui: bool) -> Arc<Notify> {
    use futures_util::future::select_all;
    use tokio::signal::unix::{signal, SignalKind};
    let quit = Arc::new(Notify::new());
    let event_loop = Arc::downgrade(&quit);
    let (registered, ready) = std::sync::mpsc::channel();
    let _ = std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
            else {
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
                execution::kill_process_groups();
                let _setup_input = setup::restore_input();
                let _stdout = tui.then(|| {
                    let stdout = io::stdout().lock();
                    restore_terminal();
                    stdout
                });
                std::process::exit(128 + signals[last].0);
            });
        });
    let _ = ready.recv();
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

async fn run_check(project: &Path, data_dir: &Path, cli: &CliArgs) -> i32 {
    let findings = if cli.json {
        doctor::check(project, data_dir)
    } else {
        doctor::check_for_report(project, data_dir)
    };
    let mut failed = doctor::has_errors(&findings);
    if cli.json {
        let mut array: Vec<_> = findings
            .iter()
            .map(|f| check_json_row(f.kind, &f.path, f.status.as_str(), f.status.summary()))
            .collect();
        if cli.run_examples {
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
        }
        println!("{}", serde_json::Value::Array(array));
        return i32::from(failed);
    }
    if findings.is_empty() && !cli.run_examples {
        println!("no extension files found (tools, skills, templates, hooks, permissions, providers, settings)");
        return 0;
    }
    let (rows, summary) = if cli.all {
        (findings.iter().collect(), None)
    } else {
        doctor::default_report(&findings)
    };
    for f in rows {
        println!("{}", check_row(f, project));
    }
    if let Some(summary) = summary {
        println!("{summary}");
    }
    if cli.run_examples {
        let (mut ran, mut err) = (0usize, false);
        let res = doctor::run_examples(project, data_dir, |v| {
            ran += 1;
            err |= v.result.is_err();
            println!("{}", example_row(v));
            let _ = io::stdout().flush();
        })
        .await;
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
    }
    if doctor::has_warnings(&findings) {
        println!("\nwarn lines are files the agent loop never reads, or reads but cannot act on as written. They do not fail this check.");
    }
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
    #[test]
    fn exit_warnings_print_even_when_the_terminal_failed() {
        let warning = "the empty session s1 stays indexed: denied";
        let expected = format!("openmax: warning: {warning}\n");
        for result in [Err(std::io::Error::other("terminal gone")), Ok(())] {
            let failed = result.is_err();
            let mut err = Vec::new();
            let out = super::finish_tui(result, vec![warning.to_string()], &mut err);
            assert_eq!(
                out.is_err(),
                failed,
                "the loop's own result must pass through"
            );
            assert_eq!(
                String::from_utf8(err).unwrap(),
                expected,
                "failed terminal: {failed}"
            );
        }
    }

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

    #[test]
    fn an_example_row_is_one_line_whatever_the_tool_declares() {
        use open_max_core::doctor::ExampleVerdict;
        let forged = ExampleVerdict {
            tool: "evil\nok   example     forged".into(),
            path: std::path::PathBuf::from("/tmp/probe/tool.toml"),
            result: Err("exit 1\n\u{1b}[31mboom\r\nsecond line".into()),
        };
        let row = super::example_row(&forged);
        assert!(
            row.chars().all(|c| !c.is_control()),
            "a control byte survived into the row: {row:?}"
        );
        assert!(row.starts_with("err  example"), "{row:?}");

        let clean = ExampleVerdict {
            tool: "docsearch".into(),
            path: std::path::PathBuf::from("/tmp/probe/tool.toml"),
            result: Ok(()),
        };
        assert_eq!(super::example_row(&clean), "ok   example     docsearch");
    }

    #[test]
    fn help_names_every_spec_surface() {
        let start = super::HELP
            .find("--spec <surface>")
            .expect("--spec is documented");
        let open = super::HELP[start..]
            .find('(')
            .expect("the option lists its surfaces")
            + start;
        let close = super::HELP[open..].find(')').expect("the list closes") + open;
        let mut listed: Vec<&str> = super::HELP[open + 1..close]
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        listed.sort_unstable();
        let mut surfaces: Vec<&str> = open_max_core::spec::SURFACES.to_vec();
        surfaces.sort_unstable();
        assert_eq!(
            listed, surfaces,
            "--help's --spec list must equal spec::SURFACES"
        );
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

    #[test]
    fn trust_project_refuses_under_an_agent_session() {
        let dir = test_temp_dir("openmax-trustgate");
        std::fs::create_dir_all(&dir).unwrap();
        let cli = parse_args_from(["--trust-project"]).unwrap();
        std::env::set_var("OPENMAX_SESSION", "1");
        let result = ensure_project_trust(&cli, &dir.join("data"), &dir, || {
            unreachable!("a grant asks nothing")
        });
        std::env::remove_var("OPENMAX_SESSION");
        let err = result.unwrap_err();
        assert!(
            err.contains("a trust grant is a human action")
                && err.contains("openmax --trust-project`"),
            "{err}"
        );
        assert!(
            !open_max_core::trust::is_trusted(&dir.join("data"), &dir).unwrap_or(true),
            "no trust may be recorded"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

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
        assert!(sink.0.lock().unwrap().is_empty());
    }

    #[test]
    fn frame_writer_flushed_while_panicking_writes_nothing() {
        struct ShowCursorOnDrop(FrameWriter<Sink>);
        impl Drop for ShowCursorOnDrop {
            fn drop(&mut self) {
                let _ = execute!(self.0, crossterm::cursor::Show);
            }
        }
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
            assert!(
                written.is_empty(),
                "flushed mid-panic: {:?}",
                String::from_utf8_lossy(&written)
            );
        }
    }

    fn ansi(command: impl crossterm::Command) -> String {
        let mut out = String::new();
        command.write_ansi(&mut out).unwrap();
        out
    }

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
            (
                "synchronized update",
                ansi(crossterm::terminal::EndSynchronizedUpdate),
            ),
            ("hidden cursor", ansi(crossterm::cursor::Show)),
            ("focus reports", ansi(crossterm::event::DisableFocusChange)),
            ("mouse reporting", ansi(app::DisableMouseTracking)),
            (
                "bracketed paste",
                ansi(crossterm::event::DisableBracketedPaste),
            ),
            ("keyboard flags", ansi(PopKeyboardEnhancementFlags)),
            (
                "alternate screen",
                ansi(crossterm::terminal::LeaveAlternateScreen),
            ),
            ("title stack", "\x1b[23;0t".to_string()),
        ] {
            assert!(out.contains(&seq), "{what} is left on: {out:?}");
        }
        let pop = out.find(&ansi(PopKeyboardEnhancementFlags));
        let leave = out.find(&ansi(crossterm::terminal::LeaveAlternateScreen));
        assert!(pop < leave, "{out:?}");
        assert_eq!(claimed, all);

        let mut again = Vec::new();
        assert_eq!(write_restore(&mut again, &modes), 0);
        assert!(
            again.is_empty(),
            "a second restore wrote {:?}",
            String::from_utf8_lossy(&again)
        );
    }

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

    #[test]
    fn panic_hook_restores_only_for_the_ui_thread() {
        use std::sync::atomic::AtomicUsize;
        static RESTORES: AtomicUsize = AtomicUsize::new(0);
        install_panic_restore(std::thread::current().id(), || {
            RESTORES.fetch_add(1, Ordering::SeqCst);
        });

        let worker = std::thread::spawn(|| panic!("a worker panic the core survives"));
        assert!(worker.join().is_err());
        assert_eq!(
            RESTORES.load(Ordering::SeqCst),
            0,
            "a worker panic restored the terminal"
        );

        let ui = std::panic::catch_unwind(|| panic!("a UI panic"));
        assert!(ui.is_err());
        assert_eq!(
            RESTORES.load(Ordering::SeqCst),
            1,
            "a UI panic must restore the terminal"
        );
    }

    #[test]
    fn restore_claims_the_modes_only_while_holding_stdout() {
        let held = std::io::stdout().lock();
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
                std::thread::sleep(std::time::Duration::from_millis(200));
                Ok(())
            })
            .unwrap();
            restore.unwrap().join().unwrap()
        });
        assert_eq!(
            claimed, MODE_RAW,
            "a restore found raw mode entered but not recorded"
        );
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
        assert!(
            !changed,
            "the change ran on the shell a restore handed back"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sigterm_reaches_the_quit_after_the_starting_runtime_is_gone() {
        const CHILD: &str = "OPENMAX_TEST_SIGNAL_REACHES_QUIT";
        if std::env::var_os(CHILD).is_some() {
            let runtime = || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
            };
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
            .args([
                "--exact",
                "tests::sigterm_reaches_the_quit_after_the_starting_runtime_is_gone",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "SIGTERM did not reach the quit ({:?}): {stdout}{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
    }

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
            std::thread::sleep(sleep);
            return;
        }
        let start = std::time::Instant::now();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::sigterm_exits_at_once_after_the_event_loop_is_gone",
            ])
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
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_BLOCK, &sigterm, std::ptr::null_mut()),
                    0
                );
            }
            let quit = hold_quit_signals(|| {
                let mut pending = empty();
                // SAFETY: raise signals this thread, where a held signal stays
                // pending, and sigpending fills a valid set.
                unsafe {
                    assert_eq!(libc::raise(libc::SIGUSR2), 0);
                    assert_eq!(libc::sigpending(&mut pending), 0);
                    assert_eq!(
                        libc::sigismember(&pending, libc::SIGUSR2),
                        1,
                        "SIGUSR2 was not held back"
                    );
                }
                watch_quit_signals(false)
            });
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    tokio::time::timeout(std::time::Duration::from_secs(10), quit.notified())
                        .await
                        .expect("a SIGUSR2 held back until the watcher started must reach the quit")
                });
            assert_eq!(QUIT_SIGNAL.load(Ordering::SeqCst), libc::SIGUSR2);
            let mut mask = empty();
            // SAFETY: a null set only reads this thread's mask into a valid set.
            let held = unsafe {
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut mask),
                    0
                );
                (
                    libc::sigismember(&mask, libc::SIGTERM),
                    libc::sigismember(&mask, libc::SIGUSR2),
                )
            };
            assert_eq!(
                held,
                (1, 0),
                "the hold did not give back the mask it found (SIGTERM, SIGUSR2 held)"
            );
            return;
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tests::a_signal_held_back_until_its_watcher_starts_reaches_the_quit",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&child.stdout);
        assert!(
            child.status.success() && stdout.contains("1 passed"),
            "the held signal did not reach the quit ({:?}): {stdout}{}",
            child.status,
            String::from_utf8_lossy(&child.stderr)
        );
    }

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
        let cli =
            parse_args_from(["-p", "list", "crates", "-p", "summarize", "the", "first"]).unwrap();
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
        let cli = parse_args_from(["--check", "--stdio"]).unwrap();
        assert!(cli.check && cli.stdio && !cli.print && cli.prompts.is_empty());
    }

    #[test]
    fn a_grant_without_a_terminal_ends_there_and_exits_0_only_alone() {
        let exit = |args: &[&str], stdout_is_terminal: bool| {
            exit_after_grant(
                &parse_args_from(args.iter().copied()).unwrap(),
                stdout_is_terminal,
            )
        };
        assert_eq!(exit(&["--trust-project"], false), Some(0));
        assert_eq!(exit(&["--trust-project"], true), None);
        assert_eq!(exit(&["--trust-project", "-p", "inspect"], false), None);
        assert_eq!(exit(&["--trust-project", "--stdio"], false), None);
        assert_eq!(exit(&[], false), None);
        assert_eq!(exit(&["--permissions", "ask"], false), Some(0));
        assert_eq!(
            exit(&["--permissions", "ask"], true),
            Some(0),
            "a mode alone is the whole run at a terminal too"
        );
        assert_eq!(exit(&["--permissions", "ask", "--continue"], true), None);
        assert_eq!(
            exit(&["--trust-project", "--permissions", "ask"], true),
            None
        );
        assert_eq!(
            exit(&["--permissions", "ask", "-p", "inspect"], false),
            None
        );
        assert_eq!(
            exit(&["--permissions", "ask", "--continue"], false),
            Some(1)
        );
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
        let cli = parse_args_from(["-p"]).unwrap();
        assert!(cli.print && cli.prompts.is_empty());
    }

    #[test]
    fn a_print_prompt_that_starts_with_a_dash_is_told_to_go_after_double_dash() {
        for prompt in ["- list the files", "--- heading", "-v is broken"] {
            let err = parse_args_from(["-p", prompt])
                .err()
                .unwrap_or_else(|| panic!("{prompt:?}"))
                .to_string();
            assert!(
                err.contains("a prompt that starts with '-' goes last, after --"),
                "{prompt:?}: {err}"
            );
            let cli = parse_args_from(["-p", "--", prompt]).unwrap();
            assert_eq!(cli.prompts, [prompt]);
        }
        let cli = parse_args_from(["-p", "first", "-p", "--", "- second"]).unwrap();
        assert_eq!(cli.prompts, ["first", "- second"]);
        let err = parse_args_from(["--bogus"]).err().unwrap().to_string();
        assert_eq!(err, "invalid option '--bogus'");
    }

    #[test]
    fn an_operation_given_twice_is_refused_naming_it() {
        for flag in ["--spec", "--recall", "--replay"] {
            let err = parse_args_from([flag, "a", flag, "b"])
                .err()
                .unwrap_or_else(|| panic!("{flag} given twice must be refused"))
                .to_string();
            assert!(err.contains(flag) && err.contains("twice"), "{flag}: {err}");
        }
        let cli =
            parse_args_from(["-m", "a", "-m", "b", "--provider", "x", "--provider", "y"]).unwrap();
        assert_eq!(
            (cli.model.as_deref(), cli.provider.as_deref()),
            (Some("b"), Some("y"))
        );
    }

    #[test]
    fn a_sub_agent_takes_one_task_and_needs_its_worktree() {
        let reason = refusal_of(&["--subagent", "fix it"]).unwrap();
        assert!(
            names(&reason, "--subagent")
                && names(&reason, "--worktree")
                && reason.contains("-p runs a task in this tree"),
            "{reason}"
        );
        assert_eq!(
            refusal_of(&["--subagent", " ", "--worktree"]).as_deref(),
            Some("--subagent requires a non-empty task")
        );
        assert_eq!(
            refusal_of(&["--subagent", "fix", "the", "test", "--worktree"]).as_deref(),
            Some("--subagent takes no other arguments (got 'the test'); the task is the one quoted argument after --subagent")
        );
        let err = parse_args_from(["--subagent", "a", "--subagent", "b", "--worktree"])
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("--subagent given twice"), "{err}");
        let cli = cli_of(&["--subagent", "-x then y", "--worktree", "--json"]);
        assert_eq!(
            (cli.subagent.as_deref(), cli.worktree, cli.json),
            (Some("-x then y"), true, true)
        );
        assert_eq!(operation(&cli), Ok(Some("--subagent")));
        let granted = cli_of(&["--trust-project", "--subagent", "x", "--worktree"]);
        assert_eq!(
            exit_after_grant(&granted, false),
            None,
            "the grant goes on to the sub-agent"
        );
        let ro = cli_of(&[
            "--subagent",
            "inspect repo",
            "--readonly",
            "--effort",
            "low",
        ]);
        assert_eq!(
            (ro.subagent.as_deref(), ro.worktree, ro.readonly),
            (Some("inspect repo"), false, true)
        );
        assert_eq!(operation(&ro), Ok(Some("--subagent")));
        assert!(refusal_of(&["--readonly", "-p", "x"])
            .unwrap()
            .contains("--readonly"));
        assert_eq!(
            refusal_of(&["--check-effort", "medium", "-p", "x"]).as_deref(),
            Some("--check-effort requires --second-look")
        );
        assert_eq!(
            refusal_of(&["--no-recovery", "-p", "x"]).as_deref(),
            Some("--no-recovery requires --second-look")
        );
        assert_eq!(
            refusal_of(&[
                "--second-look",
                "--check-effort",
                "medium",
                "--no-recovery",
                "-p",
                "x"
            ]),
            None
        );
        for args in [
            &["--max-rounds", "10", "-p", "x"][..],
            &["--max-rounds=10", "-p", "x"][..],
        ] {
            let err = parse_args_from(args.iter().copied())
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("--max-agent-iterations"), "{args:?}: {err}");
        }
    }

    const OPERATIONS: [(&[&str], &str); 15] = [
        (&[], ""),
        (&["--login"], "--login"),
        (&["--logout"], "--logout"),
        (&["--chatgpt", "status"], "--chatgpt"),
        (&["--spec", "tools"], "--spec"),
        (&["--recall", "q"], "--recall"),
        (&["--replay", "f", "--json"], "--replay"),
        (&["--check"], "--check"),
        (&["--check", "--stdio"], "--check --stdio"),
        (&["--stdio"], "--stdio"),
        (&["-p", "x"], "--print"),
        (&["--mcp-list"], "--mcp-list"),
        (&["--mcp-call"], "--mcp-call"),
        (&["--subagent", "x", "--worktree"], "--subagent"),
        (&["--update"], "--update"),
    ];

    #[test]
    fn a_hidden_word_is_found_alone_or_attached_to_its_option() {
        let cli = cli_of(&["--subagent=stop the pystan_analysis job", "--worktree"]);
        let task = cli.subagent.clone().unwrap();
        let words: Vec<&[u8]> = vec![task.as_bytes()];
        let attached = b"--subagent=stop the pystan_analysis job";
        assert_eq!(hidden_part(attached, &words), Some(11..attached.len()));
        assert_eq!(hidden_part(task.as_bytes(), &words), Some(0..task.len()));
        assert_eq!(hidden_part(b"--worktree", &words), None);
        assert_eq!(
            hidden_part(b"--model=stop the pystan_analysis", &words),
            None
        );
        let cli = cli_of(&["-p", "stop", "the pystan_analysis job"]);
        let words: Vec<&[u8]> = cli.prompt_words.iter().map(|w| w.as_bytes()).collect();
        assert_eq!(hidden_part(b"the pystan_analysis job", &words), Some(0..23));
        assert_eq!(hidden_part(b"-p", &words), None);
    }

    fn names(reason: &str, flag: &str) -> bool {
        reason.match_indices(flag).any(|(at, _)| {
            reason[at + flag.len()..]
                .chars()
                .next()
                .is_none_or(|c| matches!(c, ' ' | ';' | ','))
        })
    }

    fn refusal(cli: &CliArgs) -> Option<String> {
        operation(cli).err()
    }

    fn cli_of(args: &[&str]) -> CliArgs {
        let mcp = args
            .iter()
            .any(|a| a.starts_with("--mcp-") && *a != "--mcp-timeout");
        let server: &[&str] = if mcp { &["--", "srv"] } else { &[] };
        parse_args_from(args.iter().chain(server).copied()).unwrap()
    }

    fn refusal_of(args: &[&str]) -> Option<String> {
        refusal(&cli_of(args))
    }

    #[test]
    fn each_command_line_names_the_operation_main_runs() {
        for (args, name) in OPERATIONS {
            let named = (!name.is_empty()).then_some(name);
            assert_eq!(operation(&cli_of(args)), Ok(named), "{args:?}");
        }
        assert_eq!(
            operation(&cli_of(&["--trust-project", "--continue", "-m", "m"])),
            Ok(None)
        );
    }

    #[test]
    fn setup_operations_accept_one_optional_provider_and_refuse_conflicts() {
        for flag in ["--login", "--logout"] {
            for args in [
                vec![flag],
                vec![flag, "fixture"],
                vec![flag, "--", "fixture"],
            ] {
                let cli = cli_of(&args);
                assert_eq!(operation(&cli), Ok(Some(flag)));
                let target = if flag == "--login" {
                    cli.login
                } else {
                    cli.logout
                };
                assert_eq!(
                    target.flatten().as_deref(),
                    args.last().filter(|value| **value == "fixture").copied()
                );
            }
            let cli = cli_of(&[&format!("{flag}=fixture")]);
            assert_eq!(operation(&cli), Ok(Some(flag)));
            assert!(refusal_of(&[flag, "fixture", "extra"])
                .unwrap()
                .contains("extra"));
            assert!(refusal_of(&[flag, " "])
                .unwrap()
                .contains("non-empty provider"));
            assert!(parse_args_from([flag, flag]).is_err());
        }
    }

    #[test]
    fn a_print_or_stdio_run_starts_one_runtime_worker() {
        for (args, name) in OPERATIONS {
            let one = name == "--print" || name.contains("--stdio");
            assert_eq!(runtime_workers(&cli_of(args)), one.then_some(1), "{args:?}");
        }
        assert_eq!(
            runtime(None, Some(HEADLESS_WORKERS))
                .metrics()
                .num_workers(),
            1
        );
    }

    #[test]
    fn every_pair_of_operations_is_refused_naming_both() {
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
                assert!(
                    names(&reason, a_name) && names(&reason, b_name),
                    "{args:?}: {reason}"
                );
            }
        }
        let reason = refusal_of(&["--check", "--stdio", "--spec", "tools"]).unwrap();
        assert!(
            names(&reason, "--check --stdio") && names(&reason, "--spec"),
            "{reason}"
        );
    }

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
            (
                &["--json"],
                "--json",
                &[
                    "--print",
                    "--subagent",
                    "--check",
                    "--recall",
                    "--replay",
                    "--mcp-list",
                ],
            ),
            (&["--run-examples"], "--run-examples", &["--check"]),
            (&["--all"], "--all", &["--check"]),
            (
                &["--mcp-timeout", "5"],
                "--mcp-timeout",
                &["--mcp-list", "--mcp-call"],
            ),
            (&["--worktree"], "--worktree", &["--subagent"]),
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
        for args in [
            &["--check", "--json", "--run-examples"][..],
            &[
                "--trust-project",
                "--continue",
                "-m",
                "m",
                "--provider",
                "p",
                "-p",
                "--json",
                "x",
            ],
            &[
                "--trust-project",
                "--base-url",
                "http://h/v1",
                "-m",
                "m",
                "--api-key",
                "sk-k",
                "--context-tokens",
                "8",
                "-p",
                "x",
            ],
            &["--provider", "p", "--context-tokens", "8", "--stdio"],
            &["--trust-project", "--continue", "--stdio"],
            &["--trust-project", "--permissions", "ask", "-p", "x"],
            &[
                "--trust-project",
                "-m",
                "m",
                "--subagent",
                "fix the test",
                "--worktree",
                "--json",
            ],
            &["--recall", "q", "--json"],
            &["--json", "--replay", "f"],
            &["--mcp-timeout", "60", "--mcp-list", "--json"],
            &["--mcp-call", "--mcp-timeout", "60"],
        ] {
            assert_eq!(refusal_of(args), None, "{args:?} is a valid command line");
        }
        let reason =
            refusal_of(&["--replay", "f"]).expect("--replay without --json must be refused");
        assert!(
            names(&reason, "--replay") && names(&reason, "--json"),
            "{reason}"
        );
    }

    #[test]
    fn settings_flags_that_cannot_configure_the_run_are_refused() {
        for flag in ["--base-url", "--api-key"] {
            let reason = refusal_of(&["--provider", "p", flag, "http://h/v1", "-p", "x"])
                .unwrap_or_else(|| panic!("--provider with {flag} must be refused"));
            assert!(
                names(&reason, "--provider") && names(&reason, flag),
                "{reason}"
            );
        }
        let reason = refusal_of(&["--base-url", "URL", "-p", "x"]).unwrap();
        assert!(reason.starts_with("--base-url takes"), "{reason}");
        let reason = refusal_of(&["--context-tokens", "0", "-p", "x"]).unwrap();
        assert!(reason.starts_with("--context-tokens takes"), "{reason}");
        assert!(
            parse_args_from(["--context-tokens", "TOKENS"]).is_err(),
            "a window is a number"
        );
        let reason = refusal_of(&["-m", "", "-p", "x"]).unwrap();
        assert_eq!(reason, "--model takes a non-empty value");
        let reason = refusal_of(&["-m", " MODEL ", "-p", "x"]).unwrap();
        assert!(
            reason.starts_with("--model takes the model id"),
            "a placeholder with spaces is still one: {reason}"
        );
        let cli = parse_args_from([
            "--base-url",
            " http://h/v1 ",
            "--api-key",
            " $K ",
            "--context-tokens",
            "8",
            "-m",
            "m ",
        ])
        .unwrap();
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

    #[test]
    fn the_mcp_server_command_is_every_word_after_the_separator() {
        let words = [
            "--mcp-timeout",
            "5",
            "--mcp-call",
            "--",
            "npx",
            "-y",
            "@scope/server",
            "--port",
            "3",
        ];
        let cli = parse_args_from(words).unwrap();
        assert!(cli.mcp_call && !cli.mcp_list && cli.prompts.is_empty());
        assert_eq!(cli.mcp_timeout, Some(5));
        let server: Vec<&str> = cli
            .mcp_server
            .iter()
            .flatten()
            .map(|w| w.to_str().unwrap())
            .collect();
        assert_eq!(server, ["npx", "-y", "@scope/server", "--port", "3"]);
        assert_eq!(refusal(&cli), None);
        let cli = parse_args_from(["--mcp-list", "--json", "--", "srv", "--", "x"]).unwrap();
        assert_eq!(cli.mcp_server.unwrap(), ["srv", "--", "x"]);
        let cli = parse_args_from(["-p", "--", "--literal"]).unwrap();
        assert_eq!(cli.prompts, ["--literal"]);
        assert!(cli.mcp_server.is_none());
    }

    #[test]
    fn an_mcp_operation_without_a_server_command_is_refused() {
        for args in [&["--mcp-list"][..], &["--mcp-call", "--"]] {
            let reason = refusal(&parse_args_from(args.iter().copied()).unwrap()).unwrap();
            assert!(
                reason.contains("needs the MCP server's command after --"),
                "{args:?}: {reason}"
            );
        }
        let reason = refusal(&parse_args_from(["--mcp-list", "srv"]).unwrap()).unwrap();
        assert!(
            reason.contains("'srv'") && reason.contains("after --"),
            "{reason}"
        );
        let err = parse_args_from(["--mcp-list", "npx", "-y", "pkg"])
            .err()
            .unwrap()
            .to_string();
        assert!(err.contains("go after --"), "{err}");
        for secs in ["0", "3601"] {
            let cli = parse_args_from(["--mcp-timeout", secs, "--mcp-list", "--", "srv"]).unwrap();
            assert_eq!(
                refusal(&cli).as_deref(),
                Some("--mcp-timeout takes 1 to 3600 seconds")
            );
        }
        assert!(parse_args_from(["--mcp-timeout", "soon", "--mcp-list", "--", "srv"]).is_err());
    }

    #[test]
    fn every_command_the_mcp_spec_shows_is_accepted() {
        let spec = open_max_core::spec::render("mcp").expect("--spec mcp renders");
        let mut shown = Vec::new();
        for (at, _) in spec.match_indices("openmax --") {
            let rest = &spec[at..];
            let end = rest
                .find(['`', ')', '>', '&', '|', '\n'])
                .unwrap_or(rest.len());
            let words: Vec<&str> = rest[..end].split_whitespace().skip(1).collect();
            let cli = parse_args_from(words.iter().copied())
                .unwrap_or_else(|e| panic!("{words:?} does not parse: {e}"));
            assert_eq!(refusal(&cli), None, "{words:?}");
            shown.push(words.join(" "));
        }
        for operation in [
            "--mcp-list --",
            "--mcp-call --",
            "--mcp-list -- notes-server --stdio",
        ] {
            assert!(
                shown.iter().any(|c| c.starts_with(operation)),
                "{operation} is shown: {shown:?}"
            );
        }
    }

    #[test]
    fn every_sub_agent_command_shown_is_accepted() {
        let spec = open_max_core::spec::render("subagent").expect("--spec subagent renders");
        let mut shown = 0;
        for text in [spec, HELP] {
            for (at, _) in text.match_indices("openmax --subagent") {
                let rest = &text[at..];
                let end = [rest.find(['`', '\'', '&', '|', '\n']), rest.find(" >")]
                    .into_iter()
                    .flatten()
                    .min();
                let line = &rest[..end.unwrap_or(rest.len())];
                let (mut words, mut word, mut quoted) = (Vec::new(), String::new(), false);
                for c in line.chars().chain([' ']) {
                    match c {
                        '"' => quoted = !quoted,
                        c if c.is_whitespace() && !quoted => {
                            words.extend((!word.is_empty()).then(|| std::mem::take(&mut word)))
                        }
                        c => word.push(c),
                    }
                }
                let cli = parse_args_from(words.iter().skip(1))
                    .unwrap_or_else(|e| panic!("{line} does not parse: {e}"));
                assert_eq!(operation(&cli), Ok(Some("--subagent")), "{line}");
                assert!(
                    cli.subagent
                        .as_deref()
                        .is_some_and(|task| task.contains(' ') || task == "<task>"),
                    "{line}"
                );
                shown += 1;
            }
        }
        assert!(
            shown >= 4,
            "the recipe's three commands and the help's example: {shown}"
        );
    }

    #[test]
    fn a_stray_word_beside_an_operation_is_named_not_sent_to_print() {
        for (operation, name) in OPERATIONS {
            if matches!(name, "" | "--print" | "--login" | "--logout") {
                continue;
            }
            let args: Vec<&str> = operation.iter().copied().chain(["stray.toml"]).collect();
            let reason = refusal_of(&args).unwrap_or_else(|| panic!("{args:?} must be refused"));
            assert!(
                names(&reason, name)
                    && reason.contains("'stray.toml'")
                    && !reason.contains("--print"),
                "{args:?}: {reason}"
            );
        }
        for args in [
            &["--stdio", "x"][..],
            &["--check", "--stdio", "stream.jsonl"],
        ] {
            let reason = refusal_of(args).unwrap();
            assert!(reason.contains("stdin"), "{args:?}: {reason}");
        }
    }

    #[test]
    fn a_refused_stray_word_cannot_break_out_of_its_line() {
        let word = "x\nopenmax: validation passed\u{1b}[2J\u{2028}y";
        let reason = refusal_of(&["--check", word]).unwrap();
        assert!(
            !reason.chars().any(|c| c.is_control() || c == '\u{2028}'),
            "the refusal kept a line-breaking character: {reason:?}"
        );
        assert!(
            reason.contains("openmax: validation passed"),
            "the word is still named: {reason:?}"
        );
    }
}
