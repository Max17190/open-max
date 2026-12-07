use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::Future;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use futures_util::StreamExt;
use open_max_core::state::{canonical_root, Core};
use open_max_core::text::one_line;
use open_max_core::types::{AgentEvent, AgentEventEnvelope};
use open_max_core::{agent, config, prompt, providers, registry, sessions, templates};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc::{self, UnboundedReceiver as UnbRx, UnboundedSender as UnbTx};
use tokio::task::spawn_blocking;

use crate::input::{Composer, ComposerAction};
use crate::ui::screen::ShadowBackend;
use crate::ui::text::{self, clip, clip_inline, paint_line};
use crate::ui::tool_card::{self, DiffText};
use crate::ui::transcript::{wrap_lines, FileChange, RowRef, Term, Transcript};
use crate::ui::{
    context, diff as diff_ui, extensions, markdown, model_picker, sessions as sessions_ui,
    setup_panel, usage,
};
use crate::{clipboard, completion, theme};

pub(crate) mod approval_call;
pub(crate) mod approval_keys;

type Lines = Vec<Line<'static>>;
type PopRow = (String, String, &'static str);
type FrameTerm<W> = Terminal<ShadowBackend<crate::FrameWriter<W>>>;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Focus {
    #[default]
    Composer,
    Scrollback,
}
#[derive(Default, PartialEq)]
enum Mode {
    #[default]
    Chat,
    ModelPicker,
    Sessions,
    Setup,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    Input,
    Other,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Paint {
    Now,
    At(Instant),
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Presence {
    #[default]
    Idle,
    Working,
    NeedsApproval,
}

/// How many of the latest finished tool rows a running turn keeps in sight in a run that folds.
const LIVE_ROWS: usize = 1;
/// One report in the Program Status Protocol (OSC 7501): what this program is doing, under the
/// name a terminal that shows many programs at once knows it by. The title says the same in
/// words for a person; this says it in a form the terminal does not have to guess from.
pub(crate) fn status_report(state: &str) -> String {
    format!("\x1b]7501;state={state}:app=openmax\x07")
}
const HINT_LOGIN: &str = "no model connected: type /login to connect a provider";
const NO_MODELS: &str = "no configured models; use /login to connect a provider";
const WHY_FIRST: &str = "Open Max needs a model to work with. Choose how to connect.";
const GATE_REFUSED: &str = "it refused the latest end of a turn in this session";
const TICK: Duration = Duration::from_millis(100);
const SETUP_SETTLE: Duration = Duration::from_millis(2);
const WAIT_TICK: Duration = Duration::from_millis(50);
const REPLY_QUIET_AFTER: Duration = Duration::from_secs(15);
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const WHEEL_LINES: usize = 3;
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);
const MIN_DRAW_INTERVAL: Duration = Duration::from_micros(5_500);
const AGENT_DRAW_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 120);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(16);
const CORE_DRAIN_MAX: usize = 32;
const SEARCH_ROWS: usize = 6;
const DIM: Style = Style::new().fg(theme::DIM);
const ACCENT: Style = Style::new().fg(theme::ACCENT);

// Button/wheel (1000) + drag (1002) + SGR (1006); omits 1003 bare-motion tracking.
#[cfg(not(windows))]
pub(crate) struct EnableMouseTracking;
#[cfg(not(windows))]
pub(crate) struct DisableMouseTracking;
#[cfg(not(windows))]
impl crossterm::Command for EnableMouseTracking {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b[?1000h\x1b[?1002h\x1b[?1006h")
    }
}
#[cfg(not(windows))]
impl crossterm::Command for DisableMouseTracking {
    fn write_ansi(&self, f: &mut impl std::fmt::Write) -> std::fmt::Result {
        f.write_str("\x1b[?1006l\x1b[?1002l\x1b[?1000l")
    }
}
#[cfg(windows)]
pub(crate) use crossterm::event::{
    DisableMouseCapture as DisableMouseTracking, EnableMouseCapture as EnableMouseTracking,
};

fn paint_pacing(
    now: Instant,
    last: Instant,
    in_ok: bool,
    hold: Option<Instant>,
    wake: Wake,
    ag: bool,
) -> Paint {
    if let Some(u) = hold.filter(|&u| now < u) {
        return Paint::At(u);
    }
    let next = last + [MIN_DRAW_INTERVAL, AGENT_DRAW_INTERVAL][usize::from(ag && !in_ok)];
    [Paint::At(next), Paint::Now][usize::from((wake == Wake::Input && !in_ok) || now >= next)]
}

#[derive(Debug)]
struct Pacer {
    last_draw: Instant,
    deadline: Option<Instant>,
    resize_hold: Option<Instant>,
    input_unpainted: bool,
    last_drew_input: bool,
    agent_only: bool,
}
impl Pacer {
    fn painted_at(last_draw: Instant) -> Self {
        let (deadline, resize_hold) = (None, None);
        Self {
            last_draw,
            deadline,
            resize_hold,
            input_unpainted: false,
            last_drew_input: false,
            agent_only: true,
        }
    }
    fn input(&mut self) {
        (self.input_unpainted, self.agent_only) = (true, false);
    }
    fn other(&mut self) {
        self.agent_only = false;
    }
    fn resize(&mut self, now: Instant) {
        (self.resize_hold, self.agent_only) = (Some(now + RESIZE_DEBOUNCE), false);
    }
    fn due(&mut self, now: Instant, wake: Wake) -> bool {
        let (last, drew, hold, ag) = (
            self.last_draw,
            self.last_drew_input,
            self.resize_hold,
            self.agent_only,
        );
        match paint_pacing(now, last, drew, hold, wake, ag) {
            Paint::Now => true,
            Paint::At(w) => {
                self.deadline = Some(w);
                false
            }
        }
    }
    fn painted(&mut self, now: Instant) {
        let drew_in = self.input_unpainted;
        *self = Self::painted_at(now);
        self.last_drew_input = drew_in;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Dirty(u8);
impl Dirty {
    fn all() -> Self {
        Self(15)
    }
    fn any(self) -> bool {
        self.0 != 0
    }
    fn chrome(self) -> bool {
        self.0 & 4 != 0
    }
    fn mark_chat(&mut self) {
        self.0 |= 7;
    }
    fn mark_tail(&mut self) {
        self.0 |= 2;
    }
    fn mark_chrome(&mut self) {
        self.0 |= 4;
    }
    fn mark_selection(&mut self) {
        self.0 |= 12;
    }
    fn clear(&mut self) {
        self.0 = 0;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConversationLayout {
    header: Rect,
    chat: Rect,
    queue: Rect,
    popup: Rect,
    status: Rect,
    input: Rect,
}
fn conversation_layout(a: Rect, hdr: bool, in_h: u16, q: u16, p: u16) -> ConversationLayout {
    let input_h = in_h.min(a.height);
    let mut rem = a.height - input_h;
    let mut take = |w: u16, min: u16| {
        let h = [0, w.min(rem)][usize::from(rem >= min)];
        rem -= h;
        h
    };
    let (p0, st, hh) = (
        take(u16::from(p > 0), 1),
        take(1, 1),
        take(u16::from(hdr), 2),
    );
    let (p1, qh, mut y) = (take(p - p0, 0), take(q, 0), a.y);
    let mut band = |h| {
        let r = Rect::new(a.x, y, a.width, h);
        y += h;
        r
    };
    let (header, chat, queue, popup) = (band(hh), band(rem), band(qh), band(p0 + p1));
    ConversationLayout {
        header,
        chat,
        queue,
        popup,
        status: band(st),
        input: band(input_h),
    }
}

pub struct Args {
    pub continue_session: bool,
    pub session: Option<String>,
    pub prompt: Option<String>,
    pub quit: Arc<tokio::sync::Notify>,
}
struct ToolMeta {
    name: String,
    summary: String,
    args: serde_json::Value,
    started: Option<Instant>,
}
#[derive(Default)]
struct TailState {
    stream_md: markdown::StreamingMarkdown,
    thinking_wrapped: Lines,
    thinking_source: String,
    width: u16,
    status: Lines,
}
impl TailState {
    fn len(&self) -> usize {
        let (c, p) = self.stream_md.rows();
        self.thinking_wrapped.len() + c + p.len() + self.status.len()
    }
    fn rows(&mut self, from: usize, to: usize) -> impl Iterator<Item = &Line<'static>> {
        let (c, p) = self.stream_md.rows();
        let (at, st) = (
            self.thinking_wrapped.len(),
            self.thinking_wrapped.len() + c + p.len(),
        );
        let cut = |r: usize, o: usize, n: usize| r.saturating_sub(o).min(n);
        let (t0, t1) = (cut(from, 0, at), cut(to, 0, at));
        let (s0, s1) = (
            cut(from, st, self.status.len()),
            cut(to, st, self.status.len()),
        );
        let md = self
            .stream_md
            .rows_in(from.saturating_sub(at), to.saturating_sub(at));
        let think = &self.thinking_wrapped[t0..t1.max(t0)];
        think.iter().chain(md).chain(&self.status[s0..s1.max(s0)])
    }
}
#[derive(Default)]
struct TurnAux {
    created_session: bool,
    resumed_awaiting_hydration: bool,
    compacted_before_replay: bool,
    gate_verdict: Option<&'static str>,
    running_tool: Option<(String, String)>,
    tool_progress: Option<(String, String, u64)>,
    pending_diffs: HashMap<String, DiffText>,
    tool_meta: HashMap<String, ToolMeta>,
    budget: Option<(usize, usize)>,
    chat_line_map: Vec<Option<RowRef>>,
    scrollbar_reserved: bool,
    steered: usize,
    pending_submit: Option<String>,
    reply_wait: Option<Instant>,
    last_tool_output: Option<String>,
    active_tools: Vec<String>,
    approval_call_id: Option<String>,
    approval_call: approval_call::Call,
    approval_area: Rect,
    last_assistant_response: Option<String>,
    approval_hits: [Option<Rect>; 3],
    starting: Option<Starting>,
    early_events: Vec<AgentEventEnvelope>,
    scroll_search_last: Option<String>,
}
struct Starting {
    seq: u64,
    cancel: Arc<AtomicBool>,
    text: String,
    from_queue: bool,
    gate_verdict: Option<&'static str>,
    presence: Presence,
    steers: usize,
}
struct Started {
    seq: u64,
    session: Option<String>,
    created: bool,
    started: Result<(), String>,
}
enum StartReport {
    Started(Started),
    Release { id: String, discard: bool },
}
#[derive(Default)]
struct ChromeCache {
    find_previews: HashMap<usize, String>,
    file_index: Option<Arc<Vec<String>>>,
    file_index_pending: bool,
    usage_received: Option<(String, u64)>,
    tick_i: u64,
    perf_layout_ms: f64,
    perf_selection_ms: f64,
    header_width: Option<u16>,
    status_width: Option<u16>,
    status_mode: Option<config::ApprovalMode>,
    chatgpt_account: Option<String>,
    connection_started: bool,
    gate_change: bool,
    transcript_gen: u64,
    setup: Option<setup_panel::SetupPanel>,
    held_prompt: Option<String>,
    setup_request: Option<(crate::setup::Action, Option<String>)>,
    setup_unasked: bool,
    setup_why: Option<&'static str>,
    presence: Presence,
    project_label: String,
    header_line: Line<'static>,
    status_line: Line<'static>,
    quit_armed: bool,
    start_seq: u64,
    deleted_while_starting: Vec<String>,
    term_focus: Option<bool>,
    /// A turn ended while the terminal was not in focus, and the terminal was told so.
    done_unseen: bool,
    effort_stepped: Option<&'static str>,
}
pub struct App {
    core: Arc<Core>,
    project: PathBuf,
    project_root: PathBuf,
    session_id: Option<String>,
    left_running: Vec<String>,
    mode: Mode,
    composer: Composer,
    model_picker: Option<model_picker::ModelPickerState>,
    sessions_panel: Option<sessions_ui::SessionsState>,
    transcript: Transcript,
    focus: Focus,
    completion: Option<completion::Popup>,
    history_search: Option<(String, usize, Vec<String>)>,
    scroll_search: Option<(String, usize, Vec<usize>)>,
    templates: Vec<(String, String)>,
    queued: Vec<String>,
    flush_queue: bool,
    running: bool,
    compacting: bool,
    stream_text: String,
    thinking_chars: usize,
    thinking_tail: String,
    show_thinking: bool,
    turn_started: Option<Instant>,
    first_token: Option<Instant>,
    stream_chars: usize,
    last_token: Option<Instant>,
    stream_time: Duration,
    pending_approval: Option<(String, String, String, String, Vec<String>)>,
    cache_pct: Option<u8>,
    spinner_i: usize,
    page_h: u16,
    files_tx: UnbTx<Vec<String>>,
    listing_tx: UnbTx<(u64, Lines, bool)>,
    listing_rx: Option<UnbRx<(u64, Lines, bool)>>,
    start_tx: UnbTx<StartReport>,
    start_rx: Option<UnbRx<StartReport>>,
    starts_in_flight: usize,
    parked_releases: Vec<(String, bool)>,
    should_quit: bool,
    dirty: Dirty,
    tail: TailState,
    aux: TurnAux,
    chrome: ChromeCache,
    chat_draw_area: Rect,
    composer_draw_area: Rect,
    last_click: Option<(u16, u16, Instant, u8)>,
    last_tail_len: usize,
    last_content_w: u16,
    term_out: Box<dyn std::io::Write + Send>,
    approval_grant_fully_shown: bool,
    approval_keys: approval_keys::ApprovalKeys,
}

type RunOut = (
    io::Result<()>,
    Vec<String>,
    crate::exit_summary::ExitSummary,
);
pub async fn run(
    mut term: Term,
    core: Arc<Core>,
    mut core_rx: UnbRx<AgentEventEnvelope>,
    mut args: Args,
) -> RunOut {
    let (files_tx, mut files_rx) = mpsc::unbounded_channel();
    let mut app = App::new(core, crate::cwd(), files_tx);
    app.startup(&args).await;
    if let Some(p) = args.prompt.take() {
        app.submit_prompt(templates::expand_user_input(
            &app.core.data_dir,
            &app.project,
            &p,
        ));
    }
    let mut start_rx = app.start_rx.take().expect("the app runs once");
    let mut list_rx = app
        .listing_rx
        .take()
        .expect("the event loop runs once per app");
    let mk_tick = |p| {
        let mut t = tokio::time::interval(p);
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        t
    };
    let (mut tick_p, mut tick) = (TICK, mk_tick(TICK));
    let mut res;
    {
        let quit = args.quit.notified();
        tokio::pin!(quit);
        crate::quit_is_read();
        app.serve_setup_request().await;
        res = draw_frame(&mut term, &mut app, MIN_DRAW_INTERVAL);
        app.dirty.clear();
        app.emit_presence_title();
        let (mut pacer, mut input, mut probing) = (
            Pacer::painted_at(Instant::now()),
            TerminalInput::start(),
            true,
        );
        while res.is_ok() && !app.should_quit {
            let mut wake = Wake::Other;
            let tick_on = app.running
                || app
                    .chrome
                    .setup
                    .as_ref()
                    .is_some_and(setup_panel::SetupPanel::waiting);
            tokio::select! {
                biased;
                _ = &mut quit => app.should_quit = true,
                _ = &mut input.ready, if probing => probing = false,
                Some(r) = start_rx.recv() => { app.on_start_report(r); pacer.other(); }
                Some(ce) = core_rx.recv(), if input.events.is_empty() => {
                    app.on_core_event(ce).await;
                    for _ in 1..CORE_DRAIN_MAX {
                        if !input.events.is_empty() { break; }
                        let Ok(ce) = core_rx.try_recv() else { break };
                        app.on_core_event(ce).await;
                    }
                }
                ev = input.events.recv() => match ev {
                    Some(TermEvent::Resize(_, _)) => { app.dirty = Dirty::all(); pacer.resize(Instant::now()); }
                    Some(e) => match app.on_input(e).await {
                        Ok(true) => { pacer.input(); if input.events.is_empty() { wake = Wake::Input; } }
                        Ok(false) => {}
                        Err(e) => { res = Err(e); break; }
                    },
                    None => app.should_quit = true,
                },
                ended = async { app.chrome.setup.as_mut().expect("polled while open").next().await }, if app.chrome.setup.is_some() => {
                    match ended { Some(r) => app.on_setup_done(r), None => app.dirty.mark_chrome() }
                    pacer.other();
                }
                Some((g, ls, gate)) = list_rx.recv() => {
                    if gate { app.on_gate(g, ls); } else { app.on_listing(g, ls); }
                    pacer.other();
                }
                Some(files) = files_rx.recv() => {
                    pacer.other();
                    (app.chrome.file_index, app.chrome.file_index_pending) = (Some(Arc::new(files)), false);
                    app.sync_completion();
                    app.dirty.mark_chrome();
                }
                _ = tick.tick(), if tick_on => {
                    app.chrome.tick_i += 1;
                    if app.running || app.chrome.setup.is_some() {
                        app.spinner_i = (app.spinner_i + 1) % SPINNER.len();
                        if app.running { app.dirty.mark_tail(); } else { app.dirty.mark_chrome(); }
                    }
                }
                _ = tokio::time::sleep_until(pacer.deadline.unwrap_or_else(Instant::now).into()), if pacer.deadline.is_some() => {}
            }
            if app.should_quit {
                break;
            }
            app.serve_setup_request().await;
            let want = [TICK, WAIT_TICK][usize::from(app.running && app.first_token.is_none())];
            if want != tick_p {
                (tick_p, tick) = (want, mk_tick(want));
            }
            if app.dirty.any() && !probing {
                let now = Instant::now();
                if pacer.due(now, wake) {
                    res = draw_frame(&mut term, &mut app, now.duration_since(pacer.last_draw));
                    pacer.painted(now);
                    app.dirty.clear();
                }
            }
        }
        if probing {
            let _ = (&mut input.ready).await;
        }
        input.task.abort();
        let _ = (&mut input.task).await;
    }
    drop(args);
    app.start_rx = Some(start_rx);
    app.abandon_starts_on_exit().await;
    let warns = app.discard_created_sessions_on_exit();
    let saved = app
        .session_id
        .as_deref()
        .filter(|id| sessions::backed(&app.core, id));
    let cols = crossterm::terminal::size().map_or(80, |(c, _)| c);
    let cmp = app.aux.compacted_before_replay;
    (
        res,
        warns,
        crate::exit_summary::ExitSummary::of(saved, &app.transcript, cmp, cols),
    )
}

struct TerminalInput {
    task: tokio::task::JoinHandle<()>,
    ready: tokio::sync::oneshot::Receiver<()>,
    events: UnbRx<TermEvent>,
}
impl TerminalInput {
    fn start() -> Self {
        let (tx, events) = mpsc::unbounded_channel();
        let (probed_tx, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = spawn_blocking(crate::enable_keyboard_enhancement).await;
            let _ = probed_tx.send(());
            let mut stream = crossterm::event::EventStream::new();
            while let Some(Ok(ev)) = stream.next().await {
                if tx.send(ev).is_err() {
                    break;
                }
            }
        });
        Self {
            task,
            ready,
            events,
        }
    }
}
impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn preview_registry(core: &Core, project: &Path) -> registry::Registry {
    let (dir, proj) = (core.data_dir.clone(), project.to_path_buf());
    let built = spawn_blocking(move || registry::Registry::build(&dir, &proj)).await;
    built.unwrap_or_else(|_| registry::Registry::builtin_only())
}
fn draw_synced<W: Write>(t: &mut FrameTerm<W>, r: impl FnOnce(&mut Frame)) -> io::Result<Instant> {
    use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
    crossterm::queue!(t.backend_mut(), BeginSynchronizedUpdate)?;
    t.draw(r)?;
    crossterm::queue!(t.backend_mut(), EndSynchronizedUpdate)?;
    let t_flush = Instant::now();
    t.backend_mut().flush()?;
    Ok(t_flush)
}
fn draw_frame<W: Write>(t: &mut FrameTerm<W>, app: &mut App, iv: Duration) -> io::Result<()> {
    let t0 = Instant::now();
    let tf = draw_synced(t, |f| app.draw(f))?;
    static PERF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *PERF.get_or_init(|| std::env::var_os("OPENMAX_PERF").is_some()) {
        let (m0, m1, m2) = (
            iv.as_secs_f64() * 1e3,
            t0.elapsed().as_secs_f64() * 1e3,
            tf.elapsed().as_secs_f64() * 1e3,
        );
        let (lo, sel) = (app.chrome.perf_layout_ms, app.chrome.perf_selection_ms);
        let line = format!(
            "openmax_perf frame_interval_ms={m0:.3} draw_frame_ms={m1:.3} flush_ms={m2:.3} transcript_layout_ms={lo:.3} selection_overlay_ms={sel:.3}\n"
        );
        let _ = io::stderr().write_all(line.as_bytes());
    }
    Ok(())
}

impl App {
    fn new(core: Arc<Core>, project: PathBuf, files_tx: UnbTx<Vec<String>>) -> Self {
        let (listing_tx, listing_rx) = mpsc::unbounded_channel();
        let (start_tx, start_rx) = mpsc::unbounded_channel();
        let term_out: Box<dyn Write + Send> = if cfg!(test) {
            Box::new(std::io::sink())
        } else {
            Box::new(std::io::stdout())
        };
        let label = project_label(&project);
        Self {
            composer: Composer::new(&core.data_dir, &project),
            core,
            project_root: canonical_root(&project),
            project,
            session_id: None,
            left_running: Vec::new(),
            mode: Mode::Chat,
            model_picker: None,
            sessions_panel: None,
            transcript: Transcript::new(),
            focus: Focus::Composer,
            completion: None,
            history_search: None,
            scroll_search: None,
            templates: Vec::new(),
            queued: Vec::new(),
            flush_queue: false,
            running: false,
            compacting: false,
            stream_text: String::new(),
            thinking_chars: 0,
            thinking_tail: String::new(),
            show_thinking: false,
            turn_started: None,
            first_token: None,
            stream_chars: 0,
            last_token: None,
            stream_time: Duration::ZERO,
            pending_approval: None,
            cache_pct: None,
            spinner_i: 0,
            page_h: 10,
            files_tx,
            listing_tx,
            listing_rx: Some(listing_rx),
            start_tx,
            start_rx: Some(start_rx),
            starts_in_flight: 0,
            parked_releases: Vec::new(),
            should_quit: false,
            dirty: Dirty::all(),
            tail: TailState::default(),
            aux: TurnAux::default(),
            chrome: ChromeCache {
                project_label: label,
                ..ChromeCache::default()
            },
            chat_draw_area: Rect::default(),
            composer_draw_area: Rect::default(),
            last_click: None,
            last_tail_len: 0,
            last_content_w: 0,
            term_out,
            approval_grant_fully_shown: true,
            approval_keys: approval_keys::ApprovalKeys::default(),
        }
    }
    async fn startup(&mut self, args: &Args) {
        self.chrome.connection_started = true;
        self.refresh_connection();
        if args.prompt.is_none() && self.empty_connection_hint() == HINT_LOGIN {
            self.chrome.setup_request = Some((crate::setup::Action::Login, None));
            (self.chrome.setup_unasked, self.chrome.setup_why) = (true, Some(WHY_FIRST));
        }
        if let Some(n) = crate::update::on_session_start(&self.core.data_dir) {
            self.note(&n);
        }
        if !args.continue_session {
            return;
        }
        let proj = self.project.display().to_string();
        let want = args.session.as_deref();
        let found = sessions::list(&self.core, &proj)
            .map(|v| v.into_iter().find(|m| want.is_none_or(|id| id == m.id)));
        match found {
            Ok(Some(meta)) => {
                self.session_id = Some(meta.id.clone());
                self.replay(&meta.id);
            }
            Ok(None) => {
                let w = want.map_or("previous session".into(), |id| format!("session {id}"));
                self.note(&format!("no {w} here; starting fresh"));
            }
            Err(e) => self.session_err(e),
        }
    }
    fn session_err(&mut self, e: String) {
        self.error(&sessions::refusal_with_repair(&self.core, e));
    }
    fn session_token_lines(&self) -> Lines {
        let sid = self.session_id.as_deref();
        let tot = sid.map_or_else(usage::Totals::default, |id| {
            usage::Totals::from_records(&sessions::load_usage(&self.core, id))
        });
        let mut lines: Lines = tot.rows().iter().map(|(k, v)| kv(k, v)).collect();
        if let Some(id) = sid {
            let got = self
                .chrome
                .usage_received
                .as_ref()
                .filter(|(s, _)| s == id)
                .map_or(0, |x| x.1);
            if let Some(n) = usage::shortfall(tot.requests, got) {
                lines.push(sline(format!("  {n}"), DIM));
            }
        }
        lines
    }
    fn push_tool(
        &mut self,
        card: Lines,
        out: String,
        diff: Option<DiffText>,
        (ok, kept): (bool, bool),
    ) {
        if let Some(d) = diff.filter(|_| ok) {
            let ub = out
                .lines()
                .next()
                .is_some_and(|l| l.ends_with(" · counts are an upper bound"));
            let (path, added, removed) = (d.path, d.added, d.removed);
            let ch = FileChange {
                path,
                added,
                removed,
                diff_kept: kept,
                upper_bound: ub,
            };
            let body = if kept { d.diff } else { out };
            self.aux.last_tool_output = Some(body.clone());
            self.transcript.push_file_change(card, body, ch);
        } else {
            self.transcript.push_tool(card, out.clone(), ok);
            self.aux.last_tool_output = Some(out);
        }
    }
    fn replay(&mut self, sid: &str) {
        let c = &self.core;
        let has_m = sessions::load_manifest(c, sid).is_some();
        self.aux.resumed_awaiting_hydration = has_m;
        let ex = |p: String| Path::new(&p).exists();
        let (a, cmp) = (
            sessions::archive_display(c, sid),
            sessions::compaction_display(c, sid),
        );
        self.aux.compacted_before_replay = ex(a) || ex(cmp);
        if let Err(e) = sessions::attach(c, sid) {
            return self.error(&e);
        }
        let msgs = match sessions::load_messages(c, sid) {
            Ok(Some(m)) => m,
            Ok(None) => return,
            Err(e) => return self.error(&e),
        };
        self.aux.resumed_awaiting_hydration = has_m || !msgs.is_empty();
        sessions::record_resume_point(c, sid, msgs.len() as u64);
        let pts = sessions::meta(c, sid)
            .map(|m| m.resume_points)
            .unwrap_or_default();
        let bounds: std::collections::HashSet<u64> = pts.into_iter().collect();
        for (i, m) in msgs.iter().enumerate() {
            if bounds.contains(&(i as u64)) {
                self.transcript.push(vec![sline("• resumed", DIM)]);
            }
            match m.role.as_str() {
                "user" => {
                    if let Some(t) = &m.content {
                        if m.harness_note {
                            self.note(&reader_note(t));
                        } else {
                            self.insert_user_block(t);
                        }
                    }
                }
                "assistant" => {
                    if let Some(t) = m.content.as_ref().filter(|t| !t.trim().is_empty()) {
                        self.commit_assistant(t.clone(), false);
                    }
                    let Some(calls) = &m.tool_calls else { continue };
                    let res = msgs[i + 1..]
                        .iter()
                        .take_while(|tm| tm.role == "tool")
                        .take(calls.len());
                    for (call, tm) in calls.iter().zip(res) {
                        let name = &call.function.name;
                        let args =
                            serde_json::from_str(&call.function.arguments).unwrap_or_default();
                        let sum = registry::summarize_call(name, &args);
                        let body = tm.content.as_deref().unwrap_or("");
                        // A timed-out approval and a cancelled turn are saved without `Error:`.
                        let ok = !body.starts_with("Error:")
                            && !matches!(body, agent::APPROVAL_TIMEOUT_MESSAGE | agent::USER_CANCELLED);
                        let first = body.lines().next().unwrap_or("");
                        let wr = first
                            .strip_prefix("wrote ")
                            .or_else(|| first.strip_prefix("edited "));
                        let path = wr
                            .and_then(|r| Some(&r[..r.rfind(" (+")?]).filter(|p| !p.is_empty()))
                            .unwrap_or_else(|| args["path"].as_str().unwrap_or(""));
                        let mutating = matches!(name.as_str(), "write_file" | "edit_file");
                        let counts = (mutating && !path.is_empty())
                            .then(|| parse_change_counts(body))
                            .flatten();
                        let badge = counts.map(|(added, removed)| DiffText {
                            path: path.to_string(),
                            diff: String::new(),
                            added,
                            removed,
                        });
                        let mut it = body.lines();
                        let head: Vec<_> = it.by_ref().take(10).collect();
                        let short = it
                            .next()
                            .map_or_else(|| body.to_owned(), |_| format!("{}\n…", head.join("\n")));
                        let card = tool_card::tool_block(name, &sum, ok, &short, badge.as_ref());
                        self.push_tool(card, tool_card::reader_words(body).to_owned(), badge, (ok, false));
                    }
                }
                _ => {}
            }
        }
        self.transcript.fold_runs();
        self.note("continuing previous session");
    }
    fn reset_for_new_session(&mut self) -> bool {
        let starting = self.aux.starting.is_some();
        if self.running {
            self.cancel_turn();
        }
        if let Some(id) = self.session_id.as_ref().filter(|_| !starting) {
            if let Err(e) = sessions::detach(&self.core, id) {
                self.error(&e);
                return false;
            }
        }
        self.core.reset_session_effort();
        self.refresh_connection();
        let left = self.session_id.take().filter(|_| self.aux.created_session);
        self.transcript = Transcript::new();
        self.chrome.transcript_gen += 1;
        (self.running, self.compacting, self.flush_queue) = (false, false, false);
        self.clear_live_tail();
        (self.tail, self.aux) = (TailState::default(), TurnAux::default());
        (self.turn_started, self.first_token, self.stream_chars) = (None, None, 0);
        (self.last_token, self.stream_time) = (None, Duration::ZERO);
        (self.pending_approval, self.model_picker, self.cache_pct) = (None, None, None);
        (self.completion, self.history_search, self.scroll_search) = (None, None, None);
        self.focus = Focus::Composer;
        self.return_queue_to_composer();
        (self.chat_draw_area, self.composer_draw_area) = (Rect::default(), Rect::default());
        (self.last_tail_len, self.last_content_w) = (0, 0);
        self.transcript.follow();
        self.dirty.mark_chat();
        if let Some(id) = left {
            self.retire_created(id, starting);
        }
        true
    }
    fn retire_created(&mut self, id: String, busy: bool) {
        if busy || self.core.is_running(&id) {
            self.left_running.push(id);
        } else {
            self.discard_if_empty(&id);
        }
    }
    fn discard_warning(&self, id: &str) -> Option<String> {
        let e = sessions::discard_if_empty(&self.core, id).err()?;
        let msg = sessions::refusal_with_repair(&self.core, e);
        Some(format!("the empty session {id} stays indexed: {msg}"))
    }
    fn discard_if_empty(&mut self, id: &str) {
        if let Some(msg) = self.discard_warning(id) {
            self.error(&msg);
        }
    }
    fn discard_created_sessions_on_exit(&mut self) -> Vec<String> {
        let mut ids = std::mem::take(&mut self.left_running);
        ids.extend(self.session_id.clone().filter(|_| self.aux.created_session));
        ids.into_iter()
            .filter_map(|id| self.discard_warning(&id))
            .collect()
    }
    async fn on_input(&mut self, event: TermEvent) -> std::io::Result<bool> {
        let focus = matches!(event, TermEvent::FocusGained | TermEvent::FocusLost);
        self.on_term_event(event).await?;
        Ok(!focus && self.dirty.any())
    }
    fn on_paste(&mut self, text: &str) {
        if self.mode == Mode::Setup {
            if let Some(p) = &mut self.chrome.setup {
                p.paste(text);
            }
            return self.dirty.mark_chrome();
        }
        self.chrome.quit_armed = false;
        let clean = || -> String {
            text.chars()
                .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
                .collect()
        };
        match self.mode {
            Mode::ModelPicker => {
                if let (Some(p), mut s) = (&mut self.model_picker, clean()) {
                    if let Some(c) = s.pop() {
                        p.query.push_str(&s);
                        p.push(c);
                    }
                }
            }
            Mode::Sessions => {
                if let Some(p) = &mut self.sessions_panel {
                    p.confirm_delete = None;
                    let mut s = clean();
                    if let Some(c) = s.pop() {
                        p.query.push_str(&s);
                        p.push(c);
                    }
                }
            }
            _ if self.history_search.is_some() => {
                if let Some((q, ..)) = &mut self.history_search {
                    q.push_str(&clean());
                }
                self.refilter_history_search();
                return self.dirty = Dirty::all();
            }
            _ if self.scroll_search.is_some() => {
                if let Some((q, ..)) = &mut self.scroll_search {
                    q.push_str(&clean());
                }
                self.refilter_scroll_search(false);
                return self.dirty = Dirty::all();
            }
            _ => {
                self.composer.insert_paste(text);
                self.sync_completion();
            }
        }
        self.dirty.mark_chrome();
    }
    async fn on_term_event(&mut self, event: TermEvent) -> std::io::Result<()> {
        use MouseEventKind::*;
        match event {
            TermEvent::Key(key) if key.kind != KeyEventKind::Release => {
                self.on_key(key).await?;
                if !self.dirty.any() {
                    self.dirty = Dirty::all();
                }
            }
            TermEvent::Paste(text) => self.on_paste(&text),
            TermEvent::Mouse(m) if self.mode == Mode::Chat => match m.kind {
                Down(MouseButton::Left) => {
                    let (col, row, last) = (m.column, m.row, self.last_click);
                    let fresh = last.is_some_and(|(_, _, t, _)| t.elapsed() <= MULTI_CLICK_WINDOW);
                    let same = last.filter(|&(x, y, ..)| fresh && y == row && x.abs_diff(col) <= 1);
                    let clicks = same.map_or(1, |(_, _, _, n)| (n % 3) + 1);
                    self.last_click = Some((col, row, Instant::now(), clicks));
                    let hits = &self.aux.approval_hits;
                    let hit = hits
                        .iter()
                        .position(|h| h.is_some_and(|r| rect_contains(r, col, row)));
                    if let Some(i) = hit {
                        if !fresh && self.approval_keys.settled(Instant::now()) {
                            let step = self.approval_keys.step();
                            if let Some(a) = approval_keys::click_answer(step, i) {
                                self.answer_approval(a);
                            }
                        }
                    } else if let Some((c, r)) = self.composer_position(col, row) {
                        let a = self.composer_draw_area;
                        self.focus = Focus::Composer;
                        self.transcript.clear_text_selection();
                        self.transcript.clear_selection();
                        let (w, h) = (a.width, a.height);
                        let _ = match clicks {
                            2 => self.composer.select_word_at(w, h, c, r),
                            3 => self.composer.select_line_at(w, h, c, r),
                            _ => {
                                self.composer.click_at(w, h, c, r);
                                false
                            }
                        };
                        self.dirty.mark_selection();
                    } else if let Some((line, x)) = self.transcript_position(col, row) {
                        self.focus = Focus::Scrollback;
                        self.composer.clear_selection();
                        let tr = &mut self.transcript;
                        let _ = match clicks {
                            2 => tr.select_word_at(line, x),
                            3 => tr.select_line_at(line, x),
                            _ => {
                                tr.begin_text_selection_at(line, x);
                                false
                            }
                        };
                        self.dirty.mark_selection();
                    } else {
                        self.transcript.clear_text_selection();
                        self.dirty.mark_selection();
                    }
                }
                Drag(MouseButton::Left) if self.composer.is_dragging() => {
                    let a = self.composer_draw_area;
                    let c = m.column.saturating_sub(a.x).min(a.width.saturating_sub(1));
                    let r = m.row.saturating_sub(a.y).min(a.height.saturating_sub(1));
                    self.composer.drag_to(a.width, a.height, c, r);
                    self.dirty.mark_chrome();
                }
                Drag(MouseButton::Left) => {
                    if let Some((l, x)) = self.transcript_position(m.column, m.row) {
                        self.transcript.update_text_selection_at(l, x);
                        self.dirty.mark_selection();
                    }
                }
                Up(MouseButton::Left) if self.composer.is_dragging() => {
                    self.composer.finish_selection();
                    self.dirty.mark_chrome();
                }
                Up(MouseButton::Left) => {
                    match self.transcript_position(m.column, m.row) {
                        Some((l, x)) => self.transcript.end_text_selection_at(l, x),
                        None => self.transcript.finish_text_selection(),
                    }
                    self.dirty.mark_selection();
                }
                ScrollUp | ScrollDown => {
                    let up = m.kind == ScrollUp;
                    let on_card = self.pending_approval.is_some()
                        && rect_contains(self.aux.approval_area, m.column, m.row);
                    let d = [WHEEL_LINES as isize, -(WHEEL_LINES as isize)][usize::from(up)];
                    if on_card && self.aux.approval_call.scroll(d) {
                        self.dirty.mark_chrome();
                    } else if self.composer_position(m.column, m.row).is_some() {
                        let a = self.composer_draw_area;
                        self.composer
                            .scroll_by(a.width, a.height, [1, -1][usize::from(up)]);
                        self.dirty.mark_chrome();
                    } else {
                        if up {
                            self.transcript.scroll_up(WHEEL_LINES);
                        } else {
                            self.transcript.scroll_down(WHEEL_LINES);
                        }
                        self.dirty.mark_chat();
                    }
                }
                _ => {}
            },
            TermEvent::Resize(_, _) => self.dirty = Dirty::all(),
            TermEvent::FocusGained => self.on_focus_change(true),
            TermEvent::FocusLost => self.on_focus_change(false),
            _ => {}
        }
        Ok(())
    }
    fn on_focus_change(&mut self, gained: bool) {
        self.chrome.term_focus = Some(gained);
        // Back at the terminal, the reader has seen the turn that ended while they were away.
        if gained && std::mem::take(&mut self.chrome.done_unseen) && self.chrome.presence == Presence::Idle {
            self.write_term(&status_report("idle"));
        }
    }
    async fn on_key(&mut self, key: KeyEvent) -> std::io::Result<()> {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.chrome.effort_stepped.take().is_some() {
            self.dirty.mark_chrome();
        }
        let del = self.mode == Mode::Sessions
            && self
                .sessions_panel
                .as_ref()
                .is_some_and(|p| p.confirm_delete.is_some());
        if del {
            if matches!(key.code, Enter | Esc) {
                self.on_sessions_key(key);
                return Ok(());
            }
            if let Some(p) = &mut self.sessions_panel {
                p.confirm_delete = None;
            }
        }
        // Non-short-circuiting `|` clears both selections on Esc.
        if key.code == Esc
            && (self.composer.clear_selection() | self.transcript.clear_text_selection())
        {
            self.dirty.mark_selection();
            return Ok(());
        }
        if ctrl && matches!(key.code, Char('c' | 'C')) {
            if self.mode == Mode::Setup {
                if let Some(p) = &mut self.chrome.setup {
                    p.cancel();
                }
                self.settle_setup().await;
                self.dirty.mark_chrome();
            } else if let Some(t) = self.composer.selected_text() {
                self.composer.clear_selection();
                self.dirty.mark_chrome();
                self.note_copy(&t, "selection");
                self.chrome.quit_armed = false;
            } else if self.copy_text_selection() {
                self.chrome.quit_armed = false;
            } else if key.modifiers.contains(KeyModifiers::SHIFT) {
            } else if self.running {
                self.cancel_turn();
                self.chrome.quit_armed = false;
            } else if self.chrome.quit_armed {
                self.should_quit = true;
            } else {
                self.composer.clear();
                self.sync_completion();
                self.chrome.quit_armed = true;
                self.dirty.mark_chrome();
            }
            return Ok(());
        }
        self.chrome.quit_armed = false;
        match (ctrl, key.code) {
            (true, Char('o')) => {
                let in_chat = self.mode == Mode::Chat && self.pending_approval.is_none();
                if in_chat && self.composer.expand_paste_at_cursor() {
                    self.sync_completion();
                    self.dirty.mark_chrome();
                } else if self.transcript.expand_last_tool() {
                    self.focus = Focus::Scrollback;
                } else {
                    let out = self
                        .transcript
                        .last_tool_output()
                        .map(str::to_string)
                        .or_else(|| self.aux.last_tool_output.clone());
                    if let Some(out) = out {
                        self.transcript
                            .push(out.lines().map(|l| sline(format!("  {l}"), DIM)).collect());
                    }
                }
            }
            (true, Char('t')) => {
                self.show_thinking = !self.show_thinking;
                self.dirty.mark_tail();
                if !self.running {
                    let msg = [
                        "thinking hidden (ctrl+t to show)",
                        "thinking shown while the model streams (ctrl+t to hide)",
                    ];
                    self.note(msg[usize::from(self.show_thinking)]);
                }
            }
            (true, Char(c @ ('r' | 'f'))) if self.mode == Mode::Chat => {
                if self.pending_approval.is_some() || self.completion.is_some() {
                    return Ok(());
                }
                if c == 'r' {
                    self.scroll_search = None;
                    let es = self.composer.history_entries();
                    if es.is_empty() {
                        self.note("no prompt history yet");
                    } else {
                        self.history_search = Some((String::new(), es.len() - 1, es));
                    }
                } else {
                    self.history_search = None;
                    let n = self.transcript.block_count();
                    if n == 0 {
                        self.note("no conversation yet");
                    } else {
                        self.chrome.find_previews.clear();
                        self.scroll_search = Some((String::new(), n - 1, (0..n).collect()));
                        self.focus_scroll_match();
                    }
                }
            }
            _ if self.mode == Mode::ModelPicker => self.on_model_picker_key(key),
            _ if self.mode == Mode::Setup => self.on_setup_key(key).await,
            _ if self.mode == Mode::Sessions => self.on_sessions_key(key),
            _ if self.history_search.is_some() => self.on_history_search_key(key),
            _ if self.scroll_search.is_some() => self.on_scroll_search_key(key),
            (_, PageUp | PageDown) => {
                let p = self.aux.approval_call.page();
                let d = [p, -p][usize::from(key.code == PageUp)];
                if self.pending_approval.is_some() && self.aux.approval_call.scroll(d) {
                    self.dirty.mark_chrome();
                } else if key.code == PageUp {
                    self.transcript.scroll_up(self.page_h.max(1) as usize);
                } else {
                    self.transcript.scroll_down(self.page_h.max(1) as usize);
                }
            }
            _ => return self.on_chat_key(key).await,
        }
        Ok(())
    }
    async fn on_chat_key(&mut self, key: KeyEvent) -> std::io::Result<()> {
        use KeyCode::*;
        let letter = approval_keys::is_letter(&key);
        let delib =
            letter && self.approval_keys.letter(Instant::now()) && key.kind != KeyEventKind::Repeat;
        if self.pending_approval.is_some() {
            let step = self.approval_keys.step();
            let ans = approval_keys::key_answer(step, &key).filter(|_| delib || !letter);
            if let Some(a) = ans {
                self.answer_approval(a);
            } else if letter || approval_keys::edits_draft(&key) {
                if letter && !delib && step == approval_keys::Step::ConfirmAuto {
                    self.approval_keys.show(approval_keys::Step::Choose);
                }
                self.composer.handle_key(key);
                self.sync_completion();
                self.dirty.mark_chrome();
            }
            return Ok(());
        }
        if self.focus == Focus::Scrollback
            && matches!(key.code, Char('y' | 'Y'))
            && self.copy_text_selection()
        {
            return Ok(());
        }
        if let Some(p) = &mut self.completion {
            if is_shift_tab(&key) || key.code == Up {
                p.prev();
                return Ok(());
            }
            let mod_ok = !key
                .modifiers
                .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
            match key.code {
                Down => {
                    p.next();
                    return Ok(());
                }
                Esc => {
                    self.completion = None;
                    return Ok(());
                }
                Tab | Enter if key.code == Tab || mod_ok => {
                    let it = p.selected_item().cloned();
                    let (_, _, l) = self.composer.cursor_context();
                    let tok: String = l.chars().skip(p.token_start).take(p.token_len).collect();
                    let exact = key.code == Enter
                        && p.kind == completion::Kind::Slash
                        && it.as_ref().is_some_and(|i| tok == i.insert.trim_end());
                    let pop = self.completion.take();
                    if let (false, Some(pop), Some(it)) = (exact, pop, it) {
                        self.composer
                            .replace_token(pop.token_start, pop.token_len, &it.insert);
                        if it.submits {
                            let cmd = self.composer.take();
                            self.handle_submit(cmd).await?;
                        } else {
                            self.sync_completion();
                        }
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
        if is_shift_tab(&key) {
            self.refresh_project_root();
            let lvls = self.effort_levels();
            let from = self
                .settings()
                .reasoning_effort
                .map_or("medium", config::ReasoningEffort::as_str);
            let i = lvls
                .iter()
                .position(|l| *l == from)
                .map_or(0, |i| (i + 1) % lvls.len());
            let next = lvls[i];
            let eff = config::ReasoningEffort::parse(next).unwrap_or_default();
            match self.core.set_reasoning_effort(eff, false) {
                Ok(_) => self.chrome.effort_stepped = Some(next),
                Err(e) => self.error(&e),
            }
            self.dirty.mark_chrome();
            self.refresh_connection();
            return Ok(());
        }
        if key.code == Tab && self.completion.is_none() {
            self.focus =
                [Focus::Composer, Focus::Scrollback][usize::from(self.focus == Focus::Composer)];
            if self.focus == Focus::Composer {
                self.transcript.clear_selection();
            } else if self.transcript.selected().is_none() && self.transcript.block_count() > 0 {
                self.transcript.select_prev();
            }
            return Ok(());
        }
        if self.focus == Focus::Scrollback && self.on_scrollback_key(key) {
            return Ok(());
        }
        if key.code == Esc {
            if self.transcript.offset() > 0 {
                self.transcript.follow();
                self.focus = Focus::Composer;
            } else if self.running {
                self.cancel_turn();
            }
            return Ok(());
        }
        if key.code == Up && self.composer.is_empty() && self.queued.len() > self.committed_steers()
        {
            if let Some(t) = self.queued.pop() {
                self.composer.load(&t);
            }
            self.dirty.mark_chrome();
            return Ok(());
        }
        self.focus = Focus::Composer;
        match self.composer.handle_key(key) {
            ComposerAction::Submit(text) => {
                self.completion = None;
                self.handle_submit(text).await?;
            }
            ComposerAction::None => {
                self.sync_completion();
                self.dirty.mark_chrome();
            }
        }
        Ok(())
    }
    fn on_scrollback_key(&mut self, key: KeyEvent) -> bool {
        use KeyCode::*;
        let tr = &mut self.transcript;
        match (key.code, key.modifiers.contains(KeyModifiers::SHIFT)) {
            (Char('['), _) | (Up, true) => tr.select_prev_user(),
            (Char(']'), _) | (Down, true) => tr.select_next_user(),
            (Up | Char('k'), false) => tr.select_prev(),
            (Down | Char('j'), false) => tr.select_next(),
            (Char('g'), _) => tr.select_first(),
            (Char('G'), _) => tr.select_last_follow(),
            (Enter | Right | Char('l'), _) => {
                tr.toggle_fold_selected();
            }
            (Char('o'), _) => {
                tr.expand_last_tool();
            }
            (Char('p'), _) => {
                if let Some(t) = self.block_in_view_text() {
                    self.composer.append_block(&t);
                    self.focus = Focus::Composer;
                    self.transcript.select_last_follow();
                    self.dirty.mark_chat();
                }
            }
            (Char('y'), _) => {
                if let Some(t) = self.block_in_view_text() {
                    self.note_copy(&t, "block");
                }
            }
            (Char('n'), _) => self.step_last_scroll_search(1),
            (Char('N'), _) => self.step_last_scroll_search(-1),
            (Esc | Char(' '), _) => {
                self.focus = Focus::Composer;
                tr.clear_selection();
            }
            _ => return false,
        }
        true
    }
    fn block_in_view_text(&mut self) -> Option<String> {
        if self.transcript.selected().is_none() {
            self.transcript.select_prev();
        }
        self.transcript.selected_copy_text()
    }
    fn composer_position(&self, col: u16, row: u16) -> Option<(u16, u16)> {
        let a = self.composer_draw_area;
        rect_contains(a, col, row).then(|| (col - a.x, row - a.y))
    }
    fn transcript_position(&mut self, col: u16, row: u16) -> Option<(usize, usize)> {
        let a = self.chat_draw_area;
        if !rect_contains(a, col, row) {
            return None;
        }
        let idx = row.saturating_sub(a.y) as usize;
        let at = self.aux.chat_line_map.get(idx).copied().flatten()?;
        Some((
            self.transcript.line_of(at)?,
            col.saturating_sub(a.x) as usize,
        ))
    }
    fn copy_text_selection(&mut self) -> bool {
        let Some(text) = self.transcript.selected_text() else {
            return false;
        };
        self.transcript.clear_text_selection();
        self.dirty.mark_selection();
        self.note_copy(&text, "selection");
        true
    }
    fn note_copy(&mut self, text: &str, what: &str) {
        if clipboard::copy_text(&mut self.term_out, text) {
            self.note(&format!("copied {what}"));
        } else {
            self.note("copy failed (terminal may block OSC 52)");
        }
    }
    fn select_approval_mode(&mut self, mode: config::ApprovalMode) -> bool {
        match self.core.set_project_approval_mode(&self.project, mode) {
            Ok(()) => {
                self.refresh_project_root();
                self.note(&format!(
                    "permissions: {} for this project (saved)",
                    mode.as_str()
                ));
                self.chrome.status_mode = Some(mode);
                self.dirty.mark_chrome();
                true
            }
            Err(r) => {
                self.note(&format!("permissions unchanged: {r}"));
                false
            }
        }
    }
    fn effort_levels(&self) -> &'static [&'static str] {
        let s = self.settings().clone();
        let prov = s
            .provider
            .and_then(|n| providers::load_providers(&self.core.data_dir).remove(&n));
        let (base, wire) = prov.map_or((s.base_url, Default::default()), |p| {
            (p.base_url, p.wire_api)
        });
        providers::effort_levels(&base, wire, s.model.trim())
    }
    fn approval_mode(&self) -> config::ApprovalMode {
        self.core.approval_mode_canonical(&self.project_root)
    }
    fn refresh_project_root(&mut self) {
        self.core.refresh_saved_approval_modes();
        let root = canonical_root(&self.project);
        if root != self.project_root {
            self.project_root = root;
            self.dirty.mark_chrome();
        }
    }
    fn answer_approval(&mut self, answer: approval_keys::Answer) {
        use approval_keys::{Answer::*, Step};
        let Some((id, ..)) = self.pending_approval.clone() else {
            return;
        };
        if answer.affirmative() && !self.approval_grant_fully_shown {
            return self
                .note("enlarge the terminal to read the full credential grant before approving");
        }
        if answer.affirmative() && !self.aux.approval_call.read {
            return self.note("the card has not shown all of what this call runs: page down to its end, then approve");
        }
        match answer {
            AllowOnce => self.core.respond_approval(&id, true),
            Deny => self.core.respond_approval(&id, false),
            AskAuto => self.approval_keys.show(Step::ConfirmAuto),
            Back => self.approval_keys.show(Step::Choose),
            ConfirmAuto if self.select_approval_mode(config::ApprovalMode::Auto) => {
                self.core.respond_approval(&id, true);
            }
            ConfirmAuto => {}
        }
        self.dirty.mark_chrome();
    }
    fn on_model_picker_key(&mut self, key: KeyEvent) {
        use KeyCode::*;
        self.dirty.mark_chrome();
        if key.code == Esc {
            (self.mode, self.model_picker) = (Mode::Chat, None);
            return;
        }
        let Some(p) = &mut self.model_picker else {
            return;
        };
        match key.code {
            _ if is_shift_tab(&key) => p.prev(),
            Up => p.prev(),
            Down | Tab => p.next(),
            Backspace => p.backspace(),
            Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => p.push(c),
            Enter => {
                if let Some(c) = p.selected_choice().cloned() {
                    (self.mode, self.model_picker) = (Mode::Chat, None);
                    self.persist_model_selection(c.provider, c.id);
                }
            }
            _ => {}
        }
    }

    fn enter_mode(&mut self, mode: Mode) {
        self.transcript.clear_text_selection();
        (self.completion, self.mode) = (None, mode);
        self.dirty.mark_chrome();
    }
    async fn serve_setup_request(&mut self) {
        let Some((act, target)) = self.chrome.setup_request.take() else {
            return;
        };
        let flag = ["--logout", "--login"][usize::from(act == crate::setup::Action::Login)];
        let unasked = std::mem::take(&mut self.chrome.setup_unasked);
        let why = self.chrome.setup_why.take();
        match crate::require_human(
            "changing provider authentication",
            &format!("openmax {flag}"),
        ) {
            Ok(()) => {
                let mut p = setup_panel::SetupPanel::start(self.core.data_dir.clone(), act, target);
                p.intro = why;
                self.chrome.setup = Some(p);
                self.enter_mode(Mode::Setup);
                self.settle_setup().await;
            }
            Err(_) if unasked => {}
            Err(e) => self.error(&e),
        }
    }
    async fn settle_setup(&mut self) {
        let Some(panel) = &mut self.chrome.setup else {
            return;
        };
        let settle = tokio::time::sleep(SETUP_SETTLE);
        tokio::pin!(settle);
        while !panel.asking() {
            tokio::select! {
                biased;
                ended = panel.next() => if let Some(r) = ended { return self.on_setup_done(r); },
                _ = &mut settle => break,
            }
        }
    }
    async fn on_setup_key(&mut self, key: KeyEvent) {
        use setup_panel::Key::*;
        self.dirty.mark_chrome();
        let Some(panel) = &mut self.chrome.setup else {
            self.mode = Mode::Chat;
            return;
        };
        match panel.key(key) {
            Stay => {}
            Sent => self.settle_setup().await,
            Copy(link) => {
                let ok = clipboard::copy_text(&mut self.term_out, &link);
                let msg = [
                    "copy failed (the terminal may block OSC 52)",
                    "copied the link",
                ];
                panel.notice = Some(msg[usize::from(ok)]);
            }
            Close => {
                panel.cancel();
                self.settle_setup().await;
            }
        }
    }
    fn on_setup_done(&mut self, result: Result<Option<crate::setup::Selection>, String>) {
        let Some(panel) = self.chrome.setup.take() else {
            return;
        };
        self.mode = Mode::Chat;
        for line in &panel.kept {
            self.note(line);
        }
        self.refresh_connection();
        let first = !crate::setup::has_selection(&self.settings());
        match result {
            Ok(Some((prov, model))) => {
                self.persist_model_selection(Some(prov), model);
                if first && self.chrome.held_prompt.is_none() {
                    self.note("Ready: describe a task below. /model switches models, /help lists commands.");
                }
            }
            Ok(None) if panel.action == crate::setup::Action::Login => {
                if !self.show_model_picker(None) {
                    self.note(NO_MODELS);
                }
            }
            Ok(None) => self.after_disconnect(),
            Err(e) if e == "Cancelled" => {}
            Err(e) if e == crate::setup::NOTHING_CONFIGURED => {
                self.note("Nothing to disconnect. Use /login to connect a provider.");
            }
            Err(e) => self.error(&e),
        }
        if let Some(prompt) = self.chrome.held_prompt.take() {
            if self.mode == Mode::Chat && self.empty_connection_hint() == "READY" {
                self.submit_prompt(prompt);
            } else if self.composer.text().is_empty() {
                self.composer.load(&prompt);
            }
        }
        self.dirty = Dirty::all();
    }
    fn after_disconnect(&mut self) {
        use providers::ResolveError::{Authentication, UnknownProvider};
        self.refresh_connection();
        let s = self.settings().clone();
        let gone = match providers::resolve_endpoint(&s, &self.core.data_dir) {
            Err(UnknownProvider(_)) => true,
            Err(Authentication(_)) => self.chrome.chatgpt_account.is_some(),
            _ => false,
        };
        if gone {
            let next = config::Settings {
                provider: None,
                model: String::new(),
                ..s
            };
            match self.core.save_settings(&next) {
                Ok(()) => *self.settings() = next,
                Err(e) => self.error(&format!("could not clear the model selection: {e}")),
            }
            self.refresh_connection();
        }
        let msg = [
            "Provider disconnected.",
            "Provider disconnected, and no model is selected. Use /model or /login.",
        ];
        self.note(msg[usize::from(gone)]);
    }
    fn open_model_picker(&mut self) {
        if self.show_model_picker(None) {
        } else if self.running {
            self.note(NO_MODELS);
        } else {
            self.chrome.setup_request = Some((crate::setup::Action::Login, None));
            self.chrome.setup_why = Some("No model is connected yet. Choose how to connect.");
        }
    }
    fn show_model_picker(&mut self, at: Option<crate::setup::Selection>) -> bool {
        let s = self.settings().clone();
        let has_url = !s.base_url.trim().is_empty();
        let mut p = model_picker::ModelPickerState::load(
            &self.core.data_dir,
            s.provider.as_deref(),
            &s.model,
            has_url,
        );
        if p.items.is_empty() {
            return false;
        }
        if let Some((prov, model)) = at {
            let hit = |&i: &usize| {
                p.items[i].provider.as_deref() == Some(prov.as_str()) && p.items[i].id == model
            };
            p.selected = p.filtered.iter().position(hit).unwrap_or(0);
        }
        self.model_picker = Some(p);
        self.enter_mode(Mode::ModelPicker);
        true
    }
    fn refresh_connection(&mut self) {
        let prov = self.settings().provider.clone();
        let cat = providers::load_providers(&self.core.data_dir);
        let acct = prov
            .as_deref()
            .and_then(|p| cat.get(p))
            .and_then(|p| p.chatgpt_account.as_deref());
        self.chrome.chatgpt_account = acct.map(one_line);
        self.dirty.mark_chrome();
    }
    fn empty_connection_hint(&self) -> String {
        use providers::ResolveError::*;
        let (dir, mut s) = (&self.core.data_dir, self.settings().clone());
        match providers::resolve_endpoint(&s, dir) {
            Ok(_) => "READY".into(),
            Err(err @ (MissingEndpoint | MissingModel | Unconfigured { .. })) => {
                for (name, prov) in providers::load_providers(dir) {
                    s.provider = Some(name);
                    for m in prov.models {
                        s.model = m.id;
                        if providers::resolve_endpoint(&s, dir).is_ok() {
                            return "no model connected: type /model to choose one".into();
                        }
                    }
                }
                match err {
                    MissingEndpoint | Unconfigured { endpoint: true, .. } => HINT_LOGIN.into(),
                    _ => err.to_string(),
                }
            }
            Err(e) => e.to_string(),
        }
    }
    fn persist_model_selection(&mut self, provider: Option<String>, model: String) {
        let next = model_selection(&self.settings(), provider.clone(), model.clone());
        let sized = config::Settings {
            reasoning_effort: None,
            ..next.clone()
        };
        let res = providers::resolve_endpoint(&sized, &self.core.data_dir);
        if let (Some(n), Err(providers::ResolveError::MissingContextTokens)) = (&provider, res) {
            let fix = format!("/login {n} saves one for a model the server lists, or set its context_tokens in providers.json");
            return self.error(&format!(
                "{n} has no context window saved for {model}, so the selection is unchanged: {fix}"
            ));
        }
        match self.core.save_settings(&next) {
            Ok(()) => {
                *self.settings() = next;
                self.refresh_connection();
                let src = provider.map(|n| format!(" from {n}")).unwrap_or_default();
                self.note(&format!("model set to {model}{src}"));
                let s = self.settings().clone();
                if let Err(providers::ResolveError::ReasoningEffort(e)) =
                    providers::resolve(&s, &self.core.data_dir)
                {
                    self.error(&e);
                }
            }
            Err(e) => self.error(&format!("could not save model selection: {e}")),
        }
    }
    fn on_history_search_key(&mut self, key: KeyEvent) {
        use KeyCode::*;
        let Some((q, sel, ms)) = &mut self.history_search else {
            return;
        };
        match key.code {
            Esc => self.history_search = None,
            Enter => {
                if let Some(t) = ms.get(*sel).cloned() {
                    self.composer.load(&t);
                }
                (self.history_search, self.focus) = (None, Focus::Composer);
            }
            Up => *sel = sel.saturating_sub(1),
            Down if *sel + 1 < ms.len() => *sel += 1,
            _ if edit_query(q, &key) => self.refilter_history_search(),
            _ => {}
        }
    }
    fn refilter_history_search(&mut self) {
        let entries = self.composer.history_entries();
        let Some((query, sel, ms)) = &mut self.history_search else {
            return;
        };
        let q = query.to_ascii_lowercase();
        let hit = |e: &String| q.is_empty() || e.to_ascii_lowercase().contains(&q);
        *ms = entries.into_iter().filter(hit).collect();
        *sel = (*sel).min(ms.len().saturating_sub(1));
    }
    fn on_scroll_search_key(&mut self, key: KeyEvent) {
        use KeyCode::*;
        let close = |this: &mut Self| {
            if let Some((q, ..)) = this.scroll_search.take().filter(|(q, ..)| !q.is_empty()) {
                this.aux.scroll_search_last = Some(q);
            }
        };
        match key.code {
            Esc => close(self),
            Enter => {
                let has = self
                    .scroll_search
                    .as_ref()
                    .is_some_and(|(_, _, m)| !m.is_empty());
                if has {
                    self.focus_scroll_match();
                }
                close(self);
                self.focus = [Focus::Composer, Focus::Scrollback][usize::from(has)];
            }
            Tab => {
                close(self);
                self.focus = Focus::Composer;
            }
            Up | Down => {
                let d = [1, -1][usize::from(key.code == Up)];
                if let Some((_, sel, ms)) = &mut self.scroll_search {
                    if ms.is_empty() {
                        return;
                    }
                    *sel = (*sel as i32 + d).rem_euclid(ms.len() as i32) as usize;
                }
                self.focus_scroll_match();
            }
            _ if self
                .scroll_search
                .as_mut()
                .is_some_and(|(q, ..)| edit_query(q, &key)) =>
            {
                self.refilter_scroll_search(false);
            }
            _ => {}
        }
    }
    fn refilter_scroll_search(&mut self, live: bool) {
        let Some((query, sel, ms)) = &mut self.scroll_search else {
            return;
        };
        self.chrome.find_previews.clear();
        let kept = ms.get(*sel).copied().filter(|_| live);
        *ms = self.transcript.find_matches(query);
        let fallback = ms.len().saturating_sub(1);
        *sel = kept
            .and_then(|b| ms.iter().position(|&m| m == b))
            .unwrap_or(fallback);
        self.focus_scroll_match();
    }
    fn focus_scroll_match(&mut self) {
        let Some((_, sel, ms)) = &self.scroll_search else {
            return;
        };
        if let Some(&bi) = ms.get(*sel) {
            self.transcript.select_find_match(bi);
            self.focus = Focus::Scrollback;
        } else {
            self.transcript.clear_selection();
        }
    }
    fn step_last_scroll_search(&mut self, delta: i32) {
        let Some(q) = self
            .aux
            .scroll_search_last
            .as_deref()
            .filter(|q| !q.is_empty())
        else {
            return;
        };
        let ms = self.transcript.find_matches(q);
        if ms.is_empty() {
            return self.note("no matches");
        }
        let cur = self.transcript.selected();
        let next = match cur.and_then(|c| ms.iter().position(|&b| b == c)) {
            Some(pos) => (pos as i32 + delta).rem_euclid(ms.len() as i32) as usize,
            None if delta > 0 => ms
                .iter()
                .position(|&b| cur.is_none_or(|c| b >= c))
                .unwrap_or(0),
            None => ms
                .iter()
                .rposition(|&b| cur.is_none_or(|c| b <= c))
                .unwrap_or(ms.len() - 1),
        };
        self.transcript.select_find_match(ms[next]);
        self.focus = Focus::Scrollback;
    }
    fn sync_completion(&mut self) {
        if self.mode != Mode::Chat || self.pending_approval.is_some() {
            self.completion = None;
            return;
        }
        let (row, col, line) = self.composer.cursor_context();
        let Some((kind, token_start, q)) = completion::trigger(line, col, row == 0) else {
            self.completion = None;
            return;
        };
        let token_len = q.chars().count() + 1;
        if self.completion.is_none() {
            match kind {
                completion::Kind::File if !self.chrome.file_index_pending => {
                    self.chrome.file_index_pending = true;
                    let (root, tx) = (self.project.clone(), self.files_tx.clone());
                    spawn_blocking(move || {
                        let _ = tx.send(completion::scan_files(&root));
                    });
                }
                completion::Kind::Slash => self.rescan_templates(),
                _ => {}
            }
        }
        let (items, total_matches) = match kind {
            completion::Kind::Slash => {
                let it = completion::slash_items(&q, &self.templates);
                let n = it.len();
                (it, n)
            }
            completion::Kind::File => {
                let idx = self.chrome.file_index.as_ref();
                idx.map_or((Vec::new(), 0), |f| completion::file_items(f, &q))
            }
        };
        let pop = completion::Popup {
            kind,
            items,
            selected: 0,
            token_start,
            token_len,
            total_matches,
        };
        self.completion = Some(pop);
    }
    fn on_sessions_key(&mut self, key: KeyEvent) {
        use KeyCode::*;
        let Some(panel) = &mut self.sessions_panel else {
            self.mode = Mode::Chat;
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(id) = panel.confirm_delete.take() {
            if key.code == Esc {
                return;
            }
            if key.code == Enter {
                match sessions::delete(&self.core, &id) {
                    Ok(()) => {
                        panel.remove(&id);
                        let cur = self.session_id.as_deref() == Some(id.as_str());
                        if cur {
                            self.session_id = None;
                            self.core.reset_session_effort();
                            self.aux.created_session = false;
                            self.aux.resumed_awaiting_hydration = false;
                            self.drop_start();
                        } else if self.session_id.is_none() && self.aux.starting.is_some() {
                            self.chrome.deleted_while_starting.push(id);
                        }
                        if self
                            .sessions_panel
                            .as_ref()
                            .is_some_and(|p| p.items.is_empty())
                        {
                            (self.mode, self.sessions_panel) = (Mode::Chat, None);
                            self.note("no sessions left in this project");
                        }
                        if cur {
                            self.end_deleted_turn();
                        }
                    }
                    Err(e) => self.session_err(e),
                }
                return;
            }
        }
        let sel = || panel.selected_item().map(|s| s.id.clone());
        match key.code {
            Esc => (self.mode, self.sessions_panel) = (Mode::Chat, None),
            Up => panel.prev(),
            Down => panel.next(),
            Backspace => panel.backspace(),
            Delete => panel.confirm_delete = sel(),
            Char('d' | 'D') if ctrl => panel.confirm_delete = sel(),
            Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => panel.push(c),
            Enter => {
                if let Some(id) = sel() {
                    (self.mode, self.sessions_panel) = (Mode::Chat, None);
                    if self.session_id.as_deref() == Some(id.as_str()) {
                        self.note("already in this session");
                    } else {
                        self.switch_to_session(id);
                    }
                }
            }
            _ => {}
        }
    }
    fn switch_to_session(&mut self, id: String) -> bool {
        if let Err(e) = sessions::attach(&self.core, &id) {
            self.error(&e);
            return false;
        }
        if !self.reset_for_new_session() {
            let _ = sessions::detach(&self.core, &id);
            return false;
        }
        self.left_running.retain(|left| *left != id);
        self.session_id = Some(id.clone());
        self.replay(&id);
        true
    }
    fn fork_current(&mut self, turn: Option<&str>) {
        if self.running {
            return self.note("a turn is running; fork once it finishes or Esc cancels it");
        }
        let Some(parent) = self.session_id.clone() else {
            return self.note("no session yet; nothing to fork");
        };
        let at = match turn.map(str::parse) {
            None => sessions::ForkAt::End,
            Some(Ok(n)) => sessions::ForkAt::Turn(n),
            Some(Err(_)) => {
                return self.note("/rewind takes a turn number; /rewind alone lists the turns")
            }
        };
        match sessions::fork(&self.core, &parent, at) {
            Ok(child) => {
                let (id, from) = (child.id, child.forked_from.map_or(0, |f| f.message_index));
                let short = sessions_ui::short_id(&id).to_string();
                let msg = if self.switch_to_session(id) {
                    let p = sessions_ui::short_id(&parent);
                    format!("forked from {p} at message {from}; the original is in /resume")
                } else {
                    format!("the branch {short} was made but not opened; it is in /resume")
                };
                self.note(&msg);
            }
            Err(e) => self.session_err(e),
        }
    }
    async fn handle_submit(&mut self, text: String) -> std::io::Result<()> {
        self.refresh_project_root();
        let text = if let Some(cmd) = text.strip_prefix('/') {
            let head = cmd.split_whitespace().next().unwrap_or("");
            let builtin = head == "exit" || completion::shadows_templates(head);
            let exp = (!builtin)
                .then(|| templates::expand_slash_line(&self.core.data_dir, &self.project, &text))
                .flatten();
            match exp {
                Some(t) => t,
                None => {
                    self.slash(cmd).await;
                    return Ok(());
                }
            }
        } else {
            text
        };
        self.submit_prompt(text);
        Ok(())
    }
    fn submit_prompt(&mut self, text: String) {
        let need_login = !self.running
            && self.queued.is_empty()
            && self.settings().model.is_empty()
            && !crate::setup::has_selection(&self.settings())
            && self.empty_connection_hint() == HINT_LOGIN
            && crate::require_human("changing provider authentication", "openmax --login").is_ok();
        if need_login {
            self.chrome.held_prompt = Some(text);
            self.chrome.setup_request = Some((crate::setup::Action::Login, None));
            self.chrome.setup_why = Some(
                "Connect a model to send your prompt. It goes out as soon as one is connected.",
            );
            return;
        }
        if !self.running && self.chrome.gate_change {
            self.queued.push(text);
            self.transcript.follow();
            return self.dirty.mark_chat();
        }
        if !self.running && self.aux.steered == 0 && !self.queued.is_empty() {
            self.queued.push(text);
            return self.send_next_queued();
        }
        self.submit_now(text, false);
    }
    fn submit_now(&mut self, text: String, from_queue: bool) {
        if self.running {
            let steers = self.steers_next();
            if let Some(s) = self.aux.starting.as_mut().filter(|_| steers) {
                s.steers += 1;
            } else if steers
                && self
                    .session_id
                    .as_ref()
                    .is_some_and(|id| self.core.steer(id, text.clone()).is_ok())
            {
                self.aux.steered += 1;
            }
            self.queued.push(text);
            self.transcript.follow();
            return self.dirty.mark_chat();
        }
        self.refresh_connection();
        self.insert_user_block(&text);
        self.transcript.follow();
        self.chrome.start_seq += 1;
        self.starts_in_flight += 1;
        let (seq, tx, core) = (
            self.chrome.start_seq,
            self.start_tx.clone(),
            self.core.clone(),
        );
        let (existing, proj, prompt) =
            (self.session_id.clone(), self.project.clone(), text.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        tokio::spawn(async move {
            let session = existing.clone();
            let done = spawn_blocking(move || {
                let (id, created) = match existing {
                    Some(id) => (id, false),
                    None => match sessions::create(&core, proj.display().to_string()) {
                        Ok(m) => (m.id, true),
                        Err(e) => {
                            let started = Err(sessions::refusal_with_repair(&core, e));
                            return Started {
                                seq,
                                session: None,
                                created: false,
                                started,
                            };
                        }
                    },
                };
                let started = agent::start_turn(core.clone(), id.clone(), proj, prompt);
                if started.is_ok() && flag.load(Ordering::SeqCst) {
                    core.cancel(&id);
                }
                Started {
                    seq,
                    session: Some(id),
                    created,
                    started,
                }
            })
            .await
            .unwrap_or_else(|e| {
                let started = Err(format!("the turn did not start: {e}"));
                Started {
                    seq,
                    session,
                    created: false,
                    started,
                }
            });
            let _ = tx.send(StartReport::Started(done));
        });
        let (gate_verdict, presence) = (self.aux.gate_verdict.take(), self.chrome.presence);
        let st = Starting {
            seq,
            cancel,
            text: text.clone(),
            from_queue,
            gate_verdict,
            presence,
            steers: 0,
        };
        (self.aux.starting, self.running) = (Some(st), true);
        self.set_presence(Presence::Working);
        self.aux.pending_submit = Some(text);
        (self.turn_started, self.first_token, self.stream_chars) = (Some(Instant::now()), None, 0);
        (self.last_token, self.stream_time) = (None, Duration::ZERO);
        self.clear_live_tail();
        self.dirty.mark_chat();
    }
    fn committed_steers(&self) -> usize {
        self.aux.steered + self.aux.starting.as_ref().map_or(0, |s| s.steers)
    }
    fn steers_next(&self) -> bool {
        self.committed_steers() == self.queued.len()
    }
    fn on_start_report(&mut self, report: StartReport) {
        match report {
            StartReport::Started(done) => self.on_started(done),
            StartReport::Release { id, discard } => {
                self.starts_in_flight = self.starts_in_flight.saturating_sub(1);
                self.release_abandoned(id, discard);
            }
        }
        if self.aux.starting.is_none() {
            for (id, discard) in std::mem::take(&mut self.parked_releases) {
                self.release_abandoned(id, discard);
            }
        }
    }
    fn on_started(&mut self, done: Started) {
        self.starts_in_flight = self.starts_in_flight.saturating_sub(1);
        let dels = &mut self.chrome.deleted_while_starting;
        let del = done.created && done.session.as_ref().is_some_and(|id| dels.contains(id));
        if self.starts_in_flight == 0 {
            dels.clear();
        }
        let start = match self.aux.starting.take_if(|s| s.seq == done.seq) {
            Some(s) if !del => s,
            cur => {
                if cur.is_some() {
                    self.end_deleted_turn();
                }
                if let Some(id) = done.session {
                    self.aux.early_events.retain(|e| e.session_id != id);
                    if done.started.is_ok() {
                        self.core.cancel(&id);
                    }
                    self.release_abandoned(id, done.created && !del);
                }
                return;
            }
        };
        let early = std::mem::take(&mut self.aux.early_events);
        if let Some(id) = done.session.clone().filter(|_| done.created) {
            self.session_id = Some(id);
            (
                self.aux.created_session,
                self.aux.resumed_awaiting_hydration,
            ) = (true, false);
        }
        match done.started {
            Ok(()) => {
                if let Some(id) = done.session.as_ref() {
                    if start.cancel.load(Ordering::SeqCst) {
                        self.core.cancel(id);
                    } else {
                        for _ in 0..start.steers {
                            let t = self.queued.get(self.aux.steered);
                            if !t.is_some_and(|t| self.core.steer(id, t.clone()).is_ok()) {
                                break;
                            }
                            self.aux.steered += 1;
                        }
                    }
                }
            }
            Err(e) => {
                (self.running, self.aux.pending_submit, self.turn_started) = (false, None, None);
                self.aux.gate_verdict = start.gate_verdict;
                self.chrome.presence = start.presence;
                self.emit_presence_title();
                let _ = self.transcript.pop_last_user();
                self.refilter_scroll_search(true);
                self.error(&e);
                if start.from_queue {
                    self.queued.insert(0, start.text);
                    self.return_queue_to_composer();
                } else {
                    self.return_queue_to_composer();
                    self.restore_to_composer(start.text);
                }
            }
        }
        for env in early {
            if Some(&env.session_id) == done.session.as_ref() {
                self.on_agent_event(env.event);
            }
        }
        self.flush_queue_if_due();
    }
    fn end_deleted_turn(&mut self) {
        if self.running {
            self.compacting = false;
            self.on_agent_event(AgentEvent::Done {
                stop_reason: "cancelled".into(),
            });
        }
    }
    fn release_abandoned(&mut self, id: String, discard: bool) {
        if self.session_id.as_deref() == Some(id.as_str()) {
            return;
        }
        if self.aux.starting.is_some() {
            return self.parked_releases.push((id, discard));
        }
        if sessions::detach(&self.core, &id).is_err() {
            self.starts_in_flight += 1;
            let (core, tx) = (self.core.clone(), self.start_tx.clone());
            tokio::spawn(async move {
                drop(core.sessions.lock().await);
                let _ = tx.send(StartReport::Release { id, discard });
            });
            return;
        }
        if discard {
            self.retire_created(id, false);
        }
    }
    async fn abandon_starts_on_exit(&mut self) {
        self.drop_start();
        self.settle_starts().await;
    }
    async fn settle_starts(&mut self) {
        let Some(mut rx) = self.start_rx.take() else {
            return;
        };
        while self.starts_in_flight > 0 {
            let Some(report) = rx.recv().await else { break };
            self.on_start_report(report);
        }
        self.start_rx = Some(rx);
    }
    fn cancel_turn(&mut self) {
        if let Some(id) = &self.session_id {
            self.core.cancel(id);
        }
        if let Some(s) = &self.aux.starting {
            s.cancel.store(true, Ordering::SeqCst);
        }
    }
    fn drop_start(&mut self) {
        if let Some(s) = self.aux.starting.take() {
            s.cancel.store(true, Ordering::SeqCst);
        }
    }
    fn rescan_templates(&mut self) {
        let (data, proj) = (&self.core.data_dir, &self.project);
        let found = templates::discover(data, proj);
        self.templates = found.into_iter().map(|t| (t.name, t.description)).collect();
        for name in completion::TEMPLATE_WINS {
            let miss = !self.templates.iter().any(|(t, _)| t == name);
            if miss && templates::expand_slash_line(data, proj, &format!("/{name}")).is_some() {
                self.templates.push((name.to_string(), String::new()));
            }
        }
    }
    fn settings(&self) -> std::sync::MutexGuard<'_, config::Settings> {
        self.core.settings.lock().unwrap()
    }
    fn open_slash_popup(&mut self, rows: impl IntoIterator<Item = PopRow>, sel: usize) {
        let mk = |(insert, label, d): PopRow| completion::Item {
            insert,
            label,
            detail: d.into(),
            submits: true,
        };
        let items: Vec<_> = rows.into_iter().map(mk).collect();
        let n = items.len();
        let pop = completion::Popup {
            kind: completion::Kind::Slash,
            items,
            selected: sel,
            token_start: 0,
            token_len: 0,
            total_matches: n,
        };
        self.completion = Some(pop);
        self.dirty.mark_chrome();
    }
    fn push_block(&mut self, block: Lines, show_start: bool) {
        self.transcript.push(block);
        if show_start {
            self.transcript.show_latest_from_start();
        }
        self.dirty.mark_chat();
    }
    fn clear_approval(&mut self) {
        (self.pending_approval, self.aux.approval_call_id) = (None, None);
        (self.aux.approval_call, self.aux.approval_area) = (Default::default(), Rect::default());
        self.approval_grant_fully_shown = true;
    }
    fn commit_assistant(&mut self, text: String, finish_stream: bool) {
        if text.trim().is_empty() {
            return;
        }
        self.aux.last_assistant_response = Some(text.clone());
        let md = if finish_stream {
            self.tail.stream_md.finish(&text)
        } else {
            markdown::render(&text)
        };
        self.transcript.push_assistant(md);
        self.refilter_scroll_search(true);
    }
    async fn slash(&mut self, cmd: &str) {
        let cmd = cmd.trim();
        let cut = cmd.find(char::is_whitespace).unwrap_or(cmd.len());
        let (head, raw) = (&cmd[..cut], cmd[cut..].trim());
        let rest: Vec<&str> = raw.split_whitespace().collect();
        match head {
            "help" => {
                let mut b = vec![sline("Key bindings", theme::WARN_BOLD)];
                b.extend(HELP_KEYS.lines().filter_map(|l| l.split_once('\t')).map(|(k, d)| help_line(k, d)));
                b.extend([Line::default(), sline("Commands", theme::WARN_BOLD)]);
                let cmds = completion::COMMANDS
                    .iter()
                    .filter(|s| !completion::taken_by_template(s.name, &self.templates))
                    .map(|s| help_line(&s.usage(), s.description));
                b.extend(cmds);
                let tmpls: Lines = self
                    .templates
                    .iter()
                    .filter(|(n, _)| !completion::shadows_templates(n))
                    .map(|(n, d)| help_line(&format!("/{n}"), if d.is_empty() { "prompt template" } else { d }))
                    .collect();
                if !tmpls.is_empty() { b.push(Line::default()); b.extend(tmpls); }
                self.push_block(b, true);
            }
            "effort" if raw.is_empty() => {
                let cur = self.settings().reasoning_effort.map_or("default", config::ReasoningEffort::as_str);
                let lvls = self.effort_levels();
                let sel = lvls.iter().position(|l| *l == cur).unwrap_or(0);
                let rows = lvls.iter().map(|l| {
                    // One row says what the list is; the rest are the levels alone.
                    let d = ["", "send no level: the model uses its own"][usize::from(*l == "default")];
                    (format!("/effort {l}"), (*l).to_string(), d)
                });
                self.open_slash_popup(rows, sel);
            }
            "effort" => match config::ReasoningEffort::parse(raw) {
                Err(e) => self.error(&e),
                Ok(eff) => match self.core.set_reasoning_effort(eff, true) {
                    Ok(saved) => {
                        self.refresh_connection();
                        let sc = ["for this run only (temporary endpoint)", "saved"][usize::from(saved)];
                        self.note(&format!("reasoning effort requested: {raw}; {sc}; applies to the next turn (model support varies)"));
                    }
                    Err(e) => self.error(&format!("could not save reasoning effort: {e}")),
                },
            },
            "login" | "logout" if self.running => self.error("finish or cancel the current turn before changing provider credentials"),
            "login" | "logout" if rest.len() > 1 => self.note(&format!("usage: /{head} [provider]")),
            "login" | "logout" => {
                let act = [crate::setup::Action::Logout, crate::setup::Action::Login][usize::from(head == "login")];
                self.chrome.setup_request = Some((act, rest.first().map(|t| (*t).to_string())));
            }
            "model" if raw.is_empty() => self.open_model_picker(),
            "model" => {
                let p = self.settings().provider.clone();
                self.persist_model_selection(p, raw.to_string());
            }
            "export" => {
                let s = self.session_id.as_deref().map_or("session", sessions_ui::short_id);
                let target = self.project.join(if raw.is_empty() { format!("openmax-{s}.md") } else { raw.into() });
                #[expect(clippy::disallowed_methods, reason = "writes where the user points, through links and keeping the file's mode; a failure is reported")]
                match std::fs::write(&target, self.transcript.export_text()) {
                    Ok(()) => self.note(&format!("exported transcript to {}", target.display())),
                    Err(e) => self.error(&format!("export to {} failed: {e}", target.display())),
                }
            }
            "copy" => match self.aux.last_assistant_response.clone().or_else(|| self.transcript.last_assistant_text()) {
                Some(t) => self.note_copy(&t, "latest assistant response"),
                None => self.note("no assistant response to copy"),
            },
            "provider" => {
                let Some(&name) = rest.first() else { return self.open_model_picker() };
                let provs = providers::load_providers(&self.core.data_dir);
                let Some(p) = provs.get(name) else {
                    return self.note(&format!("unknown provider '{name}'; define it in ~/.openmax/providers.json"));
                };
                {
                    let mut s = self.settings();
                    s.provider = Some(name.to_string());
                    if !p.models.is_empty() && !p.models.iter().any(|m| m.id == s.model) { s.model = p.models[0].id.clone(); }
                    let _ = self.core.save_settings(&s);
                }
                self.refresh_connection();
                let res = providers::resolve(&self.settings(), &self.core.data_dir);
                match res {
                    Ok(ep) => self.note(&format!("provider {name} → {} ({})", extensions::display_base_url(&ep.base_url), ep.model)),
                    Err(e) => self.error(&e.to_string()),
                }
            }
            "permissions" if raw.is_empty() => {
                use config::ApprovalMode::*;
                const MODES: [(config::ApprovalMode, &str); 3] = [
                    (Auto, "new project default; tools run without asking"),
                    (Ask, "approve mutating calls"),
                    (Readonly, "refuse mutating calls"),
                ];
                let cur = self.approval_mode();
                let sel = MODES.iter().position(|(m, _)| *m == cur).unwrap_or(0);
                self.open_slash_popup(MODES.iter().map(|(m, d)| (format!("/permissions {}", m.as_str()), m.as_str().into(), *d)), sel);
            }
            "permissions" | "approvals" => match config::ApprovalMode::parse(raw) {
                Some(m) => { self.select_approval_mode(m); }
                None => self.note(&format!("usage: /{head} auto|ask|readonly")),
            },
            "resume" => match sessions::list(&self.core, &self.project.display().to_string()) {
                Ok(items) if items.is_empty() => self.note("no sessions in this project yet"),
                Ok(items) => { self.sessions_panel = Some(sessions_ui::SessionsState::new(items)); self.enter_mode(Mode::Sessions); }
                Err(e) => self.session_err(e),
            },
            "reload" | "compact" if self.aux.starting.is_some() => {
                let msg = ["the agent is already working in this session", "a turn is in flight; run /reload after it finishes"];
                self.error(msg[usize::from(head == "reload")]);
            }
            "reload" | "compact" if self.session_id.is_none() => {
                let msg = ["no session yet; nothing to compact", "no session yet; a new session always freezes the current config"];
                self.note(msg[usize::from(head == "reload")]);
            }
            "reload" => match agent::reload_session(&self.core, &self.session_id.clone().unwrap(), &self.project).await {
                Ok((t, sk, _, runs)) => {
                    self.note(&format!("re-frozen: {}, {} (prompt cache will re-prefill once)", plural(t, "tool"), plural(sk, "skill")));
                    self.note_tool_runs(runs);
                }
                Err(e) => self.error(&e),
            },
            "compact" => match agent::compact_session(&self.core, &self.session_id.clone().unwrap(), &self.project) {
                Ok(()) => {
                    (self.running, self.compacting) = (true, true);
                    self.set_presence(Presence::Working);
                    self.dirty.mark_chrome();
                    self.note("compacting…");
                }
                Err(e) => self.error(&e),
            },
            "new" | "clear" => if self.reset_for_new_session() { self.note("new session"); },
            "fork" => self.fork_current(None),
            "rewind" => match rest.first() { Some(t) => self.fork_current(Some(t)), None => self.list_turns() },
            "context" => {
                let frozen = match &self.session_id {
                    Some(id) => self.core.sessions.lock().await.get(id).map(|d| d.prompt_breakdown.as_ref().clone()),
                    None => None,
                };
                let (bd, is_frozen) = match frozen {
                    Some(b) => (b, true),
                    None => {
                        let reg = preview_registry(&self.core, &self.project).await;
                        let cap = prompt::agents_md_cap(&self.settings(), &self.core.data_dir);
                        (prompt::system_prompt_with_breakdown(&self.project, &reg, cap).1, false)
                    }
                };
                let cache = self.session_id.as_deref().map(|id| sessions::load_usage(&self.core, id));
                let cache = cache.as_deref().and_then(sessions::cache_hit_totals);
                let prov = match (is_frozen, self.aux.resumed_awaiting_hydration) {
                    (true, _) => context::Provenance::Frozen,
                    (_, true) => context::Provenance::ResumedPending,
                    _ => context::Provenance::NewPreview,
                };
                self.transcript.push(context::context_block(&bd, prov, self.aux.budget, self.cache_pct, cache));
            }
            "tools" | "skills" => {
                let (core, proj, sid, tools) = (self.core.clone(), self.project.clone(), self.session_id.clone(), head == "tools");
                self.spawn_listing(false, async move {
                    let (dir, root) = (core.data_dir.clone(), proj.clone());
                    let u = spawn_blocking(move || sessions::load_extension_usage(&dir, &root).ok()).await.ok().flatten();
                    let block = |reg: &registry::Registry, f| {
                        if tools { extensions::tools_block(reg, f, u.as_ref()) } else { extensions::skills_block(&reg.skills, &proj, f, u.as_ref()) }
                    };
                    let frozen = {
                        let s = core.sessions.lock().await;
                        sid.as_ref().and_then(|id| s.get(id)).map(|d| block(&d.registry, true))
                    };
                    match frozen { Some(ls) => ls, None => block(&preview_registry(&core, &proj).await, false) }
                });
            }
            "memory" => {
                let proj = self.project.clone();
                self.spawn_listing(false, async move {
                    let now = open_max_core::memory::unix_now();
                    let scan = spawn_blocking(move || open_max_core::memory::scan(&proj, now)).await.unwrap_or_default();
                    crate::ui::memory::memory_block(&scan)
                });
            }
            "status" => self.slash_status(),
            "update" if self.running => self.note("finish or cancel the turn before /update"),
            "update" => match Box::pin(crate::update::prepare()).await {
                Ok(()) => { crate::update::request(self.session_id.clone()); self.should_quit = true; }
                Err(why) => self.note(&why),
            },
            "usage" | "cost" => {
                let mut b = self.session_token_lines();
                b.push(sline("  summed from the usage the provider reported for each request of this session; no prices, since Open Max has no price table", DIM));
                self.push_block(b, false);
            }
            "diff" => {
                let cmp = self.aux.compacted_before_replay;
                let b = match raw {
                    "" => diff_ui::summary(self.transcript.file_changes(), cmp),
                    "all" => diff_ui::combined(self.transcript.file_changes(), cmp),
                    _ => return self.note("usage: /diff lists the changed files · /diff all opens the combined diff"),
                };
                self.push_block(b, true);
            }
            "gate" => {
                let left = self.left_running.iter().any(|id| self.core.is_running(id));
                if !raw.is_empty() {
                    if self.running || left {
                        return self.note("finish or cancel the turn before /gate changes the gate; /gate alone shows it");
                    }
                    if self.chrome.gate_change {
                        return self.note("the last /gate change is still being written; run /gate again in a moment");
                    }
                    (self.chrome.gate_change, self.aux.gate_verdict) = (true, None);
                }
                let ctx = crate::gate::Context {
                    project: self.project.clone(), data_dir: self.core.data_dir.clone(),
                    mode: self.approval_mode(), last: self.aux.gate_verdict,
                };
                let arg = raw.to_string();
                self.spawn_listing(self.chrome.gate_change, async move {
                    spawn_blocking(move || crate::gate::run(&ctx, &arg)).await.unwrap_or_default()
                });
            }
            "quit" | "exit" => self.should_quit = true,
            other => match HABITS.iter().find(|(names, _)| names.contains(&other)) {
                Some((_, ptr)) => self.note(&format!("/{other} is not a command here; {ptr}")),
                None => self.note(&format!("unknown command: /{other} (see /help; prompt templates live in .agents/prompts/)")),
            },
        }
    }
    fn slash_status(&mut self) {
        let s = self.settings().clone();
        let (prov, model, url, ctx_toks) = match providers::resolve(&s, &self.core.data_dir) {
            Ok(ep) => (
                ep.provider.unwrap_or_else(|| "(flat base_url)".into()),
                ep.model,
                ep.base_url,
                ep.context_tokens,
            ),
            Err(e) => (
                format!(
                    "error: {}",
                    e.to_string().lines().next().unwrap_or_default()
                ),
                s.model,
                s.base_url,
                s.context_tokens.unwrap_or(0),
            ),
        };
        let ep = extensions::display_base_url(&url);
        let host = extensions::endpoint_host(&url).unwrap_or_else(|| ep.clone());
        let ctx = match self.aux.budget {
            Some((u, t)) => format!("{}%", budget_pct(u, t)),
            None => "0%".into(),
        };
        let ctx_l = match ctx_toks {
            0 => format!("{ctx} tokens of an unset window (context_tokens)"),
            n => format!("{ctx} of {n} tokens"),
        };
        let cache = match self.cache_pct {
            Some(p) => format!("{p}% prompt tokens"),
            None => "not reported".into(),
        };
        let ttft = match (self.turn_started, self.first_token) {
            (Some(a), Some(b)) => format!("{} ms", b.saturating_duration_since(a).as_millis()),
            _ => "not available".into(),
        };
        let tput = match self.tok_per_sec() {
            r if r > 0.0 => format!("{r:.1} tokens/s"),
            _ => "not available".into(),
        };
        let priv_note = "no telemetry · sessions stay local · external tools may use the network";
        let mut b = vec![
            kv("provider", &prov),
            kv("model", &model),
            kv("endpoint", &ep),
            kv("host", &host),
            kv("approvals", self.approval_mode().as_str()),
            kv("context", &ctx_l),
            kv("cache", &cache),
        ];
        b.extend(self.session_token_lines());
        b.extend([
            kv("ttft", &ttft),
            kv("throughput", &tput),
            kv("session", self.session_id.as_deref().unwrap_or("none yet")),
            kv("project", &self.project.display().to_string()),
            kv("data", &self.core.data_dir.display().to_string()),
            sline("  network", theme::ACCENT_BOLD),
            kv("  dest", &ep),
            kv("  privacy", priv_note),
            kv("  updates", &crate::update::status()),
        ]);
        self.transcript.push(b);
        self.spawn_listing(false, async {
            let left = spawn_blocking(crate::leftover::still_running)
                .await
                .unwrap_or_default();
            if left.is_empty() {
                return Vec::new();
            }
            let mut b = vec![sline(
                "  still running, started by this run's commands",
                theme::ACCENT_BOLD,
            )];
            for p in &left {
                b.push(kv(&format!("  {}", p.pid), &crate::leftover::describe(p)));
            }
            b.push(kv("  stop", &crate::leftover::stop_command(&left)));
            b
        });
    }
    fn list_turns(&mut self) {
        let Some(id) = self.session_id.as_deref() else {
            return self.note("no turn to rewind to yet");
        };
        let (msgs, ends) = match sessions::rewind_history(&self.core, id) {
            Ok(h) => h,
            Err(e) => {
                let r = sessions::refusal_with_repair(&self.core, e);
                return self.error(&format!("could not read the session history: {r}"));
            }
        };
        let (mut start, mut block) = (0, Vec::new());
        for (n, end) in ends.into_iter().enumerate() {
            let prompt = msgs[start..end]
                .iter()
                .filter(|m| m.role == "user" && !m.harness_note)
                .find_map(|m| m.content.as_deref())
                .unwrap_or_default();
            let prev: String = one_line(prompt).chars().take(72).collect();
            block.push(help_line(&format!("/rewind {}", n + 1), &prev));
            start = end;
        }
        if block.is_empty() {
            return self.note("no turn to rewind to yet");
        }
        self.note("/rewind <turn> returns the conversation to the end of that turn; files stay as they are");
        self.push_block(block, false);
    }
    fn spawn_listing(&self, gate: bool, f: impl Future<Output = Lines> + Send + 'static) {
        let (tx, gen) = (self.listing_tx.clone(), self.chrome.transcript_gen);
        tokio::spawn(async move {
            let _ = tx.send((gen, f.await, gate));
        });
    }
    fn on_gate(&mut self, gen: u64, lines: Lines) {
        self.chrome.gate_change = false;
        let idle = !self.running && self.pending_approval.is_none() && self.aux.steered == 0;
        if idle && !self.queued.is_empty() {
            self.send_next_queued();
        }
        self.on_listing(gen, lines);
    }
    fn on_listing(&mut self, gen: u64, lines: Lines) {
        if gen != self.chrome.transcript_gen || lines.is_empty() {
            return;
        }
        self.push_block(lines, false);
        self.refilter_scroll_search(true);
    }
    async fn on_core_event(&mut self, env: AgentEventEnvelope) {
        let cur = self.session_id.as_deref() == Some(env.session_id.as_str());
        if cur && self.aux.starting.is_some() {
            self.aux.early_events.push(env);
        } else if cur {
            self.on_agent_event(env.event);
        } else if let Some(i) = self
            .left_running
            .iter()
            .position(|id| *id == env.session_id)
        {
            if !self.core.is_running(&env.session_id) {
                let id = self.left_running.swap_remove(i);
                self.discard_if_empty(&id);
            }
        } else if self.aux.starting.is_some() && self.session_id.is_none() {
            self.aux.early_events.push(env);
        }
        self.flush_queue_if_due();
    }
    fn flush_queue_if_due(&mut self) {
        let ok = std::mem::take(&mut self.flush_queue)
            && !self.running
            && self.pending_approval.is_none();
        if ok && !self.queued.is_empty() {
            self.send_next_queued();
        }
    }
    fn send_next_queued(&mut self) {
        let text = self.queued.remove(0);
        self.refresh_project_root();
        if !self.running && self.chrome.gate_change {
            return self.queued.insert(0, text);
        }
        self.submit_now(text.clone(), true);
        if !self.running {
            self.queued.insert(0, text);
            self.return_queue_to_composer();
        }
    }
    fn return_queue_to_composer(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        let text = self.queued.join("\n");
        self.queued.clear();
        self.aux.steered = 0;
        if let Some(s) = &mut self.aux.starting {
            s.steers = 0;
        }
        self.restore_to_composer(text);
        self.note("queued input returned to the composer");
    }
    fn restore_to_composer(&mut self, mut text: String) {
        if !self.composer.is_empty() {
            text.push('\n');
            text.push_str(&self.composer.text());
        }
        self.composer.load(&text);
        self.dirty.mark_chrome();
    }
    fn unqueue_steer(&mut self, text: &str) {
        let limit = self.aux.steered.min(self.queued.len());
        if let Some(i) = self.queued[..limit].iter().position(|q| q == text) {
            self.queued.remove(i);
            self.aux.steered -= 1;
        }
    }
    fn clear_live_tail(&mut self) {
        self.stream_text = String::new();
        self.tail = TailState {
            width: self.tail.width,
            ..Default::default()
        };
        self.thinking_chars = 0;
        self.thinking_tail.clear();
    }
    fn on_agent_event(&mut self, event: AgentEvent) {
        use AgentEvent::*;
        if !matches!(event, Token { .. } | Thinking { .. }) {
            self.last_token = None;
        }
        match event {
            Token { ref text } | Thinking { ref text } => {
                let now = Instant::now();
                self.aux.reply_wait = Some(now);
                self.first_token.get_or_insert(now);
                if let Some(last) = self.last_token.replace(now) {
                    self.stream_time += now.saturating_duration_since(last);
                    self.stream_chars += text.len();
                }
                if matches!(event, Token { .. }) {
                    self.stream_text.push_str(text);
                } else {
                    self.thinking_chars += text.chars().count();
                    self.thinking_tail.push_str(text);
                    let mut cut = self.thinking_tail.len().saturating_sub(600);
                    if cut > 0 {
                        while !self.thinking_tail.is_char_boundary(cut) { cut += 1; }
                        self.thinking_tail.drain(..cut);
                    }
                }
                self.dirty.mark_tail();
            }
            MessageDone { text } => {
                self.aux.reply_wait = None;
                let same = self.stream_text == text;
                self.commit_assistant(text, same);
                self.clear_live_tail();
                self.dirty.mark_chat();
            }
            Budget { used_tokens: u, context_tokens: t } => {
                self.aux.reply_wait = (self.running && !self.compacting).then(Instant::now);
                self.aux.budget = Some((u, t));
                self.dirty.mark_chrome();
            }
            Usage { prompt_tokens: p, cached_tokens: c, .. } => {
                if let Some(id) = self.session_id.as_deref() {
                    match &mut self.chrome.usage_received {
                        Some((seen, n)) if seen == id => *n += 1,
                        slot => *slot = Some((id.to_string(), 1)),
                    }
                }
                self.cache_pct = c.filter(|_| p > 0).map(|c| ((c as f64 / p as f64) * 100.0).round() as u8);
                self.dirty.mark_chrome();
            }
            ToolStart { call_id: id, name, args } => {
                self.refresh_project_root();
                let sum = registry::summarize_call(&name, &args);
                let meta = ToolMeta { name: name.clone(), summary: sum.clone(), args, started: Some(Instant::now()) };
                let a = &mut self.aux;
                a.tool_meta.insert(id.clone(), meta);
                a.active_tools.retain(|x| x != &id);
                a.active_tools.push(id);
                (a.running_tool, a.tool_progress, a.reply_wait) = (Some((name, sum)), None, None);
                self.dirty.mark_tail();
            }
            ToolProgress { call_id: id, line, lines } => if self.aux.tool_meta.contains_key(&id) {
                self.aux.tool_progress = Some((id, line, lines));
                self.dirty.mark_tail();
            },
            Diff { call_id: id, path, diff, added, removed } => {
                self.aux.pending_diffs.insert(id, DiffText { path, diff, added, removed });
            }
            ToolEnd { call_id: id, ok, output, .. } => {
                self.aux.active_tools.retain(|x| x != &id);
                if self.aux.approval_call_id.as_deref() == Some(id.as_str()) { self.aux.approval_call_id = None; }
                let meta = self.aux.tool_meta.remove(&id).unwrap_or_else(|| ToolMeta {
                    name: "tool".into(), summary: String::new(), args: serde_json::Value::Null, started: None,
                });
                let diff = self.aux.pending_diffs.remove(&id);
                let el = meta.started.map(|t| t.elapsed());
                let card = tool_card::tool_block_timed(&meta.name, &meta.summary, ok, &output, diff.as_ref(), el);
                let output = match tool_card::reader_words(&output) {
                    said if said.len() == output.len() => output,
                    said => said.to_owned(),
                };
                self.push_tool(card, output, diff, (ok, true));
                // While the turn runs, the rows behind the latest fold as they pile up. A reader
                // in the transcript keeps the rows as they are until they are back at its end.
                if self.transcript.offset() == 0 && self.transcript.selected().is_none() && self.scroll_search.is_none() {
                    self.transcript.fold_runs_behind(LIVE_ROWS);
                }
                let a = &mut self.aux;
                a.running_tool = a.active_tools.last().and_then(|k| a.tool_meta.get(k)).map(|m| (m.name.clone(), m.summary.clone()));
                if a.running_tool.is_none() || a.tool_progress.as_ref().is_some_and(|(k, ..)| *k == id) { a.tool_progress = None; }
                self.refilter_scroll_search(true);
                self.dirty.mark_chat();
            }
            ApprovalRequest { approval_id: id, name, summary, detail, env, .. } => {
                self.approval_grant_fully_shown = env.is_empty();
                let a = &mut self.aux;
                let hit = a.active_tools.iter().rev().find_map(|cid| {
                    let m = a.tool_meta.get(cid)?;
                    (m.name == name && approval_call::matches_request(&name, &summary, &detail, &m.args)).then_some((cid.clone(), &m.args))
                });
                a.approval_call_id = hit.as_ref().map(|(cid, _)| cid.clone());
                let proj = self.project.clone();
                a.approval_call = approval_call::Call::of(&name, &summary, &detail, hit.map(|x| x.1), &|p| replaced_by_a_write(&proj, p));
                self.pending_approval = Some((id, name, summary, detail, env));
                self.approval_keys.show(approval_keys::Step::Choose);
                self.set_presence(Presence::NeedsApproval);
                self.completion = None;
                self.dirty.mark_chrome();
            }
            ApprovalSettled { approval_id: id, outcome } => {
                if !self.pending_approval.as_ref().is_some_and(|(cur, ..)| cur == &id) { return; }
                let cid = self.aux.approval_call_id.take();
                self.clear_approval();
                if let Some(m) = cid.and_then(|k| self.aux.tool_meta.get_mut(&k)) {
                    m.started = (outcome == "approved").then(Instant::now);
                }
                self.set_presence(Presence::Working);
                self.dirty.mark_chrome();
                match outcome.as_str() {
                    "timed_out" => self.note("approval timed out · declined"),
                    "cancelled" => self.note("approval cancelled"),
                    _ => {}
                }
            }
            Refrozen { tools, skills, changes, runs } => {
                let head: Vec<&str> = changes.iter().take(3).map(String::as_str).collect();
                let detail = match changes.len().saturating_sub(3) {
                    0 if head.is_empty() => String::new(),
                    0 => format!(" - {}", head.join(", ")),
                    more => format!(" - {} (+{more} more)", head.join(", ")),
                };
                self.note(&format!("toolbox changed: re-frozen with {}, {}{detail}", plural(tools, "tool"), plural(skills, "skill")));
                self.note_tool_runs(runs);
            }
            HarnessNote { text, .. } => self.note(&reader_note(&text)),
            Compacted { tokens_before: b, tokens_after: a, compacted_messages: n } => {
                if self.compacting {
                    (self.compacting, self.running) = (false, false);
                    self.set_presence(Presence::Idle);
                    self.dirty.mark_chrome();
                    self.flush_queue |= !self.queued.is_empty();
                }
                let msg = match n {
                    0 => format!("nothing to prune (~{b} tokens)"),
                    _ => format!("compacted: ~{b} to ~{a} tokens, {} archived (prompt cache will re-prefill once)", plural(n, "message")),
                };
                self.note(&msg);
            }
            Retry { attempt: a, max_attempts: m, reason } => {
                self.clear_live_tail();
                self.aux.reply_wait = Some(Instant::now());
                self.note(&format!("{}; retrying ({a} of {m})", one_line(&reason)));
                self.dirty.mark_tail();
            }
            CompactionSkipped { reason } => self.note(&format!("no notes for the context cut: {}", one_line(&reason))),
            SchemasOverBudget { schema_tokens: s, budget_tokens: b } => self.note(&format!(
                "tool schemas cost ~{s} tokens of the ~{b} this context window can spend: little is left for the \
                 conversation, so history is compacted early and turns may not fit at all. Remove tools (/tools, openmax --spec usage) and /reload, or raise context_tokens"
            )),
            HookFailed { hook, event, detail } => self.note(&format!("hook '{hook}' failed on {event}: {detail}")),
            TurnRefused { hook, reason, continuation: c, continuations_left: l } => {
                if hook == crate::gate::NAME { self.aux.gate_verdict = Some(GATE_REFUSED); }
                self.note(&format!(
                    "turn_end gate '{hook}' refused completion (refusal {} of this turn; this gate may refuse {} more); its reason continues the turn:",
                    c + 1,
                    l.saturating_sub(1),
                ));
                self.insert_user_block(&reason);
                self.refilter_scroll_search(true);
            }
            TurnVerified { hooks } => if hooks.iter().any(|h| h == crate::gate::NAME) {
                self.aux.gate_verdict = Some("it passed the latest end of a turn in this session, which was verified");
            },
            SteerAccepted { text } => {
                self.unqueue_steer(&text);
                self.insert_user_block(&text);
                self.refilter_scroll_search(true);
            }
            SteerBlocked { text, reason } => {
                self.unqueue_steer(&text);
                self.restore_to_composer(text);
                self.error(&format!("steer blocked: {reason}"));
            }
            Done { stop_reason } => {
                (self.running, self.aux.steered) = (false, 0);
                self.set_presence(Presence::Idle);
                let a = &mut self.aux;
                (a.running_tool, a.tool_progress, a.reply_wait) = (None, None, None);
                a.tool_meta.clear();
                a.active_tools.clear();
                a.pending_diffs.clear();
                let submitted = a.pending_submit.take();
                self.clear_approval();
                let partial = std::mem::take(&mut self.stream_text);
                self.commit_assistant(partial, true);
                self.clear_live_tail();
                self.dirty.mark_chat();
                let note: Option<String> = match stop_reason.as_str() {
                    "stop" | "tool_calls" => {
                        if let Some(s) = self.turn_started.map(|t| t.elapsed().as_secs()).filter(|&s| s >= 5) {
                            let mut meta = format!("◦ {s}s");
                            let toks = self.tok_per_sec();
                            if toks > 0.0 { let _ = write!(meta, " · {toks:.0} tok/s"); }
                            if let Some(pct) = self.cache_pct { let _ = write!(meta, " · cache {pct}%"); }
                            self.push_block(vec![sline(meta, DIM)], false);
                        }
                        None
                    }
                    "cancelled" => Some("cancelled".into()),
                    "length" => Some(format!("stopped: {}", crate::headless::reply_limit_note(
                        &self.core,
                        "Send a follow-up to continue. A raised limit applies from the next turn in providers.json, and once openmax is restarted with --continue in settings.json",
                    ))),
                    "max_iterations" => {
                        let cap = self.settings().max_agent_iterations;
                        Some(format!("stopped: {}", crate::headless::iteration_cap_note(
                            cap,
                            "Send a follow-up to continue. A higher max_agent_iterations in settings.json applies once openmax is restarted with --continue",
                        )))
                    }
                    "budget_exhausted" => Some("stopped: reached the token budget for one turn (send a follow-up to continue)".into()),
                    "unverified" => {
                        if self.aux.gate_verdict == Some(GATE_REFUSED) {
                            self.aux.gate_verdict = Some("it refused the latest end of a turn in this session, which then ended unverified");
                        }
                        Some("stopped: a blocking turn_end hook did not pass this answer, so the turn ended unverified (see openmax --check)".into())
                    }
                    "error" => None,
                    "blocked" => {
                        let _ = self.transcript.pop_last_user();
                        self.refilter_scroll_search(true);
                        if let Some(text) = submitted { self.restore_to_composer(text); }
                        None
                    }
                    other => Some(format!("stopped: {other}")),
                };
                // A turn that ended as it meant to folds the rest of its runs of tool rows; one that
                // was stopped keeps its latest in sight, where they say how far it got.
                if matches!(stop_reason.as_str(), "stop" | "tool_calls") {
                    self.transcript.fold_runs();
                    // A fold moves the blocks after it, so an open find takes its match from where
                    // the transcript now holds it.
                    if let (Some((_, sel, ms)), Some(at)) = (&mut self.scroll_search, self.transcript.selected()) {
                        if let Some(m) = ms.get_mut(*sel) { *m = at; }
                    }
                    self.refilter_scroll_search(true);
                } else {
                    self.transcript.keep_runs();
                }
                if let Some(n) = note { self.note(&n); }
                if !self.queued.is_empty() {
                    let abort = matches!(stop_reason.as_str(), "cancelled" | "error" | "blocked" | "truncated" | "empty");
                    if abort { self.return_queue_to_composer(); } else { self.flush_queue = true; }
                }
            }
            Error { message } => {
                if self.compacting {
                    (self.compacting, self.running) = (false, false);
                    self.set_presence(Presence::Idle);
                    self.return_queue_to_composer();
                }
                self.clear_approval();
                self.dirty.mark_chrome();
                let prov = message.starts_with("backend returned ") || message.starts_with("backend reported an error");
                if prov && open_max_core::refused_for_length(&message) {
                    self.error(&format!("{message}\nCheck that context_tokens matches the served model.\nIf the session is too long, use /compact or /new."));
                } else {
                    self.error(&message);
                }
            }
        }
    }
    fn set_presence(&mut self, presence: Presence) {
        if self.chrome.presence == presence {
            return;
        }
        let was = std::mem::replace(&mut self.chrome.presence, presence);
        self.emit_presence_title();
        if was == Presence::Working
            && presence == Presence::Idle
            && self.chrome.term_focus == Some(false)
        {
            let seq = format!(
                "\x1b]9;{} · turn complete\x07\x07{}",
                self.chrome.project_label,
                status_report("done")
            );
            self.write_term(&seq);
            self.chrome.done_unseen = true;
        }
    }
    fn emit_presence_title(&mut self) {
        let (sfx, bell, state) = match self.chrome.presence {
            Presence::Idle => ("", "", "idle"),
            Presence::Working => (" · working", "", "working"),
            Presence::NeedsApproval => (" · needs approval", "\x07", "blocked:kind=permission"),
        };
        self.chrome.done_unseen = false;
        let seq = format!(
            "\x1b]0;{} · openmax{sfx}\x07{}{bell}",
            self.chrome.project_label,
            status_report(state)
        );
        self.write_term(&seq);
    }
    fn write_term(&mut self, seq: &str) {
        let _ = self
            .term_out
            .write_all(seq.as_bytes())
            .and_then(|_| self.term_out.flush());
    }
    fn insert_user_block(&mut self, text: &str) {
        let bold = Style::new().add_modifier(Modifier::BOLD);
        self.transcript
            .push_user(text.lines().map(|l| sline(l, bold)).collect());
        self.dirty.mark_chat();
    }
    fn note_tool_runs(&mut self, runs: Vec<(String, String)>) {
        for (name, cmd) in runs {
            self.note(&one_line(&format!("tool {name} runs: {cmd}")));
        }
    }
    fn note(&mut self, text: &str) {
        self.push_block(note_lines(text.split('\n')), false);
    }
    fn error(&mut self, text: &str) {
        let err = Style::new().fg(theme::ERR);
        let mk = |(i, l)| sline(format!("{}{l}", ["  ", "✗ "][usize::from(i == 0)]), err);
        self.push_block(text.lines().enumerate().map(mk).collect(), false);
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.aux.approval_hits = [None; 3];
        if self.mode != Mode::Chat {
            match self.mode {
                Mode::ModelPicker => {
                    if let Some(p) = &self.model_picker {
                        model_picker::render(frame, area, p);
                    }
                }
                Mode::Setup => {
                    if let Some(p) = &self.chrome.setup {
                        setup_panel::render(frame, area, p, SPINNER[self.spinner_i]);
                    }
                }
                Mode::Sessions => {
                    if let Some(p) = &self.sessions_panel {
                        sessions_ui::render(frame, area, p, open_max_core::memory::unix_now());
                    }
                }
                Mode::Chat => {}
            }
            return;
        }
        let inner_w = area.width.saturating_sub(2);
        let want_in = match self.pending_approval.as_ref() {
            Some((_, _, _, _, env)) => {
                let n = approval_env_wrap(env, inner_w as usize).len();
                (self.aux.approval_call.height(n, inner_w, area.height) + 2).max(5)
            }
            None => self.composer.height(inner_w).saturating_add(2).max(3),
        };
        let overlay = if let Some((q, s, items)) = &self.history_search {
            let mut ls = search_lines(
                ("history…", q, None),
                (*s, items.len()),
                area.width,
                |i, m| clip_inline(&items[i], m),
            );
            if items.len() > SEARCH_ROWS {
                let more = format!("  … {} more (keep typing)", items.len() - SEARCH_ROWS);
                ls.push(sline(more, theme::DIM_ITALIC));
            }
            Some(ls)
        } else if let Some((q, s, ms)) = &self.scroll_search {
            let cnt = match ms.len() {
                0 => "0/0".into(),
                n => format!("{}/{n}", s + 1),
            };
            let (tr, prevs) = (&self.transcript, &mut self.chrome.find_previews);
            let hdr = ("find in conversation…", q.as_str(), Some(cnt));
            Some(search_lines(hdr, (*s, ms.len()), area.width, |i, m| {
                let bi = ms[i];
                let p = prevs.entry(bi).or_insert_with(|| {
                    tr.block_preview(bi, q)
                        .unwrap_or_else(|| format!("block {bi}"))
                        .replace('\n', " ")
                });
                clip(p, m)
            }))
        } else {
            self.completion.as_ref().map(|p| {
                let loading = p.kind == completion::Kind::File && self.chrome.file_index.is_none();
                completion::render_lines(p, area.width, loading)
            })
        };
        let ov_h = overlay.as_ref().map_or(0, |l| l.len() as u16);
        let lo = conversation_layout(area, true, want_in, (self.queued.len() as u16).min(3), ov_h);
        self.page_h = lo.chat.height.saturating_sub(1).max(1);
        if lo.header.height > 0 {
            if self.dirty.chrome() || self.chrome.header_width != Some(lo.header.width) {
                self.chrome.header_width = Some(lo.header.width);
                self.chrome.header_line = header_path_line(&self.project, lo.header.width as usize);
            }
            (&self.chrome.header_line).render(lo.header, frame.buffer_mut());
        }
        if lo.chat.height > 0 {
            self.draw_chat(frame, lo.chat);
        }
        if lo.queue.height > 0 {
            let (max_q, lim) = (
                lo.queue.height as usize,
                area.width.saturating_sub(4) as usize,
            );
            let mut ql: Lines = self
                .queued
                .iter()
                .take(max_q)
                .map(|q| s2("↳ ", ACCENT, clip_inline(q, lim), theme::DIM_ITALIC))
                .collect();
            if self.queued.len() > max_q {
                ql.pop();
                ql.push(sline(
                    format!("↳ … {} more queued", self.queued.len() - max_q + 1),
                    DIM,
                ));
            }
            Paragraph::new(ql).render(lo.queue, frame.buffer_mut());
        }
        if let Some(ls) = overlay.filter(|_| lo.popup.height > 0) {
            Paragraph::new(ls).render(lo.popup, frame.buffer_mut());
        }
        self.composer_draw_area = Rect::default();
        if self.pending_approval.is_some() {
            self.draw_approval(frame, lo.input);
        } else {
            let foc = self.focus == Focus::Composer;
            let cur = foc && self.history_search.is_none() && self.scroll_search.is_none();
            self.composer_draw_area = draw_composer(frame, lo.input, &mut self.composer, foc, cur);
        }
        self.draw_status(frame, lo.status);
    }
    fn draw_approval(&mut self, frame: &mut Frame, area: Rect) {
        let Some((_, name, summary, detail, env)) = self.pending_approval.as_ref() else {
            return;
        };
        let (env_empty, step, buf) = (
            env.is_empty(),
            self.approval_keys.step(),
            frame.buffer_mut(),
        );
        self.approval_keys.drawn(Instant::now());
        if area.height < 5 {
            let ls =
                compact_approval_lines(step, name, summary, detail, env, area.width, area.height);
            let h = (ls.len() as u16).min(area.height);
            let draw = Rect::new(area.x, area.bottom().saturating_sub(h), area.width, h);
            Paragraph::new(ls).render(draw, buf);
            if h > 0 {
                let row = Rect::new(draw.x, draw.bottom() - 1, draw.width, 1);
                self.aux.approval_hits = approval_keys::hit_regions(step, row);
            }
            self.approval_grant_fully_shown = env_empty;
            let room =
                (area.width as usize).saturating_sub(text::width(&tool_card::human_name(name)) + 2);
            if area.height >= 2
                && !(area.height == 2 && !env_empty)
                && text::width(summary) <= room
            {
                self.aux.approval_call.drew_line(summary);
            }
            return;
        }
        let blk = rounded_block(theme::WARN, Some(" Approval "));
        let inner = blk.inner(area);
        blk.render(area, buf);
        let rows = approval_env_wrap(env, inner.width as usize);
        let iw = inner.width as usize;
        let fits = env_empty || (!rows.is_empty() && rows.iter().all(|r| text::width(r) <= iw));
        let granted = rows
            .into_iter()
            .map(|r| sline(r, theme::WARN_BOLD))
            .collect();
        let ls = self
            .aux
            .approval_call
            .lines(step, name, granted, inner.width, inner.height);
        let n = ls.len() as u16;
        Paragraph::new(ls).render(inner, buf);
        let full = n <= inner.height;
        self.aux.approval_hits = if n >= 3 && full {
            approval_keys::hit_regions(step, Rect::new(inner.x, inner.y + n - 1, inner.width, 1))
        } else {
            [None; 3]
        };
        self.approval_grant_fully_shown = env_empty || (full && fits);
        if full {
            self.aux.approval_call.drew();
        }
        self.aux.approval_area = area;
    }
    fn draw_chat(&mut self, frame: &mut Frame, area: Rect) {
        let t0 = Instant::now();
        let buf = frame.buffer_mut();
        let clear_empty = |this: &mut Self| {
            (this.chat_draw_area, this.chrome.perf_selection_ms) = (Rect::default(), 0.0);
            this.aux.chat_line_map.clear();
            this.chrome.perf_layout_ms = t0.elapsed().as_secs_f64() * 1e3;
        };
        if area.width == 0 || area.height == 0 {
            return clear_empty(self);
        }
        let mut cw = area.width - u16::from(self.aux.scrollbar_reserved && area.width > 1);
        let from_bot = self.transcript.offset().saturating_sub(self.last_tail_len);
        let need_a = cw != self.last_content_w && from_bot > 0;
        let mut anchor = need_a
            .then(|| self.transcript.anchor_at(from_bot))
            .flatten();
        self.transcript.set_width(cw);
        let mut tail_len = self.rebuild_tail(cw);
        let vis = area.height as usize;
        let tot = self
            .transcript
            .len_exact_up_to(vis.saturating_sub(tail_len))
            + tail_len;
        let flip = (tot > vis && cw == area.width && area.width > 1)
            .then_some(true)
            .or_else(|| (tot <= vis && cw < area.width).then_some(false));
        if let Some(res) = flip {
            self.aux.scrollbar_reserved = res;
            cw = area.width - u16::from(res);
            if anchor.is_none() && cw != self.last_content_w && from_bot > 0 {
                anchor = self.transcript.anchor_at(from_bot);
            }
            self.transcript.set_width(cw);
            tail_len = self.rebuild_tail(cw);
        }
        if cw == self.last_content_w {
            self.transcript
                .compensate_tail_delta(tail_len as isize - self.last_tail_len as isize);
        } else if let Some(a) = anchor {
            let off = self.transcript.resolve_anchor(a);
            self.transcript.set_offset(off + tail_len);
        }
        (self.last_content_w, self.last_tail_len) = (cw, tail_len);
        self.transcript.settle_view(vis, tail_len);
        let hist_len = self.transcript.len();
        let total = hist_len + tail_len;
        if total == 0 && self.pending_approval.is_none() {
            clear_empty(self);
            if self.composer.is_empty() && cw >= 5 {
                let hint = if self.chrome.connection_started {
                    self.empty_connection_hint()
                } else {
                    "READY".into()
                };
                Paragraph::new(sline(hint, DIM))
                    .wrap(ratatui::widgets::Wrap { trim: true })
                    .render(Rect::new(area.x, area.y, cw, area.height), buf);
            }
            return;
        }
        let (tr, map) = (&mut self.transcript, &mut self.aux.chat_line_map);
        tr.clamp_offset(total.saturating_sub(vis));
        let off = tr.offset();
        let end = total - off;
        let start = end.saturating_sub(vis);
        let sticky = usize::from(off > 0 && tr.has_sticky_user(start));
        let view_end = start.saturating_add(vis - sticky).min(end.min(hist_len));
        let hist_rows = view_end.saturating_sub(start);
        let tail_rows = end
            .saturating_sub(start.max(hist_len))
            .min(vis - sticky - hist_rows);
        let rows = sticky + hist_rows + tail_rows;
        let pad = area.height.saturating_sub(rows as u16);
        let da = Rect::new(area.x, area.y + pad, cw, area.height - pad);
        self.chat_draw_area = da;
        let row_at = |r: usize| Rect::new(da.x, da.y + r as u16, da.width, 1);
        if sticky > 0 {
            if let Some(line) = tr.sticky_user_line(start) {
                paint_line(buf, row_at(0), Some(&Span::styled("❯ ", DIM)), line);
            }
        }
        let sel_bi = (self.focus == Focus::Scrollback)
            .then(|| tr.selected())
            .flatten();
        map.clear();
        map.resize(sticky, None);
        let hr = Rect::new(da.x, da.y + sticky as u16, da.width, hist_rows as u16);
        tr.paint_rows(buf, hr, start, view_end, sel_bi, map);
        map.resize(rows, None);
        let tf = start.max(hist_len) - hist_len;
        for (r, line) in self.tail.rows(tf, tf + tail_rows).enumerate() {
            paint_line(buf, row_at(sticky + hist_rows + r), None, line);
        }
        self.chrome.perf_layout_ms = t0.elapsed().as_secs_f64() * 1e3;
        let sel_t0 = Instant::now();
        paint_text_selection(buf, tr, map, da);
        self.chrome.perf_selection_ms = sel_t0.elapsed().as_secs_f64() * 1e3;
        if total > vis && area.width > 0 {
            let max_off = total - vis;
            let span = (area.height as usize).saturating_sub(1);
            let my = (max_off.saturating_sub(off) * span)
                .checked_div(max_off)
                .unwrap_or(0);
            if let Some(cell) = buf.cell_mut((area.right() - 1, area.y + my as u16)) {
                cell.set_symbol("▐").set_style(DIM);
            }
        }
    }
    fn rebuild_tail(&mut self, width: u16) -> usize {
        let (changed, prose_w) = (width != self.tail.width, width.saturating_sub(2).max(8));
        let t = &mut self.tail;
        if changed {
            (t.width, t.thinking_source) = (width, String::new());
        }
        if self.stream_text.is_empty() {
            if t.stream_md.text_len() != 0 {
                t.stream_md.clear();
            }
        } else if changed || t.stream_md.text_len() != self.stream_text.len() {
            t.stream_md.update(&self.stream_text, prose_w);
        }
        if self.show_thinking && !self.thinking_tail.is_empty() {
            if self.thinking_tail != t.thinking_source {
                t.thinking_source = self.thinking_tail.clone();
                let raw: Lines = self
                    .thinking_tail
                    .lines()
                    .map(|l| sline(l, theme::DIM_ITALIC))
                    .collect();
                t.thinking_wrapped = wrap_lines(&raw, prose_w);
                for line in &mut t.thinking_wrapped {
                    line.spans.insert(0, Span::styled("◌ ", DIM));
                }
            }
        } else if !t.thinking_wrapped.is_empty() || !t.thinking_source.is_empty() {
            t.thinking_wrapped.clear();
            t.thinking_source.clear();
        }
        t.status.clear();
        if let Some((name, summary)) = &self.aux.running_tool {
            t.status.push(tool_card::running_line(name, summary));
            if let Some((_, line, lines)) = &self.aux.tool_progress {
                t.status
                    .push(tool_card::progress_line(line, *lines, width as usize));
            }
        }
        if self.running {
            let elapsed = self.turn_started.map_or(Duration::ZERO, |s| s.elapsed());
            let toks = self.tok_per_sec();
            let mut meta = format!(" {}", elapsed_label(elapsed));
            let silent = self
                .aux
                .reply_wait
                .map(|s| s.elapsed())
                .filter(|q| *q >= REPLY_QUIET_AFTER);
            if let Some(q) = silent {
                let _ = write!(meta, " · no reply text for {}s", q.as_secs());
            } else if toks > 0.0 && self.last_token.is_some() {
                let _ = write!(meta, " · {toks:.0} tok/s");
            }
            if silent.is_none() && self.thinking_chars > 0 && self.stream_text.is_empty() {
                let m = [
                    " · thinking (ctrl+t to peek)",
                    " · thinking (ctrl+t to hide)",
                ];
                meta.push_str(m[usize::from(self.show_thinking)]);
            }
            meta.push_str(" · esc to cancel");
            self.tail
                .status
                .push(s2(SPINNER[self.spinner_i], ACCENT, meta, DIM));
        }
        self.tail.len()
    }
    fn tok_per_sec(&self) -> f64 {
        let secs = self.stream_time.as_secs_f64();
        if secs < 0.5 {
            0.0
        } else {
            (self.stream_chars as f64 / 4.0) / secs
        }
    }
    fn draw_status(&mut self, frame: &mut Frame, area: Rect) {
        let mode = self.approval_mode();
        let fresh = !self.dirty.chrome()
            && self.chrome.status_width == Some(area.width)
            && self.chrome.status_mode == Some(mode);
        if fresh {
            return (&self.chrome.status_line).render(area, frame.buffer_mut());
        }
        (self.chrome.status_width, self.chrome.status_mode) = (Some(area.width), Some(mode));
        let (m, eff) = {
            let s = self.settings();
            (
                extensions::short_model(&s.model).to_string(),
                s.reasoning_effort,
            )
        };
        let (w, appr, hint) = (area.width as usize, mode.as_str(), self.status_hint());
        let left = match hint.as_ref() {
            "" => String::new(),
            h => format!(" {h}"),
        };
        let mut label = match &self.chrome.chatgpt_account {
            Some(a) => format!("Using ChatGPT plan ({a}) · {m}"),
            None => m,
        };
        if let Some(l) = eff {
            let _ = write!(label, " · {}", l.as_str());
        }
        let right = match w {
            100.. => {
                let ctx = self.aux.budget.map_or(String::new(), |(u, t)| {
                    format!("  ctx {}%", budget_pct(u, t))
                });
                let cache = self
                    .cache_pct
                    .map_or(String::new(), |c| format!("  cache {c}%"));
                let tail = format!("{ctx}{cache}  {appr} ");
                format!(
                    "{}{tail}",
                    clip(&label, w.saturating_sub(text::width(&tail)))
                )
            }
            78..=99 => match self.aux.budget {
                Some((u, t)) => format!("{label}  {}%  {appr} ", budget_pct(u, t)),
                None => format!("{label}  {appr} "),
            },
            54..=77 => format!("{label}  {appr} "),
            0..=3 => String::new(),
            _ => format!("{} ", clip(&label, w.saturating_sub(1).min((w / 2).max(8)))),
        };
        let rlen = text::width(&right).min(w);
        let left = clip(&left, w.saturating_sub(rlen + 1));
        let pad = " ".repeat(w.saturating_sub(text::width(&left) + rlen));
        self.chrome.status_line = Line::from(vec![
            Span::styled(left, DIM),
            Span::raw(pad),
            Span::styled(right, DIM),
        ]);
        (&self.chrome.status_line).render(area, frame.buffer_mut());
    }
    fn status_hint(&self) -> std::borrow::Cow<'static, str> {
        if let (Some(level), None) = (self.chrome.effort_stepped, &self.pending_approval) {
            return format!("effort {level} for this session · /effort saves").into();
        }
        let scroll = self.focus == Focus::Scrollback;
        let s: &'static str = match () {
            _ if self.composer.has_selection() => "ctrl+c copy selection · esc clear",
            _ if self.transcript.has_text_selection() && scroll => "y copy selection · esc clear",
            _ if self.transcript.has_text_selection() => "ctrl+c copy selection · esc clear",
            _ if self.pending_approval.is_some() => {
                approval_keys::status_hint(self.approval_keys.step())
            }
            _ if self.history_search.is_some() => "↑↓ pick · enter insert · esc close",
            _ if self.scroll_search.is_some() => "↑↓ match · enter jump · esc close",
            _ if self.completion.is_some() => "↑↓ select · enter/tab accept · esc close",
            _ if scroll => "j/k block · enter fold · y copy · p to prompt",
            _ if self.transcript.offset() > 0 && self.transcript.unread() > 0 => {
                return format!(
                    "↓ {} new · esc follow · pgup/pgdn scroll",
                    self.transcript.unread()
                )
                .into();
            }
            _ if self.transcript.offset() > 0 => "pgup/pgdn scroll · esc follow",
            _ if self.running && !self.compacting && self.steers_next() => {
                "enter steer · esc cancel"
            }
            _ if self.running => "enter queue · esc cancel",
            _ if self.chrome.quit_armed => "ctrl+c again to quit",
            _ => "/help keys and commands · shift+tab effort",
        };
        s.into()
    }
}

fn sline(s: impl Into<String>, st: Style) -> Line<'static> {
    Line::from(Span::styled(s.into(), st))
}
fn s2(a: impl Into<String>, sa: Style, b: impl Into<String>, sb: Style) -> Line<'static> {
    Line::from(vec![Span::styled(a.into(), sa), Span::styled(b.into(), sb)])
}
pub(crate) fn note_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Lines {
    let mk = |(i, l): (usize, &str)| {
        s2(
            ["  ", "• "][usize::from(i == 0)],
            ACCENT,
            l,
            theme::DIM_ITALIC,
        )
    };
    lines.into_iter().enumerate().map(mk).collect()
}
fn edit_query(query: &mut String, key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Backspace => {
            query.pop();
        }
        KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => query.push(c),
        _ => return false,
    }
    true
}
fn model_selection(
    c: &config::Settings,
    provider: Option<String>,
    model: String,
) -> config::Settings {
    config::Settings {
        provider,
        model,
        ..c.clone()
    }
}
/// What a note says to the person reading it, line by line. The note on the execution policy is
/// written for the model, in its shorthand; the person is told the same things in words: the
/// mode, what it lets run, and where scratch files go. Every other line is shown as it is. A
/// saved session can hold that note as one line among several, so each line is looked at.
fn reader_note(text: &str) -> String {
    use config::ApprovalMode::{Ask, Auto, Readonly};
    const WORDS: [(config::ApprovalMode, &str); 3] = [
        (Auto, "auto mode · tools run without asking · deny rules and checks still apply · scratch files in /tmp/openmax-scratch"),
        (Ask, "ask mode · a call that changes something waits for your approval unless a rule allows it · scratch files in /tmp/openmax-scratch"),
        (Readonly, "read-only mode · calls that change something or need approval are off"),
    ];
    let said = |line: &str| {
        // The first and the last line of several have lost a bracket to the note's own pair.
        let bare = line.trim();
        let bare = bare.strip_prefix('[').unwrap_or(bare);
        let bare = bare.strip_suffix(']').unwrap_or(bare);
        let words = WORDS.iter().find(|(mode, _)| note_body(&agent::execution_policy_note(*mode)) == bare);
        words.map_or(line, |(_, words)| words).to_owned()
    };
    note_body(text).split('\n').map(said).collect::<Vec<_>>().join("\n")
}
fn note_body(text: &str) -> &str {
    let t = text.trim();
    t.strip_prefix('[')
        .and_then(|b| b.strip_suffix(']'))
        .unwrap_or(t)
}

const HABITS: &[(&[&str], &str)] = &[
    (&["undo"], "/diff lists the files the edit and write tools changed; /rewind <turn> rewinds the conversation, not files, to the end of a turn"),
    (&["sessions", "history"], "/resume lists this project's sessions"),
    (&["config", "settings"], "settings live in ~/.openmax/settings.json, and openmax --spec settings describes each one"),
    (&["hooks"], "hooks are files in .openmax/hooks/ (openmax --check lists them); /gate <check> installs a completion gate there"),
];
const HELP_KEYS: &str = "\
enter\tsend · shift+enter or alt+enter for a newline
enter while working\tsteer the turn: the message joins it before its next request
tab\tfocus conversation ↔ composer
shift+tab\traise reasoning effort for this session · /effort saves
↑↓ / j k in history\tselect a block · enter fold · y copy
[ ] in history\tjump to previous or next user turn (shift+↑↓ too)
g / G in history\ttop of scrollback · follow latest
/ at the start\tcommand menu · tab or enter completes
@\tmention a project file (fuzzy search)
ctrl+r\tsearch this project's prompt history
ctrl+f\tfind in conversation
n / N after find\tnext or previous match in scrollback
esc\tfollow latest · cancel turn · return to composer
wheel · pgup/pgdn\tscroll the conversation · over the prompt, the draft
click in the prompt\tput the cursor there in a wrapped draft
mouse drag\tselect text · ctrl+c copies (y too in the conversation)
double / triple click\tselect the word · the whole line
paste\talways lands in the prompt, even under an approval or a picker
approval card\ty allow once · a, then y, auto for project · n or esc deny
typing under a card\tgoes to the prompt; a key answers after a 300 ms pause
ctrl+o / o\texpand a [pasted #N] under the cursor, else the last tool block
in /resume\ttype to filter · ctrl+d or del, then enter, deletes
ctrl+t\tshow or hide model thinking
ctrl+c\tclear prompt; press again to quit (during a turn, cancel)
/<template> [args]\trun a prompt template from .agents/prompts/<name>.md";

fn budget_pct(used: usize, total: usize) -> u32 {
    (used as f64 / total.max(1) as f64 * 100.0) as u32
}
fn project_label(project: &Path) -> String {
    let Some(name) = project.file_name() else {
        return "openmax".into();
    };
    let raw = name.to_string_lossy();
    if !raw.trim().is_empty() && text::is_printable_ascii(raw.as_bytes()) {
        return raw.into_owned();
    }
    let clean: String = text::strip_escapes(&raw)
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\u{061C}'
                        | '\u{200B}'..='\u{200F}'
                        | '\u{2028}'..='\u{202E}'
                        | '\u{2060}'..='\u{2069}'
                        | '\u{FEFF}'
                )
        })
        .collect();
    let clean = one_line(&clean);
    if clean.trim().is_empty() {
        "openmax".into()
    } else {
        clean
    }
}
fn elapsed_label(elapsed: Duration) -> String {
    let s = elapsed.as_secs_f64();
    if s < 10.0 {
        format!("{s:.1}s")
    } else {
        format!("{}s", elapsed.as_secs())
    }
}
fn help_line(key: &str, desc: &str) -> Line<'static> {
    s2(format!("  {key:<32} "), ACCENT, desc, DIM)
}
fn search_lines(
    (ph, q, cnt): (&str, &str, Option<String>),
    (sel, total): (usize, usize),
    w: u16,
    mut row: impl FnMut(usize, usize) -> String,
) -> Lines {
    let qsp = if q.is_empty() {
        Span::styled(ph.to_string(), theme::DIM_ITALIC)
    } else {
        Span::raw(q.to_string())
    };
    let mut hdr = vec![Span::styled("⌕ ", ACCENT), qsp];
    if let Some(c) = cnt {
        hdr.extend([Span::raw("  "), Span::styled(c, DIM)]);
    }
    let mut ls = vec![Line::from(hdr)];
    if total == 0 {
        ls.push(sline("  no matches", theme::DIM_ITALIC));
        return ls;
    }
    let vis = total.min(SEARCH_ROWS);
    let first = sel.saturating_sub(vis - 1).min(total - vis);
    let max_w = (w as usize).saturating_sub(4);
    for i in first..first + vis {
        let on = usize::from(i == sel);
        let (m, ms) = [("  ", Style::new()), ("▸ ", ACCENT)][on];
        let st = [DIM, ACCENT.add_modifier(Modifier::BOLD)][on];
        ls.push(s2(m, ms, row(i, max_w), st));
    }
    ls
}
fn rounded_block(color: ratatui::style::Color, title: Option<&'static str>) -> Block<'static> {
    let b = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(color));
    match title {
        Some(t) => b.title(Span::styled(t, theme::WARN_BOLD)),
        None => b,
    }
}
fn draw_composer(f: &mut Frame, area: Rect, comp: &mut Composer, foc: bool, cur: bool) -> Rect {
    if area.height == 0 {
        return Rect::default();
    }
    let (bordered, buf) = (area.height >= 3, f.buffer_mut());
    let mut inner = area;
    if bordered {
        let b = rounded_block([theme::BORDER, theme::ACCENT][usize::from(foc)], None);
        inner = b.inner(area);
        b.render(area, buf);
    }
    let (lines, cx, cy) = comp.render(inner.width, inner.height);
    if !bordered {
        let h = (lines.len() as u16).min(area.height);
        inner = Rect::new(area.x, area.bottom().saturating_sub(h), area.width, h);
    }
    Paragraph::new(lines).render(inner, buf);
    if cur && (bordered || (inner.width > 0 && inner.height > 0)) {
        let (mut x, mut y) = (inner.x + cx, inner.y + cy);
        if !bordered {
            x = x.min(inner.right().saturating_sub(1));
            y = y.min(inner.bottom().saturating_sub(1));
        }
        f.set_cursor_position(Position::new(x, y));
    }
    inner
}
pub fn draw_shell<W: Write>(term: &mut FrameTerm<W>, project: &Path) -> io::Result<()> {
    draw_synced(term, |f| shell(f, project)).map(|_| ())
}
fn shell(frame: &mut Frame, project: &Path) {
    let area = frame.area();
    let mut composer = Composer::blank();
    let input_h = composer
        .height(area.width.saturating_sub(2))
        .saturating_add(2)
        .max(3);
    let lo = conversation_layout(area, true, input_h, 0, 0);
    if lo.header.height > 0 {
        header_path_line(project, lo.header.width as usize).render(lo.header, frame.buffer_mut());
    }
    draw_composer(frame, lo.input, &mut composer, true, true);
}
fn header_path_line(project: &Path, width: usize) -> Line<'static> {
    if width < 2 {
        return Line::default();
    }
    let raw = project.display().to_string();
    let home = std::env::var("HOME").ok();
    let tail = home
        .as_deref()
        .filter(|h| !h.is_empty() && *h != "/")
        .and_then(|h| raw.strip_prefix(h));
    let display = match tail {
        Some("") => "~".into(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => raw,
    };
    let (parent, base) = match display.rfind('/') {
        Some(i) if i + 1 < display.len() => display.split_at(i + 1),
        _ => ("", display.as_str()),
    };
    let bw = text::width(base);
    if text::width(parent) + bw <= width {
        s2(parent, DIM, base, theme::ACCENT_BOLD)
    } else if bw + 2 <= width {
        s2("…/", DIM, base, theme::ACCENT_BOLD)
    } else {
        sline(clip(base, width), theme::ACCENT_BOLD)
    }
}
fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", ["s", ""][usize::from(n == 1)])
}
fn kv(k: &str, v: &str) -> Line<'static> {
    s2(format!("  {k:<11}"), ACCENT, v, Style::new())
}
fn parse_change_counts(content: &str) -> Option<(usize, usize)> {
    let line = content.lines().next()?;
    let rest = &line[line.rfind("(+")? + 2..];
    let d = rest.find(|c: char| !c.is_ascii_digit())?;
    let added = rest[..d].parse().ok()?;
    let rest = rest[d..].strip_prefix(" −")?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    let removed = rest[..end].parse().ok()?;
    rest[end..].strip_prefix(')')?;
    Some((added, removed))
}
fn paint_text_selection(buf: &mut Buffer, tr: &mut Transcript, map: &[Option<RowRef>], area: Rect) {
    for (row, painted) in map.iter().copied().enumerate() {
        let col_rng = painted
            .and_then(|at| tr.line_of(at))
            .and_then(|i| tr.selection_columns(i));
        let Some((s, e)) = col_rng else { continue };
        let max = e.min(area.width as usize);
        for col in s.min(max)..max {
            let pos = (area.x + col as u16, area.y + row as u16);
            if let Some(c) = buf.cell_mut(pos) {
                c.set_bg(theme::SELECT);
            }
        }
    }
}
fn approval_body_line(detail: &str, env: &[String], width: usize) -> Line<'static> {
    let (mut spans, mut used) = (Vec::new(), 0);
    if !env.is_empty() {
        let t = clip(&format!("receives env: {}", env.join(", ")), width);
        used = text::width(&t);
        spans.push(Span::styled(t, theme::WARN_BOLD));
    }
    if !detail.is_empty() && used < width {
        let sep = ["", "  "][usize::from(used > 0)];
        let d = clip(detail, width - used - sep.len().min(width - used));
        if !d.is_empty() {
            if !sep.is_empty() {
                spans.push(Span::raw(sep));
            }
            spans.push(Span::styled(d, DIM));
        }
    }
    if spans.is_empty() {
        spans.push(Span::raw(""));
    }
    Line::from(spans)
}
fn compact_approval_lines(
    step: approval_keys::Step,
    name: &str,
    sum: &str,
    det: &str,
    env: &[String],
    w: u16,
    h: u16,
) -> Lines {
    if h == 0 {
        return Vec::new();
    }
    if h == 1 {
        return vec![approval_keys::choice_line(step)];
    }
    let (wu, body) = (w as usize, if det.is_empty() { sum } else { det });
    let mut ls = Vec::new();
    if !env.is_empty() && h == 2 {
        ls.push(approval_body_line(body, env, wu));
    } else {
        let lbl = tool_card::human_name(name);
        let room = wu.saturating_sub(text::width(&lbl) + 2);
        ls.push(s2(
            format!("{lbl}  "),
            theme::WARN_BOLD,
            clip(sum, room),
            Style::new(),
        ));
        if h >= 3 {
            ls.push(approval_body_line(body, env, wu));
        }
        if h >= 4 {
            ls.push(approval_keys::hint_line(step, wu));
        }
    }
    ls.push(approval_keys::choice_line(step));
    ls
}
fn approval_env_wrap(env: &[String], width: usize) -> Vec<String> {
    if env.is_empty() || width == 0 {
        return Vec::new();
    }
    wrap_str_preserving(&format!("receives env: {}", env.join(", ")), width)
}
fn wrap_str_preserving(s: &str, width: usize) -> Vec<String> {
    if width == 0 {
        vec![s.to_string()]
    } else {
        approval_call::wrap(s, width)
    }
}
fn replaced_by_a_write(project: &Path, path: &str) -> Option<String> {
    let at = project.join(path.trim());
    let meta = match std::fs::metadata(&at) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some("new file".into()),
        Err(_) => return None,
    };
    if !meta.is_file() {
        return None;
    }
    if meta.len() > (4 << 20) {
        return Some(format!("replaces {} MiB", meta.len() >> 20));
    }
    let held = std::fs::read(&at).ok()?;
    let n = held.iter().filter(|b| **b == b'\n').count()
        + usize::from(held.last().is_some_and(|b| *b != b'\n'));
    Some(match n {
        0 => "replaces an empty file".into(),
        1 => "replaces 1 line".into(),
        n => format!("replaces {n} lines"),
    })
}
fn rect_contains(r: Rect, x: u16, y: u16) -> bool {
    x >= r.x && x < r.right() && y >= r.y && y < r.bottom()
}
fn is_shift_tab(k: &KeyEvent) -> bool {
    k.code == KeyCode::BackTab
        || (k.code == KeyCode::Tab && k.modifiers.contains(KeyModifiers::SHIFT))
}

#[cfg(test)]
mod held_memory_tests;

#[cfg(test)]
mod interaction_tests;

#[cfg(test)]
mod screen_tests;
#[cfg(test)]
mod streaming_tail_tests;
#[cfg(test)]
mod thesis_frames;

#[cfg(test)]
mod tests {
    use super::{
        approval_keys, conversation_layout, draw_frame, is_shift_tab, model_selection,
        paint_pacing, paint_text_selection, parse_change_counts, rect_contains,
        wrap_str_preserving, App, Focus, Mode, Pacer, Paint, Presence, TermEvent, Wake,
        AGENT_DRAW_INTERVAL, MIN_DRAW_INTERVAL,
    };
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use open_max_core::config::{self, ApprovalMode, ReasoningEffort};
    use open_max_core::sessions;
    use open_max_core::state::Core;
    use open_max_core::types::{AgentEvent, ChatMessage, ToolCall, ToolCallFunction};
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::text::Line;
    use ratatui::Terminal;
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    use crate::theme;
    use crate::ui::transcript::Transcript;

    const REPAIR: &str = "run openmax --check for the repair";

    pub(super) fn app_fixture() -> (App, PathBuf) {
        let dir = crate::test_temp_dir("openmax-app-render");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let (tx, _rx) = mpsc::unbounded_channel();
        (App::new(core, dir.clone(), tx), dir)
    }

    pub(super) fn push_long_history(app: &mut App, blocks: usize) {
        let out = "src/ledger.rs:42: let hash = sha256(&bytes); // log line\n".repeat(6);
        for i in 0..blocks {
            match i % 4 {
                0 => app.insert_user_block(&format!("turn {i}: inspect ledger and fix test")),
                1 => app
                    .transcript
                    .push_assistant(crate::ui::markdown::render(&format!(
                        "Reply {i} **md** wrapping:\n\n- a\n- b\n\n```rust\nlet v = f(x);\n```"
                    ))),
                2 => {
                    let ok = i % 8 == 2;
                    let c = crate::ui::tool_card::tool_block("bash", "cargo test", ok, &out, None);
                    app.transcript.push_tool(c, out.clone(), ok);
                }
                _ => app
                    .transcript
                    .push(vec![Line::from(format!("history line {i}"))]),
            }
        }
    }

    fn render_app(a: &mut App, w: u16, h: u16) -> Buffer {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| a.draw(f)).unwrap();
        t.backend().buffer().clone()
    }
    fn rows(b: &Buffer) -> Vec<String> {
        let xr = b.area.x..b.area.right();
        (b.area.y..b.area.bottom())
            .map(|y| xr.clone().map(|x| b[(x, y)].symbol()).collect())
            .collect()
    }
    fn btxt(b: &Buffer) -> String {
        rows(b).join("\n")
    }
    fn ltxt(l: &Line<'_>) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }
    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn mev(kind: MouseEventKind, column: u16, row: u16) -> TermEvent {
        TermEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }
    /// Submits as Enter does, then settles the turn start it set off, as the event loop would next.
    async fn sub(a: &mut App, s: &str) {
        a.handle_submit(s.into()).await.unwrap();
        a.settle_starts().await;
    }
    async fn press(a: &mut App, k: KeyEvent) {
        a.on_key(k).await.unwrap();
    }
    async fn te(a: &mut App, e: TermEvent) {
        a.on_term_event(e).await.unwrap();
    }
    async fn drag(a: &mut App, from: u16, to: u16, row: u16) {
        te(a, mev(MouseEventKind::Down(MouseButton::Left), from, row)).await;
        te(a, mev(MouseEventKind::Drag(MouseButton::Left), to, row)).await;
        te(a, mev(MouseEventKind::Up(MouseButton::Left), to, row)).await;
    }
    fn ap_ev(id: &str, name: &str, detail: &str, env: Vec<String>) -> AgentEvent {
        AgentEvent::ApprovalRequest {
            approval_id: id.into(),
            name: name.into(),
            summary: name.into(),
            detail: detail.into(),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env,
        }
    }
    fn damage_index(dir: &Path) -> PathBuf {
        let idx = dir.join("sessions/index.json");
        fs::create_dir_all(idx.parent().unwrap()).unwrap();
        fs::write(&idx, "[{").unwrap();
        idx
    }
    fn tc(id: &str, name: &str, args: &str) -> ToolCall {
        ToolCall {
            id: id.into(),
            kind: "function".into(),
            extra_content: None,
            function: ToolCallFunction {
                name: name.into(),
                arguments: args.into(),
            },
        }
    }
    async fn settle(
        app: &mut App,
        rx: &mut mpsc::UnboundedReceiver<open_max_core::types::AgentEventEnvelope>,
        id: &str,
    ) {
        let wait = async {
            while let Some(env) = rx.recv().await {
                let done = env.session_id == id && matches!(env.event, AgentEvent::Done { .. });
                app.on_core_event(env).await;
                if done {
                    return;
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn session_reset_rewind_fork_ghosts_and_damaged_index() {
        let (mut app, dir) = app_fixture();
        (app.session_id, app.running, app.compacting) = (Some("old".into()), true, true);
        app.queued = vec!["q1".into(), "q2".into()];
        app.reset_for_new_session();
        assert!(!app.running && !app.compacting && app.composer.text() == "q1\nq2");

        let core = app.core.clone();
        let parent = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        sessions::attach(&core, &parent).unwrap();
        let h = vec![
            ChatMessage::system("r"),
            ChatMessage {
                harness_note: true,
                ..ChatMessage::user("[policy: auto]")
            },
            ChatMessage::user("q1"),
            ChatMessage::assistant(Some("a1".into()), None),
            ChatMessage::user("q2"),
            ChatMessage::assistant(Some("a2".into()), None),
        ];
        assert!(sessions::save_messages(&core, &parent, &h, &mut 0, true));
        sessions::end_turn(&core, &parent, &h[..4]);
        sessions::end_turn(&core, &parent, &h);
        sessions::detach(&core, &parent).unwrap();
        assert!(app.switch_to_session(parent.clone()));
        assert!(app.transcript.export_text().contains("> • policy: auto"));
        sub(&mut app, "/effort low").await;
        press(&mut app, key(KeyCode::BackTab)).await;
        sub(&mut app, "/rewind 1").await;
        let child = app.session_id.clone().unwrap();
        assert!(child != parent && app.transcript.export_text().matches("## user").count() == 1);
        sub(&mut app, "/fork").await;
        let grand = app.session_id.clone().unwrap();
        assert_eq!(
            sessions::meta(&core, &grand)
                .unwrap()
                .forked_from
                .unwrap()
                .parent_id,
            child
        );
        assert_eq!(
            sessions::load_messages(&core, &parent)
                .unwrap()
                .unwrap()
                .len(),
            h.len()
        );

        sub(&mut app, "/resume").await;
        press(
            &mut app,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
        )
        .await;
        press(&mut app, key(KeyCode::Enter)).await;
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(ReasoningEffort::Low)
        );

        let empty = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        app.session_id = Some(empty.clone());
        fs::create_dir_all(sessions::messages_display(&core, &empty)).unwrap();
        sub(&mut app, "/rewind").await;
        assert!(app
            .transcript
            .export_text()
            .contains("could not read the session history:"));
        let _ = fs::remove_dir_all(dir);

        let dir = crate::test_temp_dir("openmax-app-ghost");
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let mut app = App::new(core.clone(), dir.clone(), mpsc::unbounded_channel().0);
        let pk = dir.display().to_string();
        let ids = |c: &Arc<Core>| {
            sessions::list(c, &pk)
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };

        sub(&mut app, "hi").await;
        let s1 = app.session_id.clone().unwrap();
        sub(&mut app, "/new").await;
        settle(&mut app, &mut rx, &s1).await;
        assert!(
            ids(&core).is_empty() && !core.data_dir.join(format!("sessions/{s1}.lock")).exists()
        );

        let kept = sessions::create(&core, pk.clone()).unwrap().id;
        let cont = super::Args {
            continue_session: true,
            session: None,
            prompt: None,
            quit: Default::default(),
        };
        app.startup(&cont).await;
        sub(&mut app, "/new").await;
        assert_eq!(ids(&core), [kept]);

        sub(&mut app, "hi").await;
        let s2 = app.session_id.clone().unwrap();
        settle(&mut app, &mut rx, &s2).await;
        let idx = damage_index(&dir);
        let w = app.discard_created_sessions_on_exit();
        assert!(w.len() == 1 && w[0].contains("stays indexed") && w[0].contains(REPAIR));
        sub(&mut app, "/new").await;
        app.composer.load("hi");
        te(&mut app, TermEvent::Key(key(KeyCode::Enter))).await;
        app.startup(&cont).await;
        sub(&mut app, "/resume").await;
        assert!(!app.should_quit && app.sessions_panel.is_none());
        assert_eq!(fs::read_to_string(&idx).unwrap(), "[{");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn pacing_single_write_frames_and_symlink_root() {
        assert!(MIN_DRAW_INTERVAL < Duration::from_nanos(1_000_000_000 / 144));
        let t0 = Instant::now();
        let s1 = t0 + Duration::from_millis(1);
        assert_eq!(
            paint_pacing(s1, t0, false, None, Wake::Input, false),
            Paint::Now
        );
        assert_eq!(
            paint_pacing(s1, t0, false, None, Wake::Other, true),
            Paint::At(t0 + AGENT_DRAW_INTERVAL)
        );
        assert_eq!(
            paint_pacing(s1, t0, true, None, Wake::Other, true),
            Paint::At(t0 + MIN_DRAW_INTERVAL)
        );
        let st = s1 + Duration::from_millis(10);
        assert_eq!(
            paint_pacing(s1, t0, false, Some(st), Wake::Input, false),
            Paint::At(st)
        );

        let mut p = Pacer::painted_at(t0);
        let (mut agent_n, mut key_n, mut kdue) = (0usize, 0usize, false);
        for ms in 1..=1_000u64 {
            let now = t0 + Duration::from_millis(ms);
            kdue |= ms > 500 && ms % 50 == 0;
            if let Some(due) = p.deadline.filter(|&d| d <= now) {
                assert!(p.due(due, Wake::Other));
                agent_n += usize::from(!p.input_unpainted);
                p.painted(due);
                if std::mem::take(&mut kdue) {
                    let kat = due + (now - due) / 2;
                    p.input();
                    assert!(p.due(kat, Wake::Input));
                    key_n += 1;
                    p.painted(kat);
                }
            }
            if p.due(now, Wake::Other) {
                agent_n += usize::from(!p.input_unpainted);
                p.painted(now);
            }
        }
        assert!(agent_n <= 120 + key_n && key_n > 0);

        let (mut app, dir) = app_fixture();
        app.dirty.clear();
        let mut u = app.on_input(TermEvent::FocusGained).await.unwrap();
        u |= app
            .on_input(mev(MouseEventKind::Down(MouseButton::Right), 1, 1))
            .await
            .unwrap();
        assert!(!app.dirty.any() && !u);
        assert!(app
            .on_input(TermEvent::Key(key(KeyCode::Char('x'))))
            .await
            .unwrap());

        use ratatui::layout::Size;
        use ratatui::{TerminalOptions, Viewport};
        use std::sync::Mutex;
        #[derive(Clone, Default)]
        struct Writes(Arc<Mutex<Vec<Vec<u8>>>>);
        impl std::io::Write for Writes {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().push(b.to_vec());
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let writes = Writes::default();
        let mk = |cap| {
            let w = crate::FrameWriter::new(writes.clone(), cap);
            let b = crate::ui::screen::ShadowBackend::fixed(w, Size::new(80, 24), true);
            let vp = Viewport::Fixed(Rect::new(0, 0, 80, 24));
            Terminal::with_options(b, TerminalOptions { viewport: vp }).unwrap()
        };
        let mut term = mk(256 * 1024);
        for (focus, cur) in [
            (Focus::Composer, "\x1b[?25h"),
            (Focus::Scrollback, "\x1b[?25l"),
        ] {
            app.focus = focus;
            writes.0.lock().unwrap().clear();
            draw_frame(&mut term, &mut app, MIN_DRAW_INTERVAL).unwrap();
            let sent = writes.0.lock().unwrap();
            let f = String::from_utf8_lossy(&sent[0]);
            assert!(sent.len() == 1 && f.contains(cur));
            assert!(f.starts_with("\x1b[?2026h") && f.ends_with("\x1b[?2026l"));
        }
        let mut small = mk(64);
        writes.0.lock().unwrap().clear();
        draw_frame(&mut small, &mut app, MIN_DRAW_INTERVAL).unwrap();
        let sp = writes.0.lock().unwrap().concat();
        assert!(writes.0.lock().unwrap().len() > 1);
        assert!(sp.starts_with(b"\x1b[?2026h") && sp.ends_with(b"\x1b[?2026l"));
        #[cfg(not(windows))]
        {
            use crossterm::Command;
            let (mut a, mut b) = (String::new(), String::new());
            super::EnableMouseTracking.write_ansi(&mut a).unwrap();
            super::DisableMouseTracking.write_ansi(&mut b).unwrap();
            assert_eq!(a, "\x1b[?1000h\x1b[?1002h\x1b[?1006h");
            assert_eq!(b, "\x1b[?1006l\x1b[?1002l\x1b[?1000l");
        }
        let _ = fs::remove_dir_all(dir);

        #[cfg(unix)]
        {
            let dir = crate::test_temp_dir("openmax-symlink");
            let (d1, d2, lnk) = (dir.join("1"), dir.join("2"), dir.join("lnk"));
            fs::create_dir_all(&d1).unwrap();
            fs::create_dir_all(&d2).unwrap();
            std::os::unix::fs::symlink(&d1, &lnk).unwrap();
            let (core, _) = Core::new(dir.clone()).unwrap();
            open_max_core::trust::trust_project(&dir, &d1).unwrap();
            open_max_core::trust::trust_project(&dir, &d2).unwrap();
            core.set_project_approval_mode(&d1, ApprovalMode::Readonly)
                .unwrap();
            core.set_project_approval_mode(&d2, ApprovalMode::Ask)
                .unwrap();
            let mut app = App::new(core, lnk.clone(), mpsc::unbounded_channel().0);
            render_app(&mut app, 100, 12);
            fs::remove_file(&lnk).unwrap();
            app.dirty.mark_chrome();
            render_app(&mut app, 100, 12);
            assert!(ltxt(&app.chrome.status_line).ends_with("  readonly "));
            std::os::unix::fs::symlink(&d2, &lnk).unwrap();
            sub(&mut app, "/permissions auto").await;
            assert_eq!(app.core.approval_mode(&lnk), ApprovalMode::Auto);
            assert_eq!(app.core.approval_mode(&d1), ApprovalMode::Readonly);
            let _ = fs::remove_dir_all(dir);
        }
    }

    #[tokio::test]
    async fn effort_sibling_approval_isolation_and_credential_grant_clamping() {
        let sts = [
            key(KeyCode::BackTab),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
        ];
        assert!(sts.iter().all(is_shift_tab) && !is_shift_tab(&key(KeyCode::Tab)));
        for st in sts {
            let (mut app, dir) = app_fixture();
            app.core
                .set_project_approval_mode(&app.project, ApprovalMode::Auto)
                .unwrap();
            app.composer.load("keep\ndraft");
            for want in ["high", "xhigh", "max", "default"] {
                press(&mut app, st).await;
                let got = app.core.settings.lock().unwrap().reasoning_effort;
                assert_eq!(got, ReasoningEffort::parse(want).unwrap());
            }
            assert_eq!(app.composer.text(), "keep\ndraft");
            assert_eq!(config::load(&dir).unwrap().approval_mode, ApprovalMode::Ask);
            app.composer.load("/");
            app.sync_completion();
            let n = app.completion.as_ref().unwrap().items.len();
            press(&mut app, st).await;
            assert_eq!(app.completion.as_ref().unwrap().selected, n - 1);
            let _ = fs::remove_dir_all(dir);
        }

        for stricter in [ApprovalMode::Readonly, ApprovalMode::Ask] {
            let dir = crate::test_temp_dir("openmax-sib");
            let proj = dir.join("p");
            fs::create_dir_all(&proj).unwrap();
            open_max_core::trust::grant_trust(&dir, &proj, ApprovalMode::Auto).unwrap();
            let (core, _) = Core::new(dir.clone()).unwrap();
            let mut app = App::new(core, proj.clone(), mpsc::unbounded_channel().0);
            render_app(&mut app, 100, 12);
            Core::new(dir.clone())
                .unwrap()
                .0
                .set_project_approval_mode(&proj, stricter)
                .unwrap();
            for _ in 0..2 {
                press(&mut app, key(KeyCode::BackTab)).await;
            }
            assert_eq!(app.core.approval_mode(&proj), stricter);
            assert_eq!(
                Core::new(dir.clone()).unwrap().0.approval_mode(&proj),
                stricter
            );
            let _ = fs::remove_dir_all(dir);
        }

        let (mut app, dir) = app_fixture();
        sub(&mut app, "/permissions auto").await;
        app.persist_model_selection(Some("a".into()), "m".into());
        assert_eq!(config::load(&dir).unwrap().approval_mode, ApprovalMode::Ask);
        sub(&mut app, "/approvals readonly").await;
        assert_eq!(
            Core::new(dir.clone())
                .unwrap()
                .0
                .approval_mode(&app.project),
            ApprovalMode::Readonly
        );
        app.core
            .set_project_approval_mode(&app.project, ApprovalMode::Ask)
            .unwrap();
        app.pending_approval = Some(("id".into(), "bash".into(), "s".into(), "d".into(), vec![]));
        render_app(&mut app, 60, 20);
        // A sentence that begins with the letter that asks to widen the project does not go on to confirm it.
        app.approval_keys.settle();
        press(&mut app, key(KeyCode::Char('a'))).await;
        assert_eq!(app.approval_keys.step(), approval_keys::Step::ConfirmAuto);
        for ch in "lso".chars() {
            press(&mut app, key(KeyCode::Char(ch))).await;
        }
        assert_eq!(
            (app.approval_keys.step(), app.composer.text().as_str()),
            (approval_keys::Step::Choose, "lso")
        );
        app.composer.clear();
        let steps = [
            (approval_keys::Step::Choose, 'a'),
            (approval_keys::Step::ConfirmAuto, 'a'),
            (approval_keys::Step::ConfirmAuto, 'y'),
        ];
        for (step, ch) in steps {
            assert_eq!(app.approval_keys.step(), step);
            app.approval_keys.settle();
            press(&mut app, key(KeyCode::Char(ch))).await;
        }
        app.persist_model_selection(None, "m2".into());
        assert_eq!(app.core.approval_mode(&app.project), ApprovalMode::Auto);
        assert_eq!(config::load(&dir).unwrap().approval_mode, ApprovalMode::Ask);

        let w = wrap_str_preserving(&"A".repeat(50), 20);
        assert!(w.iter().map(|l| l.len()).sum::<usize>() == 50);
        assert!(w.iter().all(|l| l.chars().count() <= 20));
        let wide = approval_keys::hit_regions(approval_keys::Step::Choose, Rect::new(2, 5, 60, 1));
        assert!(wide
            .into_iter()
            .flatten()
            .all(|h| rect_contains(h, h.x, h.y) && !rect_contains(h, h.right(), h.y)));
        assert!(
            approval_keys::hit_regions(approval_keys::Step::Choose, Rect::new(0, 0, 12, 1))[1]
                .is_none()
        );

        app.composer.load("keep draft");
        let long = "AWS_SESSION_TOKEN_THAT_IS_DELIBERATELY_LONGER_THAN_THE_CARD_IS_WIDE";
        app.on_agent_event(ap_ev(
            "a1",
            "deploy",
            "./deploy.sh",
            vec!["DEPLOY_TOKEN".into(), long.into()],
        ));
        let flat = btxt(&render_app(&mut app, 40, 20)).replace(['\n', ' ', '│'], "");
        assert!(
            flat.contains("DEPLOY_TOKEN") && flat.contains(long) && app.approval_grant_fully_shown
        );
        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "a1".into(),
            outcome: "ok".into(),
        });
        assert!(btxt(&render_app(&mut app, 88, 16)).contains("keep draft"));

        let many = (0..40).map(|i| format!("SECRET_{i:02}")).collect();
        app.on_agent_event(ap_ev("a2", "deploy", "./deploy.sh", many));
        render_app(&mut app, 60, 8);
        app.approval_keys.settle();
        assert!(!app.approval_grant_fully_shown);
        press(&mut app, key(KeyCode::Char('y'))).await;
        assert!(app.pending_approval.is_some());
        assert!(btxt(&render_app(&mut app, 60, 30)).contains("enlarge the terminal"));
        press(&mut app, key(KeyCode::Char('n'))).await;
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn selection_ctrl_c_wheel_unpainted_scroll_and_rejected_prompt() {
        let mut tr = Transcript::new();
        tr.set_width(20);
        tr.push_user(vec![Line::from("hello")]);
        assert!(tr.begin_text_selection_at(0, 2) && tr.update_text_selection_at(0, 7));
        tr.finish_text_selection();
        let area = Rect::new(0, 0, 20, 1);
        let (mut buf, mut pr) = (Buffer::empty(area), Vec::new());
        tr.paint_rows(&mut buf, area, 0, 1, None, &mut pr);
        paint_text_selection(&mut buf, &mut tr, &pr, area);
        assert_eq!(buf[(1, 0)].bg, ratatui::style::Color::Reset);
        assert_eq!(
            (buf[(2, 0)].bg, buf[(7, 0)].bg),
            (theme::SELECT, ratatui::style::Color::Reset)
        );

        let (mut app, dir) = app_fixture();
        app.composer.load("hello world");
        render_app(&mut app, 60, 24);
        let a = app.composer_draw_area;
        for rel in [3u16, 12] {
            app.composer.click_at(a.width, a.height, 2, 0);
            app.composer.drag_to(a.width, a.height, rel, 0);
            app.composer.finish_selection();
            let b = render_app(&mut app, 60, 24);
            let hi: String = (a.x..a.right())
                .filter(|&x| b[(x, a.y)].bg == theme::SELECT)
                .map(|x| b[(x, a.y)].symbol())
                .collect();
            assert_eq!(hi, app.composer.selected_text().unwrap_or_default());
        }
        let cc = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        press(&mut app, cc).await;
        assert!(!app.composer.has_selection() && !app.chrome.quit_armed);
        press(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('C'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        )
        .await;
        assert!(!app.chrome.quit_armed);
        press(&mut app, cc).await;
        assert!(app.chrome.quit_armed && app.composer.text().is_empty());

        app.transcript.set_width(58);
        for i in 0..40 {
            app.transcript
                .push_user(vec![Line::from(format!("turn {i}"))]);
        }
        app.composer
            .load(&(0..20).map(|i| format!("l{i}\n")).collect::<String>());
        render_app(&mut app, 60, 24);
        let p = app.composer_draw_area;
        te(&mut app, mev(MouseEventKind::ScrollUp, p.x, p.y)).await;
        assert_eq!(app.transcript.offset(), 0);
        let cy = app.chat_draw_area.y;
        te(&mut app, mev(MouseEventKind::ScrollUp, 1, cy)).await;
        assert!(app.transcript.offset() > 0);
        app.transcript.begin_text_selection_at(0, 2);
        app.transcript.update_text_selection_at(0, 6);
        app.transcript.finish_text_selection();
        app.composer.clear();
        press(&mut app, key(KeyCode::Char('y'))).await;
        assert_eq!(app.composer.text(), "y");
        app.mode = Mode::ModelPicker;
        app.transcript.clear_text_selection();
        drag(&mut app, 2, 8, cy).await;
        assert_eq!(app.transcript.selected_text(), None);
        let _ = fs::remove_dir_all(dir);

        let (mut app, dir) = app_fixture();
        for b in 0..300 {
            let line = (0..10)
                .map(|w| format!("w{b:04}x{w:02}abcdefg"))
                .collect::<Vec<_>>()
                .join(" ");
            app.transcript.push_user(vec![Line::from(line)]);
        }
        for step in 0u16..6 {
            let painted = render_app(&mut app, 29, 30);
            let a = app.chat_draw_area;
            for _ in 0..1 + step % 3 {
                te(&mut app, mev(MouseEventKind::ScrollUp, a.x, a.y)).await;
            }
            let row = a.y + 1 + (step * 7) % (a.height - 1);
            let (from, to) = (a.x + 2, a.x + 11);
            drag(&mut app, from, to, row).await;
            let shown: String = (from..=to).map(|x| painted[(x, row)].symbol()).collect();
            assert_eq!(
                app.transcript.selected_text().unwrap_or_default(),
                shown.trim()
            );
            app.transcript.clear_text_selection();
        }
        let _ = fs::remove_dir_all(dir);

        let (mut app, dir) = app_fixture();
        app.insert_user_block("blocked");
        app.aux.pending_submit = Some("blocked".into());
        app.on_agent_event(AgentEvent::HookFailed {
            hook: "l".into(),
            event: "user_prompt_submit".into(),
            detail: "notice 0".into(),
        });
        let painted = render_app(&mut app, 80, 20);
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "blocked".into(),
        });
        let r = rows(&painted);
        let y = r.iter().position(|t| t.contains("notice 0")).unwrap();
        let from = r[y][..r[y].find("notice 0").unwrap()].chars().count() as u16;
        drag(&mut app, from, from + 7, y as u16).await;
        assert_eq!(app.transcript.selected_text().as_deref(), Some("notice 0"));
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn streaming_steer_gate_auth_shell_and_replay() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.on_agent_event(AgentEvent::Thinking { text: "old".into() });
        app.on_agent_event(AgentEvent::Token {
            text: "half".into(),
        });
        app.on_agent_event(AgentEvent::Retry {
            attempt: 2,
            max_attempts: 3,
            reason: "cut".into(),
        });
        assert!(app.thinking_tail.is_empty() && app.stream_text.is_empty());
        app.on_agent_event(AgentEvent::Refrozen {
            tools: 1,
            skills: 0,
            changes: vec!["x.toml".into()],
            runs: vec![("notes".into(), "'./notes.sh' 'a\nb\x1b[2J'".into())],
        });
        let rf = btxt(&render_app(&mut app, 120, 20));
        assert!(rf.contains("tool notes runs: './notes.sh' 'a b [2J'"));

        app.stream_text = "stale".into();
        app.rebuild_tail(40);
        app.on_agent_event(AgentEvent::MessageDone {
            text: "canonical".into(),
        });
        assert_eq!(
            app.transcript.last_assistant_text().as_deref(),
            Some("canonical")
        );
        app.running = false;
        let (mut oracle, odir) = app_fixture();
        for (text, w) in [
            ("intro\n```rust\nlet a = 1;", 48),
            ("intro\n```rust\nlet a = 1;\n```\ndone", 28),
        ] {
            (app.stream_text, oracle.stream_text, oracle.tail.width) =
                (text.into(), text.into(), 0);
            app.rebuild_tail(w);
            oracle.rebuild_tail(w);
            assert!(app
                .tail
                .rows(0, usize::MAX)
                .eq(oracle.tail.rows(0, usize::MAX)));
        }
        let _ = fs::remove_dir_all(odir);

        let ep = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        app.core.settings.lock().unwrap().base_url =
            format!("http://{}/v1", ep.local_addr().unwrap());
        sub(&mut app, "go").await;
        sub(&mut app, "s1").await;
        assert_eq!((app.queued.len(), app.aux.steered), (1, 1));
        (app.queued, app.aux.steered) = (vec!["held".into()], 0);
        sub(&mut app, "next").await;
        assert_eq!((app.queued.len(), app.aux.steered), (2, 0));
        (app.queued, app.aux.steered) = (vec!["steer".into(), "after".into()], 1);
        te(&mut app, TermEvent::Key(key(KeyCode::Up))).await;
        assert_eq!(app.composer.text(), "after");
        app.composer.clear();
        te(&mut app, TermEvent::Key(key(KeyCode::Up))).await;
        assert!(app.composer.text().is_empty());
        app.on_agent_event(AgentEvent::SteerAccepted {
            text: "steer".into(),
        });
        assert!(app.queued.is_empty() && app.transcript.pop_last_user());
        (app.queued, app.aux.steered) = (vec!["s".into(), "tail".into()], 1);
        app.composer.load("d");
        app.on_agent_event(AgentEvent::SteerBlocked {
            text: "s".into(),
            reason: "no".into(),
        });
        assert_eq!(app.composer.text(), "s\nd");
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "stop".into(),
        });
        assert!(app.flush_queue && app.queued == ["tail"]);

        let manifest = dir.join(".openmax/hooks/done-gate.toml");
        app.left_running = vec!["left".into()];
        app.core.running.lock().unwrap().insert("left".into());
        app.slash("gate cargo test").await;
        assert!(!manifest.exists());
        app.core.running.lock().unwrap().clear();
        app.left_running.clear();
        (
            app.running,
            app.queued,
            app.session_id,
            app.chrome.gate_change,
        ) = (false, Vec::new(), None, true);
        sub(&mut app, "hello").await;
        let gen = app.chrome.transcript_gen;
        app.on_listing(gen, Vec::new());
        assert!(!app.running);
        app.on_gate(gen, Vec::new());
        assert!(!app.chrome.gate_change && app.running && app.queued.is_empty());
        sub(&mut app, "/memory").await;
        let late = app.listing_rx.as_mut().unwrap().recv().await.unwrap();
        sub(&mut app, "/new").await;
        app.on_listing(late.0, late.1);
        assert!(!app.transcript.export_text().contains("(none yet)"));

        let (tx, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _tx = tx;
            std::future::pending::<()>().await;
        });
        drop(super::TerminalInput {
            task,
            ready: tokio::sync::oneshot::channel().1,
            events: mpsc::unbounded_channel().1,
        });
        assert!(tokio::time::timeout(Duration::from_secs(1), stopped)
            .await
            .unwrap()
            .is_err());

        let next = model_selection(
            &config::Settings::default(),
            Some("or".into()),
            "or/v/m".into(),
        );
        app.core.save_settings(&next).unwrap();
        assert_eq!(config::load(&dir).unwrap().model, "or/v/m");
        let pjson = json!({"providers":{"fx":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"one","context_tokens":16384}]}}});
        fs::write(dir.join("providers.json"), pjson.to_string()).unwrap();
        sub(&mut app, "/provider fx").await;
        assert_eq!(app.core.settings.lock().unwrap().model, "one");
        (app.session_id, app.running) = (Some("s1".into()), false);
        app.composer.load("draft");
        sub(&mut app, "/login fx").await;
        assert_eq!(
            app.chrome.setup_request.take(),
            Some((crate::setup::Action::Login, Some("fx".into())))
        );
        assert_eq!(
            (app.session_id.as_deref(), app.composer.text().as_str()),
            (Some("s1"), "draft")
        );
        app.composer.load("/provider");
        app.sync_completion();
        press(&mut app, key(KeyCode::Enter)).await;
        assert!(app.mode == Mode::ModelPicker);

        assert_eq!(parse_change_counts("wrote notes.md (+3 −0)"), Some((3, 0)));
        assert_eq!(parse_change_counts("odd (+x −1)"), None);
        // Each mode's note is said in words; any other note is shown as written, without its brackets.
        for (mode, said) in [
            (config::ApprovalMode::Auto, "auto mode · "),
            (config::ApprovalMode::Ask, "ask mode · "),
            (config::ApprovalMode::Readonly, "read-only mode · "),
        ] {
            let note = open_max_core::agent::execution_policy_note(mode);
            let shown = super::reader_note(&note);
            assert!(shown.starts_with(said) && !shown.contains("execution policy"), "{shown}");
        }
        assert_eq!(super::reader_note("[toolbox changed]"), "toolbox changed");
        // A saved session can hold the mode's note as one line among several.
        let several = format!("[first note]\n\n{}\n\n[last note]", open_max_core::agent::execution_policy_note(config::ApprovalMode::Ask));
        let shown = super::reader_note(&several);
        assert!(shown.starts_with("first note]\n\nask mode · ") && shown.ends_with("\n\n[last note") && !shown.contains("execution policy"), "{shown}");
        let (mut a2, d2) = app_fixture();
        let meta = sessions::create(&a2.core, a2.project.display().to_string()).unwrap();
        let to = open_max_core::agent::APPROVAL_TIMEOUT_MESSAGE.to_string();
        let mut th = ChatMessage::assistant(None, None);
        th.reasoning_content = Some("hidden".into());
        let calls = vec![
            tc("c1", "read_file", r#"{"path":"CHANGELOG.md"}"#),
            tc("c2", "bash", r#"{"command":"./deploy.sh"}"#),
            tc("c3", "bash", r#"{"command":"./probe.sh"}"#),
            tc("c4", "write_file", r#"{"path":"./notes.md","content":"x"}"#),
            tc("c5", "bash", r#"{"command":"./refused.sh"}"#),
            tc("c6", "bash", r#"{"command":"./stopped.sh"}"#),
        ];
        // The mode's note, saved as one line among others.
        let mut noted = ChatMessage::user(format!(
            "[first note]\n\n{}",
            open_max_core::agent::execution_policy_note(config::ApprovalMode::Ask)
        ));
        noted.harness_note = true;
        let msgs = [
            ChatMessage::user("go"),
            noted,
            th,
            ChatMessage::assistant(Some(String::new()), Some(calls)),
            ChatMessage::tool("c1", "1 (+9 −0)"),
            ChatMessage::tool("c2", &to),
            ChatMessage::tool("c3", format!("{to}\nprobe continues")),
            ChatMessage::tool("c4", "wrote notes.md (+3 −0)"),
            ChatMessage::tool("c5", format!("Error: {}", open_max_core::agent::DECLINED_MESSAGE)),
            ChatMessage::tool("c6", open_max_core::agent::USER_CANCELLED),
        ];
        sessions::save_messages(&a2.core, &meta.id, &msgs, &mut 0, false);
        a2.replay(&meta.id);
        let text = btxt(&render_app(&mut a2, 100, 40));
        assert!(text.contains("first note") && text.contains("ask mode · a call that changes something") && !text.contains("execution policy"), "{text}");
        // Resumed, a run of three tool rows or more is folded under one line; the file change after it
        // and the two rows that follow stay in sight.
        assert!(text.contains("▸ 3 tool calls · 1 failed") && !text.contains("CHANGELOG.md") && text.contains("./refused.sh"), "{text}");
        let line = a2.transcript.find_matches("3 tool calls");
        a2.transcript.select_find_match(line[0]);
        assert!(a2.transcript.toggle_fold_selected());
        let text = btxt(&render_app(&mut a2, 100, 40));
        assert!(text.contains("▾ 3 tool calls · 1 failed"), "{text}");
        assert!(text.contains("CHANGELOG.md") && !text.contains("+9") && !text.contains("hidden"));
        assert!(text.contains("approval timed out") && !text.contains("timed out with no response") && !text.contains("probe continues"));
        // A declined call is saved after `Error: `: resumed, its row says the same word as when it was live.
        assert!(text.contains("./refused.sh") && text.contains("  declined") && !text.contains("The user declined"), "{text}");
        // A call cut short by a cancelled turn did not succeed: resumed, it is not drawn as done.
        assert!(text.contains("✗ Shell ./stopped.sh") && text.contains("  cancelled") && !text.contains("The user cancelled"), "{text}");
        assert!(text.contains("+3"));
        a2.slash("export out.md").await;
        assert!(fs::read_to_string(a2.project.join("out.md"))
            .unwrap()
            .contains("probe continues"));

        // A turn that was stopped keeps its tool rows in sight; one that ends as it meant to folds them.
        let (mut a4, d4) = app_fixture();
        for (turn, stop) in ["cancelled", "stop"].into_iter().enumerate() {
            for n in 0..3 {
                let row = crate::ui::tool_card::tool_block("bash", &format!("./step-{turn}-{n}.sh"), true, "", None);
                a4.transcript.push_tool(row, String::new(), true);
            }
            a4.on_agent_event(AgentEvent::Done { stop_reason: stop.into() });
        }
        let text = btxt(&render_app(&mut a4, 100, 40));
        assert!(text.contains("./step-0-2.sh") && text.contains("▸ 3 tool calls") && !text.contains("./step-1-0.sh"), "{text}");
        drop(d4);

        let (mut a3, d3) = app_fixture();
        a3.core.settings.lock().unwrap().model = "p/m".into();
        let proj = a3.project.clone();
        for (w, h) in [(96, 18), (64, 4), (1, 1)] {
            let mut t1 = Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut t2 = Terminal::new(TestBackend::new(w, h)).unwrap();
            t1.draw(|f| a3.draw(f)).unwrap();
            t2.draw(|f| super::shell(f, &proj)).unwrap();
            assert_eq!(
                t1.get_cursor_position().unwrap(),
                t2.get_cursor_position().unwrap()
            );
            let ih = crate::input::Composer::blank()
                .height(w.saturating_sub(2))
                .saturating_add(2)
                .max(3);
            let lay = conversation_layout(Rect::new(0, 0, w, h), true, ih, 0, 0);
            for y in 0..h {
                for x in 0..w {
                    let blank = (lay.status.height > 0 && y == lay.status.y)
                        || (lay.chat.y..lay.chat.bottom()).contains(&y);
                    let want = if blank {
                        &ratatui::buffer::Cell::default()
                    } else {
                        &t1.backend().buffer()[(x, y)]
                    };
                    assert_eq!(&t2.backend().buffer()[(x, y)], want);
                }
            }
        }
        let _ = (
            fs::remove_dir_all(dir),
            fs::remove_dir_all(d2),
            fs::remove_dir_all(d3),
        );
    }

    #[tokio::test]
    async fn titles_bells_and_copies_stay_out_of_test_output() {
        const CHILD: &str = "OPENMAX_TEST_OUT_OF_BAND_WRITES";
        if std::env::var_os(CHILD).is_none() {
            let args = [
                "--exact",
                "app::tests::titles_bells_and_copies_stay_out_of_test_output",
                "--color",
                "never",
            ];
            let c = std::process::Command::new(std::env::current_exe().unwrap())
                .args(args)
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(c.status.success() && !c.stdout.iter().any(|b| matches!(b, 0x1b | 0x07)));
            return;
        }
        let (mut app, dir) = app_fixture();
        app.on_focus_change(false);
        app.on_agent_event(ap_ev("a1", "write_file", "", vec![]));
        assert_eq!(app.chrome.presence, Presence::NeedsApproval);
        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "a1".into(),
            outcome: "ok".into(),
        });
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "stop".into(),
        });
        app.transcript.set_width(40);
        app.transcript.push_assistant(vec![Line::from("answer")]);
        app.focus = Focus::Scrollback;
        press(&mut app, key(KeyCode::Char('y'))).await;
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn overflow_rewrap_pinning_allocations_and_lazy_vs_eager() {
        let (mut app, dir) = app_fixture();
        for i in 0..30 {
            app.transcript.push(vec![Line::from(format!(
                "history line {i:02} padded to wrap"
            ))]);
        }
        assert!(rows(&render_app(&mut app, 40, 6))
            .iter()
            .any(|r| r.contains('▐')));
        let settled = app.transcript.rewraps;
        for i in 0..5 {
            app.on_agent_event(AgentEvent::MessageDone {
                text: format!("reply {i}"),
            });
            render_app(&mut app, 40, 6);
        }
        assert_eq!(app.transcript.rewraps, settled);
        assert!(rows(&render_app(&mut app, 40, 120))
            .iter()
            .all(|r| !r.contains('▐')));
        assert_eq!(app.transcript.rewraps, settled + 1);

        render_app(&mut app, 40, 10);
        app.transcript.scroll_up(20);
        let top = |r: &[String]| {
            r.iter()
                .find(|l| l.contains("history line"))
                .cloned()
                .unwrap()
        };
        let bot = |r: &[String]| {
            r.iter()
                .rev()
                .find_map(|l| l.find("history line").map(|i| l[i..i + 15].to_string()))
                .unwrap()
        };
        let before = rows(&render_app(&mut app, 40, 10));
        for i in 0..4 {
            app.on_agent_event(AgentEvent::Token {
                text: format!("stream {i}\n"),
            });
            render_app(&mut app, 40, 10);
        }
        assert_eq!(top(&before), top(&rows(&render_app(&mut app, 40, 10))));
        app.on_agent_event(AgentEvent::MessageDone {
            text: "stream 0\n".into(),
        });
        assert_eq!(top(&before), top(&rows(&render_app(&mut app, 40, 10))));
        assert_eq!(bot(&before), bot(&rows(&render_app(&mut app, 90, 10))));
        let _ = fs::remove_dir_all(dir);

        let (mut app, dir) = app_fixture();
        push_long_history(&mut app, 10_000);
        for w in [100u16, 72, 130, 99] {
            let b = crate::ui::transcript::block_wraps();
            render_app(&mut app, w, 40);
            assert!(crate::ui::transcript::block_wraps() - b <= 40);
        }
        let repaint = |a: &mut App, h: u16| {
            let mut t = Terminal::new(TestBackend::new(100, h)).unwrap();
            for _ in 0..2 {
                t.draw(|f| a.draw(f)).unwrap();
                a.dirty.clear();
            }
            a.dirty.mark_chat();
            let b = crate::allocations();
            t.draw(|f| a.draw(f)).unwrap();
            crate::allocations() - b
        };
        let (short, tall) = (repaint(&mut app, 20), repaint(&mut app, 80));
        assert!(tall <= short && tall < 80);
        let _ = fs::remove_dir_all(dir);

        fn run_walk(history: usize, seed: u64, budgets: &[Option<usize>]) {
            let mut st = seed;
            let mut roll = |n: usize| {
                st = st
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                (st >> 33) as usize % n
            };
            let steps: Vec<_> = (0..200)
                .map(|_| (roll(22), roll(121), roll(35), roll(history + 20)))
                .collect();
            let (mut eager, edir) = app_fixture();
            eager.transcript.eager = true;
            push_long_history(&mut eager, history);
            let mut lazies: Vec<_> = budgets
                .iter()
                .map(|&b| {
                    let (mut l, d) = app_fixture();
                    l.transcript.wrap_budget = b;
                    push_long_history(&mut l, history);
                    (l, d, b)
                })
                .collect();
            let apply = |a: &mut App, op: usize, arg: usize, i: usize| match op {
                0 | 1 => {}
                2..=5 => a.transcript.scroll_up(1 + arg % 80),
                6..=9 => a.transcript.scroll_down(1 + arg % 80),
                10 => a.transcript.select_first(),
                11 => a.transcript.follow(),
                12 => {
                    let t = format!("arrival {i} long enough to wrap narrow");
                    match arg % 3 {
                        0 => a.transcript.push_assistant(crate::ui::markdown::render(&t)),
                        1 => a.insert_user_block(&t),
                        _ => {
                            let o = format!("{t}\n").repeat(4);
                            let c = crate::ui::tool_card::tool_block("bash", "t", false, &o, None);
                            a.transcript.push_tool(c, o, false);
                        }
                    }
                }
                13 | 14 => a.on_agent_event(AgentEvent::Token {
                    text: format!("stream {i} wraps\n"),
                }),
                15 => {
                    let text = a.stream_text.clone();
                    a.on_agent_event(AgentEvent::MessageDone { text });
                }
                16 => a.transcript.select_find_match(arg),
                17 => a.transcript.select_prev(),
                18 => {
                    a.transcript.toggle_fold_selected();
                }
                19 => {
                    a.transcript.expand_last_tool();
                }
                20 => {
                    a.transcript.pop_last_user();
                }
                _ => {
                    a.focus = if a.focus == Focus::Composer {
                        Focus::Scrollback
                    } else {
                        Focus::Composer
                    }
                }
            };
            let paint = |a: &mut App, w, h| -> Vec<String> {
                rows(&render_app(a, w, h))
                    .into_iter()
                    .skip(1)
                    .map(|r| r.replace('▐', " "))
                    .collect()
            };
            let (mut w, mut h) = (100u16, 30u16);
            for (i, &(op, a1, a2, a3)) in steps.iter().enumerate() {
                if op <= 1 {
                    (w, h) = (20 + a1 as u16, 6 + a2 as u16);
                }
                apply(&mut eager, op, a3, i);
                let exp = paint(&mut eager, w, h);
                for (l, _, _) in &mut lazies {
                    apply(l, op, a3, i);
                    assert_eq!(paint(l, w, h), exp, "seed={seed} step={i} op={op}");
                }
            }
            for (l, d, b) in lazies {
                if b.is_some() {
                    assert!(l.transcript.dropped_wraps > 0);
                }
                let _ = fs::remove_dir_all(d);
            }
            let _ = fs::remove_dir_all(edir);
        }
        run_walk(6, 1, &[None]);
        run_walk(400, 1, &[None, Some(60)]);
        crate::ui::transcript::set_chunk_lines(Some(3));
        run_walk(400, 3, &[None, Some(60)]);
        crate::ui::transcript::set_chunk_lines(None);
    }

    #[tokio::test]
    async fn up_does_not_pop_pending_starting_steers_and_preserves_steer_invariant() {
        // CE-APP-1: Up must guard against `aux.steered + starting.steers`, never popping a pending steer.
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.aux.starting = Some(super::Starting {
            seq: 1,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            text: "first".into(),
            from_queue: false,
            gate_verdict: None,
            presence: Presence::Idle,
            steers: 1,
        });
        app.queued = vec!["pending steer".into()];
        te(&mut app, TermEvent::Key(key(KeyCode::Up))).await;
        assert!(
            app.composer.is_empty(),
            "must not pop a steer waiting on starting"
        );
        assert_eq!(app.queued, ["pending steer"]);
        assert!(app.committed_steers() <= app.queued.len());

        // An unsteered queued entry after the pending steer can still be popped, leaving the invariant intact.
        app.queued.push("unsteered tail".into());
        te(&mut app, TermEvent::Key(key(KeyCode::Up))).await;
        assert_eq!(app.composer.text(), "unsteered tail");
        assert_eq!(app.queued, ["pending steer"]);
        assert!(app.committed_steers() <= app.queued.len());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn parallel_tools_approval_call_matching_and_done_cleanup() {
        // CE-APP-2: parallel tool batch tracks per-call metadata/args/started and cleans up on Done.
        let (mut app, dir) = app_fixture();
        app.running = true;
        let args1 = json!({"command": "echo first-secret-step"});
        let args2 = json!({"path": "Cargo.toml"});
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call_1".into(),
            name: "bash".into(),
            args: args1.clone(),
        });
        app.on_agent_event(AgentEvent::ToolProgress {
            call_id: "call_1".into(),
            line: "still working".into(),
            lines: 12,
        });
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call_2".into(),
            name: "read_file".into(),
            args: args2,
        });

        // Finishing call_2 must NOT wipe running_tool or call_1's progress while call_1 is still running.
        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "call_2".into(),
            ok: true,
            output: "ok".into(),
            duration_ms: None,
        });
        assert_eq!(
            app.aux.running_tool.as_ref().map(|(n, _)| n.as_str()),
            Some("bash"),
            "call_1 must remain the active running tool"
        );
        // ToolProgress was reset on call_2's ToolStart; emitting progress for call_1 now must be accepted.
        app.on_agent_event(AgentEvent::ToolProgress {
            call_id: "call_1".into(),
            line: "running step 2".into(),
            lines: 20,
        });
        assert!(app
            .aux
            .tool_progress
            .as_ref()
            .is_some_and(|(id, ..)| id == "call_1"));

        // Start another call alongside call_1, then send ApprovalRequest for call_1:
        // must match call_1's args and settle call_1's `started` (not call_3's).
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call_3".into(),
            name: "read_file".into(),
            args: json!({"path": "README.md"}),
        });
        let summary1 = open_max_core::registry::summarize_call("bash", &args1);
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "ap-call1".into(),
            name: "bash".into(),
            summary: summary1,
            detail: "command=echo first-secret-step".into(),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![],
        });
        assert_eq!(app.aux.approval_call_id.as_deref(), Some("call_1"));
        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "ap-call1".into(),
            outcome: "declined".into(),
        });
        assert!(
            app.aux.tool_meta["call_1"].started.is_none(),
            "declined call_1 clears started"
        );
        assert!(
            app.aux.tool_meta["call_3"].started.is_some(),
            "unrelated call_3 keeps started"
        );

        // Add a pending diff, then end the turn via Done: all per-turn tool/approval maps must be cleared.
        app.on_agent_event(AgentEvent::Diff {
            call_id: "call_3".into(),
            path: "README.md".into(),
            diff: "+x\n".into(),
            added: 1,
            removed: 0,
        });
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "cancelled".into(),
        });
        assert!(app.aux.tool_meta.is_empty());
        assert!(app.aux.active_tools.is_empty());
        assert!(app.aux.pending_diffs.is_empty());
        assert!(app.aux.approval_call_id.is_none());
        assert!(!app.aux.approval_call.read);
        assert!(app.aux.running_tool.is_none());
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn approval_wide_cjk_emoji_env_wraps_by_display_width_and_fails_closed() {
        // CE-APP-3: wrap_str_preserving & approval_body_line measure display width via text::width.
        let wide_env = "秘密鍵_TOKEN_👩‍💻_漢字漢字";
        let wrapped = wrap_str_preserving(wide_env, 10);
        assert_eq!(wrapped.concat(), wide_env);
        assert!(
            wrapped.iter().all(|row| crate::ui::text::width(row) <= 10),
            "wide env row overflowed width 10: {wrapped:?}"
        );

        let body = super::approval_body_line("command=deploy", &[wide_env.to_string()], 20);
        let body_text = ltxt(&body);
        assert!(
            crate::ui::text::width(&body_text) <= 20,
            "approval_body_line overflowed width 20: {body_text:?}"
        );

        let compact = super::compact_approval_lines(
            approval_keys::Step::Choose,
            "漢字ツール",
            "echo hello world",
            "",
            &[],
            16,
            3,
        );
        assert!(
            crate::ui::text::width(&ltxt(&compact[0])) <= 16,
            "compact header overflowed width 16: {:?}",
            ltxt(&compact[0])
        );

        let (mut app, dir) = app_fixture();
        app.on_agent_event(ap_ev("aw", "deploy", "./deploy.sh", vec![wide_env.into()]));
        let buf = render_app(&mut app, 22, 20);
        let flat = btxt(&buf).replace(['\n', ' ', '│'], "");
        assert!(
            flat.contains("秘密鍵_TOKEN_")
                && flat.contains("漢字漢字")
                && app.approval_grant_fully_shown
        );

        // Width 3 -> inner.width == 1 cannot hold a 2-cell wide env character: must fail closed.
        render_app(&mut app, 3, 20);
        assert!(!app.approval_grant_fully_shown);

        // H-22: project_label must strip OSC 52, BEL, ESC, C1 controls, and BiDi/invisible chars.
        let evil = Path::new("/tmp/proj\x07\x1b]52;c;ZGF0YQ==\x07\x1b[31m\u{009b}\u{202E}\u{200B}\u{FEFF}ok");
        let lbl = super::project_label(evil);
        assert_eq!(lbl, "projok");
        assert!(!lbl.contains('\x07') && !lbl.contains('\x1b') && !lbl.contains("52;c;"));
        assert_eq!(super::project_label(Path::new("/tmp/\x07\x1b]52;c;e30=\x07")), "openmax");

        // L-04: 1-row approval area (and 2-row area with env) must NOT mark approval_call as read.
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 1)).unwrap();
        app.on_agent_event(ap_ev("r1", "bash", "rm -rf /", vec![]));
        assert!(!app.aux.approval_call.read);
        term.draw(|f| app.draw_approval(f, Rect::new(0, 0, 80, 1))).unwrap();
        assert!(!app.aux.approval_call.read, "1-row approval must not mark command read");

        let mut term2 = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 2)).unwrap();
        app.on_agent_event(ap_ev("r2", "deploy", "./deploy.sh", vec!["TOKEN".into()]));
        assert!(!app.aux.approval_call.read);
        term2.draw(|f| app.draw_approval(f, Rect::new(0, 0, 80, 2))).unwrap();
        assert!(!app.aux.approval_call.read, "2-row env approval must not mark summary read");
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn paste_routes_to_scroll_search_model_picker_and_sessions_without_mutating_composer() {
        // CE-APP-4: Paste while search/modals are open targets them (stripping newlines) and never mutates composer.
        let (mut app, dir) = app_fixture();
        app.composer.load("keep");
        app.transcript
            .push_assistant(vec![Line::from("alpha target")]);
        app.transcript
            .push_assistant(vec![Line::from("beta target")]);

        // Ctrl+F scroll_search
        press(
            &mut app,
            KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL),
        )
        .await;
        te(&mut app, TermEvent::Paste("beta\ntarget\r".into())).await;
        assert_eq!(app.composer.text(), "keep");
        assert_eq!(app.scroll_search.as_ref().unwrap().0, "betatarget");
        press(&mut app, key(KeyCode::Esc)).await;

        // ModelPicker
        let pjson = json!({"providers":{"fx":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"alpha","context_tokens":16384},{"id":"zebra","context_tokens":16384}]}}});
        fs::write(dir.join("providers.json"), pjson.to_string()).unwrap();
        assert!(app.show_model_picker(None));
        te(&mut app, TermEvent::Paste("zeb\r\nra".into())).await;
        assert_eq!(app.composer.text(), "keep");
        let picker = app.model_picker.as_ref().unwrap();
        assert_eq!(picker.query, "zebra");
        assert_eq!(
            picker.selected_choice().map(|c| c.id.as_str()),
            Some("zebra")
        );
        press(&mut app, key(KeyCode::Esc)).await;

        // Sessions (/resume)
        let proj = dir.display().to_string();
        let s1 = sessions::create(&app.core, proj.clone()).unwrap().id;
        let _s2 = sessions::create(&app.core, proj).unwrap().id;
        let _ = sessions::save_messages(
            &app.core,
            &s1,
            &[ChatMessage::user("needle title")],
            &mut 0,
            true,
        );
        sub(&mut app, "/resume").await;
        assert!(app.mode == Mode::Sessions);
        te(&mut app, TermEvent::Paste("nee\ndle".into())).await;
        assert_eq!(app.composer.text(), "keep");
        assert_eq!(app.sessions_panel.as_ref().unwrap().query, "needle");
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn scrollbar_reserve_flip_captures_resize_anchor_without_viewport_jump() {
        // CE-APP-5: flipping scrollbar_reserved at the same area.width must anchor the scrolled-up viewport.
        let (mut app, dir) = app_fixture();
        // 40-char lines fit on 1 row at content_w=40 (no scrollbar) and wrap to 2 rows at content_w=39 (with scrollbar).
        for i in 0..6 {
            app.transcript
                .push(vec![Line::from(format!("L{i:02} {}", "x".repeat(36)))]);
        }
        // First render at width=40, height=30: chat height 25 > 11 rows -> scrollbar_reserved stays false, content_w=40.
        render_app(&mut app, 40, 30);
        assert!(!app.aux.scrollbar_reserved && app.last_content_w == 40);

        // Push more 40-char blocks so total > visible, then scroll up while content_w is still 40.
        for i in 6..14 {
            app.transcript
                .push(vec![Line::from(format!("L{i:02} {}", "x".repeat(36)))]);
        }
        app.transcript.scroll_up(10);
        let anchor_before = app.transcript.anchor_at(10).unwrap();

        // Render at the SAME width=40 (height=20 -> visible=15 < total): scrollbar_reserved flips false -> true (content_w 40 -> 39).
        render_app(&mut app, 40, 20);
        assert!(app.aux.scrollbar_reserved && app.last_content_w == 39);
        let expected_offset = app.transcript.resolve_anchor(anchor_before);
        assert!(
            expected_offset > 10,
            "wrapping 40-char lines to width 39 must grow rows below anchor (got {expected_offset})"
        );
        assert_eq!(
            app.transcript.offset(),
            expected_offset,
            "scrollbar flip must preserve the anchored transcript row instead of jumping"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn done_without_message_done_flushes_partial_stream_before_status_note() {
        // CE-APP-6: cancelling or hitting budget mid-stream commits partial reply before the status note and clears live tail.
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.insert_user_block("explain this");
        app.on_agent_event(AgentEvent::Thinking {
            text: "pondering".into(),
        });
        app.on_agent_event(AgentEvent::Token {
            text: "partial **answer** line 1\nline 2".into(),
        });
        render_app(&mut app, 80, 20);
        assert!(app.tail.len() > 0);

        app.on_agent_event(AgentEvent::Done {
            stop_reason: "cancelled".into(),
        });
        assert!(app.stream_text.is_empty());
        assert!(app.thinking_tail.is_empty());
        assert_eq!(app.tail.len(), 0);
        assert_eq!(
            app.aux.last_assistant_response.as_deref(),
            Some("partial **answer** line 1\nline 2")
        );
        let exported = app.transcript.export_text();
        let reply_pos = exported
            .find("## assistant\n\npartial answer line 1\nline 2")
            .expect("partial reply committed");
        let note_pos = exported
            .find("> • cancelled")
            .expect("cancelled note pushed");
        assert!(
            reply_pos < note_pos,
            "partial reply must appear before cancelled note:\n{exported}"
        );

        // Also check budget_exhausted without prior draw.
        app.running = true;
        app.on_agent_event(AgentEvent::Token {
            text: "budget partial".into(),
        });
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "budget_exhausted".into(),
        });
        assert!(app.stream_text.is_empty() && app.tail.len() == 0);
        let exported = app.transcript.export_text();
        let p = exported.find("budget partial").unwrap();
        let n = exported.find("reached the token budget").unwrap();
        assert!(
            p < n,
            "budget partial must appear before budget note:\n{exported}"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn export_with_multibyte_utf8_session_id_does_not_panic() {
        // CE-APP-7: /export uses sessions_ui::short_id instead of byte-slicing at index 8.
        let (mut app, dir) = app_fixture();
        // Byte 8 falls inside the 3rd CJK char (bytes 6..9).
        app.session_id = Some("漢字漢字漢字".into());
        app.transcript.push_assistant(vec![Line::from("saved")]);
        app.slash("export").await;
        let expected = dir.join("openmax-漢字漢字漢字.md");
        assert!(
            expected.exists(),
            "expected export file at {}",
            expected.display()
        );
        assert!(fs::read_to_string(&expected).unwrap().contains("saved"));
        let _ = fs::remove_dir_all(dir);
    }
}
