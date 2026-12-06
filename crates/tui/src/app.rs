use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use futures_util::StreamExt;
use open_max_core::state::{canonical_root, Core};
use open_max_core::text::one_line;
use open_max_core::types::{AgentEvent, AgentEventEnvelope};
use open_max_core::{agent, config, prompt, providers, registry, sessions, templates};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use unicode_segmentation::UnicodeSegmentation;

use crate::clipboard;
use crate::completion;
use crate::input::{Composer, ComposerAction};
use crate::theme;
use crate::ui::diff as diff_ui;
use crate::ui::screen::ShadowBackend;
use crate::ui::sessions as sessions_ui;
use crate::ui::text::{self, clip, clip_inline, paint_line};
use crate::ui::tool_card::{self, DiffText};
use crate::ui::transcript::{wrap_lines, FileChange, RowRef, Term, Transcript};
use crate::ui::{context, extensions, markdown, model_picker, setup_panel, usage};

pub(crate) mod approval_call;
pub(crate) mod approval_keys;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Composer,
    Scrollback,
}

/// The empty conversation's hint where no provider is connected.
const HINT_LOGIN: &str = "no model connected: type /login to connect a provider";
const NO_MODELS: &str = "no configured models; use /login to connect a provider";
const WHY_FIRST: &str = "Open Max needs a model to work with. Choose how to connect.";
const TICK: Duration = Duration::from_millis(120);
/// How long a frame waits for the provider wizard's next question after an answer.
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
const DIM: Style = Style::new().fg(theme::DIM);
const ACCENT: Style = Style::new().fg(theme::ACCENT);

// Button/wheel (1000) + drag (1002) + SGR (1006); intentionally omits 1003 bare-motion tracking.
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

fn paint_pacing(
    now: Instant,
    last_draw: Instant,
    last_drew_input: bool,
    resize_hold: Option<Instant>,
    wake: Wake,
    agent_only: bool,
) -> Paint {
    if let Some(until) = resize_hold.filter(|&until| now < until) {
        return Paint::At(until);
    }
    let cap = if agent_only && !last_drew_input {
        AGENT_DRAW_INTERVAL
    } else {
        MIN_DRAW_INTERVAL
    };
    let next = last_draw + cap;
    if (wake == Wake::Input && !last_drew_input) || now >= next {
        Paint::Now
    } else {
        Paint::At(next)
    }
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
    fn painted_at(now: Instant) -> Self {
        Self {
            last_draw: now,
            deadline: None,
            resize_hold: None,
            input_unpainted: false,
            last_drew_input: false,
            agent_only: true,
        }
    }

    fn input(&mut self) {
        self.input_unpainted = true;
        self.agent_only = false;
    }

    fn other(&mut self) {
        self.agent_only = false;
    }

    fn resize(&mut self, now: Instant) {
        self.resize_hold = Some(now + RESIZE_DEBOUNCE);
        self.agent_only = false;
    }

    fn due(&mut self, now: Instant, wake: Wake) -> bool {
        match paint_pacing(
            now,
            self.last_draw,
            self.last_drew_input,
            self.resize_hold,
            wake,
            self.agent_only,
        ) {
            Paint::Now => true,
            Paint::At(when) => {
                self.deadline = Some(when);
                false
            }
        }
    }

    fn painted(&mut self, now: Instant) {
        let drew_input = self.input_unpainted;
        *self = Self::painted_at(now);
        self.last_drew_input = drew_input;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Dirty {
    chat: bool,
    tail: bool,
    chrome: bool,
    selection: bool,
}

impl Dirty {
    fn all() -> Self {
        Self {
            chat: true,
            tail: true,
            chrome: true,
            selection: true,
        }
    }

    fn any(self) -> bool {
        self.chat || self.tail || self.chrome || self.selection
    }

    fn mark_chat(&mut self) {
        (self.chat, self.tail, self.chrome) = (true, true, true);
    }

    fn mark_tail(&mut self) {
        self.tail = true;
    }

    fn mark_chrome(&mut self) {
        self.chrome = true;
    }

    fn mark_selection(&mut self) {
        (self.selection, self.chrome) = (true, true);
    }

    fn clear(&mut self) {
        *self = Self::default();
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

fn conversation_layout(
    area: Rect,
    show_header: bool,
    desired_input_h: u16,
    desired_queue_h: u16,
    desired_popup_h: u16,
) -> ConversationLayout {
    let input_h = desired_input_h.min(area.height);
    let mut rem = area.height.saturating_sub(input_h);
    let popup_min = u16::from(desired_popup_h > 0 && rem > 0);
    rem -= popup_min;
    let status_h = u16::from(rem > 0);
    rem -= status_h;
    let header_h = u16::from(show_header && rem > 1);
    rem -= header_h;
    let popup_extra = desired_popup_h.saturating_sub(popup_min).min(rem);
    rem -= popup_extra;
    let queue_h = desired_queue_h.min(rem);
    let chat_h = rem - queue_h;

    let mut y = area.y;
    let mut band = |height| {
        let rect = Rect { y, height, ..area };
        y = rect.bottom();
        rect
    };
    ConversationLayout {
        header: band(header_h),
        chat: band(chat_h),
        queue: band(queue_h),
        popup: band(popup_min + popup_extra),
        status: band(status_h),
        input: band(input_h),
    }
}

pub struct Args {
    pub continue_session: bool,
    pub session: Option<String>,
    pub prompt: Option<String>,
    pub quit: Arc<tokio::sync::Notify>,
}

#[derive(PartialEq)]
enum Mode {
    Chat,
    ModelPicker,
    Sessions,
    Setup,
}

struct ToolMeta {
    name: String,
    summary: String,
    args: serde_json::Value,
    /// When the call began to run: after its approval, if it waited for one. None for a call that was not allowed to run.
    started: Option<Instant>,
}

// The live tail's rows are the thinking peek, the reply's rows where StreamingMarkdown holds them, then the status rows.
#[derive(Default)]
struct TailState {
    stream_md: markdown::StreamingMarkdown,
    thinking_wrapped: Vec<Line<'static>>,
    thinking_source: String,
    width: u16,
    status: Vec<Line<'static>>,
}

impl TailState {
    fn len(&self) -> usize {
        let (complete, partial) = self.stream_md.rows();
        self.thinking_wrapped.len() + complete + partial.len() + self.status.len()
    }

    // Rows from..to; the reply's rows above those it keeps for its end are wrapped as they are read.
    fn rows(&mut self, from: usize, to: usize) -> impl Iterator<Item = &Line<'static>> {
        let (complete, partial) = self.stream_md.rows();
        let (at, status_at) = (self.thinking_wrapped.len(), self.thinking_wrapped.len() + complete + partial.len());
        let clip = |row: usize, at: usize, len: usize| row.saturating_sub(at).min(len);
        let thinking = &self.thinking_wrapped[clip(from, 0, at)..clip(to, 0, at).max(clip(from, 0, at))];
        let (lo, hi) = (clip(from, status_at, self.status.len()), clip(to, status_at, self.status.len()));
        let reply = self.stream_md.rows_in(from.saturating_sub(at), to.saturating_sub(at));
        thinking.iter().chain(reply).chain(&self.status[lo..hi.max(lo)])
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
    /// Active calls in start order; each id has an entry in `tool_meta`.
    active_tools: Vec<String>,
    /// The `call_id` matched to the current `pending_approval`, if any.
    approval_call_id: Option<String>,
    /// The call the approval card asks about, and where the card was drawn.
    approval_call: approval_call::Call,
    approval_area: Rect,
    last_assistant_response: Option<String>,
    approval_hits: [Option<Rect>; 3],
    starting: Option<Starting>,
    early_events: Vec<AgentEventEnvelope>,
}

/// A turn start in flight off the UI thread: the session's create when it
/// has none yet, then agent::start_turn. Until its result arrives the app
/// runs as in a turn; a reset drops it, which abandons the start. `cancel`,
/// set by Esc or the abandon, cancels the turn as soon as it has started.
struct Starting {
    seq: u64,
    cancel: Arc<AtomicBool>,
    text: String,
    from_queue: bool,
    gate_verdict: Option<&'static str>,
    presence: Presence,
    /// Prompts entered since, which steer the turn once it has started.
    steers: usize,
}

/// The result of a turn start: the session it ran in (None when its create
/// failed), whether it created that session, and whether the turn started.
struct Started {
    seq: u64,
    session: Option<String>,
    created: bool,
    started: Result<(), String>,
}

/// What the start channel carries: a start's result, or a session an
/// abandoned start left to release, sent once the session map is free.
enum StartReport {
    Started(Started),
    Release { id: String, discard: bool },
}

fn start_off_thread(
    core: Arc<Core>,
    (seq, cancel): (u64, Arc<AtomicBool>),
    existing: Option<String>,
    project: PathBuf,
    text: String,
) -> Started {
    let (id, created) = match existing {
        Some(id) => (id, false),
        None => match sessions::create(&core, project.display().to_string()) {
            Ok(meta) => (meta.id, true),
            Err(e) => {
                let started = Err(sessions::refusal_with_repair(&core, e));
                return Started { seq, session: None, created: false, started };
            }
        },
    };
    let started = agent::start_turn(core.clone(), id.clone(), project, text);
    if started.is_ok() && cancel.load(Ordering::SeqCst) {
        core.cancel(&id);
    }
    Started { seq, session: Some(id), created, started }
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
    setup_request: Option<(crate::setup::Action, Option<String>)>,
    /// The request is the launch's own, not a command: it is dropped without a word where a human must make it.
    setup_unasked: bool,
    /// Why the wizard opens, for its first question.
    setup_why: Option<&'static str>,
    presence: Presence,
    header_line: Line<'static>,
    status_line: Line<'static>,
    quit_armed: bool,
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
    /// The provider wizard's panel while it is open.
    setup: Option<setup_panel::SetupPanel>,
    /// A prompt entered with no model connected, until the wizard it opened ends.
    held_prompt: Option<String>,
    sessions_panel: Option<sessions_ui::SessionsState>,
    transcript: Transcript,
    focus: Focus,
    completion: Option<completion::Popup>,
    history_search: Option<(String, usize, Vec<String>)>,
    scroll_search: Option<(String, usize, Vec<usize>)>,
    scroll_search_last: Option<String>,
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
    pending_approval: Option<(String, String, String, String, Vec<String>)>,
    cache_pct: Option<u8>,
    spinner_i: usize,
    page_h: u16,
    files_tx: mpsc::UnboundedSender<Vec<String>>,
    listing_tx: mpsc::UnboundedSender<(u64, Vec<Line<'static>>, bool)>,
    listing_rx: Option<mpsc::UnboundedReceiver<(u64, Vec<Line<'static>>, bool)>>,
    start_tx: mpsc::UnboundedSender<StartReport>,
    start_rx: Option<mpsc::UnboundedReceiver<StartReport>>,
    start_seq: u64,
    starts_in_flight: usize,
    deleted_while_starting: Vec<String>,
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
    term_focus: Option<bool>,
    term_out: Box<dyn std::io::Write + Send>,
    approval_grant_fully_shown: bool,
    approval_keys: approval_keys::ApprovalKeys,
}

pub async fn run(
    mut terminal: Term,
    core: Arc<Core>,
    mut core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    mut args: Args,
) -> (
    std::io::Result<()>,
    Vec<String>,
    crate::exit_summary::ExitSummary,
) {
    let (files_tx, mut files_rx) = mpsc::unbounded_channel();
    let mut app = App::new(core.clone(), crate::cwd(), files_tx);
    app.startup(&args).await;
    if let Some(prompt) = args.prompt.take() {
        let text = templates::expand_user_input(&app.core.data_dir, &app.project, &prompt);
        app.submit_prompt(text);
    }
    let mut start_rx = app.start_rx.take().expect("the app runs once");
    let result = event_loop(
        &mut terminal,
        &mut app,
        &mut core_rx,
        &mut files_rx,
        &mut start_rx,
        &args.quit,
    )
    .await;
    // Drop quit's last strong handle before exit discard so a signal exits immediately.
    drop(args);
    app.start_rx = Some(start_rx);
    app.abandon_starts_on_exit().await;
    let warnings = app.discard_created_sessions_on_exit();
    let saved = app
        .session_id
        .as_deref()
        .filter(|id| sessions::backed(&app.core, id));
    let columns = crossterm::terminal::size().map_or(80, |(c, _)| c);
    let summary = crate::exit_summary::ExitSummary::of(
        saved,
        &app.transcript,
        app.aux.compacted_before_replay,
        columns,
    );
    (result, warnings, summary)
}

struct TerminalInput {
    task: tokio::task::JoinHandle<()>,
    ready: tokio::sync::oneshot::Receiver<()>,
    events: mpsc::UnboundedReceiver<TermEvent>,
}

impl TerminalInput {
    fn start() -> Self {
        let (input_tx, events) = mpsc::unbounded_channel();
        let (probed_tx, ready) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = spawn_blocking(crate::enable_keyboard_enhancement).await;
            let _ = probed_tx.send(());
            let mut term_events = crossterm::event::EventStream::new();
            while let Some(Ok(event)) = term_events.next().await {
                if input_tx.send(event).is_err() {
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

    async fn stop(&mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }
}

impl Drop for TerminalInput {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn make_tick(period: Duration) -> tokio::time::Interval {
    let mut tick = tokio::time::interval(period);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tick
}

fn paint_fresh(terminal: &mut Term, app: &mut App) -> std::io::Result<Pacer> {
    draw_frame(terminal, app, MIN_DRAW_INTERVAL)?;
    app.dirty.clear();
    app.emit_presence_title();
    Ok(Pacer::painted_at(Instant::now()))
}

async fn event_loop(
    terminal: &mut Term,
    app: &mut App,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    files_rx: &mut mpsc::UnboundedReceiver<Vec<String>>,
    start_rx: &mut mpsc::UnboundedReceiver<StartReport>,
    quit: &tokio::sync::Notify,
) -> std::io::Result<()> {
    let quit = quit.notified();
    tokio::pin!(quit);
    crate::quit_is_read();
    let mut tick_period = TICK;
    let mut tick = make_tick(tick_period);
    // A launch that opens the wizard paints it as its first frame.
    app.serve_setup_request().await;
    let mut pacer = paint_fresh(terminal, app)?;
    let mut input = TerminalInput::start();
    let mut listing_rx = app
        .listing_rx
        .take()
        .expect("the event loop runs once per app");
    let mut probing = true;

    loop {
        let mut wake = Wake::Other;
        tokio::select! {
            biased;
            _ = &mut quit => app.should_quit = true,
            _ = &mut input.ready, if probing => probing = false,
            Some(report) = start_rx.recv() => {
                app.on_start_report(report);
                pacer.other();
            }
            Some(ce) = core_rx.recv(), if input.events.is_empty() => {
                app.on_core_event(ce).await;
                for _ in 1..CORE_DRAIN_MAX {
                    if !input.events.is_empty() {
                        break;
                    }
                    match core_rx.try_recv() {
                        Ok(ce) => app.on_core_event(ce).await,
                        Err(_) => break,
                    }
                }
            }
            ev = input.events.recv() => match ev {
                Some(TermEvent::Resize(_, _)) => {
                    app.dirty = Dirty::all();
                    pacer.resize(Instant::now());
                }
                Some(e) => {
                    if app.on_input(e).await? {
                        pacer.input();
                        if input.events.is_empty() {
                            wake = Wake::Input;
                        }
                    }
                }
                None => app.should_quit = true,
            },
            ended = async { app.setup.as_mut().expect("polled while the panel is open").next().await }, if app.setup.is_some() => {
                match ended {
                    Some(result) => app.on_setup_done(result),
                    None => app.dirty.mark_chrome(),
                }
                pacer.other();
            }
            Some((generation, lines, is_gate)) = listing_rx.recv() => {
                if is_gate { app.on_gate(generation, lines); } else { app.on_listing(generation, lines); }
                pacer.other();
            }
            Some(files) = files_rx.recv() => {
                pacer.other();
                app.chrome.file_index = Some(Arc::new(files));
                app.chrome.file_index_pending = false;
                app.sync_completion();
                app.dirty.mark_chrome();
            }
            _ = tick.tick(), if app.tick_armed() => app.on_tick().await,
            _ = tokio::time::sleep_until(pacer.deadline.unwrap_or_else(Instant::now).into()), if pacer.deadline.is_some() => {}
        }
        if app.should_quit {
            break;
        }
        app.serve_setup_request().await;
        let desired_tick = app.tick_period();
        if desired_tick != tick_period {
            tick_period = desired_tick;
            tick = make_tick(desired_tick);
        }
        if app.dirty.any() && !probing {
            let now = Instant::now();
            if pacer.due(now, wake) {
                draw_frame(terminal, app, now.duration_since(pacer.last_draw))?;
                pacer.painted(now);
                app.dirty.clear();
            }
        }
    }
    // Wait for keyboard enhancement probe so its reply does not spill into the cooked shell.
    if probing {
        let _ = (&mut input.ready).await;
    }
    input.stop().await;
    Ok(())
}

async fn preview_registry(core: &Core, project: &Path) -> registry::Registry {
    let (data_dir, project) = (core.data_dir.clone(), project.to_path_buf());
    spawn_blocking(move || registry::Registry::build(&data_dir, &project))
        .await
        .unwrap_or_else(|_| registry::Registry::builtin_only())
}

fn draw_frame<W: Write>(
    terminal: &mut Terminal<ShadowBackend<crate::FrameWriter<W>>>,
    app: &mut App,
    frame_interval: Duration,
) -> std::io::Result<()> {
    let t0 = Instant::now();
    crossterm::queue!(
        terminal.backend_mut(),
        crossterm::terminal::BeginSynchronizedUpdate
    )?;
    terminal.draw(|f| app.draw(f))?;
    crossterm::queue!(
        terminal.backend_mut(),
        crossterm::terminal::EndSynchronizedUpdate
    )?;
    let t_flush = Instant::now();
    terminal.backend_mut().flush()?;
    static PERF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *PERF.get_or_init(|| std::env::var_os("OPENMAX_PERF").is_some()) {
        let line = format!(
            "openmax_perf frame_interval_ms={:.3} draw_frame_ms={:.3} flush_ms={:.3} transcript_layout_ms={:.3} selection_overlay_ms={:.3}\n",
            frame_interval.as_secs_f64() * 1e3,
            t0.elapsed().as_secs_f64() * 1e3,
            t_flush.elapsed().as_secs_f64() * 1e3,
            app.chrome.perf_layout_ms,
            app.chrome.perf_selection_ms,
        );
        let _ = std::io::stderr().write_all(line.as_bytes());
    }
    Ok(())
}

impl App {
    fn new(
        core: Arc<Core>,
        project: PathBuf,
        files_tx: mpsc::UnboundedSender<Vec<String>>,
    ) -> Self {
        let (listing_tx, listing_rx) = mpsc::unbounded_channel();
        let (start_tx, start_rx) = mpsc::unbounded_channel();
        Self {
            composer: Composer::new(&core.data_dir, &project),
            core,
            project_root: canonical_root(&project),
            project,
            session_id: None,
            left_running: Vec::new(),
            mode: Mode::Chat,
            model_picker: None,
            setup: None,
            held_prompt: None,
            sessions_panel: None,
            transcript: Transcript::new(),
            focus: Focus::Composer,
            completion: None,
            history_search: None,
            scroll_search: None,
            scroll_search_last: None,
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
            pending_approval: None,
            cache_pct: None,
            spinner_i: 0,
            page_h: 10,
            files_tx,
            listing_tx,
            listing_rx: Some(listing_rx),
            start_tx,
            start_rx: Some(start_rx),
            start_seq: 0,
            starts_in_flight: 0,
            deleted_while_starting: Vec::new(),
            parked_releases: Vec::new(),
            should_quit: false,
            dirty: Dirty::all(),
            tail: TailState::default(),
            aux: TurnAux::default(),
            chrome: ChromeCache::default(),
            chat_draw_area: Rect::default(),
            composer_draw_area: Rect::default(),
            last_click: None,
            last_tail_len: 0,
            last_content_w: 0,
            term_focus: None,
            term_out: if cfg!(test) {
                Box::new(std::io::sink())
            } else {
                Box::new(std::io::stdout())
            },
            approval_grant_fully_shown: true,
            approval_keys: approval_keys::ApprovalKeys::default(),
        }
    }

    async fn startup(&mut self, args: &Args) {
        self.chrome.connection_started = true;
        self.refresh_connection();
        // Nothing can answer until a provider is connected, so a launch with
        // none opens the wizard itself; Esc leaves the hint that names /login.
        if args.prompt.is_none() && self.empty_connection_hint() == HINT_LOGIN {
            self.chrome.setup_request = Some((crate::setup::Action::Login, None));
            self.chrome.setup_unasked = true;
            self.chrome.setup_why = Some(WHY_FIRST);
        }
        if let Some(notice) = crate::update::on_session_start(&self.core.data_dir) {
            self.note(&notice);
        }
        if args.continue_session {
            let project = self.project.display().to_string();
            let found = sessions::list(&self.core, &project).map(|here| {
                here.into_iter()
                    .find(|m| args.session.as_ref().is_none_or(|id| *id == m.id))
            });
            match found {
                Ok(Some(meta)) => {
                    self.session_id = Some(meta.id.clone());
                    self.replay(&meta.id);
                }
                Ok(None) => self.note(&format!(
                    "no {} here; starting fresh",
                    args.session
                        .as_ref()
                        .map_or("previous session".into(), |id| format!("session {id}"))
                )),
                Err(e) => self.error(&sessions::refusal_with_repair(&self.core, e)),
            }
        }
    }

    fn session_token_lines(&self) -> Vec<Line<'static>> {
        let Some(id) = self.session_id.as_deref() else {
            return usage::Totals::default()
                .rows()
                .iter()
                .map(|(k, v)| kv(k, v))
                .collect();
        };
        let totals = usage::Totals::from_records(&sessions::load_usage(&self.core, id));
        let mut lines: Vec<Line<'static>> = totals.rows().iter().map(|(k, v)| kv(k, v)).collect();
        let received = self
            .chrome
            .usage_received
            .as_ref()
            .filter(|(seen, _)| seen == id)
            .map_or(0, |(_, n)| *n);
        if let Some(note) = usage::shortfall(totals.requests, received) {
            lines.push(Line::from(Span::styled(format!("  {note}"), DIM)));
        }
        lines
    }

    fn push_tool_result(
        &mut self,
        compact: Vec<Line<'static>>,
        output: String,
        ok: bool,
        diff: Option<DiffText>,
        diff_kept: bool,
    ) {
        match diff.filter(|_| ok) {
            Some(DiffText {
                path,
                diff,
                added,
                removed,
            }) => {
                let change = FileChange {
                    path,
                    added,
                    removed,
                    diff_kept,
                    upper_bound: counts_are_an_upper_bound(&output),
                };
                let body = if diff_kept { diff } else { output };
                self.aux.last_tool_output = Some(body.clone());
                self.transcript.push_file_change(compact, body, change);
            }
            None => {
                self.transcript.push_tool(compact, output.clone(), ok);
                self.aux.last_tool_output = Some(output);
            }
        }
    }

    fn replay(&mut self, session_id: &str) {
        let has_manifest = sessions::load_manifest(&self.core, session_id).is_some();
        self.aux.resumed_awaiting_hydration = has_manifest;
        let exists = |path: String| Path::new(&path).exists();
        self.aux.compacted_before_replay =
            exists(sessions::archive_display(&self.core, session_id))
                || exists(sessions::compaction_display(&self.core, session_id));
        if let Err(e) = sessions::attach(&self.core, session_id) {
            self.error(&e);
            return;
        }
        let messages = match sessions::load_messages(&self.core, session_id) {
            Ok(Some(messages)) => messages,
            Ok(None) => return,
            Err(e) => {
                self.error(&e);
                return;
            }
        };
        self.aux.resumed_awaiting_hydration = has_manifest || !messages.is_empty();
        sessions::record_resume_point(&self.core, session_id, messages.len() as u64);
        let boundaries: std::collections::HashSet<u64> = sessions::meta(&self.core, session_id)
            .map(|meta| meta.resume_points.into_iter().collect())
            .unwrap_or_default();
        for (i, m) in messages.iter().enumerate() {
            if boundaries.contains(&(i as u64)) {
                self.transcript
                    .push(vec![Line::from(Span::styled("• resumed", DIM))]);
            }
            match m.role.as_str() {
                "user" => {
                    if let Some(text) = &m.content {
                        if m.harness_note {
                            self.note(note_body(text));
                        } else {
                            self.insert_user_block(text);
                        }
                    }
                }
                "assistant" => {
                    if let Some(text) = m.content.as_ref().filter(|t| !t.trim().is_empty()) {
                        self.aux.last_assistant_response = Some(text.clone());
                        self.transcript.push_assistant(markdown::render(text));
                    }
                    if let Some(calls) = &m.tool_calls {
                        let results = messages[i + 1..]
                            .iter()
                            .take_while(|tm| tm.role == "tool")
                            .take(calls.len());
                        for (call, tool_msg) in calls.iter().zip(results) {
                            let args: serde_json::Value =
                                serde_json::from_str(&call.function.arguments)
                                    .unwrap_or(serde_json::Value::Null);
                            let summary = registry::summarize_call(&call.function.name, &args);
                            let content = tool_msg.content.as_deref().unwrap_or("");
                            let ok = !content.starts_with("Error:")
                                && content != agent::APPROVAL_TIMEOUT_MESSAGE;
                            let mutating =
                                matches!(call.function.name.as_str(), "write_file" | "edit_file");
                            let path = changed_path(content)
                                .unwrap_or_else(|| args["path"].as_str().unwrap_or(""));
                            let badge = (mutating && !path.is_empty())
                                .then(|| parse_change_counts(content))
                                .flatten()
                                .map(|(added, removed)| DiffText {
                                    path: path.to_string(),
                                    diff: String::new(),
                                    added,
                                    removed,
                                });
                            let compact = tool_card::tool_block(
                                &call.function.name,
                                &summary,
                                ok,
                                &truncate_replay_output(content),
                                badge.as_ref(),
                            );
                            self.push_tool_result(compact, content.to_string(), ok, badge, false);
                        }
                    }
                }
                _ => {}
            }
        }
        self.note("continuing previous session");
    }

    fn context_provenance(&self, is_frozen: bool) -> context::Provenance {
        if is_frozen {
            context::Provenance::Frozen
        } else if self.aux.resumed_awaiting_hydration {
            context::Provenance::ResumedPending
        } else {
            context::Provenance::NewPreview
        }
    }

    fn reset_for_new_session(&mut self) -> bool {
        // A start in flight may hold the store's lock in attach; its report releases the session instead.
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
        self.tail = TailState::default();
        self.aux = TurnAux::default();
        (self.turn_started, self.first_token, self.stream_chars) = (None, None, 0);
        (
            self.pending_approval,
            self.model_picker,
            self.cache_pct,
            self.completion,
        ) = (None, None, None, None);
        (
            self.history_search,
            self.scroll_search,
            self.scroll_search_last,
        ) = (None, None, None);
        self.focus = Focus::Composer;
        self.return_queue_to_composer();
        (self.chat_draw_area, self.composer_draw_area) = (Rect::default(), Rect::default());
        (self.last_tail_len, self.last_content_w) = (0, 0);
        self.transcript.follow();
        self.dirty.mark_chat();
        if let Some(id) = left {
            if starting || self.core.is_running(&id) {
                self.left_running.push(id);
            } else {
                self.discard_if_empty(&id);
            }
        }
        true
    }

    fn discard_if_empty(&mut self, id: &str) {
        if let Err(e) = sessions::discard_if_empty(&self.core, id) {
            let e = sessions::refusal_with_repair(&self.core, e);
            self.error(&format!("the empty session {id} stays indexed: {e}"));
        }
    }

    fn discard_created_sessions_on_exit(&mut self) -> Vec<String> {
        let mut ids = std::mem::take(&mut self.left_running);
        ids.extend(self.session_id.clone().filter(|_| self.aux.created_session));
        ids.into_iter()
            .filter_map(|id| {
                let e = sessions::discard_if_empty(&self.core, &id).err()?;
                Some(format!(
                    "the empty session {id} stays indexed: {}",
                    sessions::refusal_with_repair(&self.core, e)
                ))
            })
            .collect()
    }

    async fn on_input(&mut self, event: TermEvent) -> std::io::Result<bool> {
        let focus = matches!(event, TermEvent::FocusGained | TermEvent::FocusLost);
        self.on_term_event(event).await?;
        Ok(!focus && self.dirty.any())
    }

    async fn on_term_event(&mut self, event: TermEvent) -> std::io::Result<()> {
        match event {
            TermEvent::Key(key) if key.kind != KeyEventKind::Release => {
                self.on_key(key).await?;
                if !self.dirty.any() {
                    self.dirty = Dirty::all();
                }
            }
            TermEvent::Paste(text) if self.mode == Mode::Setup => {
                if let Some(panel) = &mut self.setup {
                    panel.paste(&text);
                }
                self.dirty.mark_chrome();
            }
            TermEvent::Paste(text) if self.mode == Mode::ModelPicker => {
                self.chrome.quit_armed = false;
                if let Some(picker) = &mut self.model_picker {
                    let clean = single_line_paste(&text);
                    if let Some(last) = clean.chars().last() {
                        picker.query.push_str(&clean[..clean.len() - last.len_utf8()]);
                        picker.push(last);
                    }
                }
                self.dirty.mark_chrome();
            }
            TermEvent::Paste(text) if self.mode == Mode::Sessions => {
                self.chrome.quit_armed = false;
                if let Some(panel) = &mut self.sessions_panel {
                    panel.confirm_delete = None;
                    let clean = single_line_paste(&text);
                    if let Some(last) = clean.chars().last() {
                        panel.query.push_str(&clean[..clean.len() - last.len_utf8()]);
                        panel.push(last);
                    }
                }
                self.dirty.mark_chrome();
            }
            TermEvent::Paste(text) if self.history_search.is_some() => {
                self.chrome.quit_armed = false;
                if let Some((query, ..)) = &mut self.history_search {
                    query.push_str(&single_line_paste(&text));
                }
                self.refilter_history_search();
                self.dirty = Dirty::all();
            }
            TermEvent::Paste(text) if self.scroll_search.is_some() => {
                self.chrome.quit_armed = false;
                if let Some((query, ..)) = &mut self.scroll_search {
                    query.push_str(&single_line_paste(&text));
                }
                self.refilter_scroll_search(false);
                self.dirty = Dirty::all();
            }
            TermEvent::Paste(text) => {
                self.chrome.quit_armed = false;
                self.composer.insert_paste(&text);
                self.sync_completion();
                self.dirty.mark_chrome();
            }
            TermEvent::Mouse(m) if self.mode == Mode::Chat => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    let lone = self
                        .last_click
                        .is_none_or(|(_, _, at, _)| at.elapsed() > MULTI_CLICK_WINDOW);
                    let clicks = self.count_click(m.column, m.row);
                    if let Some(choice) = self.aux.approval_hits.iter().position(|hit| {
                        hit.is_some_and(|rect| rect_contains(rect, m.column, m.row))
                    }) {
                        if lone && self.approval_keys.settled(Instant::now()) {
                            if let Some(answer) =
                                approval_keys::click_answer(self.approval_keys.step(), choice)
                            {
                                self.answer_approval(answer);
                            }
                        }
                    } else if let Some((cell, row)) = self.composer_position(m.column, m.row) {
                        let area = self.composer_draw_area;
                        self.focus = Focus::Composer;
                        self.transcript.clear_text_selection();
                        self.transcript.clear_selection();
                        match clicks {
                            2 => {
                                self.composer
                                    .select_word_at(area.width, area.height, cell, row);
                            }
                            3 => {
                                self.composer
                                    .select_line_at(area.width, area.height, cell, row);
                            }
                            _ => self.composer.click_at(area.width, area.height, cell, row),
                        }
                        self.dirty.mark_chrome();
                        self.dirty.mark_selection();
                    } else if let Some((line, x)) = self.transcript_position(m.column, m.row) {
                        self.focus = Focus::Scrollback;
                        self.composer.clear_selection();
                        match clicks {
                            2 => {
                                self.transcript.select_word_at(line, x);
                            }
                            3 => {
                                self.transcript.select_line_at(line, x);
                            }
                            _ => {
                                self.transcript.begin_text_selection_at(line, x);
                            }
                        }
                        self.dirty.mark_selection();
                    } else {
                        self.transcript.clear_text_selection();
                        self.dirty.mark_selection();
                    }
                }
                MouseEventKind::Drag(MouseButton::Left) => {
                    if self.composer.is_dragging() {
                        let area = self.composer_draw_area;
                        let (cell, row) = self.composer_drag_target(m.column, m.row);
                        self.composer.drag_to(area.width, area.height, cell, row);
                        self.dirty.mark_chrome();
                    } else if let Some((line, x)) = self.transcript_position(m.column, m.row) {
                        self.transcript.update_text_selection_at(line, x);
                        self.dirty.mark_selection();
                    }
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if self.composer.is_dragging() {
                        self.composer.finish_selection();
                        self.dirty.mark_chrome();
                    } else {
                        match self.transcript_position(m.column, m.row) {
                            Some((line, x)) => self.transcript.end_text_selection_at(line, x),
                            None => self.transcript.finish_text_selection(),
                        }
                        self.dirty.mark_selection();
                    }
                }
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                    let up = m.kind == MouseEventKind::ScrollUp;
                    let on_card = self.pending_approval.is_some() && rect_contains(self.aux.approval_area, m.column, m.row);
                    if on_card && self.aux.approval_call.scroll(if up { -(WHEEL_LINES as isize) } else { WHEEL_LINES as isize }) {
                        self.dirty.mark_chrome();
                    } else if self.composer_position(m.column, m.row).is_some() {
                        let area = self.composer_draw_area;
                        self.composer
                            .scroll_by(area.width, area.height, if up { -1 } else { 1 });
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
        self.term_focus = Some(gained);
    }

    async fn on_key(&mut self, key: KeyEvent) -> std::io::Result<()> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.mode == Mode::Sessions
            && self
                .sessions_panel
                .as_ref()
                .is_some_and(|p| p.confirm_delete.is_some())
        {
            if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
                self.on_sessions_key(key);
                return Ok(());
            }
            if let Some(panel) = &mut self.sessions_panel {
                panel.confirm_delete = None;
            }
        }
        // Non-short-circuiting `|` clears both selections on Esc.
        if key.code == KeyCode::Esc
            && (self.composer.clear_selection() | self.transcript.clear_text_selection())
        {
            self.dirty.mark_chrome();
            self.dirty.mark_selection();
            return Ok(());
        }
        if ctrl && matches!(key.code, KeyCode::Char('c' | 'C')) {
            // Esc steps back through the wizard; this leaves it.
            if self.mode == Mode::Setup {
                if let Some(panel) = &mut self.setup {
                    panel.cancel();
                }
                self.settle_setup().await;
                self.dirty.mark_chrome();
                return Ok(());
            }
            if self.copy_selection() {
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
            (true, KeyCode::Char('o')) => {
                if self.mode == Mode::Chat
                    && self.pending_approval.is_none()
                    && self.composer.expand_paste_at_cursor()
                {
                    self.sync_completion();
                    self.dirty.mark_chrome();
                } else if self.transcript.expand_last_tool() {
                    self.focus = Focus::Scrollback;
                } else if let Some(output) = self
                    .transcript
                    .last_tool_output()
                    .map(str::to_string)
                    .or_else(|| self.aux.last_tool_output.clone())
                {
                    let lines = output
                        .lines()
                        .map(|l| Line::from(Span::styled(format!("  {l}"), DIM)))
                        .collect();
                    self.transcript.push(lines);
                }
            }
            (true, KeyCode::Char('t')) => {
                self.show_thinking = !self.show_thinking;
                self.dirty.mark_tail();
                if !self.running {
                    self.note(if self.show_thinking {
                        "thinking shown while the model streams (ctrl+t to hide)"
                    } else {
                        "thinking hidden (ctrl+t to show)"
                    });
                }
            }
            (true, KeyCode::Char(c @ ('r' | 'f'))) if self.mode == Mode::Chat => {
                if self.pending_approval.is_none() && self.completion.is_none() {
                    if c == 'r' {
                        self.scroll_search = None;
                        self.open_history_search();
                    } else {
                        self.history_search = None;
                        self.open_scroll_search();
                    }
                }
            }
            _ if self.mode == Mode::ModelPicker => self.on_model_picker_key(key),
            _ if self.mode == Mode::Setup => self.on_setup_key(key).await,
            _ if self.mode == Mode::Sessions => self.on_sessions_key(key),
            _ if self.history_search.is_some() => self.on_history_search_key(key),
            _ if self.scroll_search.is_some() => self.on_scroll_search_key(key),
            // A call longer than its card scrolls in it.
            (_, KeyCode::PageUp | KeyCode::PageDown) if self.pending_approval.is_some() && self.aux.approval_call.scroll(if key.code == KeyCode::PageUp { -self.aux.approval_call.page() } else { self.aux.approval_call.page() }) => {
                self.dirty.mark_chrome();
            }
            (_, KeyCode::PageUp) => self.transcript.scroll_up(self.page_h.max(1) as usize),
            (_, KeyCode::PageDown) => self.transcript.scroll_down(self.page_h.max(1) as usize),
            _ => return self.on_chat_key(key).await,
        }
        Ok(())
    }

    async fn on_chat_key(&mut self, key: KeyEvent) -> std::io::Result<()> {
        let letter = approval_keys::is_letter(&key);
        let deliberate =
            letter && self.approval_keys.letter(Instant::now()) && key.kind != KeyEventKind::Repeat;
        if self.pending_approval.is_some() {
            match approval_keys::key_answer(self.approval_keys.step(), &key)
                .filter(|_| deliberate || !letter)
            {
                Some(answer) => self.answer_approval(answer),
                None if letter || approval_keys::edits_draft(&key) => {
                    // Letters typed in a run while the card asks to widen the project are a sentence, not a yes to it: the card goes back a step.
                    if letter && !deliberate && self.approval_keys.step() == approval_keys::Step::ConfirmAuto {
                        self.approval_keys.show(approval_keys::Step::Choose);
                    }
                    self.composer.handle_key(key);
                    self.sync_completion();
                    self.dirty.mark_chrome();
                }
                None => {}
            }
            return Ok(());
        }
        if self.focus == Focus::Scrollback
            && matches!(key.code, KeyCode::Char('y' | 'Y'))
            && self.copy_text_selection()
        {
            return Ok(());
        }
        if let Some(popup) = &mut self.completion {
            if is_shift_tab(&key) || key.code == KeyCode::Up {
                popup.prev();
                return Ok(());
            }
            match key.code {
                KeyCode::Down => {
                    popup.next();
                    return Ok(());
                }
                KeyCode::Tab | KeyCode::Enter
                    if key.code == KeyCode::Tab
                        || !key
                            .modifiers
                            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
                {
                    let has_item = popup.selected_item().is_some();
                    if key.code == KeyCode::Enter && self.completion_is_typed_exactly() {
                        self.completion = None;
                    } else if has_item {
                        if let Some(command) = self.accept_completion() {
                            self.handle_submit(command).await?;
                        }
                        return Ok(());
                    } else {
                        self.completion = None;
                    }
                }
                KeyCode::Esc => {
                    self.completion = None;
                    return Ok(());
                }
                _ => {}
            }
        }
        if is_shift_tab(&key) {
            self.refresh_project_root();
            let current = self.settings().reasoning_effort;
            let levels = self.effort_levels();
            let from = current.map_or("medium", config::ReasoningEffort::as_str);
            let next = levels[levels
                .iter()
                .position(|l| *l == from)
                .map_or(0, |i| (i + 1) % levels.len())];
            let effort = config::ReasoningEffort::parse(next).unwrap_or_default();
            match self.core.set_reasoning_effort(effort, false) {
                Ok(_) => self.note(&format!("reasoning effort {next} for this session")),
                Err(error) => self.error(&error),
            }
            self.refresh_connection();
            return Ok(());
        }
        if key.code == KeyCode::Tab && self.completion.is_none() {
            self.focus = if self.focus == Focus::Composer {
                Focus::Scrollback
            } else {
                Focus::Composer
            };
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
        if key.code == KeyCode::Esc {
            if self.transcript.offset() > 0 {
                self.transcript.follow();
                self.focus = Focus::Composer;
            } else if self.running {
                self.cancel_turn();
            }
            return Ok(());
        }
        if key.code == KeyCode::Up
            && self.composer.is_empty()
            && self.queued.len() > self.committed_steers()
        {
            if let Some(text) = self.queued.pop() {
                self.composer.load(&text);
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
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match (key.code, shift) {
            (KeyCode::Char('['), _) | (KeyCode::Up, true) => self.transcript.select_prev_user(),
            (KeyCode::Char(']'), _) | (KeyCode::Down, true) => self.transcript.select_next_user(),
            (KeyCode::Up | KeyCode::Char('k'), false) => self.transcript.select_prev(),
            (KeyCode::Down | KeyCode::Char('j'), false) => self.transcript.select_next(),
            (KeyCode::Char('g'), _) => self.transcript.select_first(),
            (KeyCode::Char('G'), _) => self.transcript.select_last_follow(),
            (KeyCode::Enter | KeyCode::Right | KeyCode::Char('l'), _) => {
                self.transcript.toggle_fold_selected();
            }
            (KeyCode::Char('o'), _) => {
                self.transcript.expand_last_tool();
            }
            (KeyCode::Char('p'), _) => {
                if let Some(text) = self.block_in_view_text() {
                    self.composer.append_block(&text);
                    self.focus = Focus::Composer;
                    self.transcript.select_last_follow();
                    self.dirty.mark_chat();
                    self.dirty.mark_chrome();
                }
            }
            (KeyCode::Char('y'), _) => {
                if let Some(text) = self.block_in_view_text() {
                    self.note_copy(&text, "block");
                }
            }
            (KeyCode::Char('n'), _) => self.step_last_scroll_search(1),
            (KeyCode::Char('N'), _) => self.step_last_scroll_search(-1),
            (KeyCode::Esc | KeyCode::Char(' '), _) => {
                self.focus = Focus::Composer;
                self.transcript.clear_selection();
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

    fn count_click(&mut self, column: u16, row: u16) -> u8 {
        let count = match self.last_click {
            Some((cx, cy, at, n))
                if cy == row && cx.abs_diff(column) <= 1 && at.elapsed() <= MULTI_CLICK_WINDOW =>
            {
                (n % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some((column, row, Instant::now(), count));
        count
    }

    fn composer_position(&self, column: u16, row: u16) -> Option<(u16, u16)> {
        rect_contains(self.composer_draw_area, column, row).then(|| {
            (
                column - self.composer_draw_area.x,
                row - self.composer_draw_area.y,
            )
        })
    }

    fn composer_drag_target(&self, column: u16, row: u16) -> (u16, u16) {
        let area = self.composer_draw_area;
        (
            column
                .saturating_sub(area.x)
                .min(area.width.saturating_sub(1)),
            row.saturating_sub(area.y)
                .min(area.height.saturating_sub(1)),
        )
    }

    fn transcript_position(&mut self, column: u16, row: u16) -> Option<(usize, usize)> {
        if !rect_contains(self.chat_draw_area, column, row) {
            return None;
        }
        let painted = self
            .aux
            .chat_line_map
            .get(row.saturating_sub(self.chat_draw_area.y) as usize)
            .copied()
            .flatten()?;
        let line = self.transcript.line_of(painted)?;
        Some((line, column.saturating_sub(self.chat_draw_area.x) as usize))
    }

    fn copy_selection(&mut self) -> bool {
        if let Some(text) = self.composer.selected_text() {
            self.composer.clear_selection();
            self.dirty.mark_chrome();
            self.note_copy(&text, "selection");
            return true;
        }
        self.copy_text_selection()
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
            Err(reason) => {
                self.note(&format!("permissions unchanged: {reason}"));
                false
            }
        }
    }

    fn effort_levels(&self) -> &'static [&'static str] {
        let settings = self.settings().clone();
        let provider = settings
            .provider
            .and_then(|name| providers::load_providers(&self.core.data_dir).remove(&name));
        let (base, wire) = provider.map_or((settings.base_url, Default::default()), |p| {
            (p.base_url, p.wire_api)
        });
        providers::effort_levels(&base, wire, settings.model.trim())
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
        use approval_keys::{Answer, Step};
        let Some((id, ..)) = self.pending_approval.clone() else {
            return;
        };
        if answer.affirmative() && !self.approval_grant_fully_shown {
            self.note("enlarge the terminal to read the full credential grant before approving");
            return;
        }
        if answer.affirmative() && !self.aux.approval_call.read {
            self.note("the card has not shown all of what this call runs: page down to its end, then approve");
            return;
        }
        match answer {
            Answer::AllowOnce => self.core.respond_approval(&id, true),
            Answer::Deny => self.core.respond_approval(&id, false),
            Answer::AskAuto => self.approval_keys.show(Step::ConfirmAuto),
            Answer::Back => self.approval_keys.show(Step::Choose),
            Answer::ConfirmAuto => {
                if self.select_approval_mode(config::ApprovalMode::Auto) {
                    self.core.respond_approval(&id, true);
                }
            }
        }
        self.dirty.mark_chrome();
    }

    fn on_model_picker_key(&mut self, key: KeyEvent) {
        self.dirty.mark_chrome();
        if key.code == KeyCode::Esc {
            self.mode = Mode::Chat;
            self.model_picker = None;
            return;
        }
        let Some(picker) = &mut self.model_picker else {
            return;
        };
        match key.code {
            _ if is_shift_tab(&key) => picker.prev(),
            KeyCode::Up => picker.prev(),
            KeyCode::Down | KeyCode::Tab => picker.next(),
            KeyCode::Backspace => picker.backspace(),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => picker.push(c),
            KeyCode::Enter => {
                if let Some(choice) = picker.selected_choice().cloned() {
                    self.mode = Mode::Chat;
                    self.model_picker = None;
                    self.persist_model_selection(choice.provider, choice.id);
                }
            }
            _ => {}
        }
    }

    /// Opens the wizard a command or the launch asked for, where a human is there to answer it.
    async fn serve_setup_request(&mut self) {
        let Some((action, target)) = self.chrome.setup_request.take() else { return };
        let flag = if action == crate::setup::Action::Login { "--login" } else { "--logout" };
        let unasked = std::mem::take(&mut self.chrome.setup_unasked);
        let why = self.chrome.setup_why.take();
        match crate::require_human("changing provider authentication", &format!("openmax {flag}")) {
            Ok(()) => {
                self.open_setup(action, target);
                if let Some(panel) = &mut self.setup {
                    panel.intro = why;
                }
                self.settle_setup().await;
            }
            Err(_) if unasked => {}
            Err(error) => self.error(&error),
        }
    }

    /// Opens the provider wizard's panel over the conversation.
    fn open_setup(&mut self, action: crate::setup::Action, target: Option<String>) {
        self.setup = Some(setup_panel::SetupPanel::start(self.core.data_dir.clone(), action, target));
        self.transcript.clear_text_selection();
        self.completion = None;
        self.mode = Mode::Setup;
        self.dirty.mark_chrome();
    }

    /// Most steps follow their answer at once, and the first follows the
    /// open: the frame waits that moment for the question, so no state
    /// between two is painted and the frame pacer has nothing to hold back.
    async fn settle_setup(&mut self) {
        let Some(panel) = &mut self.setup else { return };
        let settle = tokio::time::sleep(SETUP_SETTLE);
        tokio::pin!(settle);
        while !panel.asking() {
            tokio::select! {
                biased;
                ended = panel.next() => if let Some(result) = ended {
                    return self.on_setup_done(result);
                },
                _ = &mut settle => break,
            }
        }
    }

    async fn on_setup_key(&mut self, key: KeyEvent) {
        self.dirty.mark_chrome();
        let Some(panel) = &mut self.setup else {
            self.mode = Mode::Chat;
            return;
        };
        match panel.key(key) {
            setup_panel::Key::Stay => {}
            setup_panel::Key::Sent => self.settle_setup().await,
            setup_panel::Key::Copy(link) => {
                let copied = clipboard::copy_text(&mut self.term_out, &link);
                panel.notice = Some(if copied { "copied the link" } else { "copy failed (the terminal may block OSC 52)" });
            }
            // The wizard ends cancelled at once unless a save had begun, which
            // it finishes: either way the panel closes on how it ended.
            setup_panel::Key::Close => {
                panel.cancel();
                self.settle_setup().await;
            }
        }
    }

    /// The wizard ended by itself: its outcomes go to the transcript, and a model it chose becomes the selection.
    fn on_setup_done(&mut self, result: Result<Option<crate::setup::Selection>, String>) {
        let Some(panel) = self.setup.take() else { return };
        self.mode = Mode::Chat;
        for line in &panel.kept {
            self.note(line);
        }
        self.refresh_connection();
        let first = !crate::setup::has_selection(&self.settings());
        match result {
            // The model chosen in the wizard is the one to use.
            Ok(Some((provider, model))) => {
                self.persist_model_selection(Some(provider), model);
                if first && self.held_prompt.is_none() {
                    self.note("Ready: describe a task below. /model switches models, /help lists commands.");
                }
            }
            // A sign-in connects an account's models and chooses none of them.
            Ok(None) if panel.action == crate::setup::Action::Login => {
                if !self.show_model_picker(None) {
                    self.note(NO_MODELS);
                }
            }
            Ok(None) => self.after_disconnect(),
            Err(error) if error == "Cancelled" => {}
            Err(error) if error == crate::setup::NOTHING_CONFIGURED => self.note("Nothing to disconnect. Use /login to connect a provider."),
            Err(error) => self.error(&error),
        }
        // The prompt that opened the wizard goes out now that a model can take it, or back to be sent later.
        if let Some(prompt) = self.held_prompt.take() {
            if self.mode == Mode::Chat && self.empty_connection_hint() == "READY" {
                self.submit_prompt(prompt);
            } else if self.composer.text().is_empty() {
                self.composer.load(&prompt);
            }
        }
        self.dirty = Dirty::all();
    }

    /// Leaves no selection pointing at a connection that is gone, or at an
    /// account that is signed out: the next prompt, and `/model`, then lead
    /// to one that is there.
    fn after_disconnect(&mut self) {
        use providers::ResolveError::{Authentication, UnknownProvider};
        self.refresh_connection();
        let settings = self.settings().clone();
        let gone = match providers::resolve_endpoint(&settings, &self.core.data_dir) {
            Err(UnknownProvider(_)) => true,
            // A sign-out keeps the account's entry and its models; only its sign-in is gone.
            Err(Authentication(_)) => self.chrome.chatgpt_account.is_some(),
            _ => false,
        };
        if gone {
            let next = config::Settings { provider: None, model: String::new(), ..settings };
            match self.core.save_settings(&next) {
                Ok(()) => *self.settings() = next,
                Err(error) => self.error(&format!("could not clear the model selection: {error}")),
            }
            self.refresh_connection();
        }
        self.note(if gone { "Provider disconnected, and no model is selected. Use /model or /login." } else { "Provider disconnected." });
    }

    /// The model picker, or the provider wizard where no model is configured to pick from.
    fn open_model_picker(&mut self) {
        if self.show_model_picker(None) {
        } else if self.running {
            self.note(NO_MODELS);
        } else {
            self.chrome.setup_request = Some((crate::setup::Action::Login, None));
            self.chrome.setup_why = Some("No model is connected yet. Choose how to connect.");
        }
    }

    /// Opens the model picker; false where no model is configured to pick from.
    fn show_model_picker(&mut self, at: Option<crate::setup::Selection>) -> bool {
        let settings = self.settings().clone();
        let mut picker = model_picker::ModelPickerState::load(
            &self.core.data_dir,
            settings.provider.as_deref(),
            &settings.model,
            !settings.base_url.trim().is_empty(),
        );
        if picker.items.is_empty() {
            return false;
        }
        if let Some((provider, model)) = at {
            let wanted = |i: &usize| picker.items[*i].provider.as_deref() == Some(provider.as_str()) && picker.items[*i].id == model;
            picker.selected = picker.filtered.iter().position(wanted).unwrap_or(0);
        }
        self.model_picker = Some(picker);
        self.transcript.clear_text_selection();
        self.completion = None;
        self.mode = Mode::ModelPicker;
        self.dirty.mark_chrome();
        true
    }

    fn refresh_connection(&mut self) {
        let settings = self.settings().clone();
        let catalog = providers::load_providers(&self.core.data_dir);
        self.chrome.chatgpt_account = settings
            .provider
            .as_ref()
            .and_then(|p| catalog.get(p))
            .and_then(|p| p.chatgpt_account.as_deref().map(one_line));
        self.dirty.mark_chrome();
    }

    fn empty_connection_hint(&self) -> String {
        use providers::{self, ResolveError};
        let dir = &self.core.data_dir;
        let mut settings = self.settings().clone();
        match providers::resolve_endpoint(&settings, dir) {
            Ok(_) => "READY".into(),
            Err(
                error @ (ResolveError::MissingEndpoint
                | ResolveError::MissingModel
                | ResolveError::Unconfigured { .. }),
            ) => {
                for (name, provider) in providers::load_providers(dir) {
                    settings.provider = Some(name);
                    for model in provider.models {
                        settings.model = model.id;
                        if providers::resolve_endpoint(&settings, dir).is_ok() {
                            return "no model connected: type /model to choose one".into();
                        }
                    }
                }
                match error {
                    ResolveError::MissingEndpoint
                    | ResolveError::Unconfigured { endpoint: true, .. } => HINT_LOGIN.into(),
                    _ => error.to_string(),
                }
            }
            Err(error) => error.to_string(),
        }
    }

    fn persist_model_selection(&mut self, provider: Option<String>, model: String) {
        let next = model_selection(&self.settings(), provider.clone(), model.clone());
        let sized = config::Settings {
            reasoning_effort: None,
            ..next.clone()
        };
        let window = providers::resolve_endpoint(&sized, &self.core.data_dir);
        if let (Some(name), Err(providers::ResolveError::MissingContextTokens)) =
            (&provider, window)
        {
            let fix = format!("/login {name} saves one for a model the server lists, or set its context_tokens in providers.json");
            return self.error(&format!("{name} has no context window saved for {model}, so the selection is unchanged: {fix}"));
        }
        match self.core.save_settings(&next) {
            Ok(()) => {
                *self.settings() = next;
                self.refresh_connection();
                let source = provider
                    .map(|name| format!(" from {name}"))
                    .unwrap_or_default();
                self.note(&format!("model set to {model}{source}"));
                let settings = self.settings().clone();
                if let Err(providers::ResolveError::ReasoningEffort(error)) =
                    providers::resolve(&settings, &self.core.data_dir)
                {
                    self.error(&error);
                }
            }
            Err(error) => self.error(&format!("could not save model selection: {error}")),
        }
    }

    fn open_history_search(&mut self) {
        let entries = self.composer.history_entries();
        if entries.is_empty() {
            return self.note("no prompt history yet");
        }
        self.history_search = Some((String::new(), entries.len() - 1, entries));
        self.completion = None;
    }

    fn on_history_search_key(&mut self, key: KeyEvent) {
        let Some((query, selected, matches)) = &mut self.history_search else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.history_search = None,
            KeyCode::Enter => {
                if let Some(text) = matches.get(*selected).cloned() {
                    self.composer.load(&text);
                }
                self.history_search = None;
                self.focus = Focus::Composer;
            }
            KeyCode::Up => *selected = selected.saturating_sub(1),
            KeyCode::Down if *selected + 1 < matches.len() => *selected += 1,
            _ if edit_query(query, &key) => self.refilter_history_search(),
            _ => {}
        }
    }

    fn refilter_history_search(&mut self) {
        let entries = self.composer.history_entries();
        let Some((query, selected, matches)) = &mut self.history_search else {
            return;
        };
        let q = query.to_ascii_lowercase();
        *matches = entries
            .into_iter()
            .filter(|e| q.is_empty() || e.to_ascii_lowercase().contains(&q))
            .collect();
        *selected = (*selected).min(matches.len().saturating_sub(1));
    }

    fn open_scroll_search(&mut self) {
        let n = self.transcript.block_count();
        if n == 0 {
            return self.note("no conversation yet");
        }
        self.chrome.find_previews.clear();
        self.scroll_search = Some((String::new(), n - 1, (0..n).collect()));
        self.completion = None;
        self.focus_scroll_match();
    }

    fn on_scroll_search_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.close_scroll_search(),
            KeyCode::Enter => {
                let has_match = self
                    .scroll_search
                    .as_ref()
                    .is_some_and(|(_, _, m)| !m.is_empty());
                if has_match {
                    self.focus_scroll_match();
                }
                self.close_scroll_search();
                self.focus = if has_match {
                    Focus::Scrollback
                } else {
                    Focus::Composer
                };
            }
            KeyCode::Tab => {
                self.close_scroll_search();
                self.focus = Focus::Composer;
            }
            KeyCode::Up => self.step_scroll_match(-1),
            KeyCode::Down => self.step_scroll_match(1),
            _ if self
                .scroll_search
                .as_mut()
                .is_some_and(|(q, ..)| edit_query(q, &key)) =>
            {
                self.refilter_scroll_search(false)
            }
            _ => {}
        }
    }

    fn close_scroll_search(&mut self) {
        if let Some((query, ..)) = self.scroll_search.take().filter(|(q, ..)| !q.is_empty()) {
            self.scroll_search_last = Some(query);
        }
    }

    fn refilter_scroll_search(&mut self, live: bool) {
        let Some((query, selected, matches)) = &mut self.scroll_search else {
            return;
        };
        self.chrome.find_previews.clear();
        let kept = matches.get(*selected).copied().filter(|_| live);
        *matches = self.transcript.find_matches(query);
        *selected = kept
            .and_then(|block| matches.iter().position(|&m| m == block))
            .unwrap_or(matches.len().saturating_sub(1));
        self.focus_scroll_match();
    }

    fn focus_scroll_match(&mut self) {
        let Some((_, sel, matches)) = &self.scroll_search else {
            return;
        };
        if let Some(&bi) = matches.get(*sel) {
            self.transcript.select_find_match(bi);
            self.focus = Focus::Scrollback;
        } else {
            self.transcript.clear_selection();
        }
    }

    fn step_scroll_match(&mut self, delta: i32) {
        if let Some((_, sel, matches)) = &mut self.scroll_search {
            if matches.is_empty() {
                return;
            }
            *sel = (*sel as i32 + delta).rem_euclid(matches.len() as i32) as usize;
        }
        self.focus_scroll_match();
    }

    fn step_last_scroll_search(&mut self, delta: i32) {
        let Some(query) = self.scroll_search_last.as_deref().filter(|q| !q.is_empty()) else {
            return;
        };
        let matches = self.transcript.find_matches(query);
        if matches.is_empty() {
            return self.note("no matches");
        }
        let current = self.transcript.selected();
        let next = match current.and_then(|c| matches.iter().position(|&bi| bi == c)) {
            Some(pos) => (pos as i32 + delta).rem_euclid(matches.len() as i32) as usize,
            None if delta > 0 => matches
                .iter()
                .position(|&bi| current.is_none_or(|c| bi >= c))
                .unwrap_or(0),
            None => matches
                .iter()
                .rposition(|&bi| current.is_none_or(|c| bi <= c))
                .unwrap_or(matches.len() - 1),
        };
        self.transcript.select_find_match(matches[next]);
        self.focus = Focus::Scrollback;
    }

    fn completion_is_typed_exactly(&self) -> bool {
        let Some(popup) = self
            .completion
            .as_ref()
            .filter(|p| p.kind == completion::Kind::Slash)
        else {
            return false;
        };
        let Some(item) = popup.selected_item() else {
            return false;
        };
        let (_, _, line) = self.composer.cursor_context();
        line.chars()
            .skip(popup.token_start)
            .take(popup.token_len)
            .collect::<String>()
            == item.insert.trim_end()
    }

    fn accept_completion(&mut self) -> Option<String> {
        let popup = self.completion.take()?;
        let item = popup.selected_item()?.clone();
        self.composer
            .replace_token(popup.token_start, popup.token_len, &item.insert);
        if item.submits {
            Some(self.composer.take())
        } else {
            self.sync_completion();
            None
        }
    }

    fn sync_completion(&mut self) {
        if self.mode != Mode::Chat || self.pending_approval.is_some() {
            self.completion = None;
            return;
        }
        let trigger = {
            let (row, col, line) = self.composer.cursor_context();
            completion::trigger(line, col, row == 0)
        };
        let Some((kind, token_start, query)) = trigger else {
            self.completion = None;
            return;
        };
        let token_len = query.chars().count() + 1;
        if self.completion.is_none() {
            match kind {
                completion::Kind::File => self.refresh_file_index(),
                completion::Kind::Slash => self.rescan_templates(),
            }
        }
        let (items, total_matches) = match kind {
            completion::Kind::Slash => {
                let items = completion::slash_items(&query, &self.templates);
                let total = items.len();
                (items, total)
            }
            completion::Kind::File => self
                .chrome
                .file_index
                .as_ref()
                .map_or((Vec::new(), 0), |f| completion::file_items(f, &query)),
        };
        self.completion = Some(completion::Popup {
            kind,
            items,
            selected: 0,
            token_start,
            token_len,
            total_matches,
        });
    }

    fn refresh_file_index(&mut self) {
        if self.chrome.file_index_pending {
            return;
        }
        self.chrome.file_index_pending = true;
        let (root, tx) = (self.project.clone(), self.files_tx.clone());
        spawn_blocking(move || {
            let _ = tx.send(completion::scan_files(&root));
        });
    }

    fn on_sessions_key(&mut self, key: KeyEvent) {
        let Some(panel) = &mut self.sessions_panel else {
            self.mode = Mode::Chat;
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if let Some(id) = panel.confirm_delete.take() {
            match key.code {
                KeyCode::Enter => {
                    match sessions::delete(&self.core, &id) {
                        Ok(()) => {
                            panel.remove(&id);
                            let current = self.session_id.as_deref() == Some(id.as_str());
                            if current {
                                self.session_id = None;
                                self.core.reset_session_effort();
                                self.aux.created_session = false;
                                self.aux.resumed_awaiting_hydration = false;
                                if let Some(start) = self.aux.starting.take() {
                                    start.cancel.store(true, Ordering::SeqCst);
                                }
                            } else if self.session_id.is_none() && self.aux.starting.is_some() {
                                // It may be the session the start in flight just created.
                                self.deleted_while_starting.push(id);
                            }
                            if panel.items.is_empty() {
                                self.mode = Mode::Chat;
                                self.sessions_panel = None;
                                self.note("no sessions left in this project");
                            }
                            if current {
                                self.end_deleted_turn();
                            }
                        }
                        Err(e) => self.error(&sessions::refusal_with_repair(&self.core, e)),
                    }
                    return;
                }
                KeyCode::Esc => return,
                _ => {}
            }
        }
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Chat;
                self.sessions_panel = None;
            }
            KeyCode::Up => panel.prev(),
            KeyCode::Down => panel.next(),
            KeyCode::Backspace => panel.backspace(),
            KeyCode::Delete => panel.confirm_delete = panel.selected_item().map(|s| s.id.clone()),
            KeyCode::Char('d' | 'D') if ctrl => {
                panel.confirm_delete = panel.selected_item().map(|s| s.id.clone())
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                panel.push(c)
            }
            KeyCode::Enter => {
                if let Some(id) = panel.selected_item().map(|s| s.id.clone()) {
                    self.sessions_panel = None;
                    self.mode = Mode::Chat;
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
                if self.switch_to_session(id) {
                    self.note(&format!(
                        "forked from {} at message {from}; the original is in /resume",
                        sessions_ui::short_id(&parent)
                    ));
                } else {
                    self.note(&format!(
                        "the branch {short} was made but not opened; it is in /resume"
                    ));
                }
            }
            Err(e) => self.error(&sessions::refusal_with_repair(&self.core, e)),
        }
    }

    async fn handle_submit(&mut self, text: String) -> std::io::Result<()> {
        self.refresh_project_root();
        let text = if let Some(cmd) = text.strip_prefix('/') {
            let head = cmd.split_whitespace().next().unwrap_or("");
            let builtin = head == "exit" || completion::shadows_templates(head);
            let expanded = (!builtin)
                .then(|| templates::expand_slash_line(&self.core.data_dir, &self.project, &text))
                .flatten();
            match expanded {
                Some(expanded) => expanded,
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
        // With no model to send it to, the prompt waits while the wizard connects one.
        if !self.running
            && self.queued.is_empty()
            && self.settings().model.is_empty()
            && !crate::setup::has_selection(&self.settings())
            && self.empty_connection_hint() == HINT_LOGIN
            && crate::require_human("changing provider authentication", "openmax --login").is_ok()
        {
            self.held_prompt = Some(text);
            self.chrome.setup_request = Some((crate::setup::Action::Login, None));
            self.chrome.setup_why = Some("Connect a model to send your prompt. It goes out as soon as one is connected.");
            return;
        }
        if !self.running && self.chrome.gate_change {
            self.queued.push(text);
            self.transcript.follow();
            self.dirty.mark_chat();
            return;
        }
        if !self.running && self.aux.steered == 0 && !self.queued.is_empty() {
            self.queued.push(text);
            return self.send_next_queued();
        }
        self.submit_now(text, false);
    }

    /// Paints the prompt and runs as in a turn at once; the session's create
    /// and the turn's start, which take the session store's lock and sync
    /// it, run off this thread and report to `on_started`.
    fn submit_now(&mut self, text: String, from_queue: bool) {
        if self.running {
            let steers = self.steers_next();
            if let Some(start) = self.aux.starting.as_mut().filter(|_| steers) {
                start.steers += 1;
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
            self.dirty.mark_chat();
            return;
        }
        self.refresh_connection();
        self.insert_user_block(&text);
        self.transcript.follow();
        self.start_seq += 1;
        self.starts_in_flight += 1;
        let (seq, tx, core) = (self.start_seq, self.start_tx.clone(), self.core.clone());
        let (existing, project, prompt) = (self.session_id.clone(), self.project.clone(), text.clone());
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        tokio::spawn(async move {
            let session = existing.clone();
            let start = spawn_blocking(move || start_off_thread(core, (seq, flag), existing, project, prompt));
            let done = start.await.unwrap_or_else(|e| {
                let started = Err(format!("the turn did not start: {e}"));
                Started { seq, session, created: false, started }
            });
            let _ = tx.send(StartReport::Started(done));
        });
        self.aux.starting = Some(Starting {
            seq,
            cancel,
            text: text.clone(),
            from_queue,
            gate_verdict: self.aux.gate_verdict.take(),
            presence: self.chrome.presence,
            steers: 0,
        });
        self.running = true;
        self.set_presence(Presence::Working);
        self.aux.pending_submit = Some(text);
        self.turn_started = Some(Instant::now());
        self.first_token = None;
        self.stream_chars = 0;
        self.clear_live_tail();
        self.dirty.mark_chat();
    }

    fn committed_steers(&self) -> usize {
        self.aux.steered + self.aux.starting.as_ref().map_or(0, |s| s.steers)
    }

    /// Whether the next prompt entered steers the turn: every prompt
    /// waiting has, or will once the turn's start lands.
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

    /// Lands a turn start. Events of its session wait in `early_events`
    /// until it does, so a start's result is always seen before its turn's.
    fn on_started(&mut self, done: Started) {
        self.starts_in_flight = self.starts_in_flight.saturating_sub(1);
        let deleted = done.created
            && done.session.as_ref().is_some_and(|id| self.deleted_while_starting.contains(id));
        if self.starts_in_flight == 0 {
            self.deleted_while_starting.clear();
        }
        let start = match self.aux.starting.take_if(|s| s.seq == done.seq) {
            Some(start) if !deleted => start,
            current => {
                if current.is_some() {
                    self.end_deleted_turn();
                }
                return self.abandon_start(done, deleted);
            }
        };
        let early = std::mem::take(&mut self.aux.early_events);
        if let Some(id) = done.session.clone().filter(|_| done.created) {
            self.session_id = Some(id);
            self.aux.created_session = true;
            self.aux.resumed_awaiting_hydration = false;
        }
        match done.started {
            Ok(()) => {
                let cancelled = start.cancel.load(Ordering::SeqCst);
                if let Some(id) = done.session.as_ref().filter(|_| cancelled) {
                    self.core.cancel(id);
                } else if let Some(id) = done.session.as_ref() {
                    for _ in 0..start.steers {
                        let waiting = self.queued.get(self.aux.steered);
                        if !waiting.is_some_and(|text| self.core.steer(id, text.clone()).is_ok()) {
                            break;
                        }
                        self.aux.steered += 1;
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
        for env in early.into_iter().filter(|env| Some(&env.session_id) == done.session.as_ref()) {
            self.on_agent_event(env.event);
        }
        self.flush_queue_if_due();
    }

    /// Ends on screen, as a cancelled turn ends, the turn of a session deleted
    /// under it: the app has left that session, so its Done never arrives.
    fn end_deleted_turn(&mut self) {
        if self.running {
            self.compacting = false;
            self.on_agent_event(AgentEvent::Done { stop_reason: "cancelled".into() });
        }
    }

    /// A start the app no longer waits for, after /new, /resume, a quit or a
    /// deleted session: its turn is cancelled and its session released, and
    /// a session it created is discarded when empty, once no turn runs in it.
    fn abandon_start(&mut self, done: Started, deleted: bool) {
        let Some(id) = done.session else {
            return;
        };
        self.aux.early_events.retain(|env| env.session_id != id);
        if done.started.is_ok() {
            self.core.cancel(&id);
        }
        self.release_abandoned(id, done.created && !deleted);
    }

    fn release_abandoned(&mut self, id: String, discard: bool) {
        if self.session_id.as_deref() == Some(id.as_str()) {
            return;
        }
        if self.aux.starting.is_some() {
            // That start may hold the session owners while it waits on the store's lock in attach.
            return self.parked_releases.push((id, discard));
        }
        if sessions::detach(&self.core, &id).is_err() {
            // The session map is busy: try again once it is free, not as a refusal the user would retry.
            self.starts_in_flight += 1;
            let (core, tx) = (self.core.clone(), self.start_tx.clone());
            tokio::spawn(async move {
                drop(core.sessions.lock().await);
                let _ = tx.send(StartReport::Release { id, discard });
            });
            return;
        }
        if discard {
            if self.core.is_running(&id) {
                self.left_running.push(id);
            } else {
                self.discard_if_empty(&id);
            }
        }
    }

    /// On quit, a start still in flight lands as one the app no longer waits for.
    async fn abandon_starts_on_exit(&mut self) {
        self.drop_start();
        self.settle_starts().await;
    }

    /// Waits for every turn start, and every release one left, still in flight and settles each.
    async fn settle_starts(&mut self) {
        let Some(mut rx) = self.start_rx.take() else {
            return;
        };
        while self.starts_in_flight > 0 {
            match rx.recv().await {
                Some(report) => self.on_start_report(report),
                None => break,
            }
        }
        self.start_rx = Some(rx);
    }

    fn cancel_turn(&mut self) {
        if let Some(id) = &self.session_id {
            self.core.cancel(id);
        }
        if let Some(start) = &self.aux.starting {
            start.cancel.store(true, Ordering::SeqCst);
        }
    }

    /// Abandons the start in flight, if any: it lands as one the app no longer waits for.
    fn drop_start(&mut self) {
        if let Some(start) = self.aux.starting.take() {
            start.cancel.store(true, Ordering::SeqCst);
        }
    }

    fn rescan_templates(&mut self) {
        let (data, project) = (&self.core.data_dir, &self.project);
        self.templates = templates::discover(data, project)
            .into_iter()
            .map(|t| (t.name, t.description))
            .collect();
        for name in completion::TEMPLATE_WINS {
            if !self.templates.iter().any(|(t, _)| t == name)
                && templates::expand_slash_line(data, project, &format!("/{name}")).is_some()
            {
                self.templates.push((name.to_string(), String::new()));
            }
        }
    }

    fn settings(&self) -> std::sync::MutexGuard<'_, config::Settings> {
        self.core.settings.lock().unwrap()
    }

    fn open_slash_popup(
        &mut self,
        rows: impl IntoIterator<Item = (String, String, String)>,
        selected: usize,
    ) {
        let items: Vec<_> = rows
            .into_iter()
            .map(|(insert, label, detail)| completion::Item {
                insert,
                label,
                detail,
                submits: true,
            })
            .collect();
        self.completion = Some(completion::Popup {
            kind: completion::Kind::Slash,
            selected,
            total_matches: items.len(),
            items,
            token_start: 0,
            token_len: 0,
        });
        self.dirty.mark_chrome();
    }

    async fn slash(&mut self, cmd: &str) {
        let (head, raw_rest) = command_parts(cmd);
        let rest: Vec<&str> = raw_rest.split_whitespace().collect();
        match head {
            "help" => {
                let heading = |text| Line::from(Span::styled(text, theme::WARN_BOLD));
                let mut block = vec![heading("Key bindings")];
                block.extend(HELP_KEYS.iter().map(|(k, d)| help_line(k, d)));
                block.extend([Line::default(), heading("Commands")]);
                block.extend(
                    completion::COMMANDS
                        .iter()
                        .filter(|s| !completion::taken_by_template(s.name, &self.templates))
                        .map(|s| help_line(&s.usage(), s.description)),
                );
                let templates: Vec<_> = self
                    .templates
                    .iter()
                    .filter(|(name, _)| !completion::shadows_templates(name))
                    .map(|(name, desc)| help_line(&format!("/{name}"), if desc.is_empty() { "prompt template" } else { desc }))
                    .collect();
                if !templates.is_empty() {
                    block.push(Line::default());
                    block.extend(templates);
                }
                self.transcript.push(block);
                self.transcript.show_latest_from_start();
                self.dirty.mark_chat();
            }
            "effort" => {
                use config::ReasoningEffort;
                if raw_rest.is_empty() {
                    let current = self.settings().reasoning_effort.map_or("default", ReasoningEffort::as_str);
                    let levels = self.effort_levels();
                    let sel = levels.iter().position(|l| *l == current).unwrap_or(0);
                    return self.open_slash_popup(
                        levels.iter().map(|l| (
                            format!("/effort {l}"),
                            format!("effort {l}"),
                            if *l == "default" { "omit the request setting" } else { "requested level; model validates support" }.into(),
                        )),
                        sel,
                    );
                }
                let effort = match ReasoningEffort::parse(raw_rest) {
                    Ok(effort) => effort,
                    Err(error) => return self.error(&error),
                };
                match self.core.set_reasoning_effort(effort, true) {
                    Ok(persisted) => {
                        self.refresh_connection();
                        let scope = if persisted { "saved" } else { "for this run only (temporary endpoint)" };
                        self.note(&format!("reasoning effort requested: {raw_rest}; {scope}; applies to the next turn (model support varies)"));
                    }
                    Err(error) => self.error(&format!("could not save reasoning effort: {error}")),
                }
            }
            "login" | "logout" => {
                if self.running {
                    self.error("finish or cancel the current turn before changing provider credentials");
                } else if rest.len() > 1 {
                    self.note(&format!("usage: /{head} [provider]"));
                } else {
                    let action = if head == "login" { crate::setup::Action::Login } else { crate::setup::Action::Logout };
                    self.chrome.setup_request = Some((action, rest.first().map(|t| (*t).to_string())));
                }
            }
            "model" if raw_rest.is_empty() => self.open_model_picker(),
            "model" => {
                let provider = self.settings().provider.clone();
                self.persist_model_selection(provider, raw_rest.to_string());
            }
            "export" => {
                let target = match raw_rest.trim() {
                    "" => {
                        let stem = self
                            .session_id
                            .as_deref()
                            .map_or("session", sessions_ui::short_id);
                        self.project.join(format!("openmax-{stem}.md"))
                    }
                    path => self.project.join(path),
                };
                #[expect(clippy::disallowed_methods, reason = "writes where the user points, through links and keeping the file's mode; a failure is reported")]
                match std::fs::write(&target, self.transcript.export_text()) {
                    Ok(()) => self.note(&format!("exported transcript to {}", target.display())),
                    Err(e) => self.error(&format!("export to {} failed: {e}", target.display())),
                }
            }
            "copy" => match self.aux.last_assistant_response.clone().or_else(|| self.transcript.last_assistant_text()) {
                Some(text) => self.note_copy(&text, "latest assistant response"),
                None => self.note("no assistant response to copy"),
            },
            "provider" => match rest.first() {
                None => self.open_model_picker(),
                Some(&name) => {
                    let providers = providers::load_providers(&self.core.data_dir);
                    let Some(p) = providers.get(name) else {
                        return self.note(&format!("unknown provider '{name}'; define it in ~/.openmax/providers.json"));
                    };
                    {
                        let mut s = self.settings();
                        s.provider = Some(name.to_string());
                        if !p.models.is_empty() && !p.models.iter().any(|m| m.id == s.model) {
                            s.model = p.models[0].id.clone();
                        }
                        let _ = self.core.save_settings(&s);
                    }
                    self.refresh_connection();
                    let resolved = providers::resolve(&self.settings(), &self.core.data_dir);
                    match resolved {
                        Ok(ep) => self.note(&format!("provider {name} → {} ({})", extensions::display_base_url(&ep.base_url), ep.model)),
                        Err(e) => self.error(&e.to_string()),
                    }
                }
            },
            "permissions" if raw_rest.is_empty() => {
                let current = self.approval_mode();
                let modes = [
                    (config::ApprovalMode::Auto, "new project default; tools run without asking"),
                    (config::ApprovalMode::Ask, "approve mutating calls"),
                    (config::ApprovalMode::Readonly, "refuse mutating calls"),
                ];
                let sel = modes.iter().position(|(m, _)| *m == current).unwrap_or(0);
                self.open_slash_popup(
                    modes.iter().map(|(m, d)| (format!("/permissions {}", m.as_str()), m.as_str().into(), (*d).into())),
                    sel,
                );
            }
            "permissions" | "approvals" => match config::ApprovalMode::parse(raw_rest) {
                Some(mode) => { self.select_approval_mode(mode); }
                None => self.note(&format!("usage: /{head} auto|ask|readonly")),
            },
            "resume" => match sessions::list(&self.core, &self.project.display().to_string()) {
                Ok(items) if items.is_empty() => self.note("no sessions in this project yet"),
                Ok(items) => {
                    self.sessions_panel = Some(sessions_ui::SessionsState::new(items));
                    self.completion = None;
                    self.mode = Mode::Sessions;
                }
                Err(e) => self.error(&sessions::refusal_with_repair(&self.core, e)),
            },
            // A start in flight has not claimed its session yet: refuse as core would once it has.
            "reload" if self.aux.starting.is_some() => self.error("a turn is in flight; run /reload after it finishes"),
            "compact" if self.aux.starting.is_some() => self.error("the agent is already working in this session"),
            "reload" => match self.session_id.clone() {
                None => self.note("no session yet; a new session always freezes the current config"),
                Some(id) => match agent::reload_session(&self.core, &id, &self.project).await {
                    Ok((tools, skills, _, runs)) => {
                        self.note(&format!("re-frozen: {}, {} (prompt cache will re-prefill once)", plural(tools, "tool"), plural(skills, "skill")));
                        self.note_tool_runs(runs);
                    }
                    Err(e) => self.error(&e),
                },
            },
            "compact" => match self.session_id.clone() {
                None => self.note("no session yet; nothing to compact"),
                Some(id) => match agent::compact_session(&self.core, &id, &self.project) {
                    Ok(()) => {
                        (self.running, self.compacting) = (true, true);
                        self.set_presence(Presence::Working);
                        self.dirty.mark_chrome();
                        self.note("compacting…");
                    }
                    Err(e) => self.error(&e),
                },
            },
            "new" | "clear" => {
                if self.reset_for_new_session() {
                    self.note("new session");
                }
            }
            "fork" => self.fork_current(None),
            "rewind" => match rest.first() {
                Some(turn) => self.fork_current(Some(turn)),
                None => self.list_turns(),
            },
            "context" => {
                let frozen = match &self.session_id {
                    Some(id) => self.core.sessions.lock().await.get(id).map(|d| d.prompt_breakdown.as_ref().clone()),
                    None => None,
                };
                let (breakdown, is_frozen) = match frozen {
                    Some(b) => (b, true),
                    None => (
                        prompt::system_prompt_with_breakdown(
                            &self.project,
                            &preview_registry(&self.core, &self.project).await,
                            prompt::agents_md_cap(&self.settings(), &self.core.data_dir),
                        )
                        .1,
                        false,
                    ),
                };
                let session_cache = self
                    .session_id
                    .as_deref()
                    .map(|id| sessions::load_usage(&self.core, id))
                    .as_deref()
                    .and_then(sessions::cache_hit_totals);
                let provenance = self.context_provenance(is_frozen);
                self.transcript.push(context::context_block(&breakdown, provenance, self.aux.budget, self.cache_pct, session_cache));
            }
            "tools" | "skills" => {
                let (core, project, session_id, tools) = (self.core.clone(), self.project.clone(), self.session_id.clone(), head == "tools");
                self.spawn_listing(false, async move {
                    let (data_dir, root) = (core.data_dir.clone(), project.clone());
                    let usage = spawn_blocking(move || sessions::load_extension_usage(&data_dir, &root).ok())
                        .await
                        .ok()
                        .flatten();
                    let block = |reg: &registry::Registry, frozen| {
                        if tools { extensions::tools_block(reg, frozen, usage.as_ref()) } else { extensions::skills_block(&reg.skills, &project, frozen, usage.as_ref()) }
                    };
                    let frozen = {
                        let sessions = core.sessions.lock().await;
                        session_id.as_ref().and_then(|id| sessions.get(id)).map(|d| block(&d.registry, true))
                    };
                    match frozen {
                        Some(lines) => lines,
                        None => block(&preview_registry(&core, &project).await, false),
                    }
                });
            }
            "memory" => {
                let project = self.project.clone();
                self.spawn_listing(false, async move {
                    let scan = spawn_blocking(move || open_max_core::memory::scan(&project, open_max_core::memory::unix_now()))
                        .await
                        .unwrap_or_default();
                    crate::ui::memory::memory_block(&scan)
                });
            }
            "status" => {
                let s = self.settings().clone();
                let (provider, model, base_url, context_tokens) = match providers::resolve(&s, &self.core.data_dir) {
                    Ok(ep) => (ep.provider.unwrap_or_else(|| "(flat base_url)".into()), ep.model, ep.base_url, ep.context_tokens),
                    Err(e) => (format!("error: {}", e.to_string().lines().next().unwrap_or_default()), s.model, s.base_url, s.context_tokens.unwrap_or(0)),
                };
                let endpoint = extensions::display_base_url(&base_url);
                let host = extensions::endpoint_host(&base_url).unwrap_or_else(|| endpoint.clone());
                let ctx = self.aux.budget.map_or_else(|| "0%".into(), |(u, t)| format!("{}%", budget_pct(u, t)));
                let ctx_line = if context_tokens == 0 { format!("{ctx} tokens of an unset window (context_tokens)") } else { format!("{ctx} of {context_tokens} tokens") };
                let cache = self.cache_pct.map_or_else(|| "not reported".into(), |p| format!("{p}% prompt tokens"));
                let ttft = match (self.turn_started, self.first_token) {
                    (Some(a), Some(b)) => format!("{} ms", b.saturating_duration_since(a).as_millis()),
                    _ => "not available".into(),
                };
                let rate = self.tok_per_sec();
                let throughput = if rate > 0.0 { format!("{rate:.1} tokens/s") } else { "not available".into() };
                let mut block = vec![
                    kv("provider", &provider),
                    kv("model", &model),
                    kv("endpoint", &endpoint),
                    kv("host", &host),
                    kv("approvals", self.approval_mode().as_str()),
                    kv("context", &ctx_line),
                    kv("cache", &cache),
                ];
                block.extend(self.session_token_lines());
                block.extend([
                    kv("ttft", &ttft),
                    kv("throughput", &throughput),
                    kv("session", self.session_id.as_deref().unwrap_or("none yet")),
                    kv("project", &self.project.display().to_string()),
                    kv("data", &self.core.data_dir.display().to_string()),
                    Line::from(Span::styled("  network", theme::ACCENT_BOLD)),
                    kv("  dest", &endpoint),
                    kv("  privacy", "no telemetry · sessions stay local · external tools may use the network"),
                    kv("  updates", &crate::update::status()),
                ]);
                self.transcript.push(block);
                self.spawn_listing(false, async {
                    leftover_block(&spawn_blocking(crate::leftover::still_running).await.unwrap_or_default())
                });
            }
            "update" if self.running => self.note("finish or cancel the turn before /update"),
            "update" => match Box::pin(crate::update::prepare()).await {
                Ok(()) => {
                    crate::update::request(self.session_id.clone());
                    self.should_quit = true;
                }
                Err(why) => self.note(&why),
            },
            "usage" | "cost" => {
                let mut block = self.session_token_lines();
                block.push(Line::from(Span::styled(
                    "  summed from the usage the provider reported for each request of this session; no prices, since Open Max has no price table",
                    DIM,
                )));
                self.transcript.push(block);
                self.dirty.mark_chat();
            }
            "diff" => {
                let block = match raw_rest.trim() {
                    "" => diff_ui::summary(self.transcript.file_changes(), self.aux.compacted_before_replay),
                    "all" => diff_ui::combined(self.transcript.file_changes(), self.aux.compacted_before_replay),
                    _ => return self.note("usage: /diff lists the changed files · /diff all opens the combined diff"),
                };
                self.transcript.push(block);
                self.transcript.show_latest_from_start();
                self.dirty.mark_chat();
            }
            "gate" => {
                let arg = raw_rest.trim();
                let left_turn = self.left_running.iter().any(|id| self.core.is_running(id));
                if (self.running || left_turn) && !arg.is_empty() {
                    return self.note("finish or cancel the turn before /gate changes the gate; /gate alone shows it");
                }
                if !arg.is_empty() {
                    if self.chrome.gate_change {
                        return self.note("the last /gate change is still being written; run /gate again in a moment");
                    }
                    self.chrome.gate_change = true;
                    self.aux.gate_verdict = None;
                }
                let ctx = crate::gate::Context {
                    project: self.project.clone(),
                    data_dir: self.core.data_dir.clone(),
                    mode: self.approval_mode(),
                    last: self.aux.gate_verdict,
                };
                let arg = arg.to_string();
                self.spawn_listing(self.chrome.gate_change, async move {
                    spawn_blocking(move || crate::gate::run(&ctx, &arg)).await.unwrap_or_default()
                });
            }
            "quit" | "exit" => self.should_quit = true,
            other => match HABITS.iter().find(|(names, _)| names.contains(&other)) {
                Some((_, pointer)) => self.note(&format!("/{other} is not a command here; {pointer}")),
                None => self.note(&format!("unknown command: /{other} (see /help; prompt templates live in .agents/prompts/)")),
            },
        }
    }

    fn list_turns(&mut self) {
        let Some(id) = self.session_id.as_deref() else {
            return self.note("no turn to rewind to yet");
        };
        let (messages, ends) = match sessions::rewind_history(&self.core, id) {
            Ok(history) => history,
            Err(e) => {
                return self.error(&format!(
                    "could not read the session history: {}",
                    sessions::refusal_with_repair(&self.core, e)
                ))
            }
        };
        let (mut start, mut block) = (0, Vec::new());
        for (n, end) in ends.into_iter().enumerate() {
            let prompt = messages[start..end]
                .iter()
                .filter(|m| m.role == "user" && !m.harness_note)
                .find_map(|m| m.content.as_deref())
                .unwrap_or_default();
            let preview: String = one_line(prompt).chars().take(72).collect();
            block.push(help_line(&format!("/rewind {}", n + 1), &preview));
            start = end;
        }
        if block.is_empty() {
            return self.note("no turn to rewind to yet");
        }
        self.note("/rewind <turn> returns the conversation to the end of that turn; files stay as they are");
        self.transcript.push(block);
        self.dirty.mark_chat();
    }

    fn spawn_listing(
        &self,
        is_gate: bool,
        build: impl std::future::Future<Output = Vec<Line<'static>>> + Send + 'static,
    ) {
        let (tx, generation) = (self.listing_tx.clone(), self.chrome.transcript_gen);
        tokio::spawn(async move {
            let _ = tx.send((generation, build.await, is_gate));
        });
    }

    fn on_gate(&mut self, generation: u64, lines: Vec<Line<'static>>) {
        self.chrome.gate_change = false;
        if !self.running
            && self.pending_approval.is_none()
            && self.aux.steered == 0
            && !self.queued.is_empty()
        {
            self.send_next_queued();
        }
        self.on_listing(generation, lines);
    }

    fn on_listing(&mut self, generation: u64, lines: Vec<Line<'static>>) {
        if generation != self.chrome.transcript_gen || lines.is_empty() {
            return;
        }
        self.transcript.push(lines);
        self.refilter_scroll_search(true);
        self.dirty.mark_chat();
    }

    async fn on_core_event(&mut self, env: AgentEventEnvelope) {
        let current = self.session_id.as_deref() == Some(env.session_id.as_str());
        if current && self.aux.starting.is_some() {
            // Held until the start lands: its turn's Done must not end the turn before the app knows it began.
            self.aux.early_events.push(env);
        } else if current {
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
            // The session a start is creating may report before its start does.
            self.aux.early_events.push(env);
        }
        self.flush_queue_if_due();
    }

    fn flush_queue_if_due(&mut self) {
        if self.flush_queue {
            self.flush_queue = false;
            if !self.running && self.pending_approval.is_none() && !self.queued.is_empty() {
                self.send_next_queued();
            }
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
        if let Some(start) = &mut self.aux.starting {
            start.steers = 0;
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
        // Free buffers rather than retaining long-reply capacity across turns.
        self.stream_text = String::new();
        self.tail = TailState {
            width: self.tail.width,
            ..Default::default()
        };
        self.thinking_chars = 0;
        self.thinking_tail.clear();
    }

    fn push_turn_stats(&mut self) {
        let Some(secs) = self
            .turn_started
            .map(|s| s.elapsed().as_secs())
            .filter(|&s| s >= 5)
        else {
            return;
        };
        let mut meta = format!("◦ {secs}s");
        let toks = self.tok_per_sec();
        if toks > 0.0 {
            let _ = write!(meta, " · {toks:.0} tok/s");
        }
        if let Some(pct) = self.cache_pct {
            let _ = write!(meta, " · cache {pct}%");
        }
        self.transcript
            .push(vec![Line::from(Span::styled(meta, DIM))]);
        self.dirty.mark_chat();
    }

    fn on_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Token { ref text } | AgentEvent::Thinking { ref text } => {
                let is_token = matches!(event, AgentEvent::Token { .. });
                self.aux.reply_wait = Some(Instant::now());
                self.first_token.get_or_insert_with(Instant::now);
                self.stream_chars += text.len();
                if is_token {
                    self.stream_text.push_str(text);
                } else {
                    self.thinking_chars += text.chars().count();
                    self.thinking_tail.push_str(text);
                    let overflow = self.thinking_tail.len().saturating_sub(600);
                    if overflow > 0 {
                        let cut = (overflow..)
                            .find(|&i| self.thinking_tail.is_char_boundary(i))
                            .unwrap();
                        self.thinking_tail.drain(..cut);
                    }
                }
                self.dirty.mark_tail();
            }
            AgentEvent::MessageDone { text } => {
                self.aux.reply_wait = None;
                if !text.trim().is_empty() {
                    self.aux.last_assistant_response = Some(text.clone());
                    let rendered = if self.stream_text == text {
                        self.tail.stream_md.finish(&text)
                    } else {
                        markdown::render(&text)
                    };
                    self.transcript.push_assistant(rendered);
                    self.refilter_scroll_search(true);
                }
                self.clear_live_tail();
                self.dirty.mark_chat();
            }
            AgentEvent::Budget {
                used_tokens,
                context_tokens,
            } => {
                self.aux.reply_wait = (self.running && !self.compacting).then(Instant::now);
                self.aux.budget = Some((used_tokens, context_tokens));
                self.dirty.mark_chrome();
            }
            AgentEvent::Usage {
                prompt_tokens,
                cached_tokens,
                ..
            } => {
                if let Some(id) = self.session_id.as_deref() {
                    match &mut self.chrome.usage_received {
                        Some((seen, n)) if seen == id => *n += 1,
                        slot => *slot = Some((id.to_string(), 1)),
                    }
                }
                self.cache_pct = cached_tokens
                    .filter(|_| prompt_tokens > 0)
                    .map(|c| ((c as f64 / prompt_tokens as f64) * 100.0).round() as u8);
                self.dirty.mark_chrome();
            }
            AgentEvent::ToolStart {
                call_id,
                name,
                args,
            } => {
                self.refresh_project_root();
                let summary = registry::summarize_call(&name, &args);
                self.aux.tool_meta.insert(
                    call_id.clone(),
                    ToolMeta {
                        name: name.clone(),
                        summary: summary.clone(),
                        args,
                        started: Some(Instant::now()),
                    },
                );
                self.aux.active_tools.retain(|id| id != &call_id);
                self.aux.active_tools.push(call_id);
                self.aux.running_tool = Some((name, summary));
                (self.aux.tool_progress, self.aux.reply_wait) = (None, None);
                self.dirty.mark_tail();
            }
            AgentEvent::ToolProgress {
                call_id,
                line,
                lines,
            } => {
                if self.aux.tool_meta.contains_key(&call_id) {
                    self.aux.tool_progress = Some((call_id, line, lines));
                    self.dirty.mark_tail();
                }
            }
            AgentEvent::Diff {
                call_id,
                path,
                diff,
                added,
                removed,
            } => {
                self.aux.pending_diffs.insert(
                    call_id,
                    DiffText {
                        path,
                        diff,
                        added,
                        removed,
                    },
                );
            }
            AgentEvent::ToolEnd {
                call_id,
                ok,
                output,
                ..
            } => {
                self.aux.active_tools.retain(|id| id != &call_id);
                if self.aux.approval_call_id.as_deref() == Some(call_id.as_str()) {
                    self.aux.approval_call_id = None;
                }
                let meta = self
                    .aux
                    .tool_meta
                    .remove(&call_id)
                    .unwrap_or_else(|| ToolMeta {
                        name: "tool".into(),
                        summary: String::new(),
                        args: serde_json::Value::Null,
                        started: None,
                    });
                let diff = self.aux.pending_diffs.remove(&call_id);
                let compact = tool_card::tool_block_timed(
                    &meta.name,
                    &meta.summary,
                    ok,
                    &output,
                    diff.as_ref(),
                    meta.started.map(|at| at.elapsed()),
                );
                self.push_tool_result(compact, output, ok, diff, true);
                self.aux.running_tool = self
                    .aux
                    .active_tools
                    .last()
                    .and_then(|id| self.aux.tool_meta.get(id))
                    .map(|m| (m.name.clone(), m.summary.clone()));
                if self.aux.running_tool.is_none()
                    || self
                        .aux
                        .tool_progress
                        .as_ref()
                        .is_some_and(|(id, ..)| *id == call_id)
                {
                    self.aux.tool_progress = None;
                }
                self.refilter_scroll_search(true);
                self.dirty.mark_chat();
            }
            AgentEvent::ApprovalRequest {
                approval_id,
                name,
                summary,
                detail,
                env,
                ..
            } => {
                // Fail closed until draw proves the full credential grant fits.
                self.approval_grant_fully_shown = env.is_empty();
                // Match the active call whose tool and arguments give this request's summary and detail.
                let matched = self.aux.active_tools.iter().rev().find_map(|id| {
                    let meta = self.aux.tool_meta.get(id)?;
                    (meta.name == name
                        && approval_call::matches_request(&name, &summary, &detail, &meta.args))
                    .then_some((id.clone(), &meta.args))
                });
                self.aux.approval_call_id = matched.as_ref().map(|(id, _)| id.clone());
                let started = matched.map(|(_, args)| args);
                let project = self.project.clone();
                self.aux.approval_call = approval_call::Call::of(
                    &name,
                    &summary,
                    &detail,
                    started,
                    &|path| replaced_by_a_write(&project, path),
                );
                self.pending_approval = Some((approval_id, name, summary, detail, env));
                self.approval_keys.show(approval_keys::Step::Choose);
                self.set_presence(Presence::NeedsApproval);
                self.completion = None;
                self.dirty.mark_chrome();
            }
            AgentEvent::ApprovalSettled {
                approval_id,
                outcome,
            } => {
                if self
                    .pending_approval
                    .as_ref()
                    .is_some_and(|(id, ..)| id == &approval_id)
                {
                    self.pending_approval = None;
                    self.aux.approval_call = approval_call::Call::default();
                    self.aux.approval_area = Rect::default();
                    self.approval_grant_fully_shown = true;
                    // The time a call took is the time it ran, not the time its card waited for an answer.
                    let ran = (outcome == "approved").then(Instant::now);
                    if let Some(meta) = self
                        .aux
                        .approval_call_id
                        .take()
                        .and_then(|call_id| self.aux.tool_meta.get_mut(&call_id))
                    {
                        meta.started = ran;
                    }
                    self.set_presence(Presence::Working);
                    self.dirty.mark_chrome();
                    match outcome.as_str() {
                        "timed_out" => self.note("approval timed out · declined"),
                        "cancelled" => self.note("approval cancelled"),
                        _ => {}
                    }
                }
            }
            AgentEvent::Refrozen {
                tools,
                skills,
                changes,
                runs,
            } => {
                let head: Vec<&str> = changes.iter().take(3).map(String::as_str).collect();
                let detail = match changes.len().saturating_sub(3) {
                    0 if head.is_empty() => String::new(),
                    0 => format!(" - {}", head.join(", ")),
                    more => format!(" - {} (+{more} more)", head.join(", ")),
                };
                self.note(&format!(
                    "toolbox changed: re-frozen with {}, {}{detail}",
                    plural(tools, "tool"),
                    plural(skills, "skill")
                ));
                self.note_tool_runs(runs);
            }
            AgentEvent::HarnessNote { text, .. } => self.note(note_body(&text)),
            AgentEvent::Compacted {
                tokens_before,
                tokens_after,
                compacted_messages,
            } => {
                if self.compacting {
                    (self.compacting, self.running) = (false, false);
                    self.set_presence(Presence::Idle);
                    self.dirty.mark_chrome();
                    self.flush_queue |= !self.queued.is_empty();
                }
                if compacted_messages == 0 {
                    self.note(&format!("nothing to prune (~{tokens_before} tokens)"));
                } else {
                    self.note(&format!(
                        "compacted: ~{tokens_before} to ~{tokens_after} tokens, {} archived (prompt cache will re-prefill once)",
                        plural(compacted_messages, "message"),
                    ));
                }
            }
            AgentEvent::Retry {
                attempt,
                max_attempts,
                reason,
            } => {
                self.clear_live_tail();
                self.aux.reply_wait = Some(Instant::now());
                self.note(&format!(
                    "{}; retrying ({attempt} of {max_attempts})",
                    one_line(&reason)
                ));
                self.dirty.mark_tail();
            }
            AgentEvent::CompactionSkipped { reason } => {
                self.note(&format!(
                    "no notes for the context cut: {}",
                    one_line(&reason)
                ));
            }
            AgentEvent::SchemasOverBudget {
                schema_tokens,
                budget_tokens,
            } => {
                self.note(&format!(
                    "tool schemas cost ~{schema_tokens} tokens of the ~{budget_tokens} this context window can spend: little is left for the \
                     conversation, so history is compacted early and turns may not fit at all. Remove tools (/tools, openmax --spec usage) and /reload, or raise context_tokens"
                ));
            }
            AgentEvent::HookFailed {
                hook,
                event,
                detail,
            } => self.note(&format!("hook '{hook}' failed on {event}: {detail}")),
            AgentEvent::TurnRefused {
                hook,
                reason,
                continuation,
                continuations_left,
            } => {
                if hook == crate::gate::NAME {
                    self.aux.gate_verdict = Some(GATE_REFUSED);
                }
                self.note(&format!(
                    "turn_end gate '{hook}' refused completion (refusal {} of this turn; this gate may refuse {} more); its reason continues the turn:",
                    continuation + 1,
                    continuations_left.saturating_sub(1),
                ));
                self.insert_user_block(&reason);
                self.refilter_scroll_search(true);
            }
            AgentEvent::TurnVerified { hooks } => {
                if hooks.iter().any(|h| h == crate::gate::NAME) {
                    self.aux.gate_verdict = Some(
                        "it passed the latest end of a turn in this session, which was verified",
                    );
                }
            }
            AgentEvent::SteerAccepted { text } => {
                self.unqueue_steer(&text);
                self.insert_user_block(&text);
                self.refilter_scroll_search(true);
                self.dirty.mark_chat();
            }
            AgentEvent::SteerBlocked { text, reason } => {
                self.unqueue_steer(&text);
                self.restore_to_composer(text);
                self.error(&format!("steer blocked: {reason}"));
            }
            AgentEvent::Done { stop_reason } => {
                (self.running, self.aux.steered) = (false, 0);
                self.set_presence(Presence::Idle);
                (
                    self.aux.running_tool,
                    self.aux.tool_progress,
                    self.aux.reply_wait,
                    self.pending_approval,
                ) = (None, None, None, None);
                self.aux.tool_meta.clear();
                self.aux.active_tools.clear();
                self.aux.pending_diffs.clear();
                self.aux.approval_call_id = None;
                self.aux.approval_call = approval_call::Call::default();
                self.aux.approval_area = Rect::default();
                self.approval_grant_fully_shown = true;
                if !self.stream_text.is_empty()
                    || self.tail.len() > 0
                    || !self.thinking_tail.is_empty()
                    || self.thinking_chars > 0
                {
                    let partial = std::mem::take(&mut self.stream_text);
                    if !partial.trim().is_empty() {
                        self.aux.last_assistant_response = Some(partial.clone());
                        let rendered = self.tail.stream_md.finish(&partial);
                        self.transcript.push_assistant(rendered);
                        self.refilter_scroll_search(true);
                    }
                    self.clear_live_tail();
                }
                self.dirty.mark_chat();
                let submitted = self.aux.pending_submit.take();
                match stop_reason.as_str() {
                    "stop" | "tool_calls" => self.push_turn_stats(),
                    "cancelled" => self.note("cancelled"),
                    "length" => self.note(&format!("stopped: {}", crate::headless::reply_limit_note(
                        &self.core,
                        "Send a follow-up to continue. A raised limit applies from the next turn in providers.json, and once openmax is restarted with --continue in settings.json",
                    ))),
                    "max_iterations" => {
                        let cap = self.settings().max_agent_iterations;
                        self.note(&format!("stopped: {}", crate::headless::iteration_cap_note(
                            cap,
                            "Send a follow-up to continue. A higher max_agent_iterations in settings.json applies once openmax is restarted with --continue",
                        )));
                    }
                    "budget_exhausted" => self.note("stopped: reached the token budget for one turn (send a follow-up to continue)"),
                    "unverified" => {
                        if self.aux.gate_verdict == Some(GATE_REFUSED) {
                            self.aux.gate_verdict = Some("it refused the latest end of a turn in this session, which then ended unverified");
                        }
                        self.note("stopped: a blocking turn_end hook did not pass this answer, so the turn ended unverified (see openmax --check)");
                    }
                    "error" => {}
                    "blocked" => {
                        let _ = self.transcript.pop_last_user();
                        self.refilter_scroll_search(true);
                        if let Some(text) = submitted {
                            self.restore_to_composer(text);
                        }
                    }
                    other => self.note(&format!("stopped: {other}")),
                }
                if !self.queued.is_empty() {
                    if matches!(
                        stop_reason.as_str(),
                        "cancelled" | "error" | "blocked" | "truncated" | "empty"
                    ) {
                        self.return_queue_to_composer();
                    } else {
                        self.flush_queue = true;
                    }
                }
            }
            AgentEvent::Error { message } => {
                if self.compacting {
                    (self.compacting, self.running) = (false, false);
                    self.set_presence(Presence::Idle);
                    self.return_queue_to_composer();
                }
                self.pending_approval = None;
                self.aux.approval_call_id = None;
                self.aux.approval_call = approval_call::Call::default();
                self.aux.approval_area = Rect::default();
                self.approval_grant_fully_shown = true;
                self.dirty.mark_chrome();
                let provider_err = message.starts_with("backend returned ")
                    || message.starts_with("backend reported an error");
                if provider_err && open_max_core::refused_for_length(&message) {
                    self.error(&format!("{message}\nCheck that context_tokens matches the served model.\nIf the session is too long, use /compact or /new."));
                } else {
                    self.error(&message);
                }
            }
        }
    }

    fn tick_armed(&self) -> bool {
        self.running || self.setup.as_ref().is_some_and(setup_panel::SetupPanel::waiting)
    }

    fn set_presence(&mut self, presence: Presence) {
        if self.chrome.presence == presence {
            return;
        }
        let was = self.chrome.presence;
        self.chrome.presence = presence;
        self.emit_presence_title();
        if turn_end_rings(was, presence, self.term_focus) {
            self.write_term(&format!(
                "\x1b]9;{} · turn complete\x07\x07",
                project_label(&self.project)
            ));
        }
    }

    fn emit_presence_title(&mut self) {
        let mut seq = format!(
            "\x1b]0;{}\x07",
            presence_title(self.chrome.presence, &self.project)
        );
        if self.chrome.presence == Presence::NeedsApproval {
            seq.push('\x07');
        }
        self.write_term(&seq);
    }

    fn write_term(&mut self, seq: &str) {
        let _ = self
            .term_out
            .write_all(seq.as_bytes())
            .and_then(|_| self.term_out.flush());
    }

    fn tick_period(&self) -> Duration {
        if self.running && self.first_token.is_none() {
            WAIT_TICK
        } else {
            TICK
        }
    }

    async fn on_tick(&mut self) {
        self.chrome.tick_i += 1;
        if self.running {
            self.spinner_i = (self.spinner_i + 1) % SPINNER.len();
            self.dirty.mark_tail();
        } else if self.setup.is_some() {
            self.spinner_i = (self.spinner_i + 1) % SPINNER.len();
            self.dirty.mark_chrome();
        }
    }

    fn insert_user_block(&mut self, text: &str) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        self.transcript.push_user(
            text.lines()
                .map(|l| Line::from(Span::styled(l.to_string(), bold)))
                .collect(),
        );
        self.dirty.mark_chat();
    }

    fn note_tool_runs(&mut self, runs: Vec<(String, String)>) {
        for (name, command) in runs {
            self.note(&one_line(&format!("tool {name} runs: {command}")));
        }
    }

    fn note(&mut self, text: &str) {
        self.transcript.push(note_lines(text.split('\n')));
        self.dirty.mark_chat();
    }

    fn error(&mut self, text: &str) {
        let err = Style::default().fg(theme::ERR);
        let lines = text
            .lines()
            .enumerate()
            .map(|(i, l)| {
                Line::from(Span::styled(
                    format!("{}{l}", if i == 0 { "✗ " } else { "  " }),
                    err,
                ))
            })
            .collect();
        self.transcript.push(lines);
        self.dirty.mark_chat();
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.aux.approval_hits = [None; 3];
        match self.mode {
            Mode::ModelPicker => {
                if let Some(picker) = &self.model_picker {
                    model_picker::render(frame, area, picker);
                }
                return;
            }
            Mode::Setup => {
                if let Some(panel) = &self.setup {
                    setup_panel::render(frame, area, panel, SPINNER[self.spinner_i]);
                }
                return;
            }
            Mode::Sessions => {
                if let Some(panel) = &self.sessions_panel {
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    sessions_ui::render(frame, area, panel, now);
                }
                return;
            }
            Mode::Chat => {}
        }

        let inner_w = area.width.saturating_sub(2);
        let desired_input_h = match self.pending_approval.as_ref() {
            Some((_, _, _, _, env)) => {
                let granted = approval_env_wrap(env, inner_w as usize).len();
                (self.aux.approval_call.height(granted, inner_w, area.height) + 2).max(5)
            }
            None => self.composer.height(inner_w).saturating_add(2).max(3),
        };
        let desired_queue_h = (self.queued.len() as u16).min(3);
        let overlay_lines = self
            .history_search
            .as_ref()
            .map(|(q, sel, items)| history_search_lines(q, *sel, items, area.width))
            .or_else(|| {
                self.scroll_search.as_ref().map(|(q, sel, matches)| {
                    scroll_search_lines(
                        q,
                        *sel,
                        matches,
                        &self.transcript,
                        &mut self.chrome.find_previews,
                        area.width,
                    )
                })
            })
            .or_else(|| {
                self.completion.as_ref().map(|p| {
                    completion::render_lines(
                        p,
                        area.width,
                        p.kind == completion::Kind::File && self.chrome.file_index.is_none(),
                    )
                })
            });
        let desired_popup_h = overlay_lines.as_ref().map_or(0, |l| l.len() as u16);
        let layout = conversation_layout(
            area,
            true,
            desired_input_h,
            desired_queue_h,
            desired_popup_h,
        );
        self.page_h = layout.chat.height.saturating_sub(1).max(1);

        if layout.header.height > 0 {
            self.draw_header(frame, layout.header);
        }
        if layout.chat.height > 0 {
            self.draw_chat(frame, layout.chat);
        }
        if layout.queue.height > 0 {
            let max_q = layout.queue.height as usize;
            let mut qlines: Vec<Line> = self
                .queued
                .iter()
                .take(max_q)
                .map(|q| {
                    Line::from(vec![
                        Span::styled("↳ ", ACCENT),
                        Span::styled(
                            clip_inline(q, area.width.saturating_sub(4) as usize),
                            theme::DIM_ITALIC,
                        ),
                    ])
                })
                .collect();
            if self.queued.len() > max_q {
                qlines.pop();
                qlines.push(Line::from(Span::styled(
                    format!("↳ … {} more queued", self.queued.len() - max_q + 1),
                    DIM,
                )));
            }
            Paragraph::new(qlines).render(layout.queue, frame.buffer_mut());
        }
        if let Some(lines) = overlay_lines.filter(|_| layout.popup.height > 0) {
            Paragraph::new(lines).render(layout.popup, frame.buffer_mut());
        }

        self.composer_draw_area = Rect::default();
        if self.pending_approval.is_some() {
            self.draw_approval(frame, layout.input);
        } else {
            let focused = self.focus == Focus::Composer;
            let cursor = focused && self.history_search.is_none() && self.scroll_search.is_none();
            self.composer_draw_area =
                draw_composer(frame, layout.input, &mut self.composer, focused, cursor);
        }
        self.draw_status(frame, layout.status);
    }

    fn draw_approval(&mut self, frame: &mut Frame, area: Rect) {
        let Some((_, name, summary, detail, env)) = self.pending_approval.as_ref() else {
            return;
        };
        let env_empty = env.is_empty();
        let step = self.approval_keys.step();
        self.approval_keys.drawn(Instant::now());
        let choice_row = |r: Rect, y| Rect {
            x: r.x,
            y,
            width: r.width,
            height: 1,
        };
        if area.height < 5 {
            let lines =
                compact_approval_lines(step, name, summary, detail, env, area.width, area.height);
            let height = (lines.len() as u16).min(area.height);
            let draw_area = Rect {
                y: area.bottom().saturating_sub(height),
                height,
                ..area
            };
            Paragraph::new(lines).render(draw_area, frame.buffer_mut());
            if height > 0 {
                self.aux.approval_hits =
                    approval_keys::hit_regions(step, choice_row(draw_area, draw_area.bottom() - 1));
            }
            // Compact card cannot lay out a wrapped grant; refuse y/a if any env is granted.
            self.approval_grant_fully_shown = env_empty;
            // It shows a call that is one line its first row has room for, and no other whole.
            let room = (area.width as usize).saturating_sub(text::width(&tool_card::human_name(name)) + 2);
            if text::width(summary) <= room {
                self.aux.approval_call.drew_line(summary);
            }
            return;
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::WARN))
            .title(Span::styled(" Approval ", theme::WARN_BOLD));
        let inner = block.inner(area);
        block.render(area, frame.buffer_mut());
        let granted_rows = approval_env_wrap(env, inner.width as usize);
        let grant_fits = env_empty
            || (!granted_rows.is_empty()
                && granted_rows
                    .iter()
                    .all(|row| text::width(row) <= inner.width as usize));
        let granted = granted_rows
            .into_iter()
            .map(|row| Line::from(Span::styled(row, theme::WARN_BOLD)))
            .collect();
        let lines = self
            .aux
            .approval_call
            .lines(step, name, granted, inner.width, inner.height);
        let row_count = lines.len() as u16;
        Paragraph::new(lines).render(inner, frame.buffer_mut());

        let fully_shown = row_count <= inner.height;
        self.aux.approval_hits = if row_count >= 3 && fully_shown {
            approval_keys::hit_regions(step, choice_row(inner, inner.y + row_count - 1))
        } else {
            [None; 3]
        };
        // Refuse affirmative approval when a clamped card hides part of an env grant, or part of the call.
        self.approval_grant_fully_shown = env_empty || (fully_shown && grant_fits);
        if fully_shown {
            self.aux.approval_call.drew();
        }
        self.aux.approval_area = area;
    }

    fn draw_header(&mut self, frame: &mut Frame, area: Rect) {
        if self.dirty.chrome || self.chrome.header_width != Some(area.width) {
            self.chrome.header_width = Some(area.width);
            self.chrome.header_line = header_path_line(&self.project, area.width as usize);
        }
        (&self.chrome.header_line).render(area, frame.buffer_mut());
    }

    fn draw_chat(&mut self, frame: &mut Frame, area: Rect) {
        let layout_started = Instant::now();
        if area.width == 0 || area.height == 0 {
            self.chat_draw_area = Rect::default();
            self.aux.chat_line_map.clear();
            self.chrome.perf_layout_ms = layout_started.elapsed().as_secs_f64() * 1e3;
            self.chrome.perf_selection_ms = 0.0;
            return;
        }
        let mut content_w = if self.aux.scrollbar_reserved && area.width > 1 {
            area.width - 1
        } else {
            area.width
        };
        let from_bottom = self.transcript.offset().saturating_sub(self.last_tail_len);
        let mut resize_anchor = (content_w != self.last_content_w && from_bottom > 0)
            .then(|| self.transcript.anchor_at(from_bottom))
            .flatten();
        self.transcript.set_width(content_w);
        let mut tail_len = self.rebuild_tail(content_w);

        let visible = area.height as usize;
        let total = self
            .transcript
            .len_exact_up_to(visible.saturating_sub(tail_len))
            + tail_len;
        let next_reserve = if total > visible && content_w == area.width && area.width > 1 {
            Some(true)
        } else if total <= visible && content_w < area.width {
            Some(false)
        } else {
            None
        };
        if let Some(reserve) = next_reserve {
            self.aux.scrollbar_reserved = reserve;
            content_w = if reserve { area.width - 1 } else { area.width };
            let from_bottom = self.transcript.offset().saturating_sub(self.last_tail_len);
            if resize_anchor.is_none() && content_w != self.last_content_w && from_bottom > 0 {
                resize_anchor = self.transcript.anchor_at(from_bottom);
            }
            self.transcript.set_width(content_w);
            tail_len = self.rebuild_tail(content_w);
        }
        if content_w == self.last_content_w {
            self.transcript
                .compensate_tail_delta(tail_len as isize - self.last_tail_len as isize);
        } else if let Some(anchor) = resize_anchor {
            let from_bottom = self.transcript.resolve_anchor(anchor);
            self.transcript.set_offset(from_bottom + tail_len);
        }
        self.last_content_w = content_w;
        self.last_tail_len = tail_len;
        self.transcript.settle_view(visible, tail_len);
        let hist_len = self.transcript.len();
        let total = hist_len + tail_len;
        if total == 0 && self.pending_approval.is_none() {
            self.aux.chat_line_map.clear();
            self.chat_draw_area = Rect::default();
            self.chrome.perf_layout_ms = layout_started.elapsed().as_secs_f64() * 1e3;
            self.chrome.perf_selection_ms = 0.0;
            if self.composer.is_empty() {
                let hint = if self.chrome.connection_started {
                    self.empty_connection_hint()
                } else {
                    "READY".into()
                };
                render_ready(
                    &hint,
                    Rect {
                        width: content_w,
                        ..area
                    },
                    frame.buffer_mut(),
                );
            }
            return;
        }
        self.transcript.clamp_offset(total.saturating_sub(visible));
        let offset = self.transcript.offset();
        let end = total - offset;
        let start = end.saturating_sub(visible);

        let sticky_rows = usize::from(offset > 0 && self.transcript.has_sticky_user(start));
        let view_end = start
            .saturating_add(visible - sticky_rows)
            .min(end.min(hist_len));
        let history_rows = view_end.saturating_sub(start);
        let tail_rows = end
            .saturating_sub(start.max(hist_len))
            .min(visible - sticky_rows - history_rows);
        let pad = area
            .height
            .saturating_sub((sticky_rows + history_rows + tail_rows) as u16);
        let draw_area = Rect {
            x: area.x,
            y: area.y + pad,
            width: content_w,
            height: area.height - pad,
        };
        self.chat_draw_area = draw_area;
        let row_at = |row: usize| Rect {
            y: draw_area.y + row as u16,
            height: 1,
            ..draw_area
        };

        if sticky_rows > 0 {
            if let Some(line) = self.transcript.sticky_user_line(start) {
                let gutter = Span::styled("❯ ", DIM);
                paint_line(frame.buffer_mut(), row_at(0), Some(&gutter), line);
            }
        }
        let selected_bi = (self.focus == Focus::Scrollback)
            .then(|| self.transcript.selected())
            .flatten();
        self.aux.chat_line_map.clear();
        self.aux
            .chat_line_map
            .extend(std::iter::repeat_n(None, sticky_rows));
        self.transcript.paint_rows(
            frame.buffer_mut(),
            Rect {
                height: history_rows as u16,
                ..row_at(sticky_rows)
            },
            start,
            view_end,
            selected_bi,
            &mut self.aux.chat_line_map,
        );
        self.aux
            .chat_line_map
            .resize(sticky_rows + history_rows + tail_rows, None);
        let tail_from = start.max(hist_len) - hist_len;
        for (row, line) in self
            .tail
            .rows(tail_from, tail_from + tail_rows)
            .enumerate()
        {
            paint_line(
                frame.buffer_mut(),
                row_at(sticky_rows + history_rows + row),
                None,
                line,
            );
        }
        self.chrome.perf_layout_ms = layout_started.elapsed().as_secs_f64() * 1e3;

        let selection_started = Instant::now();
        paint_text_selection(
            frame.buffer_mut(),
            &mut self.transcript,
            &self.aux.chat_line_map,
            draw_area,
        );
        self.chrome.perf_selection_ms = selection_started.elapsed().as_secs_f64() * 1e3;

        if total > visible && area.width > 0 {
            let max_off = total - visible;
            let from_top = max_off.saturating_sub(offset);
            let marker_y = (from_top * (area.height as usize).saturating_sub(1))
                .checked_div(max_off)
                .unwrap_or(0);
            if let Some(cell) = frame
                .buffer_mut()
                .cell_mut((area.x + area.width - 1, area.y + marker_y as u16))
            {
                cell.set_symbol("▐");
                cell.set_style(DIM);
            }
        }
    }

    fn rebuild_tail(&mut self, width: u16) -> usize {
        let t = &mut self.tail;
        let width_changed = width != t.width;
        let prose_width = width.saturating_sub(2).max(8);
        if width_changed {
            t.width = width;
            t.thinking_source.clear();
        }
        if self.stream_text.is_empty() {
            if t.stream_md.text_len() != 0 {
                t.stream_md.clear();
            }
        } else if width_changed || t.stream_md.text_len() != self.stream_text.len() {
            t.stream_md.update(&self.stream_text, prose_width);
        }

        if self.show_thinking && !self.thinking_tail.is_empty() {
            if self.thinking_tail != t.thinking_source {
                t.thinking_source = self.thinking_tail.clone();
                let raw: Vec<Line<'static>> = self
                    .thinking_tail
                    .lines()
                    .map(|l| Line::from(Span::styled(l.to_string(), theme::DIM_ITALIC)))
                    .collect();
                t.thinking_wrapped = wrap_lines(&raw, prose_width);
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
            let elapsed = self.turn_started.map_or(Duration::ZERO, |t| t.elapsed());
            let toks = self.tok_per_sec();
            let mut meta = format!(" {}", elapsed_label(elapsed));
            let silent = self
                .aux
                .reply_wait
                .map(|t| t.elapsed())
                .filter(|q| *q >= REPLY_QUIET_AFTER);
            if let Some(quiet) = silent {
                let _ = write!(meta, " · no reply text for {}s", quiet.as_secs());
            } else if toks > 0.0 {
                let _ = write!(meta, " · {toks:.0} tok/s");
            }
            if silent.is_none() && self.thinking_chars > 0 && self.stream_text.is_empty() {
                meta.push_str(if self.show_thinking {
                    " · thinking (ctrl+t to hide)"
                } else {
                    " · thinking (ctrl+t to peek)"
                });
            }
            meta.push_str(" · esc to cancel");
            self.tail.status.push(Line::from(vec![
                Span::styled(SPINNER[self.spinner_i].to_string(), ACCENT),
                Span::styled(meta, DIM),
            ]));
        }
        self.tail.len()
    }

    fn tok_per_sec(&self) -> f64 {
        let secs = self.first_token.map_or(0.0, |t| t.elapsed().as_secs_f64());
        if secs < 0.5 {
            0.0
        } else {
            (self.stream_chars as f64 / 4.0) / secs
        }
    }

    fn draw_status(&mut self, frame: &mut Frame, area: Rect) {
        // Read mode before locking settings (approval_mode also locks settings).
        let mode = self.approval_mode();
        if self.dirty.chrome
            || self.chrome.status_width != Some(area.width)
            || self.chrome.status_mode != Some(mode)
        {
            self.chrome.status_width = Some(area.width);
            self.chrome.status_mode = Some(mode);
            let approvals = mode.as_str();
            let (model, effort) = {
                let s = self.settings();
                (s.model.clone(), s.reasoning_effort)
            };
            let width = area.width as usize;
            let hint = self.status_hint();
            let left = if hint.is_empty() {
                String::new()
            } else {
                format!(" {hint}")
            };
            let short_model = extensions::short_model(&model);
            let billed = self
                .chrome
                .chatgpt_account
                .as_ref()
                .map(|a| format!("Using ChatGPT plan ({a}) · {short_model}"));
            let short_model = billed.as_deref().unwrap_or(short_model);
            let with_effort = effort.map(|l| format!("{short_model} · {}", l.as_str()));
            let short_model = with_effort.as_deref().unwrap_or(short_model);
            let right = match width {
                100.. => wide_status_right(
                    short_model,
                    self.aux.budget,
                    self.cache_pct,
                    approvals,
                    width,
                ),
                78..=99 => match self.aux.budget {
                    Some((used, total)) => {
                        format!("{short_model}  {}%  {approvals} ", budget_pct(used, total))
                    }
                    None => format!("{short_model}  {approvals} "),
                },
                54..=77 => format!("{short_model}  {approvals} "),
                0..=3 => String::new(),
                _ => format!(
                    "{} ",
                    clip(
                        short_model,
                        width.saturating_sub(1).min(width.saturating_div(2).max(8))
                    )
                ),
            };
            let right_len = text::width(&right).min(width);
            let left = clip(&left, width.saturating_sub(right_len + 1));
            let padding = width.saturating_sub(text::width(&left) + right_len);
            self.chrome.status_line = Line::from(vec![
                Span::styled(left, DIM),
                Span::raw(" ".repeat(padding)),
                Span::styled(right, DIM),
            ]);
        }
        (&self.chrome.status_line).render(area, frame.buffer_mut());
    }

    fn status_hint(&self) -> std::borrow::Cow<'static, str> {
        let hint: &'static str = if self.composer.has_selection() {
            "ctrl+c copy selection · esc clear"
        } else if self.transcript.has_text_selection() {
            if self.focus == Focus::Scrollback {
                "y copy selection · esc clear"
            } else {
                "ctrl+c copy selection · esc clear"
            }
        } else if self.pending_approval.is_some() {
            approval_keys::status_hint(self.approval_keys.step())
        } else if self.history_search.is_some() {
            "↑↓ pick · enter insert · esc close"
        } else if self.scroll_search.is_some() {
            "↑↓ match · enter jump · esc close"
        } else if self.completion.is_some() {
            "↑↓ select · enter/tab accept · esc close"
        } else if self.focus == Focus::Scrollback {
            "j/k block · enter fold · y copy · p to prompt"
        } else if self.transcript.offset() > 0 {
            let unread = self.transcript.unread();
            if unread > 0 {
                return format!("↓ {unread} new · esc follow · pgup/pgdn scroll").into();
            }
            "pgup/pgdn scroll · esc follow"
        } else if self.running && !self.compacting && self.steers_next() {
            "enter steer · esc cancel"
        } else if self.running {
            "enter queue · esc cancel"
        } else if self.chrome.quit_armed {
            "ctrl+c again to quit"
        } else {
            "/help keys and commands · shift+tab effort"
        };
        hint.into()
    }
}

pub(crate) fn note_lines<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<Line<'static>> {
    lines
        .into_iter()
        .enumerate()
        .map(|(i, line)| {
            Line::from(vec![
                Span::styled(if i == 0 { "• " } else { "  " }, ACCENT),
                Span::styled(line.to_string(), theme::DIM_ITALIC),
            ])
        })
        .collect()
}

fn single_line_paste(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c, '\u{2028}' | '\u{2029}'))
        .collect()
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

fn command_parts(command: &str) -> (&str, &str) {
    let command = command.trim();
    let head_end = command.find(char::is_whitespace).unwrap_or(command.len());
    (&command[..head_end], command[head_end..].trim())
}

fn render_ready(text: &str, area: Rect, buf: &mut ratatui::buffer::Buffer) {
    if area.width < 5 || area.height == 0 {
        return;
    }
    Paragraph::new(Line::from(Span::styled(text.to_string(), DIM)))
        .wrap(ratatui::widgets::Wrap { trim: true })
        .render(area, buf);
}

fn model_selection(
    current: &config::Settings,
    provider: Option<String>,
    model: String,
) -> config::Settings {
    let mut next = current.clone();
    next.provider = provider;
    next.model = model;
    next
}

fn note_body(text: &str) -> &str {
    let text = text.trim();
    text.strip_prefix('[')
        .and_then(|body| body.strip_suffix(']'))
        .unwrap_or(text)
}

const GATE_REFUSED: &str = "it refused the latest end of a turn in this session";

const HABITS: &[(&[&str], &str)] = &[
    (&["undo"], "/diff lists the files the edit and write tools changed; /rewind <turn> rewinds the conversation, not files, to the end of a turn"),
    (&["sessions", "history"], "/resume lists this project's sessions"),
    (&["config", "settings"], "settings live in ~/.openmax/settings.json, and openmax --spec settings describes each one"),
    (&["hooks"], "hooks are files in .openmax/hooks/ (openmax --check lists them); /gate <check> installs a completion gate there"),
];

const HELP_KEYS: &[(&str, &str)] = &[
    ("enter", "send · shift+enter or alt+enter for a newline"),
    (
        "enter while working",
        "steer the turn: the message joins it before its next request",
    ),
    ("tab", "focus conversation ↔ composer"),
    (
        "shift+tab",
        "raise reasoning effort for this session · /effort saves",
    ),
    (
        "↑↓ / j k in history",
        "select a block · enter fold · y copy",
    ),
    (
        "[ ] in history",
        "jump to previous or next user turn (shift+↑↓ too)",
    ),
    ("g / G in history", "top of scrollback · follow latest"),
    ("/ at the start", "command menu · tab or enter completes"),
    ("@", "mention a project file (fuzzy search)"),
    ("ctrl+r", "search this project's prompt history"),
    ("ctrl+f", "find in conversation"),
    ("n / N after find", "next or previous match in scrollback"),
    ("esc", "follow latest · cancel turn · return to composer"),
    (
        "wheel · pgup/pgdn",
        "scroll the conversation · over the prompt, the draft",
    ),
    (
        "click in the prompt",
        "put the cursor there in a wrapped draft",
    ),
    (
        "mouse drag",
        "select text · ctrl+c copies (y too in the conversation)",
    ),
    ("double / triple click", "select the word · the whole line"),
    (
        "paste",
        "always lands in the prompt, even under an approval or a picker",
    ),
    (
        "approval card",
        "y allow once · a, then y, auto for project · n or esc deny",
    ),
    (
        "typing under a card",
        "goes to the prompt; a key answers after a 300 ms pause",
    ),
    (
        "ctrl+o / o",
        "expand a [pasted #N] under the cursor, else the last tool block",
    ),
    (
        "in /resume",
        "type to filter · ctrl+d or del, then enter, deletes",
    ),
    ("ctrl+t", "show or hide model thinking"),
    (
        "ctrl+c",
        "clear prompt; press again to quit (during a turn, cancel)",
    ),
    (
        "/<template> [args]",
        "run a prompt template from .agents/prompts/<name>.md",
    ),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Presence {
    #[default]
    Idle,
    Working,
    NeedsApproval,
}

fn budget_pct(used: usize, total: usize) -> u32 {
    (used as f64 / total.max(1) as f64 * 100.0) as u32
}

fn wide_status_right(
    short_model: &str,
    budget: Option<(usize, usize)>,
    cache_pct: Option<u8>,
    approvals: &str,
    width: usize,
) -> String {
    let mut tail = String::new();
    if let Some((used, total)) = budget {
        let _ = write!(tail, "  ctx {}%", budget_pct(used, total));
    }
    if let Some(cache) = cache_pct {
        let _ = write!(tail, "  cache {cache}%");
    }
    let _ = write!(tail, "  {approvals} ");
    format!(
        "{}{tail}",
        clip(short_model, width.saturating_sub(text::width(&tail)))
    )
}

fn project_label(project: &Path) -> String {
    project
        .file_name()
        .map_or_else(|| "openmax".into(), |n| n.to_string_lossy().into_owned())
}

fn presence_title(presence: Presence, project: &Path) -> String {
    let base = project_label(project);
    match presence {
        Presence::Idle => format!("{base} · openmax"),
        Presence::Working => format!("{base} · openmax · working"),
        Presence::NeedsApproval => format!("{base} · openmax · needs approval"),
    }
}

fn turn_end_rings(was: Presence, now: Presence, term_focus: Option<bool>) -> bool {
    was == Presence::Working && now == Presence::Idle && term_focus == Some(false)
}

fn elapsed_label(elapsed: Duration) -> String {
    let secs = elapsed.as_secs_f64();
    if secs < 10.0 {
        format!("{secs:.1}s")
    } else {
        format!("{}s", elapsed.as_secs())
    }
}

fn help_line(key: &str, description: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {key:<32} "), ACCENT),
        Span::styled(description.to_string(), DIM),
    ])
}

fn history_search_lines(
    query: &str,
    selected: usize,
    items: &[String],
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = search_lines(
        "history…",
        query,
        None,
        selected,
        items.len(),
        width,
        |i, max| clip_inline(&items[i], max),
    );
    if items.len() > SEARCH_ROWS {
        lines.push(Line::from(Span::styled(
            format!("  … {} more (keep typing)", items.len() - SEARCH_ROWS),
            theme::DIM_ITALIC,
        )));
    }
    lines
}

fn scroll_search_lines(
    query: &str,
    selected: usize,
    matches: &[usize],
    transcript: &Transcript,
    previews: &mut HashMap<usize, String>,
    width: u16,
) -> Vec<Line<'static>> {
    let count = if matches.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", selected + 1, matches.len())
    };
    search_lines(
        "find in conversation…",
        query,
        Some(count),
        selected,
        matches.len(),
        width,
        |i, max| {
            let bi = matches[i];
            let preview = previews.entry(bi).or_insert_with(|| {
                transcript
                    .block_preview(bi, query)
                    .unwrap_or_else(|| format!("block {bi}"))
                    .replace('\n', " ")
            });
            clip(preview, max)
        },
    )
}

const SEARCH_ROWS: usize = 6;

fn search_lines(
    placeholder: &str,
    query: &str,
    count: Option<String>,
    selected: usize,
    total: usize,
    width: u16,
    mut row: impl FnMut(usize, usize) -> String,
) -> Vec<Line<'static>> {
    let mut header = vec![
        Span::styled("⌕ ", ACCENT),
        if query.is_empty() {
            Span::styled(placeholder.to_string(), theme::DIM_ITALIC)
        } else {
            Span::styled(query.to_string(), Style::default())
        },
    ];
    if let Some(count) = count {
        header.push(Span::raw("  "));
        header.push(Span::styled(count, DIM));
    }
    let mut lines = vec![Line::from(header)];
    if total == 0 {
        lines.push(Line::from(Span::styled("  no matches", theme::DIM_ITALIC)));
        return lines;
    }
    let visible = total.min(SEARCH_ROWS);
    let first = selected.saturating_sub(visible - 1).min(total - visible);
    for i in first..first + visible {
        let (marker, style) = if i == selected {
            let accent = ACCENT;
            (
                Span::styled("▸ ", accent),
                accent.add_modifier(Modifier::BOLD),
            )
        } else {
            (Span::raw("  "), DIM)
        };
        lines.push(Line::from(vec![
            marker,
            Span::styled(row(i, (width as usize).saturating_sub(4)), style),
        ]));
    }
    lines
}

fn draw_composer(
    frame: &mut Frame,
    area: Rect,
    composer: &mut Composer,
    focused: bool,
    cursor: bool,
) -> Rect {
    if area.height >= 3 {
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(if focused {
                theme::ACCENT
            } else {
                theme::BORDER
            }));
        let inner = block.inner(area);
        block.render(area, frame.buffer_mut());
        let (lines, cx, cy) = composer.render(inner.width, inner.height);
        Paragraph::new(lines).render(inner, frame.buffer_mut());
        if cursor {
            frame.set_cursor_position(Position::new(inner.x + cx, inner.y + cy));
        }
        return inner;
    }
    if area.height == 0 {
        return Rect::default();
    }
    let (lines, cx, cy) = composer.render(area.width, area.height);
    let h = (lines.len() as u16).min(area.height);
    let inner = Rect {
        y: area.bottom().saturating_sub(h),
        height: h,
        ..area
    };
    Paragraph::new(lines).render(inner, frame.buffer_mut());
    if cursor && inner.width > 0 && inner.height > 0 {
        frame.set_cursor_position(Position::new(
            (inner.x + cx).min(inner.right().saturating_sub(1)),
            (inner.y + cy).min(inner.bottom().saturating_sub(1)),
        ));
    }
    inner
}

pub fn draw_shell<W: Write>(
    terminal: &mut Terminal<ShadowBackend<crate::FrameWriter<W>>>,
    project: &Path,
) -> std::io::Result<()> {
    crossterm::queue!(
        terminal.backend_mut(),
        crossterm::terminal::BeginSynchronizedUpdate
    )?;
    terminal.draw(|f| shell(f, project))?;
    crossterm::queue!(
        terminal.backend_mut(),
        crossterm::terminal::EndSynchronizedUpdate
    )?;
    terminal.backend_mut().flush()
}

fn shell(frame: &mut Frame, project: &Path) {
    let area = frame.area();
    let mut composer = Composer::blank();
    let input_h = composer
        .height(area.width.saturating_sub(2))
        .saturating_add(2)
        .max(3);
    let layout = conversation_layout(area, true, input_h, 0, 0);
    if layout.header.height > 0 {
        header_path_line(project, layout.header.width as usize)
            .render(layout.header, frame.buffer_mut());
    }
    draw_composer(frame, layout.input, &mut composer, true, true);
}

fn header_path_line(project: &Path, width: usize) -> Line<'static> {
    if width < 2 {
        return Line::default();
    }
    let home = std::env::var("HOME").ok();
    let display = home_shortened(&project.display().to_string(), home.as_deref());
    let (parent, base) = match display.rfind('/') {
        Some(i) if i + 1 < display.len() => display.split_at(i + 1),
        _ => ("", display.as_str()),
    };
    let base_w = text::width(base);
    if text::width(parent) + base_w <= width {
        Line::from(vec![
            Span::styled(parent.to_string(), DIM),
            Span::styled(base.to_string(), theme::ACCENT_BOLD),
        ])
    } else if base_w + 2 <= width {
        Line::from(vec![
            Span::styled("…/", DIM),
            Span::styled(base.to_string(), theme::ACCENT_BOLD),
        ])
    } else {
        Line::from(Span::styled(clip(base, width), theme::ACCENT_BOLD))
    }
}

fn home_shortened(path: &str, home: Option<&str>) -> String {
    match home
        .filter(|h| !h.is_empty() && *h != "/")
        .and_then(|h| path.strip_prefix(h))
    {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

fn leftover_block(left: &[crate::leftover::Left]) -> Vec<Line<'static>> {
    if left.is_empty() {
        return Vec::new();
    }
    let mut block = vec![Line::from(Span::styled(
        "  still running, started by this run's commands".to_string(),
        theme::ACCENT_BOLD,
    ))];
    block.extend(
        left.iter()
            .map(|p| kv(&format!("  {}", p.pid), &crate::leftover::describe(p))),
    );
    block.push(kv("  stop", &crate::leftover::stop_command(left)));
    block
}

fn kv(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {k:<11}"), ACCENT),
        Span::raw(v.to_string()),
    ])
}

fn counts_are_an_upper_bound(content: &str) -> bool {
    content
        .lines()
        .next()
        .is_some_and(|l| l.ends_with(" · counts are an upper bound"))
}

fn changed_path(content: &str) -> Option<&str> {
    let line = content.lines().next()?;
    let rest = line
        .strip_prefix("wrote ")
        .or_else(|| line.strip_prefix("edited "))?;
    Some(&rest[..rest.rfind(" (+")?]).filter(|p| !p.is_empty())
}

fn parse_change_counts(content: &str) -> Option<(usize, usize)> {
    let line = content.lines().next()?;
    let rest = &line[line.rfind("(+")? + 2..];
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    let added = rest[..digits].parse().ok()?;
    let rest = rest[digits..].strip_prefix(" −")?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    let removed = rest[..end].parse().ok()?;
    rest[end..].strip_prefix(')')?;
    Some((added, removed))
}

fn truncate_replay_output(output: &str) -> String {
    let mut it = output.lines();
    let head: Vec<&str> = it.by_ref().take(10).collect();
    if it.next().is_some() {
        format!("{}\n…", head.join("\n"))
    } else {
        output.to_string()
    }
}

fn paint_text_selection(
    buffer: &mut ratatui::buffer::Buffer,
    transcript: &mut Transcript,
    line_map: &[Option<RowRef>],
    area: Rect,
) {
    for (row, painted) in line_map.iter().copied().enumerate() {
        let Some((start_col, end_col)) = painted
            .and_then(|at| transcript.line_of(at))
            .and_then(|idx| transcript.selection_columns(idx))
        else {
            continue;
        };
        let max_col = end_col.min(area.width as usize);
        for col in start_col.min(max_col)..max_col {
            if let Some(cell) = buffer.cell_mut((area.x + col as u16, area.y + row as u16)) {
                cell.set_bg(theme::SELECT);
            }
        }
    }
}

fn approval_body_line(detail: &str, env: &[String], width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0;
    if !env.is_empty() {
        let text = clip(&format!("receives env: {}", env.join(", ")), width);
        used = text::width(&text);
        spans.push(Span::styled(text, theme::WARN_BOLD));
    }
    if !detail.is_empty() && used < width {
        let sep = if used > 0 { "  " } else { "" };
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
    summary: &str,
    detail: &str,
    env: &[String],
    width: u16,
    height: u16,
) -> Vec<Line<'static>> {
    if height == 0 {
        return Vec::new();
    }
    if height == 1 {
        return vec![approval_keys::choice_line(step)];
    }
    let width = width as usize;
    let body = if detail.is_empty() { summary } else { detail };
    let mut lines = Vec::new();
    if !env.is_empty() && height == 2 {
        lines.push(approval_body_line(body, env, width));
    } else {
        let label = tool_card::human_name(name);
        let room = width.saturating_sub(text::width(&label) + 2);
        lines.push(Line::from(vec![
            Span::styled(format!("{label}  "), theme::WARN_BOLD),
            Span::raw(clip(summary, room)),
        ]));
        if height >= 3 {
            lines.push(approval_body_line(body, env, width));
        }
        if height >= 4 {
            lines.push(approval_keys::hint_line(step, width));
        }
    }
    lines.push(approval_keys::choice_line(step));
    lines
}

fn approval_env_wrap(env: &[String], width: usize) -> Vec<String> {
    if env.is_empty() || width == 0 {
        return Vec::new();
    }
    wrap_str_preserving(&format!("receives env: {}", env.join(", ")), width)
}

fn wrap_str_preserving(s: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![s.to_string()];
    }
    let (mut lines, mut cur, mut cur_len) = (Vec::new(), String::new(), 0usize);
    for word in s.split(' ') {
        let wlen = text::width(word);
        let sep = usize::from(!cur.is_empty());
        if cur_len + sep + wlen <= width {
            if sep == 1 {
                cur.push(' ');
            }
            cur.push_str(word);
            cur_len += sep + wlen;
            continue;
        }
        if !cur.is_empty() {
            lines.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        if wlen <= width {
            cur.push_str(word);
            cur_len = wlen;
        } else {
            for g in word.graphemes(true) {
                let gw = text::width(g);
                if cur_len + gw > width && !cur.is_empty() {
                    lines.push(std::mem::take(&mut cur));
                    cur_len = 0;
                }
                cur.push_str(g);
                cur_len += gw;
            }
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// What a write to `path` in `project` replaces, for the card that asks
/// about it: a file's lines, or its size where it is too large to count.
fn replaced_by_a_write(project: &Path, path: &str) -> Option<String> {
    const COUNTED: u64 = 4 << 20;
    let at = project.join(path.trim());
    let meta = match std::fs::metadata(&at) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some("new file".into()),
        // What cannot be looked at is not described.
        Err(_) => return None,
    };
    if !meta.is_file() {
        return None;
    }
    if meta.len() > COUNTED {
        return Some(format!("replaces {} MiB", meta.len() >> 20));
    }
    let held = std::fs::read(&at).ok()?;
    let lines = held.iter().filter(|byte| **byte == b'\n').count() + usize::from(held.last().is_some_and(|byte| *byte != b'\n'));
    Some(match lines {
        0 => "replaces an empty file".into(),
        1 => "replaces 1 line".into(),
        lines => format!("replaces {lines} lines"),
    })
}

fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

fn is_shift_tab(key: &KeyEvent) -> bool {
    key.code == KeyCode::BackTab
        || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))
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
                1 => app.transcript.push_assistant(crate::ui::markdown::render(&format!(
                    "Reply {i} **md** wrapping:\n\n- a\n- b\n\n```rust\nlet v = f(x);\n```"
                ))),
                2 => {
                    let ok = i % 8 == 2;
                    let c = crate::ui::tool_card::tool_block("bash", "cargo test", ok, &out, None);
                    app.transcript.push_tool(c, out.clone(), ok);
                }
                _ => app.transcript.push(vec![Line::from(format!("history line {i}"))]),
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
    fn btxt(b: &Buffer) -> String { rows(b).join("\n") }
    fn ltxt(l: &Line<'_>) -> String { l.spans.iter().map(|s| s.content.as_ref()).collect() }
    fn key(c: KeyCode) -> KeyEvent { KeyEvent::new(c, KeyModifiers::NONE) }
    fn mev(kind: MouseEventKind, column: u16, row: u16) -> TermEvent {
        TermEvent::Mouse(MouseEvent { kind, column, row, modifiers: KeyModifiers::NONE })
    }
    /// Submits as Enter does, then settles the turn start it set off, as the event loop would next.
    async fn sub(a: &mut App, s: &str) {
        a.handle_submit(s.into()).await.unwrap();
        a.settle_starts().await;
    }
    async fn press(a: &mut App, k: KeyEvent) { a.on_key(k).await.unwrap(); }
    async fn te(a: &mut App, e: TermEvent) { a.on_term_event(e).await.unwrap(); }
    async fn drag(a: &mut App, from: u16, to: u16, row: u16) {
        te(a, mev(MouseEventKind::Down(MouseButton::Left), from, row)).await;
        te(a, mev(MouseEventKind::Drag(MouseButton::Left), to, row)).await;
        te(a, mev(MouseEventKind::Up(MouseButton::Left), to, row)).await;
    }
    fn ap_ev(id: &str, name: &str, detail: &str, env: Vec<String>) -> AgentEvent {
        AgentEvent::ApprovalRequest {
            approval_id: id.into(), name: name.into(), summary: name.into(), detail: detail.into(),
            reason: "gate".into(), source_path: String::new(), source_sha: String::new(), env,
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
            id: id.into(), kind: "function".into(), extra_content: None,
            function: ToolCallFunction { name: name.into(), arguments: args.into() },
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
                if done { return; }
            }
        };
        tokio::time::timeout(Duration::from_secs(30), wait).await.unwrap();
    }

    #[tokio::test]
    async fn session_reset_rewind_fork_ghosts_and_damaged_index() {
        let (mut app, dir) = app_fixture();
        (app.session_id, app.running, app.compacting) = (Some("old".into()), true, true);
        app.queued = vec!["q1".into(), "q2".into()];
        app.reset_for_new_session();
        assert!(!app.running && !app.compacting && app.composer.text() == "q1\nq2");

        let core = app.core.clone();
        let parent = sessions::create(&core, dir.display().to_string()).unwrap().id;
        sessions::attach(&core, &parent).unwrap();
        let h = vec![
            ChatMessage::system("r"),
            ChatMessage { harness_note: true, ..ChatMessage::user("[policy: auto]") },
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
        assert_eq!(sessions::meta(&core, &grand).unwrap().forked_from.unwrap().parent_id, child);
        assert_eq!(sessions::load_messages(&core, &parent).unwrap().unwrap().len(), h.len());

        sub(&mut app, "/resume").await;
        press(&mut app, KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)).await;
        press(&mut app, key(KeyCode::Enter)).await;
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(ReasoningEffort::Low));

        let empty = sessions::create(&core, dir.display().to_string()).unwrap().id;
        app.session_id = Some(empty.clone());
        fs::create_dir_all(sessions::messages_display(&core, &empty)).unwrap();
        sub(&mut app, "/rewind").await;
        assert!(app.transcript.export_text().contains("could not read the session history:"));
        let _ = fs::remove_dir_all(dir);

        let dir = crate::test_temp_dir("openmax-app-ghost");
        let (core, mut rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let mut app = App::new(core.clone(), dir.clone(), mpsc::unbounded_channel().0);
        let pk = dir.display().to_string();
        let ids = |c: &Arc<Core>| sessions::list(c, &pk).unwrap().into_iter().map(|m| m.id).collect::<Vec<_>>();

        sub(&mut app, "hi").await;
        let s1 = app.session_id.clone().unwrap();
        sub(&mut app, "/new").await;
        settle(&mut app, &mut rx, &s1).await;
        assert!(ids(&core).is_empty() && !core.data_dir.join(format!("sessions/{s1}.lock")).exists());

        let kept = sessions::create(&core, pk.clone()).unwrap().id;
        let cont = super::Args { continue_session: true, session: None, prompt: None, quit: Default::default() };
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
        assert_eq!(paint_pacing(s1, t0, false, None, Wake::Input, false), Paint::Now);
        assert_eq!(paint_pacing(s1, t0, false, None, Wake::Other, true), Paint::At(t0 + AGENT_DRAW_INTERVAL));
        assert_eq!(paint_pacing(s1, t0, true, None, Wake::Other, true), Paint::At(t0 + MIN_DRAW_INTERVAL));
        let st = s1 + Duration::from_millis(10);
        assert_eq!(paint_pacing(s1, t0, false, Some(st), Wake::Input, false), Paint::At(st));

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
        u |= app.on_input(mev(MouseEventKind::Down(MouseButton::Right), 1, 1)).await.unwrap();
        assert!(!app.dirty.any() && !u);
        assert!(app.on_input(TermEvent::Key(key(KeyCode::Char('x')))).await.unwrap());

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
            fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
        }
        let writes = Writes::default();
        let mk = |cap| {
            let w = crate::FrameWriter::new(writes.clone(), cap);
            let b = crate::ui::screen::ShadowBackend::fixed(w, Size::new(80, 24), true);
            let vp = Viewport::Fixed(Rect::new(0, 0, 80, 24));
            Terminal::with_options(b, TerminalOptions { viewport: vp }).unwrap()
        };
        let mut term = mk(256 * 1024);
        for (focus, cur) in [(Focus::Composer, "\x1b[?25h"), (Focus::Scrollback, "\x1b[?25l")] {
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
            core.set_project_approval_mode(&d1, ApprovalMode::Readonly).unwrap();
            core.set_project_approval_mode(&d2, ApprovalMode::Ask).unwrap();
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
        let sts = [key(KeyCode::BackTab), KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT)];
        assert!(sts.iter().all(is_shift_tab) && !is_shift_tab(&key(KeyCode::Tab)));
        for st in sts {
            let (mut app, dir) = app_fixture();
            app.core.set_project_approval_mode(&app.project, ApprovalMode::Auto).unwrap();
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
            Core::new(dir.clone()).unwrap().0.set_project_approval_mode(&proj, stricter).unwrap();
            for _ in 0..2 { press(&mut app, key(KeyCode::BackTab)).await; }
            assert_eq!(app.core.approval_mode(&proj), stricter);
            assert_eq!(Core::new(dir.clone()).unwrap().0.approval_mode(&proj), stricter);
            let _ = fs::remove_dir_all(dir);
        }

        let (mut app, dir) = app_fixture();
        sub(&mut app, "/permissions auto").await;
        app.persist_model_selection(Some("a".into()), "m".into());
        assert_eq!(config::load(&dir).unwrap().approval_mode, ApprovalMode::Ask);
        sub(&mut app, "/approvals readonly").await;
        assert_eq!(Core::new(dir.clone()).unwrap().0.approval_mode(&app.project), ApprovalMode::Readonly);
        app.core.set_project_approval_mode(&app.project, ApprovalMode::Ask).unwrap();
        app.pending_approval = Some(("id".into(), "bash".into(), "s".into(), "d".into(), vec![]));
        render_app(&mut app, 60, 20);
        // A sentence that begins with the letter that asks to widen the project does not go on to confirm it.
        app.approval_keys.settle();
        press(&mut app, key(KeyCode::Char('a'))).await;
        assert_eq!(app.approval_keys.step(), approval_keys::Step::ConfirmAuto);
        for ch in "lso".chars() {
            press(&mut app, key(KeyCode::Char(ch))).await;
        }
        assert_eq!((app.approval_keys.step(), app.composer.text().as_str()), (approval_keys::Step::Choose, "lso"));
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
        assert!(wide.into_iter().flatten().all(|h| rect_contains(h, h.x, h.y) && !rect_contains(h, h.right(), h.y)));
        assert!(approval_keys::hit_regions(approval_keys::Step::Choose, Rect::new(0, 0, 12, 1))[1].is_none());

        app.composer.load("keep draft");
        let long = "AWS_SESSION_TOKEN_THAT_IS_DELIBERATELY_LONGER_THAN_THE_CARD_IS_WIDE";
        app.on_agent_event(ap_ev("a1", "deploy", "./deploy.sh", vec!["DEPLOY_TOKEN".into(), long.into()]));
        let flat = btxt(&render_app(&mut app, 40, 20)).replace(['\n', ' ', '│'], "");
        assert!(flat.contains("DEPLOY_TOKEN") && flat.contains(long) && app.approval_grant_fully_shown);
        app.on_agent_event(AgentEvent::ApprovalSettled { approval_id: "a1".into(), outcome: "ok".into() });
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
        assert_eq!((buf[(2, 0)].bg, buf[(7, 0)].bg), (theme::SELECT, ratatui::style::Color::Reset));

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
        press(&mut app, KeyEvent::new(KeyCode::Char('C'), KeyModifiers::CONTROL | KeyModifiers::SHIFT)).await;
        assert!(!app.chrome.quit_armed);
        press(&mut app, cc).await;
        assert!(app.chrome.quit_armed && app.composer.text().is_empty());

        app.transcript.set_width(58);
        for i in 0..40 { app.transcript.push_user(vec![Line::from(format!("turn {i}"))]); }
        app.composer.load(&(0..20).map(|i| format!("l{i}\n")).collect::<String>());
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
            let line = (0..10).map(|w| format!("w{b:04}x{w:02}abcdefg")).collect::<Vec<_>>().join(" ");
            app.transcript.push_user(vec![Line::from(line)]);
        }
        for step in 0u16..6 {
            let painted = render_app(&mut app, 29, 30);
            let a = app.chat_draw_area;
            for _ in 0..1 + step % 3 { te(&mut app, mev(MouseEventKind::ScrollUp, a.x, a.y)).await; }
            let row = a.y + 1 + (step * 7) % (a.height - 1);
            let (from, to) = (a.x + 2, a.x + 11);
            drag(&mut app, from, to, row).await;
            let shown: String = (from..=to).map(|x| painted[(x, row)].symbol()).collect();
            assert_eq!(app.transcript.selected_text().unwrap_or_default(), shown.trim());
            app.transcript.clear_text_selection();
        }
        let _ = fs::remove_dir_all(dir);

        let (mut app, dir) = app_fixture();
        app.insert_user_block("blocked");
        app.aux.pending_submit = Some("blocked".into());
        app.on_agent_event(AgentEvent::HookFailed {
            hook: "l".into(), event: "user_prompt_submit".into(), detail: "notice 0".into(),
        });
        let painted = render_app(&mut app, 80, 20);
        app.on_agent_event(AgentEvent::Done { stop_reason: "blocked".into() });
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
        app.on_agent_event(AgentEvent::Token { text: "half".into() });
        app.on_agent_event(AgentEvent::Retry { attempt: 2, max_attempts: 3, reason: "cut".into() });
        assert!(app.thinking_tail.is_empty() && app.stream_text.is_empty());
        app.on_agent_event(AgentEvent::Refrozen {
            tools: 1, skills: 0, changes: vec!["x.toml".into()],
            runs: vec![("notes".into(), "'./notes.sh' 'a\nb\x1b[2J'".into())],
        });
        let rf = btxt(&render_app(&mut app, 120, 20));
        assert!(rf.contains("tool notes runs: './notes.sh' 'a b [2J'"));

        app.stream_text = "stale".into();
        app.rebuild_tail(40);
        app.on_agent_event(AgentEvent::MessageDone { text: "canonical".into() });
        assert_eq!(app.transcript.last_assistant_text().as_deref(), Some("canonical"));
        app.running = false;
        let (mut oracle, odir) = app_fixture();
        for (text, w) in [("intro\n```rust\nlet a = 1;", 48), ("intro\n```rust\nlet a = 1;\n```\ndone", 28)] {
            (app.stream_text, oracle.stream_text, oracle.tail.width) = (text.into(), text.into(), 0);
            app.rebuild_tail(w);
            oracle.rebuild_tail(w);
            assert!(app.tail.rows(0, usize::MAX).eq(oracle.tail.rows(0, usize::MAX)));
        }
        let _ = fs::remove_dir_all(odir);

        let ep = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        app.core.settings.lock().unwrap().base_url = format!("http://{}/v1", ep.local_addr().unwrap());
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
        app.on_agent_event(AgentEvent::SteerAccepted { text: "steer".into() });
        assert!(app.queued.is_empty() && app.transcript.pop_last_user());
        (app.queued, app.aux.steered) = (vec!["s".into(), "tail".into()], 1);
        app.composer.load("d");
        app.on_agent_event(AgentEvent::SteerBlocked { text: "s".into(), reason: "no".into() });
        assert_eq!(app.composer.text(), "s\nd");
        app.on_agent_event(AgentEvent::Done { stop_reason: "stop".into() });
        assert!(app.flush_queue && app.queued == ["tail"]);

        let manifest = dir.join(".openmax/hooks/done-gate.toml");
        app.left_running = vec!["left".into()];
        app.core.running.lock().unwrap().insert("left".into());
        app.slash("gate cargo test").await;
        assert!(!manifest.exists());
        app.core.running.lock().unwrap().clear();
        app.left_running.clear();
        (app.running, app.queued, app.session_id, app.chrome.gate_change) = (false, Vec::new(), None, true);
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
        let task = tokio::spawn(async move { let _tx = tx; std::future::pending::<()>().await; });
        drop(super::TerminalInput {
            task, ready: tokio::sync::oneshot::channel().1, events: mpsc::unbounded_channel().1,
        });
        assert!(tokio::time::timeout(Duration::from_secs(1), stopped).await.unwrap().is_err());

        let next = model_selection(&config::Settings::default(), Some("or".into()), "or/v/m".into());
        app.core.save_settings(&next).unwrap();
        assert_eq!(config::load(&dir).unwrap().model, "or/v/m");
        let pjson = json!({"providers":{"fx":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"one","context_tokens":16384}]}}});
        fs::write(dir.join("providers.json"), pjson.to_string()).unwrap();
        sub(&mut app, "/provider fx").await;
        assert_eq!(app.core.settings.lock().unwrap().model, "one");
        (app.session_id, app.running) = (Some("s1".into()), false);
        app.composer.load("draft");
        sub(&mut app, "/login fx").await;
        assert_eq!(app.chrome.setup_request.take(), Some((crate::setup::Action::Login, Some("fx".into()))));
        assert_eq!((app.session_id.as_deref(), app.composer.text().as_str()), (Some("s1"), "draft"));
        app.composer.load("/provider");
        app.sync_completion();
        press(&mut app, key(KeyCode::Enter)).await;
        assert!(app.mode == Mode::ModelPicker);

        assert_eq!(parse_change_counts("wrote notes.md (+3 −0)"), Some((3, 0)));
        assert_eq!(parse_change_counts("odd (+x −1)"), None);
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
        ];
        let msgs = [
            ChatMessage::user("go"), th, ChatMessage::assistant(Some(String::new()), Some(calls)),
            ChatMessage::tool("c1", "1 (+9 −0)"), ChatMessage::tool("c2", &to),
            ChatMessage::tool("c3", format!("{to}\nprobe continues")),
            ChatMessage::tool("c4", "wrote notes.md (+3 −0)"),
        ];
        sessions::save_messages(&a2.core, &meta.id, &msgs, &mut 0, false);
        a2.replay(&meta.id);
        let text = btxt(&render_app(&mut a2, 100, 40));
        assert!(text.contains("CHANGELOG.md") && !text.contains("+9") && !text.contains("hidden"));
        assert!(text.contains("timed out with no response") && !text.contains("probe continues"));
        assert!(text.contains("+3"));
        a2.slash("export out.md").await;
        assert!(fs::read_to_string(a2.project.join("out.md")).unwrap().contains("probe continues"));

        let (mut a3, d3) = app_fixture();
        a3.core.settings.lock().unwrap().model = "p/m".into();
        let proj = a3.project.clone();
        for (w, h) in [(96, 18), (64, 4), (1, 1)] {
            let mut t1 = Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut t2 = Terminal::new(TestBackend::new(w, h)).unwrap();
            t1.draw(|f| a3.draw(f)).unwrap();
            t2.draw(|f| super::shell(f, &proj)).unwrap();
            assert_eq!(t1.get_cursor_position().unwrap(), t2.get_cursor_position().unwrap());
            let ih = crate::input::Composer::blank().height(w.saturating_sub(2)).saturating_add(2).max(3);
            let lay = conversation_layout(Rect::new(0, 0, w, h), true, ih, 0, 0);
            for y in 0..h {
                for x in 0..w {
                    let blank = (lay.status.height > 0 && y == lay.status.y)
                        || (lay.chat.y..lay.chat.bottom()).contains(&y);
                    let want = if blank { &ratatui::buffer::Cell::default() } else { &t1.backend().buffer()[(x, y)] };
                    assert_eq!(&t2.backend().buffer()[(x, y)], want);
                }
            }
        }
        let _ = (fs::remove_dir_all(dir), fs::remove_dir_all(d2), fs::remove_dir_all(d3));
    }

    #[tokio::test]
    async fn titles_bells_and_copies_stay_out_of_test_output() {
        const CHILD: &str = "OPENMAX_TEST_OUT_OF_BAND_WRITES";
        if std::env::var_os(CHILD).is_none() {
            let args = ["--exact", "app::tests::titles_bells_and_copies_stay_out_of_test_output", "--color", "never"];
            let c = std::process::Command::new(std::env::current_exe().unwrap())
                .args(args).env(CHILD, "1").output().unwrap();
            assert!(c.status.success() && !c.stdout.iter().any(|b| matches!(b, 0x1b | 0x07)));
            return;
        }
        let (mut app, dir) = app_fixture();
        app.on_focus_change(false);
        app.on_agent_event(ap_ev("a1", "write_file", "", vec![]));
        assert_eq!(app.chrome.presence, Presence::NeedsApproval);
        app.on_agent_event(AgentEvent::ApprovalSettled { approval_id: "a1".into(), outcome: "ok".into() });
        app.on_agent_event(AgentEvent::Done { stop_reason: "stop".into() });
        app.transcript.set_width(40);
        app.transcript.push_assistant(vec![Line::from("answer")]);
        app.focus = Focus::Scrollback;
        press(&mut app, key(KeyCode::Char('y'))).await;
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn overflow_rewrap_pinning_allocations_and_lazy_vs_eager() {
        let (mut app, dir) = app_fixture();
        for i in 0..30 { app.transcript.push(vec![Line::from(format!("history line {i:02} padded to wrap"))]); }
        assert!(rows(&render_app(&mut app, 40, 6)).iter().any(|r| r.contains('▐')));
        let settled = app.transcript.rewraps;
        for i in 0..5 {
            app.on_agent_event(AgentEvent::MessageDone { text: format!("reply {i}") });
            render_app(&mut app, 40, 6);
        }
        assert_eq!(app.transcript.rewraps, settled);
        assert!(rows(&render_app(&mut app, 40, 120)).iter().all(|r| !r.contains('▐')));
        assert_eq!(app.transcript.rewraps, settled + 1);

        render_app(&mut app, 40, 10);
        app.transcript.scroll_up(20);
        let top = |r: &[String]| r.iter().find(|l| l.contains("history line")).cloned().unwrap();
        let bot = |r: &[String]| {
            r.iter().rev().find_map(|l| l.find("history line").map(|i| l[i..i + 15].to_string())).unwrap()
        };
        let before = rows(&render_app(&mut app, 40, 10));
        for i in 0..4 {
            app.on_agent_event(AgentEvent::Token { text: format!("stream {i}\n") });
            render_app(&mut app, 40, 10);
        }
        assert_eq!(top(&before), top(&rows(&render_app(&mut app, 40, 10))));
        app.on_agent_event(AgentEvent::MessageDone { text: "stream 0\n".into() });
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
            for _ in 0..2 { t.draw(|f| a.draw(f)).unwrap(); a.dirty.clear(); }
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
                st = st.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
                (st >> 33) as usize % n
            };
            let steps: Vec<_> = (0..200).map(|_| (roll(22), roll(121), roll(35), roll(history + 20))).collect();
            let (mut eager, edir) = app_fixture();
            eager.transcript.eager = true;
            push_long_history(&mut eager, history);
            let mut lazies: Vec<_> = budgets.iter().map(|&b| {
                let (mut l, d) = app_fixture();
                l.transcript.wrap_budget = b;
                push_long_history(&mut l, history);
                (l, d, b)
            }).collect();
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
                13 | 14 => a.on_agent_event(AgentEvent::Token { text: format!("stream {i} wraps\n") }),
                15 => {
                    let text = a.stream_text.clone();
                    a.on_agent_event(AgentEvent::MessageDone { text });
                }
                16 => a.transcript.select_find_match(arg),
                17 => a.transcript.select_prev(),
                18 => { a.transcript.toggle_fold_selected(); }
                19 => { a.transcript.expand_last_tool(); }
                20 => { a.transcript.pop_last_user(); }
                _ => a.focus = if a.focus == Focus::Composer { Focus::Scrollback } else { Focus::Composer },
            };
            let paint = |a: &mut App, w, h| -> Vec<String> {
                rows(&render_app(a, w, h)).into_iter().skip(1).map(|r| r.replace('▐', " ")).collect()
            };
            let (mut w, mut h) = (100u16, 30u16);
            for (i, &(op, a1, a2, a3)) in steps.iter().enumerate() {
                if op <= 1 { (w, h) = (20 + a1 as u16, 6 + a2 as u16); }
                apply(&mut eager, op, a3, i);
                let exp = paint(&mut eager, w, h);
                for (l, _, _) in &mut lazies {
                    apply(l, op, a3, i);
                    assert_eq!(paint(l, w, h), exp, "seed={seed} step={i} op={op}");
                }
            }
            for (l, d, b) in lazies {
                if b.is_some() { assert!(l.transcript.dropped_wraps > 0); }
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
        assert!(app.composer.is_empty(), "must not pop a steer waiting on starting");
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
        assert!(app.aux.tool_progress.as_ref().is_some_and(|(id, ..)| id == "call_1"));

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
        assert!(app.aux.tool_meta["call_1"].started.is_none(), "declined call_1 clears started");
        assert!(app.aux.tool_meta["call_3"].started.is_some(), "unrelated call_3 keeps started");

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
        assert!(flat.contains("秘密鍵_TOKEN_") && flat.contains("漢字漢字") && app.approval_grant_fully_shown);

        // Width 3 -> inner.width == 1 cannot hold a 2-cell wide env character: must fail closed.
        render_app(&mut app, 3, 20);
        assert!(!app.approval_grant_fully_shown);
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn paste_routes_to_scroll_search_model_picker_and_sessions_without_mutating_composer() {
        // CE-APP-4: Paste while search/modals are open targets them (stripping newlines) and never mutates composer.
        let (mut app, dir) = app_fixture();
        app.composer.load("keep");
        app.transcript.push_assistant(vec![Line::from("alpha target")]);
        app.transcript.push_assistant(vec![Line::from("beta target")]);

        // Ctrl+F scroll_search
        press(&mut app, KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)).await;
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
        assert_eq!(picker.selected_choice().map(|c| c.id.as_str()), Some("zebra"));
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
            app.transcript.push(vec![Line::from(format!(
                "L{i:02} {}",
                "x".repeat(36)
            ))]);
        }
        // First render at width=40, height=30: chat height 25 > 11 rows -> scrollbar_reserved stays false, content_w=40.
        render_app(&mut app, 40, 30);
        assert!(!app.aux.scrollbar_reserved && app.last_content_w == 40);

        // Push more 40-char blocks so total > visible, then scroll up while content_w is still 40.
        for i in 6..14 {
            app.transcript.push(vec![Line::from(format!(
                "L{i:02} {}",
                "x".repeat(36)
            ))]);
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
        app.on_agent_event(AgentEvent::Thinking { text: "pondering".into() });
        app.on_agent_event(AgentEvent::Token { text: "partial **answer** line 1\nline 2".into() });
        render_app(&mut app, 80, 20);
        assert!(app.tail.len() > 0);

        app.on_agent_event(AgentEvent::Done { stop_reason: "cancelled".into() });
        assert!(app.stream_text.is_empty());
        assert!(app.thinking_tail.is_empty());
        assert_eq!(app.tail.len(), 0);
        assert_eq!(
            app.aux.last_assistant_response.as_deref(),
            Some("partial **answer** line 1\nline 2")
        );
        let exported = app.transcript.export_text();
        let reply_pos = exported.find("## assistant\n\npartial answer line 1\nline 2").expect("partial reply committed");
        let note_pos = exported.find("> • cancelled").expect("cancelled note pushed");
        assert!(reply_pos < note_pos, "partial reply must appear before cancelled note:\n{exported}");

        // Also check budget_exhausted without prior draw.
        app.running = true;
        app.on_agent_event(AgentEvent::Token { text: "budget partial".into() });
        app.on_agent_event(AgentEvent::Done { stop_reason: "budget_exhausted".into() });
        assert!(app.stream_text.is_empty() && app.tail.len() == 0);
        let exported = app.transcript.export_text();
        let p = exported.find("budget partial").unwrap();
        let n = exported.find("reached the token budget").unwrap();
        assert!(p < n, "budget partial must appear before budget note:\n{exported}");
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
        assert!(expected.exists(), "expected export file at {}", expected.display());
        assert!(fs::read_to_string(&expected).unwrap().contains("saved"));
        let _ = fs::remove_dir_all(dir);
    }
}
