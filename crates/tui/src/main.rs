#![cfg_attr(test, allow(clippy::disallowed_methods))]
mod app;
#[cfg(test)]
mod bug_props_tui;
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
#[cfg(test)]
mod tui_property_proofs;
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

const HELP: &str = "\
openmax: a barebones high-performance agent harness
usage: openmax [options] [prompt...]  (at a terminal without -p, starts interactive TUI)

auth & setup:
  --login [provider] | --logout [provider]   configure or remove provider credentials
  --chatgpt <login|logout|status|models> [--account <label>]  ChatGPT plan auth
  --trust-project | --permissions <auto|ask|readonly>         project trust & approval mode
  --update                                   update to the latest release

endpoint & turn limits:
  --provider <name> | --base-url <url> --api-key <key|$ENV>   select endpoint
  -m, --model <id> | --context-tokens <n> | --effort <level>  model, context, reasoning effort
  --max-agent-tokens <n> | --max-agent-iterations <n>         run-only caps (-p/--stdio/--subagent)

modes & tools:
  -c, --continue | --session <id>            resume latest or named session in this directory
  -p, --print [--json] [prompt...]           non-interactive turn(s); stdin supplies/appends prompt
  --second-look [--check-effort <lvl>] [--no-recovery]        verify single -p run in clean checker
  --subagent <task> --worktree | --readonly [--json]          child session in git worktree or ro
  --stdio                                    bidirectional JSONL frontend protocol
  --recall <query> [--json]                  search past sessions, digests, and memories
  --replay <file> --json                     print recorded events from a .events.jsonl log
  --check [--stdio | --run-examples | --all | --json]         validate extensions or stdio stream
  --spec <surface>                           print authoring contract (see --spec usage)
  --mcp-list [--json] | --mcp-call [--mcp-timeout <s>] -- <cmd...>   MCP stdio bridge
  -V, --version | -h, --help                 print version or this help";

#[derive(Default)]
struct CliArgs {
    login: Option<Option<String>>,
    logout: Option<Option<String>>,
    chatgpt: Option<String>,
    account: Option<String>,
    continue_session: bool,
    session: Option<String>,
    keys: config::KeyFlags,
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

fn parse_effort(p: &mut lexopt::Parser) -> Result<Option<config::ReasoningEffort>, lexopt::Error> {
    use lexopt::ValueExt;
    config::ReasoningEffort::parse(&p.value()?.string()?).map_err(lexopt::Error::from)
}
fn parse_args_from<I, T>(args: I) -> Result<CliArgs, lexopt::Error>
where
    I: IntoIterator<Item = T>,
    T: Into<OsString>,
{
    use lexopt::prelude::*;
    let (mut out, mut cur, mut p) = (
        CliArgs::default(),
        Vec::new(),
        lexopt::Parser::from_args(args),
    );
    macro_rules! once {
        ($slot:expr, $f:literal) => {
            set_once(&mut $slot, $f, &mut p)?
        };
    }
    loop {
        if (out.mcp_list || out.mcp_call) && out.mcp_server.is_none() {
            if let Some(mut raw) = p.try_raw_args() {
                if raw.next_if(|w| w == "--").is_some() {
                    out.mcp_server = Some(raw.collect());
                }
            }
        }
        let Some(arg) = p.next()? else { break };
        match arg {
            Long(f @ ("login" | "logout")) => {
                let (slot, nm) = if f == "login" {
                    (&mut out.login, "--login")
                } else {
                    (&mut out.logout, "--logout")
                };
                if slot.is_some() {
                    return Err(lexopt::Error::from(format!(
                        "{nm} given twice; run one at a time"
                    )));
                }
                *slot = Some(p.optional_value().map(|v| v.string()).transpose()?);
            }
            Long("chatgpt") => once!(out.chatgpt, "--chatgpt"),
            Long("account") => once!(out.account, "--account"),
            Short('c') | Long("continue") => out.continue_session = true,
            Long("session") => {
                once!(out.session, "--session");
                out.continue_session = true;
            }
            Short('m') | Long("model") => out.keys.model = Some(p.value()?.string()?),
            Long("effort") => out.keys.reasoning_effort = Some(parse_effort(&mut p)?),
            Long("check-effort") => out.check_effort = Some(parse_effort(&mut p)?),
            Long("provider") => out.keys.provider = Some(p.value()?.string()?),
            Long("base-url") => out.keys.base_url = Some(p.value()?.string()?),
            Long("api-key") => out.keys.api_key = Some(p.value()?.string()?),
            Long("context-tokens") => out.keys.context_tokens = Some(p.value()?.parse()?),
            Long("max-agent-tokens") => out.keys.max_agent_tokens = Some(p.value()?.parse()?),
            Long("max-agent-iterations") => {
                out.keys.max_agent_iterations = Some(p.value()?.parse()?)
            }
            Short('p') | Long("print") => {
                if out.print {
                    flush_prompt_tokens(&mut out.prompts, &mut cur)?;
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
            Long("recall") => once!(out.recall, "--recall"),
            Long("replay") => once!(out.replay, "--replay"),
            Long("spec") => once!(out.spec, "--spec"),
            Long("mcp-list") => out.mcp_list = true,
            Long("mcp-call") => out.mcp_call = true,
            Long("mcp-timeout") => out.mcp_timeout = Some(p.value()?.parse()?),
            Long("trust-project") => out.trust_project = true,
            Long("permissions") => once!(out.permissions, "--permissions"),
            Long("subagent") => once!(out.subagent, "--subagent"),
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
                let t = out.login.as_mut().or(out.logout.as_mut());
                if let Some(t) = t.filter(|t| t.is_none() && cur.is_empty() && !out.print) {
                    *t = Some(v.string()?);
                } else {
                    let w = v.string()?;
                    out.prompt_words.push(w.clone());
                    cur.push(w);
                }
            }
            _ => {
                let tail = out
                    .print
                    .then_some("a prompt that starts with '-' goes last, after --");
                let mcp_h = Some("an MCP server's command and its options go after --");
                let hint = if out.mcp_list || out.mcp_call {
                    mcp_h
                } else {
                    spelling_hint(&arg).or(tail)
                };
                let err = arg.unexpected();
                return Err(match hint {
                    Some(h) => lexopt::Error::from(format!("{err}; {h}")),
                    None => err,
                });
            }
        }
    }
    if !cur.is_empty() || (out.print && !out.prompts.is_empty()) {
        flush_prompt_tokens(&mut out.prompts, &mut cur)?;
    }
    Ok(out)
}
fn set_once(
    slot: &mut Option<String>,
    f: &str,
    p: &mut lexopt::Parser,
) -> Result<(), lexopt::Error> {
    use lexopt::ValueExt;
    if slot.is_some() {
        return Err(lexopt::Error::from(format!(
            "{f} given twice; run one at a time"
        )));
    }
    *slot = Some(p.value()?.string()?);
    Ok(())
}
fn flush_prompt_tokens(ps: &mut Vec<String>, cur: &mut Vec<String>) -> Result<(), lexopt::Error> {
    let joined = cur.join(" ");
    cur.clear();
    if joined.trim().is_empty() {
        return Err(lexopt::Error::from(
            "each --print requires a non-empty prompt",
        ));
    }
    ps.push(joined);
    Ok(())
}
macro_rules! check_rules {
    ($($bad:expr => $msg:expr;)*) => { $(if $bad { return Err($msg.into()); })* };
}
fn require_human(what: &str, repair: &str) -> Result<(), String> {
    let att = std::env::var_os("OPENMAX_HUMAN_ATTEST").is_some_and(|v| v == "1");
    check_rules! {
        std::env::var_os("OPENMAX_SESSION").is_some() =>
            format!("{what} is a human action: this process was started from an agent session; ask the user to run `{repair}`");
        !att && !io::stdin().is_terminal() =>
            format!("{what} is a human action and this process has no terminal; run `{repair}` from an interactive shell (automation a human runs may set OPENMAX_HUMAN_ATTEST=1)");
    }
    Ok(())
}
fn operation(c: &CliArgs) -> Result<Option<&'static str>, String> {
    let chk = ["--check", "--check --stdio"][usize::from(c.stdio)];
    let raw_ops = [
        (c.login.is_some(), "--login"),
        (c.logout.is_some(), "--logout"),
        (c.chatgpt.is_some(), "--chatgpt"),
        (c.spec.is_some(), "--spec"),
        (c.mcp_list, "--mcp-list"),
        (c.mcp_call, "--mcp-call"),
        (c.recall.is_some(), "--recall"),
        (c.replay.is_some(), "--replay"),
        (c.check, chk),
        (c.stdio && !c.check, "--stdio"),
        (c.print, "--print"),
        (c.subagent.is_some(), "--subagent"),
        (c.update, "--update"),
    ];
    let mut ops = raw_ops.into_iter().filter_map(|(on, f)| on.then_some(f));
    let operation = ops.next();
    if let (Some(a), Some(b)) = (operation, ops.next()) {
        return Err(format!(
            "{a} and {b} are separate operations; run them one at a time"
        ));
    }
    const SESS: &str = "chat --stdio --print";
    const RUNS: &str = "chat --stdio --print --subagent";
    const BG: &str = "--stdio --print --subagent";
    const MCP: &str = "--mcp-list --mcp-call";
    const JSON: &str = "--print --subagent --check --recall --replay --mcp-list";
    let (op, k) = (operation.unwrap_or("chat"), &c.keys);
    let opts = [
        (c.account.is_some(), "--account", "--chatgpt"),
        (c.trust_project, "--trust-project", RUNS),
        (c.permissions.is_some(), "--permissions", RUNS),
        (c.continue_session, "--continue", SESS),
        (c.session.is_some(), "--session", SESS),
        (k.model.is_some(), "--model", RUNS),
        (k.reasoning_effort.is_some(), "--effort", RUNS),
        (k.provider.is_some(), "--provider", RUNS),
        (k.base_url.is_some(), "--base-url", RUNS),
        (k.api_key.is_some(), "--api-key", RUNS),
        (k.context_tokens.is_some(), "--context-tokens", RUNS),
        (k.max_agent_tokens.is_some(), "--max-agent-tokens", BG),
        (
            k.max_agent_iterations.is_some(),
            "--max-agent-iterations",
            BG,
        ),
        (c.json, "--json", JSON),
        (c.run_examples, "--run-examples", "--check"),
        (c.all, "--all", "--check"),
        (c.mcp_timeout.is_some(), "--mcp-timeout", MCP),
        (c.worktree, "--worktree", "--subagent"),
        (c.readonly, "--readonly", "--subagent"),
        (c.second_look, "--second-look", "--print"),
        (c.check_effort.is_some(), "--check-effort", "--print"),
        (c.no_recovery, "--no-recovery", "--print"),
    ];
    for (on, flag, rd) in opts {
        if !on || rd.split(' ').any(|r| r == op) {
            continue;
        }
        return Err(match operation {
            Some(op) => format!("{op} does not use {flag}; run them separately"),
            None => {
                let ns: Vec<_> = rd.split(' ').filter(|&s| s != "chat").collect();
                let list = match ns.split_last() {
                    Some((last, rest)) if !rest.is_empty() => {
                        format!("{}, or {last}", rest.join(", "))
                    }
                    _ => ns.concat(),
                };
                format!("{flag} requires {list}")
            }
        });
    }
    if let Some(m) = c
        .permissions
        .as_deref()
        .filter(|m| config::ApprovalMode::parse(m).is_none())
    {
        return Err(format!(
            "--permissions takes auto, ask or readonly, not '{m}'"
        ));
    }
    if let Some(op) = operation.filter(|o| *o != "--print" && !c.prompts.is_empty()) {
        let hint = match op {
            "--stdio" => "; it reads commands on stdin",
            "--check --stdio" => "; it reads the stream on stdin",
            "--mcp-list" => "; the server's command goes after --",
            "--mcp-call" => "; the server's command goes after --, and the call on stdin",
            "--subagent" => "; the task is the one quoted argument after --subagent",
            _ => "",
        };
        return Err(format!(
            "{op} takes no other arguments (got '{}'){hint}",
            one_line(&c.prompts.join(" "))
        ));
    }
    let empty = |t: &Option<Option<String>>| {
        t.as_ref()
            .and_then(Option::as_ref)
            .is_some_and(|n| n.trim().is_empty())
    };
    let bad_to = c
        .mcp_timeout
        .is_some_and(|s| !(1..=mcp::MAX_TIMEOUT_SECS).contains(&s));
    let bad_cg = c
        .chatgpt
        .as_deref()
        .is_some_and(|a| !matches!(a, "login" | "logout" | "status" | "models"));
    check_rules! {
        c.second_look && c.prompts.len() > 1 => "--second-look checks one prompt; give a single -p";
        c.check_effort.is_some() && !c.second_look => "--check-effort requires --second-look";
        c.no_recovery && !c.second_look => "--no-recovery requires --second-look";
        operation == Some("--replay") && !c.json => "--replay prints the recorded JSON lines; add --json";
        matches!(operation, Some("--mcp-list" | "--mcp-call")) && c.mcp_server.as_ref().is_none_or(Vec::is_empty) =>
            format!("{op} needs the MCP server's command after --: openmax {op} -- <command> [args...]");
        c.subagent.as_deref().is_some_and(|t| t.trim().is_empty()) => "--subagent requires a non-empty task";
        c.subagent.is_some() && !c.worktree && !c.readonly =>
            "--subagent requires --worktree or --readonly; --worktree runs the child in a new git worktree and --readonly runs it in place without writes (-p runs a task in this tree)";
        bad_to => format!("--mcp-timeout takes 1 to {} seconds", mcp::MAX_TIMEOUT_SECS);
        k.base_url.is_some() && k.provider.is_some() =>
            "--provider and --base-url both choose the endpoint; a provider's base_url and key are in ~/.openmax/providers.json";
        k.api_key.is_some() && k.provider.is_some() =>
            "--provider and --api-key both choose the endpoint; a provider's base_url and key are in ~/.openmax/providers.json";
        empty(&c.login) => "--login takes a non-empty provider name";
        empty(&c.logout) => "--logout takes a non-empty provider name";
        bad_cg => "--chatgpt takes login, logout, status, or models";
    }
    key_flags(c).problem().map_or(Ok(operation), Err)
}
fn key_flags(cli: &CliArgs) -> config::KeyFlags {
    let tr = |v: &Option<String>| v.as_deref().map(|s| s.trim().to_string());
    let k = &cli.keys;
    config::KeyFlags {
        provider: tr(&k.provider),
        base_url: tr(&k.base_url),
        api_key: tr(&k.api_key),
        model: tr(&k.model),
        ..k.clone()
    }
}
fn settings_conflict(cli: &CliArgs, data_dir: &Path) -> Option<String> {
    if cli.keys.api_key.is_none() || cli.keys.base_url.is_some() {
        return None;
    }
    config::load(data_dir)
        .ok()
        .and_then(|f| key_flags(cli).conflict(&f))
}
fn spelling_hint(arg: &lexopt::Arg<'_>) -> Option<&'static str> {
    use lexopt::prelude::*;
    match arg {
        Long("resume") | Short('r') => {
            Some("use --continue for the latest session or --session <id> for a named session")
        }
        Long("max-rounds") => Some("use --max-agent-iterations <n> to cap rounds per turn"),
        Value(w) if w == "help" => Some("'help' is not a command"),
        Value(w) if w == "version" => {
            Some("'version' is not a command; use --version to see the version")
        }
        _ => None,
    }
}
#[cold]
fn usage_error(reason: impl std::fmt::Display) -> ! {
    eprintln!(
        "openmax: {}\nRun openmax --help to see the options.",
        one_line(&reason.to_string())
    );
    std::process::exit(2);
}
fn main() -> io::Result<ExitCode> {
    let cli = match parse_args_from(std::env::args_os().skip(1)) {
        Ok(a) => a,
        Err(_) if execution::lifeline(&std::env::args_os().skip(1).collect::<Vec<_>>()) => {
            return Ok(ExitCode::SUCCESS)
        }
        Err(e) => usage_error(e),
    };
    let op = operation(&cli).unwrap_or_else(|r| usage_error(r));
    hide_from_command_line(
        cli.prompt_words
            .iter()
            .chain(&cli.subagent)
            .chain(&cli.keys.api_key),
    );
    if let Some(file) = &cli.replay {
        let mut out = io::BufWriter::new(io::stdout().lock());
        std::process::exit(match sessions::replay_events(Path::new(file), &mut out) {
            Ok(()) => 0,
            Err(e) => {
                drop(out);
                eprintln!("openmax: {e}");
                1
            }
        });
    }
    if op == Some("--subagent") && cli.worktree {
        subagent::clear_repository_variables();
    }
    if op.is_none() {
        if let [w] = cli.prompt_words.as_slice() {
            if let Some(h) = spelling_hint(&lexopt::Arg::Value(w.into())) {
                usage_error(h);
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
    if let Some(s) = &cli.spec {
        if s == "usage" {
            print_usage_economics(&data_dir());
            std::process::exit(0);
        }
        match spec::render(s) {
            Some(t) => {
                println!("{t}");
                std::process::exit(0);
            }
            None => die(
                2,
                format!(
                    "unknown spec surface '{s}'; available: {}",
                    spec::SURFACES.join(", ")
                ),
            ),
        }
    }
    if cli.mcp_list || cli.mcp_call {
        let srv = cli.mcp_server.as_deref().unwrap_or_default();
        let to = Duration::from_secs(cli.mcp_timeout.unwrap_or(mcp::DEFAULT_TIMEOUT_SECS));
        std::process::exit(if cli.mcp_list {
            mcp::list(srv, to, cli.json)
        } else {
            mcp::call(srv, to)
        });
    }
    if cli.check && cli.stdio {
        std::process::exit(stdio::run_conformance());
    }
    if let Some(query) = &cli.recall {
        let (core, _rx, bad) = Core::read_only(data_dir());
        if let Some(r) = bad {
            eprintln!("openmax: {r}\n  searching history anyway: recall never reads settings, but every other command will refuse until this is fixed");
        }
        let rep = recall::recall(&core, &cwd(), query).unwrap_or_else(|e| die(2, e));
        if cli.json {
            println!(
                "{}",
                serde_json::to_string(&rep).unwrap_or_else(|_| "{}".into())
            );
        } else {
            print!("{}", recall::render(&rep));
        }
        std::process::exit(0);
    }
    if cli.check && !cli.run_examples {
        let (dir, proj) = (data_dir(), cwd());
        execution::reap_left_behind_groups(&dir, true);
        std::process::exit(run_check_sync(&proj, &dir, cli));
    }
}
#[cfg(target_os = "linux")]
fn hide_from_command_line<'a>(words: impl Iterator<Item = &'a String>) {
    let words: Vec<_> = words
        .map(|w| w.as_bytes())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return;
    }
    let range = std::fs::read_to_string("/proc/self/stat")
        .ok()
        .and_then(|st| {
            let mut f = st.rsplit_once(')')?.1.split_whitespace().skip(45);
            Some((
                f.next()?.parse::<usize>().ok()?,
                f.next()?.parse::<usize>().ok()?,
            ))
        });
    let Some((s, e)) = range.filter(|&(s, e)| s != 0 && e > s) else {
        return;
    };
    // SAFETY: [s, e) is the kernel-mapped argv block; single-threaded and args already read.
    let block = unsafe { std::slice::from_raw_parts_mut(s as *mut u8, e - s) };
    for w in block.split_mut(|b| *b == 0).skip(1) {
        if let Some(h) = hidden_part(w, &words) {
            w[h].fill(0);
        }
    }
}
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn hidden_part(word: &[u8], words: &[&[u8]]) -> Option<std::ops::Range<usize>> {
    if words.contains(&word) {
        return Some(0..word.len());
    }
    let val = word.strip_prefix(b"--")?.iter().position(|b| *b == b'=')? + 3;
    words.contains(&&word[val..]).then_some(val..word.len())
}
#[cfg(not(target_os = "linux"))]
fn hide_from_command_line<'a>(_: impl Iterator<Item = &'a String>) {}
const HEADLESS_WORKERS: usize = 2;
fn runtime_workers(cli: &CliArgs) -> Option<usize> {
    (cli.print || cli.stdio).then_some(HEADLESS_WORKERS)
}
fn runtime(granted: Option<&str>, workers: Option<usize>) -> tokio::runtime::Runtime {
    let mut b = tokio::runtime::Builder::new_multi_thread();
    if let Some(w) = workers {
        b.worker_threads(w);
    }
    b.enable_all()
        .build()
        .unwrap_or_else(|e| refuse(1, &format!("failed to start the runtime: {e}"), granted))
}
fn session(cli: CliArgs) -> io::Result<ExitCode> {
    let dir = data_dir();
    QUIT_UNREAD.store(true, Ordering::SeqCst);
    let (mut term, proj, quit) = hold_quit_signals(|| {
        let mut t = init_terminal()
            .unwrap_or_else(|e| refuse(1, &format!("failed to initialize terminal: {e}"), None));
        let proj = cwd();
        if let Err(e) = app::draw_shell(&mut t, &proj) {
            refuse(1, &format!("failed to draw the first frame: {e}"), None);
        }
        (t, proj, watch_quit_signals(true))
    });
    signal_keys(true);
    execution::reap_left_behind_groups(&dir, true);
    if let Some(r) = settings_conflict(&cli, &dir) {
        refuse(2, &r, None);
    }
    let ask = || {
        enable_mode(MODE_PASTE, crossterm::event::EnableBracketedPaste);
        let mode = ui::trust_card::ask(&mut term, &proj, crossterm::event::read)
            .unwrap_or_else(|e| refuse(1, &format!("failed to ask on the terminal: {e}"), None))
            .ok_or("project remains untrusted; run openmax again to choose a mode")?;
        trust::grant_trust(&dir, &proj, mode)?;
        app::draw_shell(&mut term, &proj)
            .map_err(|e| format!("failed to draw the first frame: {e}"))
    };
    let granted =
        ensure_project_trust(&cli, &dir, &proj, ask).unwrap_or_else(|e| refuse(3, &e, None));
    let (core, rx) = Core::new(dir).unwrap_or_else(|e| refuse(2, &e, granted.as_deref()));
    let notes =
        apply_endpoint_flags(&core, &cli).unwrap_or_else(|e| refuse(1, &e, granted.as_deref()));
    let granted = granted
        .into_iter()
        .chain(notes)
        .reduce(|a, b| format!("{a}\n{b}"));
    start_input();
    let rt = runtime(granted.as_deref(), None);
    let args = app::Args {
        continue_session: cli.continue_session,
        session: cli.session,
        prompt: cli.prompts.into_iter().next(),
        quit,
    };
    let (res, warn, sum) = rt.block_on(app::run(term, core.clone(), rx, args));
    let sum = if update::requested() {
        Default::default()
    } else {
        sum
    };
    restore_terminal();
    rt.block_on(open_max_core::chatgpt::finish_refreshes());
    let code = end_session(res, warn, granted);
    print_lines(&sum.head);
    drop(rt);
    print_lines(&leftover::exit_report(&leftover::left_after_exit(
        Duration::from_millis(50),
    )));
    print_lines(sum.resume.as_slice());
    match update::relaunch(&core) {
        Some(f) => Ok(ExitCode::from(u8::try_from(f).unwrap_or(1))),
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
    if QUIT_UNREAD.swap(false, Ordering::SeqCst) {
        signal_keys(false);
    }
}
#[cfg(unix)]
fn signal_keys(on: bool) {
    while_raw(&TERM_MODES, || unsafe {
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
    });
}
#[cfg(not(unix))]
fn signal_keys(_: bool) {}
async fn authenticate<F: std::future::Future<Output = Result<(), String>>>(
    run: impl FnOnce(PathBuf) -> F,
) -> ExitCode {
    let quit = watch_quit_signals(false);
    let res = tokio::select! { r = run(data_dir()) => Some(r), _ = quit.notified() => None };
    open_max_core::chatgpt::finish_refreshes().await;
    match res {
        _ if signalled() => ExitCode::from(quit_status() as u8),
        Some(Ok(())) => ExitCode::SUCCESS,
        Some(Err(e)) => {
            eprintln!("openmax: {e}");
            ExitCode::from(1)
        }
        None => ExitCode::from(quit_status() as u8),
    }
}
fn data_dir() -> PathBuf {
    default_data_dir().unwrap_or_else(|r| refuse(2, r, None))
}
pub(crate) fn cwd() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}
fn die(code: i32, msg: impl std::fmt::Display) -> ! {
    eprintln!("openmax: {msg}");
    std::process::exit(code);
}
async fn run(mut cli: CliArgs) -> io::Result<ExitCode> {
    let req = cli
        .login
        .as_ref()
        .map(|t| (setup::Action::Login, t.as_deref(), "--login"))
        .or_else(|| {
            cli.logout
                .as_ref()
                .map(|t| (setup::Action::Logout, t.as_deref(), "--logout"))
        });
    if let Some((action, target, flag)) = req {
        let ok = if std::env::var_os("OPENMAX_SESSION").is_none() && !setup::has_terminal() {
            Err(format!("no terminal for provider setup. Run `openmax {flag}` in a terminal.\nFor unattended setup with files or flags, see docs/unattended.md: Set up state and the model."))
        } else {
            require_human(
                "changing provider authentication",
                &format!("openmax {flag}"),
            )
        };
        if let Err(e) = ok {
            die(3, e);
        }
        let code = authenticate(|dir| async move {
            match Box::pin(setup::run(&dir, action, target)).await? {
                Some((p, m)) => setup::select_unless_chosen(&dir, &p, &m),
                None => Ok(()),
            }
        })
        .await;
        return Ok(code);
    }
    if cli.update {
        let code = u8::try_from(Box::pin(update::run(&data_dir())).await).unwrap_or(1);
        return Ok(ExitCode::from(code));
    }
    if let Some(act) = &cli.chatgpt {
        if matches!(act.as_str(), "login" | "logout") {
            let cmd = format!("openmax --chatgpt {act}");
            if let Err(e) = require_human("changing ChatGPT authentication", &cmd) {
                die(3, e);
            }
        }
        let acct = cli.account.as_deref().unwrap_or("main");
        return Ok(authenticate(|dir: PathBuf| async move {
            let mut wait = std::future::pending();
            chatgpt::run(&dir, act, acct, &mut chatgpt::print, &mut wait).await
        })
        .await);
    }
    let (dir, proj) = (data_dir(), cwd());
    execution::reap_left_behind_groups(&dir, true);
    if cli.check {
        std::process::exit(run_check(&proj, &dir, &cli).await);
    }
    if let Some(r) = settings_conflict(&cli, &dir) {
        die(2, r);
    }
    let ask = || prompt_trust(&mut io::stdin().lock(), &mut io::stderr(), &dir, &proj);
    match ensure_project_trust(&cli, &dir, &proj, ask) {
        Ok(Some(g)) => eprintln!("{g}"),
        Ok(None) => {}
        Err(e) => die(3, e),
    }
    if let Some(code) = exit_after_grant(&cli, io::stdout().is_terminal()) {
        if !io::stdout().is_terminal() {
            eprintln!("openmax: stdout is not a terminal, so no session was started");
        }
        std::process::exit(code);
    }
    let (core, rx) = Core::new(dir).unwrap_or_else(|e| die(2, e));
    apply_endpoint_flags(&core, &cli)
        .unwrap_or_else(|e| die(1, e))
        .iter()
        .for_each(|l| eprintln!("{l}"));
    let unattended = cli.stdio || cli.print || cli.subagent.is_some();
    if unattended {
        let ep = providers::resolve(&core.settings.lock().unwrap(), &core.data_dir)
            .unwrap_or_else(|e| die(2, e));
        if let Some(eff) = cli.check_effort {
            let v = providers::validate_reasoning_effort(&ep.base_url, ep.wire_api, &ep.model, eff);
            if let Err(e) = v {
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
            let o = subagent::Options {
                worktree: cli.worktree,
                readonly: cli.readonly,
                json: cli.json,
            };
            subagent::run(core, rx, &proj, task, o, quit.clone()).await
        } else if cli.stdio {
            let a = stdio::StdioArgs {
                continue_session: cli.continue_session,
                session: cli.session,
                quit: quit.clone(),
            };
            stdio::run(core, rx, a).await
        } else {
            let check_options = check::CheckOptions {
                effort: cli.check_effort,
                recovery: !cli.no_recovery,
            };
            let a = headless::HeadlessArgs {
                prompts: cli.prompts,
                project: proj.clone(),
                continue_session: cli.continue_session,
                session: cli.session,
                json: cli.json,
                second_look: cli.second_look,
                check_options,
                internal_checker: false,
                quit: quit.clone(),
            };
            headless::run(core, rx, a).await
        };
        if cli.stdio || cli.print {
            execution::kill_process_groups();
        }
        open_max_core::chatgpt::finish_refreshes().await;
        std::process::exit([code, quit_status()][usize::from(stopped_by_a_signal())]);
    }
    let term =
        init_terminal().unwrap_or_else(|e| die(1, format!("failed to initialize terminal: {e}")));
    start_input();
    let a = app::Args {
        continue_session: cli.continue_session,
        session: cli.session,
        prompt: None,
        quit,
    };
    let (res, warn, sum) = app::run(term, core, rx, a).await;
    restore_terminal();
    execution::kill_process_groups();
    open_max_core::chatgpt::finish_refreshes().await;
    let code = end_session(res, warn, None);
    print_lines(&sum.head);
    print_lines(sum.resume.as_slice());
    code
}
fn print_lines(lines: &[String]) {
    for l in lines {
        let _ = writeln!(io::stderr(), "{l}");
    }
}
#[inline(never)]
fn prepare_print_prompts(prompts: &mut Vec<String>) {
    if let Err(e) = read_print_input(prompts) {
        die(2, format!("reading the --print prompt from stdin: {e}"));
    }
    if prompts.iter().all(|p| p.trim().is_empty()) {
        usage_error("--print requires a prompt; pass one after -p or pipe it on stdin");
    }
}
fn read_print_input(prompts: &mut Vec<String>) -> io::Result<()> {
    use io::Read;
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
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
        if unsafe { libc::poll(&mut fd, 1, 3000) } == 0 {
            eprintln!("openmax: waiting for piped input; close the pipe or rerun with </dev/null to skip stdin");
        }
    } else if kind != libc::S_IFREG {
        return Ok(());
    }
    let mut input = Vec::new();
    io::stdin().take(MAX_BYTES + 1).read_to_end(&mut input)?;
    let bad = |m| io::Error::new(io::ErrorKind::InvalidData, m);
    if input.len() as u64 > MAX_BYTES {
        return Err(bad("input exceeds 8 MiB; send less data"));
    }
    if !input.is_empty() {
        let s = String::from_utf8(input).map_err(|_| bad("stream did not contain valid UTF-8"))?;
        match prompts.first_mut() {
            Some(first) => {
                first.push_str("\n\n");
                first.push_str(&s);
            }
            None => prompts.push(s),
        }
    }
    Ok(())
}
fn withheld_key_notice(p: &Path, has_env_key: bool) -> String {
    let p = p.display();
    if has_env_key {
        format!("openmax: the api_key in {p} is for the server its base_url names, and --base-url names another; this run uses OPENMAX_API_KEY from the environment instead")
    } else {
        format!("openmax: this run sends no api_key: the one in {p} is for the server its base_url names, and --base-url names another; pass --api-key to send one")
    }
}
fn apply_endpoint_flags(core: &Core, cli: &CliArgs) -> Result<Vec<String>, String> {
    let mut flags = key_flags(cli);
    let sub_eff = cli
        .subagent
        .as_ref()
        .and_then(|_| flags.reasoning_effort.take());
    let ap = core
        .apply_key_flags(&flags)
        .map_err(|e| format!("cannot write settings: {e}"))?;
    if let Some(eff) = sub_eff {
        core.set_reasoning_effort(eff, false)?;
    }
    let path = config::settings_path(&core.data_dir);
    let p = path.display();
    let mut lines = Vec::new();
    if !ap.written.is_empty() {
        lines.push(format!("openmax: wrote {} to {p}", ap.written.join(", ")));
    }
    if !ap.overridden.is_empty() {
        let ov = ap.overridden.join(", ");
        lines.push(format!("openmax: for this run only, the command line sets {ov}; they were not written to {p}, so save them there to keep them"));
    }
    if ap.withheld_key {
        let env_key = std::env::var("OPENMAX_API_KEY").is_ok_and(|v| !v.trim().is_empty());
        lines.push(withheld_key_notice(&path, env_key));
    }
    if let Some(flag) = cli.keys.context_tokens {
        if let Ok(ep) = providers::resolve(&core.settings.lock().unwrap(), &core.data_dir) {
            if flag != ep.context_tokens {
                let (pr, m, n) = (
                    ep.provider.as_deref().unwrap_or_default(),
                    ep.model,
                    ep.context_tokens,
                );
                lines.push(format!("openmax: --context-tokens {flag} is not this run's window: provider '{pr}' gives model {m} {n} tokens in ~/.openmax/providers.json, which wins"));
            }
        }
    }
    Ok(lines)
}
fn start_input() {
    let _ = crossterm::event::poll(Duration::ZERO);
    enable_mode(MODE_PASTE, crossterm::event::EnableBracketedPaste);
    enable_mode(MODE_MOUSE, app::EnableMouseTracking);
    enable_mode(MODE_FOCUS, crossterm::event::EnableFocusChange);
}
fn end_session(
    res: io::Result<()>,
    warn: Vec<String>,
    granted: Option<String>,
) -> io::Result<ExitCode> {
    restore_terminal();
    if let Some(line) = granted {
        let _ = writeln!(io::stderr(), "{line}");
    }
    let res = finish_tui(res, warn, &mut io::stderr());
    if signalled() {
        if let Err(e) = &res {
            let _ = writeln!(io::stderr(), "openmax: {e}");
        }
        return Ok(ExitCode::from(quit_status() as u8));
    }
    res.map(|()| ExitCode::SUCCESS)
}
fn finish_tui(res: io::Result<()>, warn: Vec<String>, err: &mut impl Write) -> io::Result<()> {
    for w in warn {
        let _ = writeln!(err, "openmax: warning: {}", one_line(&w));
    }
    res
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
const STATUS_CLEAR: &[u8] = b"\x1b]7501;state=clear\x07";
fn enable_mode(mode: u8, cmd: impl crossterm::Command) {
    TERM_MODES.fetch_or(mode, Ordering::SeqCst);
    let _ = execute!(io::stdout(), cmd);
}
fn enable_keyboard_enhancement() {
    static SPEAKS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let ok = *SPEAKS
        .get_or_init(|| crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false));
    if !ok {
        return;
    }
    let mut out = io::stdout().lock();
    if TERM_MODES.load(Ordering::SeqCst) & MODE_ALT_SCREEN != 0 {
        TERM_MODES.fetch_or(MODE_KEYBOARD, Ordering::SeqCst);
        let _ = execute!(
            out,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
}
fn restore_terminal() {
    let mut out = io::stdout().lock();
    if write_restore(&mut out, &TERM_MODES) & MODE_RAW != 0 {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}
fn write_restore<W: Write>(out: &mut W, modes: &AtomicU8) -> u8 {
    use crossterm::cursor::Show;
    use crossterm::event::{DisableBracketedPaste, DisableFocusChange};
    use crossterm::terminal::{EndSynchronizedUpdate, LeaveAlternateScreen};
    let on = modes.swap(0, Ordering::SeqCst);
    macro_rules! q {
        ($m:expr => $($c:expr),+) => { if on & $m != 0 { let _ = queue!(out, $($c),+); } };
    }
    q!(MODE_ALT_SCREEN => EndSynchronizedUpdate, Show);
    q!(MODE_FOCUS => DisableFocusChange);
    q!(MODE_MOUSE => app::DisableMouseTracking);
    q!(MODE_PASTE => DisableBracketedPaste);
    q!(MODE_KEYBOARD => PopKeyboardEnhancementFlags);
    q!(MODE_ALT_SCREEN => LeaveAlternateScreen);
    if on & MODE_TITLE != 0 {
        // The terminal keeps no status for a program that has left it.
        let _ = out.write_all(STATUS_CLEAR);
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
fn write_nonblocking_stdout(mut bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    unsafe {
        let orig = libc::fcntl(libc::STDOUT_FILENO, libc::F_GETFL);
        if orig < 0 {
            return;
        }
        let nb = (orig & libc::O_NONBLOCK) != 0;
        let tog =
            !nb && libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, orig | libc::O_NONBLOCK) == 0;
        if nb || tog {
            while !bytes.is_empty() {
                let n = libc::write(libc::STDOUT_FILENO, bytes.as_ptr().cast(), bytes.len());
                if n > 0 {
                    bytes = &bytes[n as usize..];
                } else if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
                {
                    break;
                }
            }
        }
        if tog {
            let _ = libc::fcntl(libc::STDOUT_FILENO, libc::F_SETFL, orig);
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
fn set_sigaction(number: libc::c_int, handler: libc::sighandler_t, flags: libc::c_int) -> bool {
    unsafe {
        let mut act: libc::sigaction = std::mem::zeroed();
        act.sa_sigaction = handler;
        libc::sigemptyset(&mut act.sa_mask);
        act.sa_flags = flags;
        libc::sigaction(number, &act, std::ptr::null_mut()) == 0
    }
}
#[cfg(unix)]
fn cleanup_failed_signal_watcher(installed: &[libc::c_int], rfd: libc::c_int, wfd: libc::c_int) {
    QUIT_PIPE_WRITE.store(-1, Ordering::Release);
    for &n in installed {
        set_sigaction(n, libc::SIG_DFL, 0);
    }
    unsafe {
        libc::close(rfd);
        libc::close(wfd);
    }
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
    unsafe {
        let (saved, b) = (errno.map(|p| *p), sig as u8);
        let _ = libc::write(fd, (&b as *const u8).cast(), 1);
        if let (Some(p), Some(v)) = (errno, saved) {
            *p = v;
        }
    }
}
#[cfg(unix)]
#[inline(always)]
fn errno_ptr() -> Option<*mut libc::c_int> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    return Some(unsafe { libc::__errno_location() });
    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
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
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return None;
    }
    #[cfg(not(target_os = "linux"))]
    unsafe {
        if libc::pipe(fds.as_mut_ptr()) != 0 {
            return None;
        }
        for fd in fds {
            let _ = libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC);
        }
    }
    unsafe {
        let fl = libc::fcntl(fds[1], libc::F_GETFL);
        if fl >= 0 {
            let _ = libc::fcntl(fds[1], libc::F_SETFL, fl | libc::O_NONBLOCK);
        }
    }
    Some((fds[0], fds[1]))
}
#[cfg(unix)]
fn read_quit_signal(fd: libc::c_int) -> Option<libc::c_int> {
    let mut b = 0u8;
    loop {
        let n = unsafe { libc::read(fd, (&mut b as *mut u8).cast(), 1) };
        if n == 1 {
            return Some(libc::c_int::from(b));
        }
        if n == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return None;
        }
    }
}
#[cfg(unix)]
fn watch_quit_signals(tui: bool) -> Arc<Notify> {
    let quit = Arc::new(Notify::new());
    let weak = Arc::downgrade(&quit);
    let Some((rfd, wfd)) = open_signal_pipe() else {
        return quit;
    };
    QUIT_PIPE_WRITE.store(wfd, Ordering::Release);
    let h = quit_signal_handler as *const () as libc::sighandler_t;
    let inst: Vec<_> = QUIT_SIGNALS
        .into_iter()
        .filter(|&n| !ignored(n) && set_sigaction(n, h, libc::SA_RESTART))
        .collect();
    if inst.is_empty() {
        cleanup_failed_signal_watcher(&inst, rfd, wfd);
        return quit;
    }
    let spawned = std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let Some(first) = read_quit_signal(rfd) else {
                unsafe { libc::close(rfd) };
                return;
            };
            let last = match weak
                .upgrade()
                .filter(|_| !QUIT_UNREAD.load(Ordering::SeqCst))
            {
                Some(q) => {
                    QUIT_SIGNAL.store(first, Ordering::SeqCst);
                    q.notify_one();
                    drop(q);
                    match read_quit_signal(rfd) {
                        Some(second) => second,
                        None => {
                            unsafe { libc::close(rfd) };
                            return;
                        }
                    }
                }
                None => first,
            };
            force_exit_on_signal(tui, last);
        });
    if spawned.is_err() {
        cleanup_failed_signal_watcher(&inst, rfd, wfd);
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
    unsafe {
        let (mut held, mut mask): (libc::sigset_t, libc::sigset_t) =
            (std::mem::zeroed(), std::mem::zeroed());
        libc::sigemptyset(&mut held);
        QUIT_SIGNALS.iter().for_each(|&s| {
            libc::sigaddset(&mut held, s);
        });
        let ok = libc::pthread_sigmask(libc::SIG_BLOCK, &held, &mut mask) == 0;
        let val = f();
        if ok {
            libc::pthread_sigmask(libc::SIG_SETMASK, &mask, std::ptr::null_mut());
        }
        val
    }
}
#[cfg(unix)]
fn ignored(sig: libc::c_int) -> bool {
    unsafe {
        let mut cur: libc::sigaction = std::mem::zeroed();
        libc::sigaction(sig, std::ptr::null(), &mut cur) == 0 && cur.sa_sigaction == libc::SIG_IGN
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
        .and_then(|s| s.parse().ok())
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
    let (tx, rx) = tokio::sync::oneshot::channel();
    let _ = std::thread::Builder::new()
        .name("stop-deadline".into())
        .spawn(move || {
            std::thread::sleep(at.saturating_duration_since(Instant::now()));
            let _ = tx.send(());
        });
    rx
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
    let mut exp = stop_by.map(deadline);
    loop {
        tokio::select! {
            biased;
            done = &mut work => return Some(done.unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()))),
            _ = &mut quit, if exp.is_none() => {
                let by = Instant::now() + stop_settle();
                *stop_by = Some(by);
                exp = Some(deadline(by));
            }
            _ = wait_opt(&mut exp), if exp.is_some() => return None,
        }
    }
}
pub(crate) async fn discard_empty_session(
    core: &Arc<Core>,
    sid: &str,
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
    let hist = Arc::new(std::sync::OnceLock::new());
    let (c, id, h) = (core.clone(), sid.to_string(), hist.clone());
    let job = tokio::task::spawn_blocking(move || {
        if *h.get_or_init(|| sessions::backed(&c, &id)) {
            return Ok(());
        }
        if past {
            return Err(stopped());
        }
        sessions::discard_if_empty(&c, &id)
            .map(|_| ())
            .map_err(|e| sessions::refusal_with_repair(&c, e))
    });
    let quit = quit.notified();
    tokio::pin!(job, quit);
    let mut exp = if past {
        Some(deadline(Instant::now() + HISTORY_CHECK_WAIT))
    } else {
        stop_by.map(deadline)
    };
    let kept = loop {
        tokio::select! {
            j = &mut job => break j.unwrap_or_else(|e| Err(e.to_string())),
            _ = &mut quit, if exp.is_none() => exp = Some(deadline(Instant::now() + stop_settle())),
            _ = wait_opt(&mut exp), if exp.is_some() => break match hist.get() {
                Some(true) => Ok(()),
                Some(false) => Err(stopped()),
                None => {
                    let dl = stop_settle();
                    eprintln!("openmax: warning: the session {sid} stays indexed and may be empty: the stop's {dl:?} deadline passed before it could be checked");
                    return;
                }
            },
        }
    };
    if let Err(e) = kept {
        eprintln!(
            "openmax: warning: the empty session {sid} stays indexed: {}",
            one_line(&e)
        );
    }
}
fn init_terminal() -> io::Result<ui::transcript::Term> {
    install_panic_restore(std::thread::current().id(), restore_terminal);
    let enter = || -> io::Result<()> {
        enter_raw_mode(&TERM_MODES, crossterm::terminal::enable_raw_mode)?;
        TERM_MODES.fetch_or(MODE_TITLE | MODE_ALT_SCREEN, Ordering::SeqCst);
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[22;0t").and_then(|_| out.flush());
        execute!(out, crossterm::terminal::EnterAlternateScreen)
    };
    let make = |()| {
        ratatui::Terminal::new(ui::screen::ShadowBackend::new(FrameWriter::new(
            io::stdout(),
            256 * 1024,
        )))
    };
    enter().and_then(make).inspect_err(|_| restore_terminal())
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
    fn new(inner: W, cap: usize) -> Self {
        Self(Some(io::BufWriter::with_capacity(cap, inner)))
    }
    fn buf(&mut self) -> &mut io::BufWriter<W> {
        self.0.as_mut().expect("writer present until drop")
    }
}
impl<W: Write> Write for FrameWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if std::thread::panicking() {
            Ok(buf.len())
        } else {
            self.buf().write(buf)
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        if std::thread::panicking() {
            if let Some(w) = self.0.take() {
                let cap = w.capacity();
                self.0 = Some(io::BufWriter::with_capacity(cap, w.into_parts().0));
            }
            return Ok(());
        }
        let b = self.buf().buffer();
        if b.starts_with(b"\x1b[?2026h") && !b.ends_with(b"\x1b[?2026l") {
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
fn json_rows(fs: &[doctor::Finding]) -> Vec<serde_json::Value> {
    fs.iter()
        .map(|f| check_json_row(f.kind, &f.path, f.status.as_str(), f.status.summary()))
        .collect()
}
fn print_check_rows(fs: &[doctor::Finding], project: &Path, all: bool) {
    let (rows, sum) = if all {
        (fs.iter().collect(), None)
    } else {
        doctor::default_report(fs)
    };
    rows.into_iter()
        .for_each(|f| println!("{}", check_row(f, project)));
    if let Some(s) = sum {
        println!("{s}");
    }
}
fn print_check_warnings(fs: &[doctor::Finding]) {
    if doctor::has_warnings(fs) {
        println!("\nwarn lines are files the agent loop never reads, or reads but cannot act on as written. They do not fail this check.");
    }
}
fn run_check_sync(project: &Path, data_dir: &Path, cli: &CliArgs) -> i32 {
    let f = if cli.json {
        doctor::check(project, data_dir)
    } else {
        doctor::check_for_report(project, data_dir)
    };
    if cli.json {
        println!("{}", serde_json::Value::Array(json_rows(&f)));
    } else if f.is_empty() {
        println!("no extension files found (tools, skills, templates, hooks, permissions, providers, settings)");
    } else {
        print_check_rows(&f, project, cli.all);
        print_check_warnings(&f);
    }
    i32::from(doctor::has_errors(&f))
}
async fn run_check(project: &Path, data_dir: &Path, cli: &CliArgs) -> i32 {
    let f = if cli.json {
        doctor::check(project, data_dir)
    } else {
        doctor::check_for_report(project, data_dir)
    };
    let (mut failed, mut ran) = (doctor::has_errors(&f), 0usize);
    if !cli.json {
        print_check_rows(&f, project, cli.all);
    }
    let res = doctor::run_examples(project, data_dir, |v| {
        ran += 1;
        failed |= v.result.is_err();
        if !cli.json {
            println!("{}", example_row(v));
            let _ = io::stdout().flush();
        }
    })
    .await;
    execution::kill_process_groups();
    if cli.json {
        let mut arr = json_rows(&f);
        match res {
            Ok(vs) => {
                for v in vs {
                    let (st, msg) = match &v.result {
                        Ok(()) => ("ok", format!("example for '{}' ran", v.tool)),
                        Err(r) => ("err", r.clone()),
                    };
                    arr.push(check_json_row("example", &v.path, st, &msg));
                }
            }
            Err(r) => {
                failed = true;
                arr.push(check_json_row("example", project, "err", &r));
            }
        }
        println!("{}", serde_json::Value::Array(arr));
        return i32::from(failed);
    }
    match res {
        Err(r) => {
            println!(
                "{}",
                one_line(&format!("err  example     {}  {r}", project.display()))
            );
            failed = true;
        }
        Ok(_) if ran == 0 => {
            let bad = f
                .iter()
                .filter(|x| x.kind == "tool" && matches!(x.status, doctor::Status::Err(_)))
                .count();
            if bad == 0 {
                println!("no tool declares an [example]");
            } else {
                println!("no tool declares a runnable [example] ({bad} tool file(s) failed to load; see the err lines above)");
            }
        }
        Ok(_) => {}
    }
    print_check_warnings(&f);
    i32::from(failed)
}
fn print_usage_economics(data_dir: &Path) {
    let proj = cwd();
    let reg = registry::Registry::build(data_dir, &proj);
    let usage = sessions::load_extension_usage(data_dir, &proj).unwrap_or_default();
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
    let exts: Vec<_> = reg
        .tools
        .iter()
        .filter(|s| matches!(s.kind, registry::ToolKind::External(_)))
        .collect();
    let cap = config::load(data_dir).map_or(prompt::MIN_AGENTS_MD_BYTES, |s| {
        prompt::agents_md_cap(&s, data_dir)
    });
    let trusted = trust::is_trusted(data_dir, &proj) == Ok(true);
    let (_, bd) = prompt::system_prompt_with_breakdown_for_trust(&proj, &reg, cap, trusted);
    let sc = reg.tool_schemas_wire().len();
    let tot = bd.components.iter().map(|(_, c)| *c).sum::<usize>() + sc;
    println!("frozen prompt prefix (paid on every request):");
    for (n, c) in &bd.components {
        let n = one_line(&ui::text::strip_escapes(n));
        println!("  {n:<26} {c:>7} chars  ~{} tok", c / 4);
    }
    println!("  {:<26} {sc:>7} chars  ~{} tok", "tool schemas", sc / 4);
    println!("  {:<26} {tot:>7} chars  ~{} tok  total\n", "", tot / 4);
    if exts.is_empty() && reg.skills.is_empty() && bd.memory.is_empty() {
        println!("no tool or skill extensions installed, and no memory note is in the frozen index; the frozen prefix above is the harness base plus any AGENTS.md and layout map (faded or byte-capped memory notes may still be on disk: openmax --recall searches them).");
        return;
    }
    let row = |n: &str, k: &str, c: usize, e: Option<&sessions::UsageEntry>| {
        let n = one_line(&ui::text::strip_escapes(n));
        let (ca, ok, er, ls) = e.map_or(("-".into(), "-".into(), "-".into(), "-".into()), |e| {
            (
                e.calls.to_string(),
                e.ok.to_string(),
                e.err.to_string(),
                ago(e.last_used),
            )
        });
        println!("{n:<24} {k:<6} {c:>12} {ca:>7} {ok:>5} {er:>5} {ls:>10}");
    };
    println!("extension                kind   prompt_chars   calls    ok   err  last_used");
    let empty = sessions::UsageEntry::default();
    for s in &exts {
        let v = serde_json::json!({"type": "function", "function": {"name": s.name, "description": s.description, "parameters": s.parameters}});
        let u = usage.tools.get(&s.name).unwrap_or(&empty);
        row(&s.name, "tool", v.to_string().len(), Some(u));
    }
    let mut capped = 0usize;
    let sk_costs = prompt::skill_index_costs(&proj, &reg.skills);
    for (sk, (_, c)) in reg.skills.iter().zip(sk_costs) {
        capped += usize::from(c == 0);
        row(
            &sk.name,
            "skill",
            c,
            Some(usage.skills.get(&sk.name).unwrap_or(&empty)),
        );
    }
    for (n, c) in &bd.memory {
        row(n, "memory", *c, None);
    }
    println!("\nprompt_chars are paid on every request while the extension is installed.\n{} recorded calls total. Delete what you do not use.", usage.total_calls);
    if capped > 0 {
        println!("{capped} skill(s) show 0 prompt_chars: past the index byte cap, so not in the frozen prompt and free until others shrink; the agent cannot see them either (openmax --check names them).");
    }
    if reg.skills_omitted > 0 {
        println!("{} more skill(s) were discovered beyond the {}-skill index cap: not listed, not indexed, and costing nothing.", reg.skills_omitted, skills::MAX_SKILLS);
    }
}
fn exit_after_grant(cli: &CliArgs, stdout_tty: bool) -> Option<i32> {
    let wants =
        cli.continue_session || !cli.prompts.is_empty() || key_flags(cli) != Default::default();
    let ends = (cli.trust_project || cli.permissions.is_some())
        && !(cli.print || cli.stdio || cli.subagent.is_some())
        && !(stdout_tty && (cli.trust_project || wants));
    ends.then_some(i32::from(wants))
}
fn ensure_project_trust(
    cli: &CliArgs,
    data_dir: &Path,
    project: &Path,
    ask: impl FnOnce() -> Result<(), String>,
) -> Result<Option<String>, String> {
    use open_max_core::{config::ApprovalMode, doctor::trust_command};
    let sel = |m: Option<ApprovalMode>| {
        m.map_or(String::new(), |m| format!(" --permissions {}", m.as_str()))
    };
    let perms = cli.permissions.as_deref().and_then(ApprovalMode::parse);
    let trusted = trust::is_trusted(data_dir, project)?;
    if cli.trust_project && !(trusted && perms.is_some()) {
        require_human("a trust grant", &(trust_command(project) + &sel(perms)))?;
        match trust::grant_trust(data_dir, project, perms.unwrap_or(ApprovalMode::Auto))? {
            (r, Some(m)) => return Ok(Some(format!("openmax: trusted project {} in {} mode (change it with /permissions)", r.display(), m.as_str()))),
            (r, None) if perms.is_none() => return Ok(Some(format!("openmax: project {} was already trusted; its approval mode is unchanged (change it with /permissions)", r.display()))),
            _ => {}
        }
    }
    if let Some(m) = perms.filter(|_| trusted || cli.trust_project) {
        let repair = format!(
            "cd {} && openmax{}",
            doctor::shell_quote(project),
            sel(Some(m))
        );
        require_human("selecting an approval mode", &repair)?;
        let (r, changed) = trust::set_approval_mode(data_dir, project, m)?;
        let (rd, ms) = (r.display(), m.as_str());
        let msg = if changed {
            format!("openmax: saved {ms} mode for project {rd}")
        } else {
            format!("openmax: project {rd} was already in {ms} mode; nothing changed")
        };
        return Ok(Some(msg));
    }
    if trusted {
        return Ok(None);
    }
    let non_tty = perms.is_some()
        || std::env::var_os("OPENMAX_SESSION").is_some()
        || cli.print
        || cli.stdio
        || cli.subagent.is_some()
        || !io::stdin().is_terminal();
    check_rules! {
        non_tty => format!("project {} is not trusted; inspect it, then trust it once from a terminal with `{}{}`", project.display(), trust_command(project), sel(perms.filter(|m| *m != ApprovalMode::Auto)));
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
    const MSG: &str =
        "Open Max can execute repository code with your user authority.\nTrust project ";
    const TAIL: &str = "?\n  y  yes, in auto mode: tools and extensions run without asking (deny rules and hooks still apply)\n  a  yes, in ask mode: mutating calls wait for your approval\n  r  yes, in readonly mode: mutating calls are refused\n  N  no\nThe mode is saved for this project; change it later with /permissions.\n[y/a/r/N] ";
    let shown = one_line(&ui::text::strip_escapes(&project.display().to_string()));
    write!(prompt, "{MSG}{shown}{TAIL}")
        .and_then(|()| prompt.flush())
        .map_err(|e| e.to_string())?;
    let mut ans = String::new();
    input.read_line(&mut ans).map_err(|e| e.to_string())?;
    let mode = match ans.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalMode::Auto,
        "a" | "ask" => ApprovalMode::Ask,
        "r" | "readonly" => ApprovalMode::Readonly,
        _ => return Err("project remains untrusted".into()),
    };
    trust::grant_trust(data_dir, project, mode)?;
    Ok(())
}
fn check_row(f: &doctor::Finding, project: &Path) -> String {
    let p = doctor::report_path(&f.path, project);
    let (k, p) = (f.kind, p.display());
    let row = match &f.status {
        doctor::Status::Ok(s) => format!("ok   {k:<11} {p}  ({s})"),
        doctor::Status::Warn(r) => format!("warn {k:<11} {p}  {r}"),
        doctor::Status::Err(r) => format!("err  {k:<11} {p}  {r}"),
    };
    one_line(&row)
}
fn example_row(v: &doctor::ExampleVerdict) -> String {
    let row = match &v.result {
        Ok(()) => format!("ok   example     {}", v.tool),
        Err(r) => format!("err  example     {}  {r}", v.tool),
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
            let res = if fail {
                Err(io::Error::other("x"))
            } else {
                Ok(())
            };
            let mut err = Vec::new();
            assert_eq!(finish_tui(res, vec!["w".into()], &mut err).is_err(), fail);
            assert_eq!(err, b"openmax: warning: w\n");
        }
        use open_max_core::doctor::{ExampleVerdict, Finding, Status};
        let clean = |s: &str| {
            s.chars()
                .all(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        };
        let f = Finding {
            kind: "tool",
            path: "a\n\u{2028}\x1b[31m.t".into(),
            status: Status::Err("b\r\nc".into()),
        };
        let ev = ExampleVerdict {
            tool: "a\nb".into(),
            path: "/t".into(),
            result: Err("e\n\x1b[31mb".into()),
        };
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

        let cases = [
            ("y\n", Some(M::Auto)),
            ("a\n", Some(M::Ask)),
            ("r\n", Some(M::Readonly)),
            ("\n", None),
        ];
        for (ans, want) in cases {
            let d = test_temp_dir("openmax-tp");
            let (data, proj) = (d.join("d"), d.join("p"));
            std::fs::create_dir_all(&proj).unwrap();
            let r = prompt_trust(&mut ans.as_bytes(), &mut Vec::new(), &data, &proj);
            let ok = trust::is_trusted(&data, &proj).unwrap();
            assert_eq!((r.is_ok(), ok), (want.is_some(), want.is_some()));
            if let Some(m) = want {
                assert_eq!(
                    open_max_core::state::Core::new(data)
                        .unwrap()
                        .0
                        .approval_mode(&proj),
                    m
                );
            }
            let _ = std::fs::remove_dir_all(d);
        }

        let sink = Sink::default();
        FrameWriter::new(sink.clone(), 1024)
            .write_all(b"ok")
            .unwrap();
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
        let all = MODE_RAW
            | MODE_TITLE
            | MODE_ALT_SCREEN
            | MODE_KEYBOARD
            | MODE_PASTE
            | MODE_MOUSE
            | MODE_FOCUS;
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
        assert_eq!(
            (unclaimed, TERM_MODES.load(Ordering::SeqCst)),
            (MODE_RAW, 0)
        );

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
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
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
        let c = spawn_self(
            "tests::sigterm_reaches_the_quit_after_the_starting_runtime_is_gone",
            K,
        );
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
        let c = spawn_self(
            "tests::sigterm_exits_at_once_after_the_event_loop_is_gone",
            K,
        );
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
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_BLOCK, &st, std::ptr::null_mut()),
                    0
                );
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
                assert_eq!(
                    libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut m),
                    0
                );
                let pair = (
                    libc::sigismember(&m, libc::SIGTERM),
                    libc::sigismember(&m, libc::SIGUSR2),
                );
                assert_eq!(pair, (1, 0));
            }
            return;
        }
        let c = spawn_self(
            "tests::a_signal_held_back_until_its_watcher_starts_reaches_the_quit",
            K,
        );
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
        let c = spawn_self(
            "tests::second_quit_signal_never_deadlocks_on_locked_or_full_stdout",
            K,
        );
        assert_eq!(c.status.code(), Some(128 + libc::SIGTERM));
        assert!(
            t0.elapsed() < Duration::from_secs(3),
            "force exit hung: {:?}",
            t0.elapsed()
        );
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
                assert_eq!(
                    libc::sigaction(libc::SIGUSR1, &act, std::ptr::null_mut()),
                    0
                );
            }
            cleanup_failed_signal_watcher(&[libc::SIGUSR1], rfd, wfd);
            assert_eq!(QUIT_PIPE_WRITE.load(Ordering::Acquire), -1);
            unsafe {
                let mut cur: libc::sigaction = std::mem::zeroed();
                assert_eq!(
                    libc::sigaction(libc::SIGUSR1, std::ptr::null(), &mut cur),
                    0
                );
                assert_eq!(cur.sa_sigaction, libc::SIG_DFL);
                assert_eq!(libc::fcntl(rfd, libc::F_GETFD), -1);
                assert_eq!(libc::fcntl(wfd, libc::F_GETFD), -1);
            }
            return;
        }
        let c = spawn_self(
            "tests::failed_signal_watcher_cleanup_restores_sig_dfl_and_closes_fds",
            K,
        );
        assert!(c.status.success() && String::from_utf8_lossy(&c.stdout).contains("1 passed"));
    }

    fn cli_of(args: &[&str]) -> CliArgs {
        let mcp = args
            .iter()
            .any(|a| a.starts_with("--mcp-") && *a != "--mcp-timeout");
        let tail = if mcp { &["--", "srv"][..] } else { &[] };
        parse_args_from(args.iter().chain(tail).copied()).unwrap()
    }
    fn refusal_of(args: &[&str]) -> Option<String> {
        operation(&cli_of(args)).err()
    }

    #[test]
    fn cli_parsing_operations_exclusivity_and_flags() {
        let ps = parse_args_from(["-p", "a", "b", "-p", "--", "- c"])
            .unwrap()
            .prompts;
        assert_eq!(ps, ["a b", "- c"]);
        assert!(
            parse_args_from(["-p", "-p", "x"]).is_err() && parse_args_from(["-p", ""]).is_err()
        );
        assert!(parse_args_from(["--spec"]).is_err());
        assert!(parse_args_from(["--spec", "a", "--spec", "b"]).is_err());
        let mr = parse_args_from(["--max-rounds=10", "-p", "x"])
            .err()
            .unwrap()
            .to_string();
        assert!(mr.contains("--max-agent-iterations"));

        let ex =
            |a: &[&str], tty| exit_after_grant(&parse_args_from(a.iter().copied()).unwrap(), tty);
        assert_eq!(
            (
                ex(&["--trust-project"], false),
                ex(&["--trust-project"], true)
            ),
            (Some(0), None)
        );
        assert_eq!(ex(&["--permissions", "ask"], true), Some(0));
        assert_eq!(ex(&["--permissions", "ask", "--continue"], false), Some(1));
        assert_eq!(ex(&["--trust-project", "-m", "m"], false), Some(1));

        assert!(refusal_of(&["--subagent", "fix"])
            .unwrap()
            .contains("--worktree"));
        assert_eq!(
            operation(&cli_of(&["--subagent", "x", "--readonly"])),
            Ok(Some("--subagent"))
        );
        assert!(refusal_of(&["--readonly", "-p", "x"]).is_some());
        assert!(refusal_of(&["--check-effort", "medium", "-p", "x"]).is_some());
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

        let att = b"--subagent=stop job";
        assert_eq!(hidden_part(att, &[b"stop job"]), Some(11..att.len()));
        assert_eq!(hidden_part(b"--api-key=sk-secret", &[b"sk-secret"]), Some(10..19));
        assert_eq!(hidden_part(b"sk-secret", &[b"sk-secret"]), Some(0..9));
        assert_eq!(hidden_part(b"--model=stop", &[b"stop job"]), None);

        // L-03: withheld_key notice reflects OPENMAX_API_KEY accurately.
        let with_env = withheld_key_notice(Path::new("/tmp/settings.json"), true);
        assert!(with_env.contains("OPENMAX_API_KEY") && !with_env.contains("sends no api_key"), "{with_env}");
        let without_env = withheld_key_notice(Path::new("/tmp/settings.json"), false);
        assert!(without_env.contains("this run sends no api_key"), "{without_env}");

        // M-12: prompt_trust must strip ANSI/OSC escapes from project path.
        let mut out = Vec::new();
        let mut inp = io::Cursor::new(b"n\n");
        let _ = prompt_trust(&mut inp, &mut out, Path::new("/tmp"), Path::new("/tmp/p\x1b]52;c;abc\x07x"));
        let txt = String::from_utf8_lossy(&out);
        assert!(!txt.contains('\x1b') && !txt.contains("52;c;") && txt.contains("/tmp/px"), "{txt:?}");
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
            assert_eq!(
                runtime_workers(&cli),
                (*name == "--print" || name.contains("--stdio")).then_some(HEADLESS_WORKERS)
            );
        }
        let ops: Vec<_> = all_ops
            .iter()
            .filter(|(_, n)| !n.is_empty() && *n != "--check --stdio")
            .collect();
        for (i, (a, an)) in ops.iter().enumerate() {
            for (b, bn) in &ops[i + 1..] {
                let args: Vec<&str> = a.iter().chain(b.iter()).copied().collect();
                let r = refusal_of(&args);
                if (*an, *bn) == ("--check", "--stdio") {
                    assert_eq!(r, None);
                    continue;
                }
                let reason = r.unwrap();
                assert!(
                    reason.contains(an) && reason.contains(bn),
                    "{args:?}: {reason}"
                );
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
                assert_eq!(
                    refusal_of(&args).is_none(),
                    readers.contains(name),
                    "{args:?}"
                );
            }
        }
        assert!(refusal_of(&["--provider", "p", "--base-url", "http://h/v1", "-p", "x"]).is_some());
        assert!(refusal_of(&["--context-tokens", "0", "-p", "x"]).is_some());
        assert!(refusal_of(&["--replay", "f"]).is_some());
        let raw = [
            "--base-url",
            " http://h/v1 ",
            "--api-key",
            " $K ",
            "--context-tokens",
            "8",
            "-m",
            "m ",
        ];
        let kf = key_flags(&parse_args_from(raw).unwrap());
        assert_eq!(kf.base_url.as_deref(), Some("http://h/v1"));
        assert_eq!(
            (
                kf.api_key.as_deref(),
                kf.model.as_deref(),
                kf.context_tokens
            ),
            (Some("$K"), Some("m"), Some(8))
        );
    }
}
