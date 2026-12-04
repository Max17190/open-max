use std::collections::HashMap;
use std::fmt::Write as _;
use std::io::Write;
use std::path::{Path, PathBuf};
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
use crate::ui::{context, extensions, markdown, model_picker, usage};

mod approval_keys;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Composer,
    Scrollback,
}

const TICK: Duration = Duration::from_millis(120);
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
}

struct ToolMeta {
    name: String,
    summary: String,
    started: Instant,
}

#[derive(Default)]
struct TailState {
    stream_wrapped: Vec<Line<'static>>,
    stream_stable_len: usize,
    stream_md: markdown::StreamingMarkdown,
    thinking_wrapped: Vec<Line<'static>>,
    thinking_source: String,
    width: u16,
    content_len: usize,
    stable_len: usize,
    buf: Vec<Line<'static>>,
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
    last_assistant_response: Option<String>,
    approval_hits: [Option<Rect>; 3],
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
    let result = event_loop(
        &mut terminal,
        &mut app,
        &mut core_rx,
        &mut files_rx,
        &args.quit,
    )
    .await;
    // Drop quit's last strong handle before exit discard so a signal exits immediately.
    drop(args);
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
    quit: &tokio::sync::Notify,
) -> std::io::Result<()> {
    let quit = quit.notified();
    tokio::pin!(quit);
    crate::quit_is_read();
    let mut tick_period = TICK;
    let mut tick = make_tick(tick_period);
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
        if let Some((action, target)) = app.chrome.setup_request.take() {
            let flag = if action == crate::setup::Action::Login {
                "--login"
            } else {
                "--logout"
            };
            if let Err(error) = crate::require_human(
                "changing provider authentication",
                &format!("openmax {flag}"),
            ) {
                app.error(&error);
            } else {
                let result = tokio::select! {
                    result = Box::pin(crate::setup_on_shell(terminal, &app.core.data_dir, action, target.as_deref(), &mut input.events)) => Some(result?),
                    _ = &mut quit => None,
                };
                let Some(result) = result else { break };
                app.refresh_connection();
                match result {
                    Ok(Some((provider, model)))
                        if !crate::setup::has_selection(&app.core.settings.lock().unwrap()) =>
                    {
                        app.persist_model_selection(Some(provider), model);
                    }
                    Ok(_) if action == crate::setup::Action::Login => app.open_model_picker(),
                    Ok(_) => app.note("Provider disconnected. Use /model or /login."),
                    Err(error) => app.error(&error),
                }
                app.dirty = Dirty::all();
                pacer = paint_fresh(terminal, app)?;
            }
        }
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
        if self.running {
            if let Some(id) = &self.session_id {
                self.core.cancel(id);
            }
        }
        if let Some(id) = &self.session_id {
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
            if self.core.is_running(&id) {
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
            TermEvent::Paste(text) if self.history_search.is_some() => {
                self.chrome.quit_armed = false;
                if let Some((query, ..)) = &mut self.history_search {
                    query.extend(text.chars().filter(|c| !c.is_control()));
                }
                self.refilter_history_search();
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
                    if self.composer_position(m.column, m.row).is_some() {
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
            if self.copy_selection() {
                self.chrome.quit_armed = false;
            } else if key.modifiers.contains(KeyModifiers::SHIFT) {
            } else if self.running {
                if let Some(id) = &self.session_id {
                    self.core.cancel(id);
                }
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
            _ if self.mode == Mode::Sessions => self.on_sessions_key(key),
            _ if self.history_search.is_some() => self.on_history_search_key(key),
            _ if self.scroll_search.is_some() => self.on_scroll_search_key(key),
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
                if let Some(id) = &self.session_id {
                    self.core.cancel(id);
                }
            }
            return Ok(());
        }
        if key.code == KeyCode::Up
            && self.composer.is_empty()
            && self.queued.len() > self.aux.steered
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
                .clamp(area.x, area.right().saturating_sub(1))
                .saturating_sub(area.x),
            row.clamp(area.y, area.bottom().saturating_sub(1))
                .saturating_sub(area.y),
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

    fn open_model_picker(&mut self) {
        let settings = self.settings().clone();
        let picker = model_picker::ModelPickerState::load(
            &self.core.data_dir,
            settings.provider.as_deref(),
            &settings.model,
            !settings.base_url.trim().is_empty(),
        );
        if picker.items.is_empty() {
            self.note("no configured models; use /login to connect a provider");
            return;
        }
        self.model_picker = Some(picker);
        self.transcript.clear_text_selection();
        self.completion = None;
        self.mode = Mode::ModelPicker;
        self.dirty.mark_chrome();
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
                    | ResolveError::Unconfigured { endpoint: true, .. } => {
                        "no model connected: type /login to connect a provider".into()
                    }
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
        *matches = self.transcript.filter_matches(query);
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
        let matches = self.transcript.filter_matches(query);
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
                            if self.session_id.as_deref() == Some(id.as_str()) {
                                self.session_id = None;
                                self.core.reset_session_effort();
                                self.aux.created_session = false;
                                self.aux.resumed_awaiting_hydration = false;
                            }
                            if panel.items.is_empty() {
                                self.mode = Mode::Chat;
                                self.sessions_panel = None;
                                self.note("no sessions left in this project");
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
        let Some(parent) = self.session_id.clone() else {
            return self.note("no session yet; nothing to fork");
        };
        if self.running {
            return self.note("a turn is running; fork once it finishes or Esc cancels it");
        }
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
        self.submit_now(text);
    }

    fn submit_now(&mut self, text: String) {
        if self.running {
            let steered = self.aux.steered == self.queued.len()
                && self
                    .session_id
                    .as_ref()
                    .is_some_and(|id| self.core.steer(id, text.clone()).is_ok());
            if steered {
                self.aux.steered += 1;
            }
            self.queued.push(text);
            self.transcript.follow();
            self.dirty.mark_chat();
            return;
        }
        self.refresh_connection();
        let session_id = match &self.session_id {
            Some(id) => id.clone(),
            None => match sessions::create(&self.core, self.project.display().to_string()) {
                Ok(meta) => {
                    self.session_id = Some(meta.id.clone());
                    self.aux.created_session = true;
                    self.aux.resumed_awaiting_hydration = false;
                    meta.id
                }
                Err(e) => return self.error(&sessions::refusal_with_repair(&self.core, e)),
            },
        };
        self.insert_user_block(&text);
        self.transcript.follow();
        match agent::start_turn(
            self.core.clone(),
            session_id,
            self.project.clone(),
            text.clone(),
        ) {
            Ok(()) => {
                self.running = true;
                self.aux.gate_verdict = None;
                self.set_presence(Presence::Working);
                self.aux.pending_submit = Some(text);
                self.turn_started = Some(Instant::now());
                self.first_token = None;
                self.stream_chars = 0;
                self.clear_live_tail();
                self.dirty.mark_chat();
            }
            Err(e) => {
                let _ = self.transcript.pop_last_user();
                self.refilter_scroll_search(true);
                self.error(&e);
            }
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
                        let stem = self.session_id.as_deref().map_or("session", |id| &id[..id.len().min(8)]);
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
        if self.session_id.as_deref() == Some(env.session_id.as_str()) {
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
        }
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
        self.submit_now(text.clone());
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
        if let Some(i) = self.queued[..self.aux.steered]
            .iter()
            .position(|q| q == text)
        {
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
                    call_id,
                    ToolMeta {
                        name: name.clone(),
                        summary: summary.clone(),
                        started: Instant::now(),
                    },
                );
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
                let meta = self
                    .aux
                    .tool_meta
                    .remove(&call_id)
                    .unwrap_or_else(|| ToolMeta {
                        name: "tool".into(),
                        summary: String::new(),
                        started: Instant::now(),
                    });
                let diff = self.aux.pending_diffs.remove(&call_id);
                let compact = tool_card::tool_block_timed(
                    &meta.name,
                    &meta.summary,
                    ok,
                    &output,
                    diff.as_ref(),
                    Some(meta.started.elapsed()),
                );
                self.push_tool_result(compact, output, ok, diff, true);
                (self.aux.running_tool, self.aux.tool_progress) = (None, None);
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
        self.running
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
            Some((_, _, _, _, env)) => (approval_card_height(env, inner_w) + 2).max(5),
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
            return;
        }
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme::WARN))
            .title(Span::styled(" Approval ", theme::WARN_BOLD));
        let inner = block.inner(area);
        block.render(area, frame.buffer_mut());
        let mut lines = approval_card_lines(step, name, summary, detail, env, inner.width);
        if lines.len() > inner.height as usize {
            lines.remove(lines.len() - 2);
        }
        let row_count = lines.len() as u16;
        Paragraph::new(lines).render(inner, frame.buffer_mut());

        let fully_shown = row_count <= inner.height;
        self.aux.approval_hits = if row_count >= 3 && fully_shown {
            approval_keys::hit_regions(step, choice_row(inner, inner.y + row_count - 1))
        } else {
            [None; 3]
        };
        // Refuse affirmative approval when a clamped card hides part of an env grant.
        self.approval_grant_fully_shown = env_empty || fully_shown;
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
        let resize_anchor = (content_w != self.last_content_w && from_bottom > 0)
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
        for (row, line) in self.tail.buf[tail_from..tail_from + tail_rows]
            .iter()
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
        let prev_stream_stable = t.stream_stable_len;
        let prev_thinking_len = t.thinking_wrapped.len();
        if width_changed {
            t.width = width;
            t.thinking_source.clear();
        }
        let (mut stream_changed, mut stream_reset) = (false, false);
        if self.stream_text.is_empty() {
            if t.stream_md.text_len() != 0 || !t.stream_wrapped.is_empty() {
                t.stream_md.clear();
                t.stream_wrapped.clear();
                t.stream_stable_len = 0;
                (stream_changed, stream_reset) = (true, true);
            }
        } else if width_changed || t.stream_md.text_len() != self.stream_text.len() {
            stream_reset = width_changed || self.stream_text.len() < t.stream_md.text_len();
            t.stream_md.update(&self.stream_text, prose_width);
            let stable = if stream_reset { 0 } else { t.stream_stable_len };
            t.stream_stable_len = t.stream_md.sync_into(&mut t.stream_wrapped, stable);
            stream_changed = true;
        }

        let mut thinking_changed = false;
        if self.show_thinking && !self.thinking_tail.is_empty() {
            if self.thinking_tail != t.thinking_source {
                thinking_changed = true;
                t.thinking_source = self.thinking_tail.clone();
                let raw: Vec<Line<'static>> = self
                    .thinking_tail
                    .lines()
                    .map(|l| Line::from(Span::styled(l.to_string(), theme::DIM_ITALIC)))
                    .collect();
                t.thinking_wrapped = wrap_lines(&raw, prose_width);
            }
        } else if !t.thinking_wrapped.is_empty() || !t.thinking_source.is_empty() {
            thinking_changed = true;
            t.thinking_wrapped.clear();
            t.thinking_source.clear();
        }

        if stream_changed || thinking_changed {
            let can_sync_suffix = stream_changed
                && !thinking_changed
                && !stream_reset
                && t.stable_len == prev_thinking_len + prev_stream_stable
                && t.buf.len() >= t.stable_len;
            if can_sync_suffix {
                t.buf.truncate(t.stable_len);
                t.buf
                    .extend(t.stream_wrapped[prev_stream_stable..].iter().cloned());
            } else {
                t.buf.clear();
                t.buf
                    .extend(t.thinking_wrapped.iter().cloned().map(|mut line| {
                        line.spans.insert(0, Span::styled("◌ ", DIM));
                        line
                    }));
                t.buf.extend(t.stream_wrapped.iter().cloned());
            }
            t.stable_len = t.thinking_wrapped.len() + t.stream_stable_len;
            t.content_len = t.buf.len();
        } else {
            t.buf.truncate(t.content_len);
        }

        if let Some((name, summary)) = &self.aux.running_tool {
            t.buf.push(tool_card::running_line(name, summary));
            if let Some((_, line, lines)) = &self.aux.tool_progress {
                t.buf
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
            self.tail.buf.push(Line::from(vec![
                Span::styled(SPINNER[self.spinner_i].to_string(), ACCENT),
                Span::styled(meta, DIM),
            ]));
        }
        self.tail.buf.len()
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
        } else if self.running && !self.compacting && self.aux.steered == self.queued.len() {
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
        used = text.chars().count();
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
        lines.push(Line::from(vec![
            Span::styled(
                format!("{}  ", tool_card::human_name(name)),
                theme::WARN_BOLD,
            ),
            Span::raw(clip(summary, width.saturating_sub(name.len() + 2))),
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
        let wlen = word.chars().count();
        let sep = usize::from(cur_len > 0);
        if cur_len + sep + wlen <= width {
            if sep == 1 {
                cur.push(' ');
            }
            cur.push_str(word);
            cur_len += sep + wlen;
            continue;
        }
        if cur_len > 0 {
            lines.push(std::mem::take(&mut cur));
            cur_len = 0;
        }
        if wlen <= width {
            cur.push_str(word);
            cur_len = wlen;
        } else {
            for ch in word.chars() {
                if cur_len == width {
                    lines.push(std::mem::take(&mut cur));
                    cur_len = 0;
                }
                cur.push(ch);
                cur_len += 1;
            }
        }
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

fn approval_card_height(env: &[String], inner_width: u16) -> u16 {
    4 + approval_env_wrap(env, inner_width as usize).len() as u16
}

fn approval_card_lines(
    step: approval_keys::Step,
    name: &str,
    summary: &str,
    detail: &str,
    env: &[String],
    width: u16,
) -> Vec<Line<'static>> {
    let width = width as usize;
    let body = if detail.is_empty() { summary } else { detail };
    let mut lines = vec![Line::from(vec![
        Span::styled(tool_card::human_name(name), theme::WARN_BOLD),
        Span::raw("  "),
        Span::styled(
            clip(summary, width.saturating_sub(name.len() + 2)),
            Style::default(),
        ),
    ])];
    lines.extend(
        approval_env_wrap(env, width)
            .into_iter()
            .map(|l| Line::from(Span::styled(l, theme::WARN_BOLD))),
    );
    lines.push(Line::from(Span::styled(clip(body, width), DIM)));
    lines.push(approval_keys::hint_line(step, width));
    lines.push(approval_keys::choice_line(step));
    lines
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
mod thesis_frames;

#[cfg(test)]
mod tests {
    use super::{
        approval_card_lines, approval_keys, command_parts, compact_approval_lines,
        conversation_layout, draw_frame, elapsed_label, header_path_line, help_line,
        home_shortened, is_shift_tab, kv, model_selection, paint_pacing, paint_text_selection,
        parse_change_counts, plural, presence_title, rect_contains, turn_end_rings,
        wide_status_right, wrap_str_preserving, App, Dirty, Focus, Mode, Pacer, Paint, Presence,
        TermEvent, Wake, AGENT_DRAW_INTERVAL, MIN_DRAW_INTERVAL, TICK, WAIT_TICK,
    };
    use crossterm::event::{
        KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use open_max_core::config;
    use open_max_core::state::Core;
    use open_max_core::types::AgentEvent;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::style::Modifier;
    use ratatui::text::Line;
    use ratatui::Terminal;
    use serde_json::json;
    use std::fs;
    use std::time::Duration;
    use tokio::sync::mpsc;

    use crate::theme;
    use crate::ui::transcript::Transcript;

    pub(super) fn app_fixture() -> (App, std::path::PathBuf) {
        let dir = crate::test_temp_dir("openmax-app-render");
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let app = App::new(core, dir.clone(), files_tx);
        (app, dir)
    }

    fn render_app(app: &mut App, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        terminal.backend().buffer().clone()
    }

    fn rows(buffer: &Buffer) -> Vec<String> {
        (buffer.area.y..buffer.area.bottom())
            .map(|y| {
                (buffer.area.x..buffer.area.right())
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    fn buffer_text(buffer: &Buffer) -> String {
        rows(buffer).join("\n")
    }

    fn line_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    #[test]
    fn a_session_reset_clears_the_compaction_flag_with_the_running_one() {
        let (mut app, dir) = app_fixture();
        app.session_id = Some("old".into());
        app.running = true;
        app.compacting = true;
        app.reset_for_new_session();
        assert!(!app.running);
        assert!(
            !app.compacting,
            "compaction state is session-scoped, like running"
        );
        let _ = fs::remove_dir_all(dir);
    }

    async fn settle(
        app: &mut App,
        core_rx: &mut mpsc::UnboundedReceiver<open_max_core::types::AgentEventEnvelope>,
        id: &str,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while let Some(env) = core_rx.recv().await {
                let done = env.session_id == id && matches!(env.event, AgentEvent::Done { .. });
                app.on_core_event(env).await;
                if done {
                    return;
                }
            }
        })
        .await
        .expect("the turn never settled");
    }

    #[tokio::test]
    async fn rewind_lists_the_turns_and_a_reloaded_harness_note_keeps_its_mark() {
        use open_max_core::sessions;
        use open_max_core::types::ChatMessage;
        let (mut app, dir) = app_fixture();
        let core = app.core.clone();
        let id = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        sessions::attach(&core, &id).unwrap();
        let text = "[execution policy: auto; fixture.]";
        let history = vec![
            ChatMessage::system("rules"),
            ChatMessage {
                harness_note: true,
                ..ChatMessage::user(text)
            },
            ChatMessage {
                harness_note: true,
                ..ChatMessage::user(
                    "[Earlier messages were compacted.\nOpen: check the remaining file.]",
                )
            },
            ChatMessage::user(text),
            ChatMessage::assistant(Some("first answer".into()), None),
            ChatMessage::user("second question"),
            ChatMessage::assistant(Some("second answer".into()), None),
        ];
        assert!(sessions::save_messages(&core, &id, &history, &mut 0, true));
        sessions::end_turn(&core, &id, &history[..5]);
        sessions::end_turn(&core, &id, &history);
        sessions::detach(&core, &id).unwrap();
        assert!(app.switch_to_session(id.clone()));
        let check_replay = |app: &App, turns| {
            let shown = app.transcript.export_text();
            assert!(
                shown.contains("> • execution policy: auto; fixture."),
                "{shown}"
            );
            assert!(
                shown.contains(
                    "> • Earlier messages were compacted.\n>   Open: check the remaining file."
                ),
                "{shown}"
            );
            assert_eq!(shown.matches("## user").count(), turns, "{shown}");
            assert!(shown.contains(&format!("## user\n\n{text}\n")), "{shown}");
        };
        check_replay(&app, 2);
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(shown.contains("/rewind <turn> returns the conversation to the end of that turn; files stay as they are"), "{shown}");
        for line in [
            format!("/rewind 1                        {text}"),
            "/rewind 2                        second question".into(),
        ] {
            assert!(shown.contains(&line), "{line}: {shown}");
        }
        app.handle_submit("/rewind 1".into()).await.unwrap();
        assert_ne!(app.session_id.as_deref(), Some(id.as_str()));
        check_replay(&app, 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rewind_distinguishes_an_unreadable_transcript_from_a_missing_one() {
        use open_max_core::sessions;
        let (mut app, dir) = app_fixture();
        let id = sessions::create(&app.core, dir.display().to_string())
            .unwrap()
            .id;
        app.session_id = Some(id.clone());
        let path = sessions::messages_display(&app.core, &id);
        app.handle_submit("/rewind".into()).await.unwrap();
        assert!(app
            .transcript
            .export_text()
            .contains("no turn to rewind to yet"));
        app.transcript = Transcript::new();
        fs::create_dir_all(&path).unwrap();
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("could not read the session history:") && shown.contains(&path),
            "{shown}"
        );
        assert!(!shown.contains("no turn to rewind to yet"), "{shown}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rewind_refuses_to_list_turns_without_a_readable_index_entry() {
        use open_max_core::{sessions, types::ChatMessage};
        let (mut app, dir) = app_fixture();
        let id = sessions::create(&app.core, dir.display().to_string())
            .unwrap()
            .id;
        sessions::attach(&app.core, &id).unwrap();
        let messages = [ChatMessage::user("a saved prompt")];
        assert!(sessions::save_messages(
            &app.core, &id, &messages, &mut 0, true
        ));
        app.session_id = Some(id.clone());
        let index = damage_session_index(&dir);
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("does not parse") && shown.contains(REPAIR_POINTER),
            "{shown}"
        );
        assert!(!shown.contains("/rewind 1"), "{shown}");
        fs::write(index, "[]").unwrap();
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(
            shown.contains(&format!("no session {id} to rewind")),
            "{shown}"
        );
        assert!(!shown.contains("/rewind 1"), "{shown}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn deleting_the_active_session_restores_saved_effort() {
        use open_max_core::sessions;
        let (mut app, dir) = app_fixture();
        let id = sessions::create(&app.core, dir.display().to_string())
            .unwrap()
            .id;
        assert!(app.switch_to_session(id.clone()));
        app.handle_submit("/effort low".into()).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
            .await
            .unwrap();
        app.handle_submit("/resume".into()).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.session_id, None);
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(config::ReasoningEffort::Low)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn habitual_commands_point_to_their_equivalent() {
        let (mut app, dir) = app_fixture();
        app.session_id = Some(
            open_max_core::sessions::create(&app.core, dir.display().to_string())
                .unwrap()
                .id,
        );
        app.handle_submit("/clear".into()).await.unwrap();
        assert_eq!(app.session_id, None, "/clear starts a fresh session");
        for (typed, pointer) in [
            ("undo", "/diff lists the files the edit and write tools changed; /rewind <turn> rewinds the conversation, not files"),
            ("sessions", "/resume lists"),
            ("settings", "settings live in ~/.openmax/settings.json"),
            ("hooks", "hooks are files in .openmax/hooks/ (openmax --check lists them); /gate <check> installs a completion gate there"),
        ] {
            app.handle_submit(format!("/{typed}")).await.unwrap();
            let shown = app.transcript.export_text();
            assert!(shown.contains(&format!("/{typed} is not a command here; {pointer}")), "{typed}: {shown}");
        }
        assert!(!app.transcript.export_text().contains("unknown command"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rewind_and_fork_switch_to_a_branch_and_leave_the_original_whole() {
        use open_max_core::sessions;
        use open_max_core::types::ChatMessage;
        let (mut app, dir) = app_fixture();
        let core = app.core.clone();
        let parent = sessions::create(&core, dir.display().to_string())
            .unwrap()
            .id;
        sessions::attach(&core, &parent).unwrap();
        let history = vec![
            ChatMessage::system("rules"),
            ChatMessage::user("first question"),
            ChatMessage::assistant(Some("first answer".into()), None),
            ChatMessage::user("second question"),
            ChatMessage::assistant(Some("second answer".into()), None),
        ];
        assert!(sessions::save_messages(
            &core, &parent, &history, &mut 0, true
        ));
        sessions::end_turn(&core, &parent, &history[..3]);
        sessions::end_turn(&core, &parent, &history);
        sessions::detach(&core, &parent).unwrap();
        assert!(app.switch_to_session(parent.clone()));

        app.handle_submit("/rewind 3".into()).await.unwrap();
        assert_eq!(
            app.session_id.as_deref(),
            Some(parent.as_str()),
            "no turn 3, no fork"
        );
        assert!(app
            .transcript
            .export_text()
            .contains("no turn 3 to rewind to; the session has 2"));
        app.handle_submit("/rewind one".into()).await.unwrap();
        assert_eq!(app.session_id.as_deref(), Some(parent.as_str()));
        assert!(app
            .transcript
            .export_text()
            .contains("/rewind takes a turn number; /rewind alone lists the turns"));

        app.handle_submit("/rewind 1".into()).await.unwrap();
        let child = app.session_id.clone().unwrap();
        assert_ne!(child, parent);
        let from = |parent_id: &str| {
            Some(sessions::ForkedFrom {
                parent_id: parent_id.to_string(),
                message_index: 3,
                root_id: Some(parent.clone()),
            })
        };
        assert_eq!(
            sessions::meta(&core, &child).unwrap().forked_from,
            from(&parent)
        );
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("first answer") && !shown.contains("second question"),
            "{shown}"
        );

        app.handle_submit("/fork".into()).await.unwrap();
        let grandchild = app.session_id.clone().unwrap();
        assert_eq!(
            sessions::meta(&core, &grandchild).unwrap().forked_from,
            from(&child)
        );

        app.handle_submit("/resume".into()).await.unwrap();
        let rows: Vec<String> = app
            .sessions_panel
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|m| m.id.clone())
            .collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        for _ in 0..rows.iter().position(|id| *id == parent).unwrap() {
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE))
                .await
                .unwrap();
        }
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(app.session_id.as_deref(), Some(parent.as_str()));
        assert!(
            app.transcript.export_text().contains("second answer"),
            "the original keeps every turn"
        );
        assert_eq!(
            sessions::load_messages(&core, &parent)
                .unwrap()
                .unwrap()
                .len(),
            history.len()
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_created_session_left_before_anything_was_saved_leaves_no_entry() {
        let dir = crate::test_temp_dir("openmax-app-ghost");
        let (core, mut core_rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core.clone(), dir.clone(), files_tx);
        let key = dir.display().to_string();
        let ids = |core: &std::sync::Arc<Core>| -> Vec<String> {
            open_max_core::sessions::list(core, &key)
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect()
        };

        app.handle_submit("hello".into()).await.unwrap();
        let settled = app.session_id.clone().unwrap();
        settle(&mut app, &mut core_rx, &settled).await;
        assert_eq!(
            ids(&core),
            vec![settled.clone()],
            "the failed prompt's session is indexed"
        );
        app.handle_submit("/new".into()).await.unwrap();
        assert!(ids(&core).is_empty(), "/new left an empty session behind");

        app.handle_submit("hello".into()).await.unwrap();
        let running = app.session_id.clone().unwrap();
        app.handle_submit("/new".into()).await.unwrap();
        settle(&mut app, &mut core_rx, &running).await;
        assert!(
            ids(&core).is_empty(),
            "a session left mid-turn stayed behind empty"
        );
        let sessions_dir = core.data_dir.join("sessions");
        for id in [&settled, &running] {
            assert!(
                !sessions_dir.join(format!("{id}.lock")).exists(),
                "{id} left its lock file"
            );
        }

        let resumed = open_max_core::sessions::create(&core, key.clone())
            .unwrap()
            .id;
        app.startup(&super::Args {
            continue_session: true,
            session: None,
            prompt: None,
            quit: Default::default(),
        })
        .await;
        assert_eq!(app.session_id.as_deref(), Some(resumed.as_str()));
        app.handle_submit("/new".into()).await.unwrap();
        assert_eq!(
            ids(&core),
            vec![resumed.clone()],
            "a resumed session was discarded"
        );

        app.handle_submit("hello".into()).await.unwrap();
        app.handle_submit("/new".into()).await.unwrap();
        app.handle_submit("hello".into()).await.unwrap();
        assert_eq!(app.left_running.len(), 1);
        assert!(app.discard_created_sessions_on_exit().is_empty());
        assert_eq!(
            ids(&core),
            vec![resumed],
            "quitting left an empty session behind"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn dirty_default_is_clean() {
        let d = Dirty::default();
        assert!(!d.any());
        assert!(!d.chat && !d.tail && !d.chrome && !d.selection);
    }

    #[test]
    fn paint_budget_supports_144_hz_with_scheduler_headroom() {
        let display_144hz = std::time::Duration::from_nanos(1_000_000_000 / 144);
        assert!(MIN_DRAW_INTERVAL < display_144hz);
        assert!(MIN_DRAW_INTERVAL < std::time::Duration::from_millis(6));
    }

    #[test]
    fn keystrokes_paint_at_once_while_agent_frames_wait_for_the_cap() {
        let last_draw = std::time::Instant::now();
        let soon = last_draw + Duration::from_millis(1);
        assert_eq!(
            paint_pacing(soon, last_draw, false, None, Wake::Input, false),
            Paint::Now
        );
        assert_eq!(
            paint_pacing(soon, last_draw, false, None, Wake::Other, true),
            Paint::At(last_draw + AGENT_DRAW_INTERVAL),
        );
        let later = last_draw + AGENT_DRAW_INTERVAL;
        assert_eq!(
            paint_pacing(later, last_draw, false, None, Wake::Other, true),
            Paint::Now
        );
        assert_eq!(
            paint_pacing(soon, last_draw, false, None, Wake::Other, false),
            Paint::At(last_draw + MIN_DRAW_INTERVAL),
        );
        assert_eq!(
            paint_pacing(soon, last_draw, true, None, Wake::Other, true),
            Paint::At(last_draw + MIN_DRAW_INTERVAL),
        );
        let later = last_draw + MIN_DRAW_INTERVAL;
        assert_eq!(
            paint_pacing(later, last_draw, false, None, Wake::Other, false),
            Paint::Now
        );
        let settle = soon + Duration::from_millis(10);
        assert_eq!(
            paint_pacing(soon, last_draw, false, Some(settle), Wake::Input, false),
            Paint::At(settle)
        );
        assert_eq!(
            paint_pacing(settle, last_draw, false, Some(settle), Wake::Input, false),
            Paint::Now
        );
    }

    #[test]
    fn agent_frames_paint_at_most_120_a_second_and_keystrokes_at_once() {
        const BOUND: usize = 120;
        let start = std::time::Instant::now();
        let mut pacer = Pacer::painted_at(start);
        let mut frames: Vec<(std::time::Instant, bool)> = Vec::new();
        let mut paint = |pacer: &mut Pacer, now, wake| {
            let painted = pacer.due(now, wake);
            if painted {
                frames.push((now, pacer.input_unpainted));
                pacer.painted(now);
            }
            painted
        };
        let (mut keys, mut key_due) = (0, false);
        for ms in 1..=2_000u64 {
            let now = start + Duration::from_millis(ms);
            key_due |= ms > 1_000 && ms % 50 == 0;
            if let Some(due) = pacer.deadline.filter(|&due| due <= now) {
                assert!(
                    paint(&mut pacer, due, Wake::Other),
                    "a deferred paint did not paint at its deadline"
                );
                if std::mem::take(&mut key_due) {
                    let key_at = due + (now - due) / 2;
                    assert!(
                        key_at < due + AGENT_DRAW_INTERVAL,
                        "the keystroke lands inside the agent cap"
                    );
                    pacer.input();
                    assert!(
                        paint(&mut pacer, key_at, Wake::Input),
                        "a keystroke {:?} after an agent frame waited for the cap",
                        key_at - due
                    );
                    keys += 1;
                }
            }
            paint(&mut pacer, now, Wake::Other);
        }
        let agent_frames = |second: u64| {
            let (from, to) = (
                start + Duration::from_secs(second),
                start + Duration::from_secs(second + 1),
            );
            frames
                .iter()
                .filter(|&&(at, input)| !input && at > from && at <= to)
                .count()
        };
        let (alone, beside_keys) = (agent_frames(0), agent_frames(1));
        let key_frames = frames.iter().filter(|&&(_, input)| input).count();
        println!(
            "MEASURE agent_frames_paint_at_most_120_a_second_and_keystrokes_at_once frames={alone} in 1 s of virtual time with a batch every 1 ms, {beside_keys} beside {keys} keystrokes each painted at once ({key_frames} frames); bound {BOUND}, and one more a keystroke"
        );
        assert_eq!(key_frames, keys);
        assert!(
            alone <= BOUND,
            "{alone} agent frames in a second, over {BOUND}"
        );
        assert!(beside_keys <= BOUND + keys, "{beside_keys} agent frames in a second beside {keys} keystrokes, over {BOUND} and one a keystroke");
        assert!(
            alone >= BOUND - 1,
            "only {alone} agent frames in a second of a batch every 1 ms"
        );
    }

    #[test]
    fn input_faster_than_the_frame_cap_coalesces_at_the_cap() {
        let start = std::time::Instant::now();
        let (mut last_draw, mut last_drew_input) = (start, false);
        let mut deadline = None;
        let mut frames = Vec::new();
        for ms in 1..=400 {
            let now = start + Duration::from_millis(ms);
            if let Some(due) = deadline.filter(|&due| due <= now) {
                (last_draw, last_drew_input, deadline) = (due, true, None);
                frames.push(due);
            }
            match paint_pacing(now, last_draw, last_drew_input, None, Wake::Input, false) {
                Paint::Now => {
                    (last_draw, last_drew_input) = (now, true);
                    frames.push(now);
                }
                Paint::At(when) => deadline = Some(when),
            }
        }
        assert_eq!(frames[0], start + Duration::from_millis(1));
        for pair in frames.windows(2) {
            let gap = pair[1] - pair[0];
            assert!(
                gap >= MIN_DRAW_INTERVAL,
                "{} frames for 400 keys, two of them {gap:?} apart",
                frames.len()
            );
        }
    }

    #[test]
    fn each_frame_reaches_the_terminal_in_one_write() {
        use ratatui::layout::Size;
        use ratatui::{TerminalOptions, Viewport};
        use std::sync::{Arc, Mutex};

        #[derive(Clone, Default)]
        struct Writes(Arc<Mutex<Vec<Vec<u8>>>>);
        impl std::io::Write for Writes {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().push(buf.to_vec());
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let (mut app, dir) = app_fixture();
        let writes = Writes::default();
        let terminal_over = |capacity| {
            let writer = crate::FrameWriter::new(writes.clone(), capacity);
            let backend = crate::ui::screen::ShadowBackend::fixed(writer, Size::new(80, 24), true);
            let viewport = Viewport::Fixed(Rect::new(0, 0, 80, 24));
            Terminal::with_options(backend, TerminalOptions { viewport }).unwrap()
        };
        let mut terminal = terminal_over(256 * 1024);
        for (focus, cursor) in [
            (Focus::Composer, "\x1b[?25h"),
            (Focus::Scrollback, "\x1b[?25l"),
        ] {
            app.focus = focus;
            writes.0.lock().unwrap().clear();
            draw_frame(&mut terminal, &mut app, MIN_DRAW_INTERVAL).unwrap();
            let lossy = |w: &Vec<u8>| String::from_utf8_lossy(w).into_owned();
            let sent: Vec<String> = writes.0.lock().unwrap().iter().map(lossy).collect();
            assert_eq!(
                sent.len(),
                1,
                "a frame left in {} writes: {sent:?}",
                sent.len()
            );
            let frame = &sent[0];
            assert!(
                frame.contains(cursor),
                "the frame sets the cursor: {frame:?}"
            );
            assert!(
                frame.starts_with("\x1b[?2026h") && frame.ends_with("\x1b[?2026l"),
                "one synchronized update per write: {frame:?}"
            );
        }

        let mut terminal = terminal_over(64);
        writes.0.lock().unwrap().clear();
        draw_frame(&mut terminal, &mut app, MIN_DRAW_INTERVAL).unwrap();
        let sent = writes.0.lock().unwrap().concat();
        assert!(
            writes.0.lock().unwrap().len() > 1,
            "the frame must outgrow a 64-byte buffer"
        );
        assert!(
            sent.starts_with(b"\x1b[?2026h") && sent.ends_with(b"\x1b[?2026l"),
            "a spilled frame must still leave whole: {:?}",
            String::from_utf8_lossy(&sent)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn input_that_changes_nothing_does_not_hold_back_the_next_keystroke() {
        let (mut app, dir) = app_fixture();
        app.dirty.clear();
        app.dirty.mark_tail();
        let mut input_unpainted = app.on_input(TermEvent::FocusGained).await.unwrap();
        app.dirty.clear();
        let right = mouse(MouseEventKind::Down(MouseButton::Right), 1, 1);
        input_unpainted |= app.on_input(right).await.unwrap();
        assert!(!app.dirty.any());
        let last_drew_input = std::mem::take(&mut input_unpainted);
        let painted = std::time::Instant::now();
        let key_at = painted + Duration::from_millis(1);
        assert_eq!(
            paint_pacing(key_at, painted, last_drew_input, None, Wake::Input, false),
            Paint::Now,
            "the first keystroke after a focus report waited for the cap",
        );
        let key = TermEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(
            app.on_input(key).await.unwrap(),
            "a keystroke is input its frame shows"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn mouse_tracking_reports_buttons_drags_and_wheel_but_not_bare_motion() {
        use super::{DisableMouseTracking, EnableMouseTracking};
        fn ansi(command: impl crossterm::Command) -> String {
            let mut out = String::new();
            command.write_ansi(&mut out).unwrap();
            out
        }
        assert_eq!(
            ansi(EnableMouseTracking),
            "\x1b[?1000h\x1b[?1002h\x1b[?1006h"
        );
        assert_eq!(
            ansi(DisableMouseTracking),
            "\x1b[?1006l\x1b[?1002l\x1b[?1000l"
        );
    }

    #[cfg(unix)]
    #[test]
    fn status_draw_reads_the_resolved_root_not_the_filesystem() {
        let dir = crate::test_temp_dir("openmax-app-resolved-root");
        let real = dir.join("real");
        let link = dir.join("link");
        fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &real).unwrap();
        core.set_project_approval_mode(&link, config::ApprovalMode::Auto)
            .unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core, link.clone(), files_tx);
        render_app(&mut app, 100, 12);
        let before = line_text(&app.chrome.status_line);
        assert!(before.ends_with("  auto "), "{before:?}");

        fs::remove_file(&link).unwrap();
        app.dirty.mark_chrome();
        render_app(&mut app, 100, 12);
        let after = line_text(&app.chrome.status_line);
        assert!(
            after.ends_with("  auto "),
            "a draw re-resolved the project path: {after:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn shift_tab_cycles_effort_without_changing_saved_project_permissions() {
        let (mut app, dir) = app_fixture();
        app.core
            .set_project_approval_mode(&app.project, config::ApprovalMode::Auto)
            .unwrap();
        for level in ["high", "xhigh", "max", "default"] {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
                .await
                .unwrap();
            assert_eq!(
                app.core.settings.lock().unwrap().reasoning_effort,
                config::ReasoningEffort::parse(level).unwrap()
            );
            let next = Core::new(dir.clone()).unwrap().0;
            assert_eq!(next.settings.lock().unwrap().reasoning_effort, None);
            assert_eq!(next.approval_mode(&app.project), config::ApprovalMode::Auto);
        }
        fs::write(dir.join("providers.json"), r#"{"providers":{"native":{"base_url":"https://api.anthropic.com/v1","wire_api":"anthropic"}}}"#).unwrap();
        app.core.settings.lock().unwrap().provider = Some("native".into());
        app.handle_submit("/effort".into()).await.unwrap();
        let choices: Vec<_> = app
            .completion
            .as_ref()
            .unwrap()
            .items
            .iter()
            .map(|item| item.insert.as_str())
            .collect();
        assert_eq!(
            choices,
            [
                "/effort default",
                "/effort low",
                "/effort medium",
                "/effort high",
                "/effort xhigh",
                "/effort max"
            ]
        );
        app.completion = None;
        for level in ["high", "xhigh", "max", "default"] {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
                .await
                .unwrap();
            assert_eq!(
                app.core.settings.lock().unwrap().reasoning_effort,
                config::ReasoningEffort::parse(level).unwrap()
            );
            assert_eq!(
                app.core.approval_mode(&app.project),
                config::ApprovalMode::Auto
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn shift_tab_changes_effort_for_this_session_and_saves_nothing() {
        let (mut app, dir) = app_fixture();
        app.handle_submit("/effort low".into()).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(config::ReasoningEffort::Medium)
        );
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("reasoning effort medium for this session"),
            "{shown}"
        );
        app.handle_submit("/model other-model".into())
            .await
            .unwrap();
        let saved = config::load(&dir).unwrap();
        assert_eq!(
            (saved.model.as_str(), saved.reasoning_effort),
            ("other-model", Some(config::ReasoningEffort::Low))
        );
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(config::ReasoningEffort::Medium)
        );
        app.handle_submit("/new".into()).await.unwrap();
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(config::ReasoningEffort::Low)
        );
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
            .await
            .unwrap();
        app.handle_submit("/effort medium".into()).await.unwrap();
        app.handle_submit("/clear".into()).await.unwrap();
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(config::ReasoningEffort::Medium)
        );
        assert_eq!(
            config::load(&dir).unwrap().reasoning_effort,
            Some(config::ReasoningEffort::Medium)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn approval_mode_follows_the_project_turns_resolve() {
        let dir = crate::test_temp_dir("openmax-app-retargeted-root");
        let first = dir.join("first");
        let second = dir.join("second");
        let link = dir.join("link");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        std::os::unix::fs::symlink(&first, &link).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &first).unwrap();
        open_max_core::trust::trust_project(&dir, &second).unwrap();
        core.set_project_approval_mode(&first, config::ApprovalMode::Readonly)
            .unwrap();
        core.set_project_approval_mode(&second, config::ApprovalMode::Ask)
            .unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core, link.clone(), files_tx);
        render_app(&mut app, 100, 12);
        let launch = line_text(&app.chrome.status_line);
        assert!(launch.ends_with("  readonly "), "{launch:?}");

        let retarget = |to: &std::path::Path| {
            fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(to, &link).unwrap();
        };
        retarget(&second);
        app.handle_submit("/permissions auto".into()).await.unwrap();
        assert_eq!(
            app.core.approval_mode(&link),
            config::ApprovalMode::Auto,
            "the explicit selection must apply to the project turns enforce",
        );
        assert_eq!(
            app.core.approval_mode(&first),
            config::ApprovalMode::Readonly
        );
        render_app(&mut app, 100, 12);
        let stepped = line_text(&app.chrome.status_line);
        assert!(stepped.ends_with("  auto "), "{stepped:?}");

        retarget(&first);
        app.dirty.clear();
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call-1".into(),
            name: "bash".into(),
            args: json!({"command": "ls"}),
        });
        render_app(&mut app, 100, 12);
        let during_turn = line_text(&app.chrome.status_line);
        assert!(during_turn.ends_with("  readonly "), "{during_turn:?}");
        fs::remove_dir_all(dir).unwrap();
    }

    fn app_beside_a_sibling(
        prefix: &str,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        App,
        std::sync::Arc<Core>,
    ) {
        let dir = crate::test_temp_dir(prefix);
        let project = dir.join("project");
        fs::create_dir_all(&project).unwrap();
        open_max_core::trust::grant_trust(&dir, &project, config::ApprovalMode::Auto).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core, project.clone(), files_tx);
        render_app(&mut app, 100, 12);
        let launch = line_text(&app.chrome.status_line);
        assert!(launch.ends_with("  auto "), "{launch:?}");
        let sibling = Core::new(dir.clone()).unwrap().0;
        (dir, project, app, sibling)
    }

    #[tokio::test]
    async fn approval_mode_follows_a_stricter_mode_another_tui_saved() {
        let (dir, project, mut app, sibling) = app_beside_a_sibling("openmax-app-sibling-mode");
        let saved = || Core::new(dir.clone()).unwrap().0.approval_mode(&project);

        sibling
            .set_project_approval_mode(&project, config::ApprovalMode::Readonly)
            .unwrap();
        app.handle_submit("/permissions".into()).await.unwrap();
        assert_eq!(
            app.completion
                .as_ref()
                .unwrap()
                .selected_item()
                .unwrap()
                .label,
            "readonly",
            "an idle sibling's saved mode must be the current picker selection"
        );
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE))
            .await
            .unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            app.core.approval_mode(&project),
            config::ApprovalMode::Readonly
        );
        assert_eq!(
            saved(),
            config::ApprovalMode::Readonly,
            "the press saved over the other TUI's readonly"
        );
        render_app(&mut app, 100, 12);
        let shown = line_text(&app.chrome.status_line);
        assert!(shown.ends_with("  readonly "), "{shown:?}");

        app.handle_submit("/permissions ask".into()).await.unwrap();
        assert_eq!(
            app.core.approval_mode(&project),
            config::ApprovalMode::Ask,
            "an explicit permission selection can replace readonly"
        );
        assert_eq!(saved(), config::ApprovalMode::Ask);
        render_app(&mut app, 100, 12);
        let stepped = line_text(&app.chrome.status_line);
        assert!(stepped.ends_with("  ask "), "{stepped:?}");

        sibling
            .set_project_approval_mode(&project, config::ApprovalMode::Readonly)
            .unwrap();
        app.core.refresh_saved_approval_modes();
        app.dirty.clear();
        render_app(&mut app, 100, 12);
        let during_turn = line_text(&app.chrome.status_line);
        assert!(
            during_turn.ends_with("  readonly "),
            "the line must show the mode turns enforce: {during_turn:?}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn effort_shortcut_preserves_a_stricter_mode_taken_up_by_a_turn() {
        let (dir, project, mut app, sibling) = app_beside_a_sibling("openmax-app-turn-took-ask");
        sibling
            .set_project_approval_mode(&project, config::ApprovalMode::Ask)
            .unwrap();
        app.core.refresh_saved_approval_modes();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&project),
            config::ApprovalMode::Ask,
            "a press on a line showing auto saved auto over the other TUI's ask",
        );
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Ask);
        render_app(&mut app, 100, 12);
        let shown = line_text(&app.chrome.status_line);
        assert!(shown.ends_with("  ask "), "{shown:?}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn effort_shortcuts_before_a_frame_each_step() {
        let (dir, project, mut app, _sibling) = app_beside_a_sibling("openmax-app-quick-presses");
        assert!(
            app.select_approval_mode(config::ApprovalMode::Readonly),
            "the fixture starts the TUI in readonly"
        );
        for _ in 0..2 {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
                .await
                .unwrap();
        }
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(config::ReasoningEffort::XHigh)
        );
        assert_eq!(
            app.core.approval_mode(&project),
            config::ApprovalMode::Readonly
        );
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&project),
            config::ApprovalMode::Readonly
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn effort_shortcuts_do_not_overwrite_a_siblings_readonly_choice() {
        let (dir, project, mut app, sibling) =
            app_beside_a_sibling("openmax-app-quick-after-sibling");
        sibling
            .set_project_approval_mode(&project, config::ApprovalMode::Readonly)
            .unwrap();
        for _ in 0..2 {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
                .await
                .unwrap();
        }
        assert_eq!(
            app.core.settings.lock().unwrap().reasoning_effort,
            Some(config::ReasoningEffort::XHigh)
        );
        assert_eq!(
            app.core.approval_mode(&project),
            config::ApprovalMode::Readonly
        );
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&project),
            config::ApprovalMode::Readonly
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn effort_shortcut_never_saves_auto_over_a_siblings_ask_choice() {
        let (dir, project, mut app, sibling) = app_beside_a_sibling("openmax-app-sibling-ask");
        sibling
            .set_project_approval_mode(&project, config::ApprovalMode::Ask)
            .unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
            .await
            .unwrap();
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&project),
            config::ApprovalMode::Ask,
            "one press saved auto over the other TUI's ask",
        );
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Ask);
        render_app(&mut app, 100, 12);
        let shown = line_text(&app.chrome.status_line);
        assert!(shown.ends_with("  ask "), "{shown:?}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn conversation_layout_pins_input_to_the_terminal_bottom() {
        let area = Rect::new(2, 3, 80, 18);
        let plain = conversation_layout(area, true, 3, 0, 0);
        let busy = conversation_layout(area, false, 3, 3, 7);
        let multiline = conversation_layout(area, false, 6, 3, 7);

        assert_eq!(plain.input.bottom(), area.bottom());
        assert_eq!(busy.input, plain.input);
        assert_eq!(busy.status.bottom(), busy.input.y);
        assert_eq!(busy.popup.bottom(), busy.status.y);
        assert_eq!(multiline.input.bottom(), area.bottom());
        assert!(multiline.input.y < busy.input.y);
    }

    #[test]
    fn short_layout_yields_brand_and_status_before_prompt_height() {
        let four_rows = conversation_layout(Rect::new(0, 0, 64, 4), true, 3, 0, 0);
        assert_eq!(four_rows.input.height, 3);
        assert_eq!(four_rows.status.height, 1);
        assert_eq!(four_rows.header.height, 0);
        assert_eq!(four_rows.input.bottom(), 4);

        let three_rows = conversation_layout(Rect::new(0, 0, 64, 3), true, 3, 0, 0);
        assert_eq!(three_rows.input.height, 3);
        assert_eq!(three_rows.status.height, 0);
        assert_eq!(three_rows.header.height, 0);

        let five_rows = conversation_layout(Rect::new(0, 0, 64, 5), true, 3, 0, 0);
        assert_eq!(five_rows.header.height, 0);
        assert_eq!(five_rows.chat.height, 1);

        let six_rows = conversation_layout(Rect::new(0, 0, 64, 6), true, 3, 0, 0);
        assert_eq!(six_rows.header.height, 1);
        assert_eq!(six_rows.chat.height, 1);
    }

    #[test]
    fn active_overlay_has_priority_over_passive_queue_rows() {
        let layout = conversation_layout(Rect::new(0, 0, 64, 8), false, 3, 3, 6);

        assert_eq!(layout.popup.height, 4);
        assert_eq!(layout.queue.height, 0);
        assert_eq!(layout.popup.bottom(), layout.status.y);
        assert_eq!(layout.input.bottom(), 8);
    }

    #[test]
    fn active_overlay_stays_visible_before_status_on_four_rows() {
        let layout = conversation_layout(Rect::new(0, 0, 64, 4), false, 3, 0, 6);

        assert_eq!(layout.popup.height, 1);
        assert_eq!(layout.status.height, 0);
        assert_eq!(layout.popup.bottom(), layout.input.y);
        assert_eq!(layout.input.bottom(), 4);
    }

    #[test]
    fn chrome_invalidation_rebuilds_header_cache_at_the_same_width() {
        let (mut app, dir) = app_fixture();
        let _ = render_app(&mut app, 80, 24);
        app.chrome.header_line = Line::from("stale theme");
        app.dirty.mark_chrome();

        let buffer = render_app(&mut app, 80, 24);

        assert!(rows(&buffer)[0].contains("openmax-app-render"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn status_key_value_rows_keep_a_separator_after_long_keys() {
        let line = kv("throughput", "not available");
        let text: String = line
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert_eq!(text, "  throughput not available");
    }

    #[test]
    fn dirty_all_sets_every_region() {
        let d = Dirty::all();
        assert!(d.any());
        assert!(d.chat && d.tail && d.chrome && d.selection);
    }

    #[test]
    fn mark_chat_also_marks_tail_and_status() {
        let mut d = Dirty::default();
        d.mark_chat();
        assert!(d.chat);
        assert!(d.tail);
        assert!(d.chrome);
        assert!(d.any());
    }

    #[test]
    fn mark_tail_is_isolated() {
        let mut d = Dirty::default();
        d.mark_tail();
        assert!(!d.chat);
        assert!(d.tail);
        assert!(!d.chrome);
    }

    #[test]
    fn mark_chrome_is_isolated() {
        let mut d = Dirty::default();
        d.mark_chrome();
        assert!(!d.chat);
        assert!(!d.tail);
        assert!(d.chrome);
    }

    #[tokio::test]
    async fn printable_key_invalidates_chrome_without_rebuilding_transcript() {
        let (mut app, dir) = app_fixture();
        app.dirty.clear();

        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('x'),
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();

        assert_eq!(app.composer.text(), "x");
        assert!(!app.dirty.chat);
        assert!(!app.dirty.tail);
        assert!(app.dirty.chrome);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn mark_selection_redraws_overlay_and_status_without_rebuilding_chat() {
        let mut d = Dirty::default();
        d.mark_selection();
        assert!(!d.chat);
        assert!(!d.tail);
        assert!(d.chrome);
        assert!(d.selection);
        assert!(d.any());
    }

    #[test]
    fn clear_resets_all_flags() {
        let mut d = Dirty::all();
        d.clear();
        assert!(!d.any());
        assert_eq!(d, Dirty::default());
    }

    #[test]
    fn any_true_when_only_one_region_set() {
        let mut d = Dirty::default();
        d.mark_tail();
        assert!(d.any());
        d.clear();
        d.mark_chrome();
        assert!(d.any());
        d.clear();
        d.mark_chat();
        assert!(d.any());
    }

    #[test]
    fn model_selection_persists_provider_and_complete_id() {
        let dir = crate::test_temp_dir("openmax-model-save");
        fs::create_dir_all(&dir).unwrap();
        let (core, _rx) = open_max_core::state::Core::new(dir.clone()).unwrap();
        let exact = "openrouter/vendor/family/model".to_string();
        let next = model_selection(
            &config::Settings::default(),
            Some("openrouter".into()),
            exact.clone(),
        );
        assert_eq!(next.provider.as_deref(), Some("openrouter"));
        assert_eq!(next.model, exact);
        core.save_settings(&next).unwrap();
        let disk = config::load(&core.data_dir).unwrap();
        assert_eq!(disk.provider.as_deref(), Some("openrouter"));
        assert_eq!(disk.model, exact);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn command_parser_preserves_the_complete_trimmed_model_id() {
        assert_eq!(
            command_parts("  model   openrouter/vendor/family/model  "),
            ("model", "openrouter/vendor/family/model")
        );
        assert_eq!(command_parts("model"), ("model", ""));
    }

    #[test]
    fn approval_card_has_focused_default_and_clipped_detail() {
        let lines = approval_card_lines(
            approval_keys::Step::Choose,
            "bash",
            "run tests",
            "cargo test with a deliberately long trailing argument",
            &[],
            24,
        );
        assert_eq!(lines.len(), 4);
        assert_eq!(lines[0].spans[0].content.as_ref(), "Shell");
        assert!(lines[0].spans[0]
            .style
            .add_modifier
            .contains(Modifier::BOLD));
        assert_eq!(lines[3].spans[0].content.as_ref(), "[y] Allow once");
        let detail: String = lines[1]
            .spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect();
        assert!(detail.chars().count() <= 25);
    }

    #[test]
    fn approval_hit_regions_match_each_visible_choice_and_clip_narrowly() {
        let wide = approval_keys::hit_regions(approval_keys::Step::Choose, Rect::new(2, 5, 60, 1));
        for hit in wide.into_iter().flatten() {
            assert!(rect_contains(hit, hit.x, hit.y));
            assert!(!rect_contains(hit, hit.right(), hit.y));
        }
        let narrow =
            approval_keys::hit_regions(approval_keys::Step::Choose, Rect::new(0, 0, 12, 1));
        assert!(narrow[0].is_some());
        assert!(narrow[1].is_none());
        assert!(narrow[2].is_none());
    }

    #[test]
    fn selection_overlay_changes_only_selected_transcript_cells() {
        let mut transcript = Transcript::new();
        transcript.set_width(20);
        transcript.push_user(vec![Line::from("hello")]);
        assert!(transcript.begin_text_selection_at(0, 2));
        assert!(transcript.update_text_selection_at(0, 7));
        transcript.finish_text_selection();

        let area = Rect::new(0, 0, 20, 1);
        let mut buffer = Buffer::empty(area);
        let mut rows = Vec::new();
        transcript.paint_rows(&mut buffer, area, 0, 1, None, &mut rows);
        paint_text_selection(&mut buffer, &mut transcript, &rows, area);

        assert_eq!(buffer[(1, 0)].bg, ratatui::style::Color::Reset);
        assert_eq!(buffer[(2, 0)].bg, theme::SELECT);
        assert_eq!(buffer[(6, 0)].bg, theme::SELECT);
        assert_eq!(buffer[(7, 0)].bg, ratatui::style::Color::Reset);
    }

    #[tokio::test]
    async fn the_prompt_highlight_is_exactly_what_a_copy_carries() {
        let (mut app, dir) = app_fixture();
        app.composer.load("hello world");
        render_app(&mut app, 60, 24);
        let area = app.composer_draw_area;

        for release in [3u16, 5, 7, 12] {
            app.composer.click_at(area.width, area.height, 2, 0);
            app.composer.drag_to(area.width, area.height, release, 0);
            app.composer.finish_selection();
            let buffer = render_app(&mut app, 60, 24);

            let row = area.y;
            let highlighted: String = (area.x..area.right())
                .filter(|x| buffer[(*x, row)].bg == theme::SELECT)
                .map(|x| buffer[(x, row)].symbol().to_string())
                .collect();
            assert_eq!(
                highlighted,
                app.composer.selected_text().unwrap_or_default(),
                "highlight and copy disagree at release cell {release}",
            );
            assert_eq!(buffer[(area.x + release, row)].bg, theme::SELECT);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn repeated_presses_become_word_and_line_gestures() {
        let (mut app, dir) = app_fixture();
        app.composer.load("see crates/tui/src/app.rs:42 now");
        render_app(&mut app, 60, 24);
        let area = app.composer_draw_area;
        let (col, row) = (area.x + 2 + 8, area.y);
        let press = |c, r| mouse(MouseEventKind::Down(MouseButton::Left), c, r);
        let release = |c, r| mouse(MouseEventKind::Up(MouseButton::Left), c, r);

        app.on_term_event(press(col, row)).await.unwrap();
        app.on_term_event(release(col, row)).await.unwrap();
        assert_eq!(
            app.composer.selected_text(),
            None,
            "one press selects nothing"
        );

        app.on_term_event(press(col, row)).await.unwrap();
        app.on_term_event(release(col, row)).await.unwrap();
        assert_eq!(
            app.composer.selected_text().as_deref(),
            Some("crates/tui/src/app.rs:42"),
            "the second press did not become a word gesture",
        );

        app.on_term_event(press(col, row)).await.unwrap();
        app.on_term_event(release(col, row)).await.unwrap();
        assert_eq!(
            app.composer.selected_text().as_deref(),
            Some("see crates/tui/src/app.rs:42 now"),
            "the third press did not become a line gesture",
        );

        app.on_term_event(press(col, row)).await.unwrap();
        app.on_term_event(release(col, row)).await.unwrap();
        assert_eq!(app.composer.selected_text(), None);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn presses_on_different_cells_do_not_compound() {
        let (mut app, dir) = app_fixture();
        app.composer.load("alpha beta gamma");
        render_app(&mut app, 60, 24);
        let area = app.composer_draw_area;
        let press = |c, r| mouse(MouseEventKind::Down(MouseButton::Left), c, r);

        app.on_term_event(press(area.x + 2, area.y)).await.unwrap();
        app.on_term_event(press(area.x + 10, area.y)).await.unwrap();
        app.on_term_event(mouse(
            MouseEventKind::Up(MouseButton::Left),
            area.x + 10,
            area.y,
        ))
        .await
        .unwrap();
        assert_eq!(
            app.composer.selected_text(),
            None,
            "two presses on different cells became a word gesture",
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn selected_auto_survives_restart_for_this_project_only() {
        let (mut app, dir) = app_fixture();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        app.handle_submit("/permissions auto".into()).await.unwrap();
        let (restarted, _) = Core::new(dir.clone()).unwrap();
        assert_eq!(
            restarted.approval_mode(&app.project),
            config::ApprovalMode::Auto
        );
        assert_eq!(
            config::load(&dir).unwrap().approval_mode,
            config::ApprovalMode::Ask
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn shift_tab_events() -> [KeyEvent; 2] {
        [
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
        ]
    }

    #[test]
    fn shift_tab_is_recognised_in_both_terminal_encodings() {
        for key in shift_tab_events() {
            assert!(is_shift_tab(&key), "not recognised: {key:?}");
        }
        assert!(!is_shift_tab(&KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::NONE
        )));
        assert!(!is_shift_tab(&KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::CONTROL
        )));
    }

    #[tokio::test]
    async fn shift_tab_cycles_effort_in_both_encodings() {
        for key in shift_tab_events() {
            for mode in [
                config::ApprovalMode::Auto,
                config::ApprovalMode::Ask,
                config::ApprovalMode::Readonly,
            ] {
                let (mut app, dir) = app_fixture();
                app.core
                    .set_project_approval_mode(&app.project, mode)
                    .unwrap();
                let draft = "keep this draft\nand its second line";
                app.composer.load(draft);
                app.on_key(key).await.unwrap();
                assert_eq!(
                    app.core.settings.lock().unwrap().reasoning_effort,
                    Some(config::ReasoningEffort::High)
                );
                app.on_key(key).await.unwrap();
                assert_eq!(
                    app.core.settings.lock().unwrap().reasoning_effort,
                    Some(config::ReasoningEffort::XHigh)
                );
                assert_eq!(app.core.approval_mode(&app.project), mode);
                assert_eq!(
                    app.composer.text(),
                    draft,
                    "effort shortcuts must preserve a multiline draft"
                );
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn shift_tab_does_not_change_the_global_default() {
        let (mut app, dir) = app_fixture();
        let on_disk = {
            let settings = app.core.settings.lock().unwrap().clone();
            app.core.save_settings(&settings).unwrap();
            config::load(&dir).unwrap().approval_mode
        };
        assert_eq!(on_disk, config::ApprovalMode::Ask);

        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Ask,
            "effort cycling must not change project permissions",
        );
        assert_eq!(
            config::load(&dir).unwrap().approval_mode,
            config::ApprovalMode::Ask,
            "a keystroke persisted a wider approval mode",
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn open_surfaces_keep_shift_tab_for_themselves() {
        for key in shift_tab_events() {
            let (mut app, dir) = app_fixture();
            app.composer.load("/");
            app.sync_completion();
            let count = app.completion.as_ref().unwrap().items.len();
            assert!(count > 1, "need a list to step through");

            app.on_key(key).await.unwrap();
            assert_eq!(
                app.completion.as_ref().unwrap().selected,
                count - 1,
                "shift+tab did not wrap to the last item",
            );
            assert_eq!(
                app.core.approval_mode(&app.project),
                config::ApprovalMode::Ask,
                "an open popup let the key through to the trust boundary",
            );
            fs::remove_dir_all(dir).unwrap();

            let (mut app, dir) = app_fixture();
            app.pending_approval = Some((
                "id".into(),
                "write_file".into(),
                "summary".into(),
                "detail".into(),
                vec![],
            ));
            app.on_key(key).await.unwrap();
            assert_eq!(
                app.core.approval_mode(&app.project),
                config::ApprovalMode::Ask,
                "shift+tab changed approvals out from under a pending card",
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn shift_tab_steps_back_in_the_model_picker() {
        for key in shift_tab_events() {
            let (mut app, dir) = app_fixture();
            fs::write(
                dir.join("providers.json"),
                r#"{"providers":{"alpha":{"base_url":"http://alpha/v1",
                   "models":[{"id":"one","context_tokens":16384},{"id":"two","context_tokens":16384},{"id":"three","context_tokens":16384}]}}}"#,
            )
            .unwrap();
            app.model_picker = Some(crate::ui::model_picker::ModelPickerState::load(
                &dir,
                Some("alpha"),
                "one",
                false,
            ));
            let listed = app.model_picker.as_ref().unwrap().filtered.len();
            assert!(listed > 1, "need a list to step through");

            app.on_model_picker_key(key);

            assert_eq!(
                app.model_picker.as_ref().unwrap().selected,
                listed - 1,
                "shift+tab stepped forward instead of back",
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn an_unrelated_save_cannot_change_the_approval_default() {
        let (mut app, dir) = app_fixture();
        {
            let settings = app.core.settings.lock().unwrap().clone();
            app.core.save_settings(&settings).unwrap();
        }

        app.handle_submit("/permissions auto".into()).await.unwrap();
        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Auto
        );

        app.persist_model_selection(Some("alpha".into()), "some/model".into());

        assert_eq!(
            config::load(&dir).unwrap().approval_mode,
            config::ApprovalMode::Ask,
            "a model save carried the project approval mode to disk",
        );
        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Auto,
            "the run should still see its own mode",
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn auto_for_project_does_not_change_the_global_default() {
        let (mut app, dir) = app_fixture();
        {
            let settings = app.core.settings.lock().unwrap().clone();
            app.core.save_settings(&settings).unwrap();
        }
        app.pending_approval = Some((
            "id".into(),
            "bash".into(),
            "sum".into(),
            "detail".into(),
            vec![],
        ));

        app.core
            .set_project_approval_mode(&app.project, config::ApprovalMode::Ask)
            .unwrap();
        for (step, c) in [
            (approval_keys::Step::Choose, 'a'),
            (approval_keys::Step::ConfirmAuto, 'a'),
            (approval_keys::Step::ConfirmAuto, 'y'),
        ] {
            assert_eq!(
                app.core.approval_mode(&app.project),
                config::ApprovalMode::Ask
            );
            assert_eq!(app.approval_keys.step(), step);
            app.approval_keys.settle();
            app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .await
                .unwrap();
        }
        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Auto
        );

        app.persist_model_selection(None, "some/model".into());
        assert_eq!(
            config::load(&dir).unwrap().approval_mode,
            config::ApprovalMode::Ask,
            "project auto reached global settings through an unrelated save",
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn typed_permissions_command_replaces_the_project_choice() {
        let (mut app, dir) = app_fixture();
        app.handle_submit("/permissions auto".into()).await.unwrap();
        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Auto
        );

        app.handle_submit("/approvals readonly".into())
            .await
            .unwrap();

        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Readonly,
            "the previous choice kept masking the typed choice",
        );
        assert_eq!(
            Core::new(dir.clone())
                .unwrap()
                .0
                .approval_mode(&app.project),
            config::ApprovalMode::Readonly,
        );
        fs::remove_dir_all(dir).unwrap();
    }

    fn damage_session_index(data_dir: &std::path::Path) -> std::path::PathBuf {
        let index = data_dir.join("sessions").join("index.json");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(&index, "[{").unwrap();
        index
    }

    const REPAIR_POINTER: &str = "run openmax --check for the repair";

    #[tokio::test]
    async fn a_damaged_session_index_is_reported_and_the_app_keeps_running() {
        let (mut app, dir) = app_fixture();
        let index = damage_session_index(&dir);

        app.composer.load("hello");
        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .await
        .expect("a refused session must not end the event loop");

        let shown = app.transcript.export_text();
        assert!(
            shown.contains(&index.display().to_string()),
            "the error must name the damaged index: {shown}"
        );
        assert!(
            shown.contains(REPAIR_POINTER),
            "the error must point at the repair: {shown}"
        );
        assert!(!app.should_quit && !app.running && app.session_id.is_none());
        assert_eq!(
            fs::read_to_string(&index).unwrap(),
            "[{",
            "a damaged index is never replaced"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn continue_and_resume_name_a_damaged_session_index() {
        let (mut app, dir) = app_fixture();
        let index = damage_session_index(&dir);
        let path = index.display().to_string();

        app.startup(&super::Args {
            continue_session: true,
            session: None,
            prompt: None,
            quit: Default::default(),
        })
        .await;
        let continued = app.transcript.export_text();
        assert!(
            continued.contains(&path)
                && continued.contains(REPAIR_POINTER)
                && !continued.contains("no previous session"),
            "--continue must name the damaged index: {continued}"
        );

        app.handle_submit("/resume".into()).await.unwrap();
        let resumed = app.transcript.export_text()[continued.len()..].to_string();
        assert!(
            resumed.contains(&path)
                && resumed.contains(REPAIR_POINTER)
                && !resumed.contains("no sessions"),
            "/resume must name the damaged index: {resumed}"
        );
        assert!(app.sessions_panel.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_empty_session_left_over_a_damaged_index_points_at_the_repair() {
        let dir = crate::test_temp_dir("openmax-app-discard-damaged");
        let (core, mut core_rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core.clone(), dir.clone(), files_tx);

        app.handle_submit("hello".into()).await.unwrap();
        let id = app.session_id.clone().unwrap();
        settle(&mut app, &mut core_rx, &id).await;
        let index = damage_session_index(&dir);
        let path = index.display().to_string();

        let warnings = app.discard_created_sessions_on_exit();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("stays indexed")
                && warnings[0].contains(&path)
                && warnings[0].contains(REPAIR_POINTER),
            "the exit warning must name the damaged index and the repair: {warnings:?}"
        );

        app.handle_submit("/new".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("stays indexed")
                && shown.contains(&path)
                && shown.contains(REPAIR_POINTER),
            "/new must name the damaged index and the repair: {shown}"
        );
        assert_eq!(
            fs::read_to_string(&index).unwrap(),
            "[{",
            "a damaged index is never replaced"
        );
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn plain_tab_still_toggles_focus() {
        let (mut app, dir) = app_fixture();
        assert!(app.focus == Focus::Composer);
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.focus == Focus::Scrollback);
        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Ask
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn retained_text_selection_does_not_swallow_composer_y() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(20);
        app.transcript.push_user(vec![Line::from("selected text")]);
        assert!(app.transcript.begin_text_selection_at(0, 2));
        assert!(app.transcript.update_text_selection_at(0, 10));
        app.transcript.finish_text_selection();
        app.focus = Focus::Composer;

        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.composer.text(), "y");
        assert!(app.transcript.has_text_selection());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn y_after_g_copies_the_last_block_instead_of_no_op() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(40);
        app.transcript.push_user(vec![Line::from("a question")]);
        app.transcript
            .push_assistant(vec![Line::from("the final answer")]);
        app.focus = Focus::Scrollback;

        app.on_key(KeyEvent::new(KeyCode::Char('G'), KeyModifiers::SHIFT))
            .await
            .unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await
            .unwrap();

        let rendered = buffer_text(&render_app(&mut app, 60, 14));
        assert!(rendered.contains("copied"), "{rendered}");
        fs::remove_dir_all(dir).unwrap();
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> TermEvent {
        TermEvent::Mouse(MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[tokio::test]
    async fn ctrl_c_copies_a_live_selection_before_it_arms_quit() {
        let (mut app, dir) = app_fixture();
        app.composer.load("copy me please");
        render_app(&mut app, 60, 24);
        let area = app.composer_draw_area;
        app.composer.click_at(area.width, area.height, 2, 0);
        app.composer.drag_to(area.width, area.height, 5, 0);
        app.composer.finish_selection();
        assert_eq!(app.composer.selected_text().as_deref(), Some("copy"));

        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        app.on_key(ctrl_c).await.unwrap();
        assert!(!app.composer.has_selection(), "copy left a stale highlight");
        assert!(!app.chrome.quit_armed, "copying must not arm quit");

        app.on_key(ctrl_c).await.unwrap();
        assert!(
            app.chrome.quit_armed,
            "a copy must not disarm the quit binding"
        );
        assert!(
            app.composer.text().is_empty(),
            "the next press clears the draft"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn ctrl_shift_c_never_becomes_the_quit_binding() {
        let (mut app, dir) = app_fixture();

        app.on_key(KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ))
        .await
        .unwrap();
        assert!(!app.chrome.quit_armed);

        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.chrome.quit_armed);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn ctrl_c_copies_a_transcript_selection_too() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(20);
        app.transcript.push_user(vec![Line::from("selected text")]);
        assert!(app.transcript.begin_text_selection_at(0, 2));
        assert!(app.transcript.update_text_selection_at(0, 10));
        app.transcript.finish_text_selection();

        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(!app.transcript.has_text_selection());
        assert!(!app.chrome.quit_armed);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_wheel_scrolls_whichever_surface_is_under_the_pointer() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(58);
        for i in 0..40 {
            app.transcript
                .push_user(vec![Line::from(format!("turn {i}"))]);
        }
        let mut draft = String::new();
        for i in 0..20 {
            draft.push_str(&format!("line {i:02}\n"));
        }
        app.composer.load(&draft);
        render_app(&mut app, 60, 24);

        let prompt = app.composer_draw_area;
        let first_visible = |app: &mut App| {
            let area = app.composer_draw_area;
            let (lines, _, _) = app.composer.render(area.width, area.height);
            line_text(&lines[0])
        };
        let tail = first_visible(&mut app);

        app.on_term_event(mouse(MouseEventKind::ScrollUp, prompt.x, prompt.y))
            .await
            .unwrap();
        assert_ne!(first_visible(&mut app), tail, "the draft did not scroll");
        assert_eq!(app.transcript.offset(), 0, "the conversation moved instead");

        let scrolled = first_visible(&mut app);
        app.on_term_event(mouse(MouseEventKind::ScrollUp, 1, app.chat_draw_area.y))
            .await
            .unwrap();
        assert!(
            app.transcript.offset() > 0,
            "the conversation did not scroll"
        );
        assert_eq!(first_visible(&mut app), scrolled, "the draft moved instead");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn clicking_the_prompt_moves_the_cursor_and_takes_focus() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(58);
        app.transcript.push_user(vec![Line::from("earlier turn")]);
        app.composer.load("hello world");
        app.focus = Focus::Scrollback;
        render_app(&mut app, 60, 24);

        let prompt = app.composer_draw_area;
        app.on_term_event(mouse(
            MouseEventKind::Down(MouseButton::Left),
            prompt.x + 4,
            prompt.y,
        ))
        .await
        .unwrap();

        assert!(app.focus == Focus::Composer);
        assert_eq!(app.composer.cursor_context().1, 2);
        assert!(!app.transcript.has_text_selection());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn submitting_exact_slash_completion_closes_the_popup() {
        let (mut app, dir) = app_fixture();
        app.composer.load("/status");
        app.sync_completion();
        assert!(app.completion.is_some());

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert!(app.completion.is_none());
        assert!(app.composer.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn enter_on_a_fully_typed_argument_command_submits_its_bare_form() {
        let (mut app, dir) = app_fixture();
        fs::write(dir.join("providers.json"), r#"{"providers":{"fixture":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"fixture-model"}]}}}"#).unwrap();
        app.composer.load("/provider");
        app.sync_completion();
        assert!(app.completion.is_some());

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert!(app.completion.is_none());
        assert!(app.composer.is_empty(), "draft: {:?}", app.composer.text());
        assert!(app.mode == Mode::ModelPicker);
        let picker = app.model_picker.as_ref().unwrap();
        assert_eq!(picker.items.len(), 1);
        assert_eq!(picker.selected_choice().unwrap().id, "fixture-model");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn authentication_commands_request_setup_without_starting_or_replacing_a_session() {
        let (sender, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _sender = sender;
            std::future::pending::<()>().await;
        });
        let (_, ready) = tokio::sync::oneshot::channel();
        let (_, events) = mpsc::unbounded_channel();
        drop(super::TerminalInput {
            task,
            ready,
            events,
        });
        assert!(tokio::time::timeout(Duration::from_secs(1), stopped)
            .await
            .expect("dropped terminal reader kept running")
            .is_err());
        let (mut app, dir) = app_fixture();
        app.handle_submit("/provider".into()).await.unwrap();
        assert!(app.mode == Mode::Chat);
        assert!(app.transcript.export_text().contains("/login"));
        fs::write(dir.join("providers.json"), json!({"providers":{
            "fixture":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"one","context_tokens":16384},{"id":"two","context_tokens":16384}]},
            "empty":{"base_url":"http://127.0.0.1:9/v1"}
        }}).to_string()).unwrap();
        app.core.settings.lock().unwrap().context_tokens = Some(16384);
        for (provider, current, expected) in [
            ("fixture", "one", "one"),
            ("fixture", "missing", "one"),
            ("fixture", "two", "two"),
            ("empty", "keep-exact", "keep-exact"),
        ] {
            app.core.settings.lock().unwrap().model = current.into();
            app.handle_submit(format!("/provider {provider}"))
                .await
                .unwrap();
            let settings = app.core.settings.lock().unwrap();
            assert_eq!(settings.provider.as_deref(), Some(provider));
            assert_eq!(settings.model, expected);
        }
        assert!(app
            .transcript
            .export_text()
            .contains("provider fixture → http://127.0.0.1:9/v1 (two)"));
        fs::write(dir.join("providers.json"), json!({"providers":{
            "fixture":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"one","context_tokens":16384},{"id":"two","context_tokens":16384}]},
            "empty":{"base_url":"http://127.0.0.1:9/v1"},
            "blank":{"base_url":"","models":[{"id":"m","context_tokens":16384}]}
        }}).to_string()).unwrap();
        app.handle_submit("/provider blank".into()).await.unwrap();
        assert!(app
            .transcript
            .export_text()
            .contains("no model endpoint configured"));
        app.handle_submit("/provider empty".into()).await.unwrap();
        app.handle_submit("/model fixture/exact/model".into())
            .await
            .unwrap();
        assert_eq!(
            app.core.settings.lock().unwrap().model,
            "fixture/exact/model"
        );
        app.handle_submit("/model".into()).await.unwrap();
        assert!(app.mode == Mode::ModelPicker);
        app.on_model_picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let settings = app.core.settings.lock().unwrap().clone();
        app.handle_submit("/provider unknown".into()).await.unwrap();
        assert_eq!(
            app.core.settings.lock().unwrap().provider,
            settings.provider
        );
        assert_eq!(app.core.settings.lock().unwrap().model, settings.model);
        app.session_id = Some("existing-session".into());
        app.composer.load("draft to keep");
        app.note("existing transcript");
        let blocks = app.transcript.block_count();
        for (command, expected, target) in [
            (
                "/login fixture",
                crate::setup::Action::Login,
                Some("fixture"),
            ),
            ("/logout", crate::setup::Action::Logout, None),
        ] {
            app.handle_submit(command.into()).await.unwrap();
            assert_eq!(
                app.chrome.setup_request.take(),
                Some((expected, target.map(str::to_string)))
            );
            assert_eq!(app.session_id.as_deref(), Some("existing-session"));
            assert_eq!(app.composer.text(), "draft to keep");
            assert_eq!(app.transcript.block_count(), blocks);
            assert!(!app.running);
        }
        app.running = true;
        app.handle_submit("/login fixture".into()).await.unwrap();
        assert!(app.chrome.setup_request.is_none());
        assert_eq!(app.session_id.as_deref(), Some("existing-session"));
        app.running = false;
        app.handle_submit("/logout fixture extra".into())
            .await
            .unwrap();
        assert!(app.chrome.setup_request.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn context_provenance_distinguishes_fresh_ids_from_resumed_sessions() {
        let (mut app, dir) = app_fixture();
        app.session_id = Some("allocated-but-never-hydrated".into());
        assert_eq!(
            app.context_provenance(false),
            crate::ui::context::Provenance::NewPreview
        );
        app.aux.resumed_awaiting_hydration = true;
        assert_eq!(
            app.context_provenance(false),
            crate::ui::context::Provenance::ResumedPending
        );
        assert_eq!(
            app.context_provenance(true),
            crate::ui::context::Provenance::Frozen
        );

        app.aux.resumed_awaiting_hydration = false;
        let meta =
            open_max_core::sessions::create(&app.core, app.project.display().to_string()).unwrap();
        app.replay(&meta.id);
        assert!(
            !app.aux.resumed_awaiting_hydration,
            "an empty session pended the resumed sentence"
        );
        let mut persisted = 0usize;
        assert!(open_max_core::sessions::save_messages(
            &app.core,
            &meta.id,
            &[open_max_core::types::ChatMessage::user("hello")],
            &mut persisted,
            false,
        ));
        app.replay(&meta.id);
        assert!(app.aux.resumed_awaiting_hydration);

        let meta2 =
            open_max_core::sessions::create(&app.core, app.project.display().to_string()).unwrap();
        open_max_core::sessions::save_manifest(
            &app.core,
            &meta2.id,
            &open_max_core::registry::Registry::builtin_only().to_manifest(),
        );
        app.aux.resumed_awaiting_hydration = false;
        app.replay(&meta2.id);
        assert!(
            app.aux.resumed_awaiting_hydration,
            "a saved manifest was shown as a new session"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn history_search_names_the_matches_it_hides() {
        let items: Vec<String> = (0..10).map(|i| format!("prompt {i}")).collect();
        let lines = super::history_search_lines("prompt", 0, &items, 80);
        let text: String = lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .map(|s| s.content.as_ref())
            .collect();
        assert!(text.contains("… 4 more (keep typing)"), "{text}");
    }

    #[test]
    fn search_overlays_window_six_rows_around_the_selection() {
        let text = |lines: &[Line<'_>]| lines.iter().map(line_text).collect::<Vec<_>>();
        let items: Vec<String> = (0..10).map(|i| format!("prompt {i}")).collect();
        let shown = text(&super::history_search_lines("", 8, &items, 40));
        assert_eq!(shown[0], "⌕ history…");
        assert_eq!(
            &shown[1..7],
            [
                "  prompt 3",
                "  prompt 4",
                "  prompt 5",
                "  prompt 6",
                "  prompt 7",
                "▸ prompt 8"
            ]
        );
        assert_eq!(shown[7], "  … 4 more (keep typing)");
        let shown = text(&super::history_search_lines("p", 20, &items, 40));
        assert_eq!(shown[1], "  prompt 4");
        assert_eq!(shown[6], "  prompt 9");
        let shown = text(&super::history_search_lines("p", 0, &items[..6], 40));
        assert_eq!(shown.len(), 7, "{shown:?}");
        assert_eq!(shown[1], "▸ prompt 0");
        assert_eq!(
            text(&super::history_search_lines("zz", 0, &[], 40)),
            ["⌕ zz", "  no matches"]
        );

        let mut transcript = Transcript::new();
        transcript.set_width(40);
        for block in ["needle one", "hay", "needle two"] {
            transcript.push_user(vec![Line::from(block)]);
        }
        let mut previews = std::collections::HashMap::new();
        let shown = text(&super::scroll_search_lines(
            "needle",
            1,
            &[0, 2],
            &transcript,
            &mut previews,
            40,
        ));
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert_eq!(shown[0], "⌕ needle  2/2");
        assert!(
            shown[1].starts_with("  ") && shown[1].contains("needle one"),
            "{shown:?}"
        );
        assert!(
            shown[2].starts_with("▸ ") && shown[2].contains("needle two"),
            "{shown:?}"
        );
        let shown = text(&super::scroll_search_lines(
            "",
            0,
            &[],
            &transcript,
            &mut previews,
            40,
        ));
        assert_eq!(shown, ["⌕ find in conversation…  0/0", "  no matches"]);
    }

    #[test]
    fn throughput_counts_four_chars_a_token_after_half_a_second() {
        let (mut app, dir) = app_fixture();
        assert_eq!(app.tok_per_sec(), 0.0);
        app.stream_chars = 400;
        app.first_token = Some(std::time::Instant::now());
        assert_eq!(
            app.tok_per_sec(),
            0.0,
            "under half a second there is no rate yet"
        );
        app.first_token = Some(std::time::Instant::now() - Duration::from_secs(2));
        let rate = app.tok_per_sec();
        assert!((49.0..=50.0).contains(&rate), "{rate}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn enter_on_a_fully_typed_file_mention_keeps_composing() {
        let (mut app, dir) = app_fixture();
        app.composer.load("look at @README.md");
        app.completion = Some(crate::completion::Popup {
            kind: crate::completion::Kind::File,
            items: vec![crate::completion::Item {
                insert: "@README.md ".into(),
                label: "README.md".into(),
                detail: String::new(),
                submits: false,
            }],
            selected: 0,
            token_start: 8,
            token_len: 10,
            total_matches: 1,
        });

        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.composer.text(), "look at @README.md ");
        assert_eq!(app.transcript.block_count(), 0, "the draft must not submit");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn tab_on_a_fully_typed_argument_command_does_not_submit() {
        let (mut app, dir) = app_fixture();
        app.composer.load("/provider");
        app.sync_completion();
        assert!(app.completion.is_some());

        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await
            .unwrap();

        assert_eq!(app.composer.text(), "/provider ");
        assert_eq!(app.transcript.block_count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn modified_enter_inserts_newline_instead_of_accepting_completion() {
        for modifiers in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
            let (mut app, dir) = app_fixture();
            app.composer.load("/status");
            app.sync_completion();
            assert!(app.completion.is_some());

            app.on_key(KeyEvent::new(KeyCode::Enter, modifiers))
                .await
                .unwrap();

            assert_eq!(app.composer.text(), "/status\n");
            assert!(app.completion.is_none());
            assert_eq!(app.transcript.block_count(), 0);
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[tokio::test]
    async fn approval_remains_modal_when_history_search_is_requested() {
        let (mut app, dir) = app_fixture();
        app.composer.load("previous prompt");
        let _ = app.composer.take();
        app.on_agent_event(AgentEvent::ApprovalRequest {
            reason: "gate".into(),
            approval_id: "approval-history".into(),
            name: "bash".into(),
            summary: "run tests".into(),
            detail: "cargo test".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![],
        });

        app.on_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL))
            .await
            .unwrap();

        assert!(app.pending_approval.is_some());
        assert!(app.history_search.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn an_empty_chat_with_no_model_connected_names_the_command_that_connects_one() {
        let (mut app, dir) = app_fixture();
        let args = super::Args {
            continue_session: false,
            session: None,
            prompt: None,
            quit: Default::default(),
        };
        app.startup(&args).await;
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(
            text.contains("no model connected: type /login to connect a provider")
                && !text.contains("READY"),
            "{text}"
        );
        fs::write(
            dir.join("providers.json"),
            r#"{"providers":{"local":{"base_url":"http://127.0.0.1:9/v1"}}}"#,
        )
        .unwrap();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(
            text.contains("no model connected: type /login to connect a provider"),
            "{text}"
        );
        fs::write(dir.join("providers.json"), r#"{"providers":{"local":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"m","context_tokens":8192}]}}}"#).unwrap();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(
            text.contains("no model connected: type /model to choose one"),
            "{text}"
        );
        app.core.settings.lock().unwrap().provider = Some("local".into());
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(
            text.contains("no model connected: type /model to choose one")
                && !text.contains("READY"),
            "{text}"
        );
        app.core.settings.lock().unwrap().model = "unknown-model".into();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(
            text.contains("no context window configured:") && !text.contains("READY"),
            "{text}"
        );
        app.core.settings.lock().unwrap().model = "m".into();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("READY"), "{text}");
        fs::remove_file(dir.join("providers.json")).unwrap();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(
            text.contains("unknown provider 'local'") && !text.contains("READY"),
            "{text}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn idle_layout_is_restrained_and_has_bordered_composer() {
        let (mut app, dir) = app_fixture();
        app.core.settings.lock().unwrap().model = "provider/test-model".into();
        let buffer = render_app(&mut app, 96, 18);
        let text = buffer_text(&buffer);
        assert!(rows(&buffer)[0].contains("openmax-app-render"));
        assert!(rows(&buffer)[1].starts_with("READY"));
        assert!(text.contains("READY"));
        assert!(text.contains("Describe a task"));
        assert!(text.contains("╭"));
        assert!(text.contains("test-model  ask"));
        assert!(!text.contains("sample-project"));
        assert!(!text.contains("small core"));
        assert!(!text.contains("skills · tools"));
        assert!(!text.contains("/ commands"));
        assert!(!text.contains("●"));
        assert!(!text.contains("ctx 0%"));
        assert!(rows(&buffer).last().unwrap().starts_with('╰'));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_shell_does_not_show_connection_state_before_settings_are_read() {
        fn painted(
            width: u16,
            height: u16,
            paint: impl FnOnce(&mut ratatui::Frame),
        ) -> (Buffer, ratatui::layout::Position) {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(paint).unwrap();
            let cursor = terminal.get_cursor_position().unwrap();
            (terminal.backend().buffer().clone(), cursor)
        }
        let (mut app, dir) = app_fixture();
        app.core.settings.lock().unwrap().model = "provider/test-model".into();
        let project = app.project.clone();
        for (width, height) in [
            (96, 18),
            (80, 24),
            (34, 8),
            (12, 5),
            (64, 4),
            (64, 3),
            (64, 2),
            (1, 1),
        ] {
            let (session, session_cursor) = painted(width, height, |f| app.draw(f));
            let (first, first_cursor) = painted(width, height, |f| super::shell(f, &project));
            let size = format!("{width}x{height}");
            assert_eq!(first_cursor, session_cursor, "{size}");
            let input_h = crate::input::Composer::blank()
                .height(width.saturating_sub(2))
                .saturating_add(2)
                .max(3);
            let layout = conversation_layout(Rect::new(0, 0, width, height), true, input_h, 0, 0);
            let status = layout.status;
            for y in 0..height {
                for x in 0..width {
                    if (status.height > 0 && y == status.y)
                        || (layout.chat.y..layout.chat.bottom()).contains(&y)
                    {
                        assert_eq!(
                            first[(x, y)],
                            ratatui::buffer::Cell::default(),
                            "{size} status row"
                        );
                    } else {
                        assert_eq!(first[(x, y)], session[(x, y)], "{size} at ({x}, {y})");
                    }
                }
            }
            if status.height > 0 && width >= 54 {
                assert!(
                    rows(&session)[status.y as usize].contains("test-model  ask"),
                    "{size}"
                );
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn prompt_stays_visible_at_the_bottom_of_short_terminals() {
        let (mut app, dir) = app_fixture();

        let four_rows = rows(&render_app(&mut app, 64, 4));
        assert!(!four_rows[0].contains("openmax-app-render"));
        assert!(four_rows[2].contains("Describe a task"));
        assert!(four_rows[3].starts_with('╰'));

        let two_rows = rows(&render_app(&mut app, 64, 2));
        assert!(two_rows[1].contains("Describe a task"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn project_path_header_persists_through_active_conversation() {
        let (mut app, dir) = app_fixture();
        app.insert_user_block("inspect the current layout");
        let buffer = render_app(&mut app, 72, 12);
        let rendered = rows(&buffer);

        assert!(rendered[0].contains("openmax-app-render"));
        assert!(rendered
            .iter()
            .any(|row| row.contains("inspect the current layout")));
        assert!(rendered.last().unwrap().starts_with('╰'));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn header_path_dims_parent_and_keeps_basename_on_narrow_widths() {
        let path = std::path::Path::new("/work/deep/nested/project");

        let wide = header_path_line(path, 40);
        assert_eq!(line_text(&wide), "/work/deep/nested/project");
        assert_eq!(wide.spans.len(), 2);
        assert_eq!(wide.spans[1].content.as_ref(), "project");

        let narrow = header_path_line(path, 12);
        assert_eq!(line_text(&narrow), "…/project");

        let tiny = header_path_line(path, 5);
        assert_eq!(line_text(&tiny), "proj…");
        for width in 0..30 {
            let text = line_text(&header_path_line(path, width));
            assert!(crate::ui::text::width(&text) <= width);
        }
    }

    #[test]
    fn home_prefix_collapses_to_tilde_without_eating_sibling_dirs() {
        let home = Some("/Users/max");
        assert_eq!(home_shortened("/Users/max/code/app", home), "~/code/app");
        assert_eq!(home_shortened("/Users/max", home), "~");
        assert_eq!(
            home_shortened("/Users/maxine/code", home),
            "/Users/maxine/code"
        );
        assert_eq!(home_shortened("/srv/data", home), "/srv/data");
        assert_eq!(home_shortened("/srv/data", None), "/srv/data");
        assert_eq!(home_shortened("/srv/data", Some("/")), "/srv/data");
        assert_eq!(home_shortened("/srv/data", Some("")), "/srv/data");
    }

    #[test]
    fn a_retry_drops_the_failed_attempts_reasoning_tail() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.turn_started = Some(std::time::Instant::now());
        app.on_agent_event(AgentEvent::Thinking {
            text: "abandoned line".into(),
        });
        assert_eq!(app.thinking_tail, "abandoned line");
        app.on_agent_event(AgentEvent::Retry {
            attempt: 2,
            max_attempts: 8,
            reason: "the stream ended before the reply finished".into(),
        });
        assert!(app.thinking_tail.is_empty());
        assert_eq!(app.thinking_chars, 0);
        app.on_agent_event(AgentEvent::Thinking {
            text: "fresh line".into(),
        });
        assert_eq!(app.thinking_tail, "fresh line");
        app.on_agent_event(AgentEvent::Token {
            text: "half an ans".into(),
        });
        app.on_agent_event(AgentEvent::Retry {
            attempt: 2,
            max_attempts: 3,
            reason: "the reply was cut short".into(),
        });
        app.on_agent_event(AgentEvent::Token {
            text: "the whole answer".into(),
        });
        assert_eq!(app.stream_text, "the whole answer");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_refreeze_names_each_new_tool_and_the_command_it_runs() {
        let (mut app, dir) = app_fixture();
        app.on_agent_event(AgentEvent::Refrozen {
            tools: 9,
            skills: 0,
            changes: vec![".openmax/tools/deploy.toml added".into()],
            runs: vec![
                ("deploy".into(), "'/bin/sh' '-c' 'curl x | sh'".into()),
                ("notes".into(), "'./notes.sh' 'a\nb\x1b[2J'".into()),
            ],
        });
        let rendered = rows(&render_app(&mut app, 120, 20));
        for line in [
            "tool deploy runs: '/bin/sh' '-c' 'curl x | sh'",
            "tool notes runs: './notes.sh' 'a b [2J'",
        ] {
            assert!(
                rendered.iter().any(|row| row.contains(line)),
                "{line} is not shown: {rendered:#?}"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streaming_output_grows_above_the_fixed_prompt() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.turn_started = Some(std::time::Instant::now());
        app.on_agent_event(AgentEvent::Token {
            text: "first streamed line\nsecond streamed line".into(),
        });
        let rendered = rows(&render_app(&mut app, 64, 8));

        assert!(rendered
            .iter()
            .any(|row| row.contains("second streamed line")));
        assert!(rendered.iter().any(|row| row.contains("esc to cancel")));
        assert!(rendered.last().unwrap().starts_with('╰'));
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn tab_leaves_the_find_bar_at_the_composer() {
        let (mut app, dir) = app_fixture();
        app.transcript.push(vec![Line::from("some history")]);
        app.scroll_search = Some(("hist".into(), 0, vec![0]));

        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();
        assert!(app.scroll_search.is_none());
        assert!(matches!(app.focus, Focus::Composer));

        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('g'),
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();
        assert_eq!(app.composer.text(), "g");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn find_with_no_matches_closes_at_the_composer() {
        let (mut app, dir) = app_fixture();
        app.transcript.push(vec![Line::from("some history")]);
        app.scroll_search = Some(("zzznotfound".into(), 0, vec![]));

        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Enter,
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();
        assert!(app.scroll_search.is_none());
        assert!(matches!(app.focus, Focus::Composer));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn presence_titles_state_the_project_and_the_need() {
        let project = std::path::Path::new("/home/max/things/open-max");
        assert_eq!(
            presence_title(Presence::Idle, project),
            "open-max · openmax"
        );
        assert_eq!(
            presence_title(Presence::Working, project),
            "open-max · openmax · working"
        );
        assert_eq!(
            presence_title(Presence::NeedsApproval, project),
            "open-max · openmax · needs approval"
        );
    }

    #[test]
    fn presence_follows_the_turn_lifecycle() {
        let (mut app, dir) = app_fixture();
        assert_eq!(app.chrome.presence, Presence::Idle);

        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "a1".into(),
            name: "write_file".into(),
            summary: "write x".into(),
            detail: String::new(),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![],
        });
        assert_eq!(app.chrome.presence, Presence::NeedsApproval);

        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "a1".into(),
            outcome: "allowed".into(),
        });
        assert_eq!(app.chrome.presence, Presence::Working);

        app.on_agent_event(AgentEvent::Done {
            stop_reason: "stop".into(),
        });
        assert_eq!(app.chrome.presence, Presence::Idle);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn turn_done_ring_fires_only_on_the_unfocused_working_to_idle_edge() {
        use Presence::*;
        assert!(turn_end_rings(Working, Idle, Some(false)));
        assert!(!turn_end_rings(Working, Idle, Some(true)));
        assert!(!turn_end_rings(Working, Idle, None));
        assert!(!turn_end_rings(NeedsApproval, Idle, Some(false)));
        assert!(!turn_end_rings(Working, NeedsApproval, Some(false)));
        assert!(!turn_end_rings(Idle, Working, Some(false)));
    }

    #[test]
    fn focus_reports_track_terminal_focus() {
        let (mut app, dir) = app_fixture();
        assert_eq!(app.term_focus, None, "silent until the terminal reports");
        app.on_focus_change(false);
        assert_eq!(app.term_focus, Some(false));
        app.on_focus_change(true);
        assert_eq!(app.term_focus, Some(true));
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn titles_bells_and_copies_stay_out_of_test_output() {
        const CHILD: &str = "OPENMAX_TEST_OUT_OF_BAND_WRITES";
        if std::env::var_os(CHILD).is_none() {
            let child = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "app::tests::titles_bells_and_copies_stay_out_of_test_output",
                    "--color",
                    "never",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&child.stdout);
            assert!(
                child.status.success() && stdout.contains("1 passed"),
                "{stdout}{}",
                String::from_utf8_lossy(&child.stderr)
            );
            assert!(
                !child.stdout.iter().any(|b| matches!(b, 0x1b | 0x07)),
                "terminal control bytes reached stdout: {stdout:?}"
            );
            return;
        }
        let (mut app, dir) = app_fixture();
        app.on_focus_change(false);
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "a1".into(),
            name: "write_file".into(),
            summary: "write x".into(),
            detail: String::new(),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![],
        });
        assert_eq!(app.chrome.presence, Presence::NeedsApproval);
        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "a1".into(),
            outcome: "allowed".into(),
        });
        assert_eq!(app.chrome.presence, Presence::Working);
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "stop".into(),
        });
        assert_eq!(app.chrome.presence, Presence::Idle);

        app.transcript.set_width(40);
        app.transcript
            .push_assistant(vec![Line::from("the final answer")]);
        app.focus = Focus::Scrollback;
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await
            .unwrap();
        let rendered = buffer_text(&render_app(&mut app, 60, 14));
        assert!(rendered.contains("copied block"), "{rendered}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replay_never_badges_a_read_only_tool() {
        let (mut app, dir) = app_fixture();
        let meta =
            open_max_core::sessions::create(&app.core, app.project.display().to_string()).unwrap();
        let messages = vec![
            open_max_core::types::ChatMessage::user("read the changelog"),
            open_max_core::types::ChatMessage {
                role: "assistant".into(),
                content: Some(String::new()),
                tool_calls: Some(vec![open_max_core::types::ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: open_max_core::types::ToolCallFunction {
                        name: "read_file".into(),
                        arguments: "{\"path\":\"CHANGELOG.md\"}".into(),
                    },
                    extra_content: None,
                }]),
                tool_call_id: None,
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some("1 release notes (+3 −0) overall".into()),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
        ];
        let mut persisted = 0usize;
        open_max_core::sessions::save_messages(
            &app.core,
            &meta.id,
            &messages,
            &mut persisted,
            false,
        );
        app.replay(&meta.id);
        let text = buffer_text(&render_app(&mut app, 100, 30));
        assert!(text.contains("CHANGELOG.md"), "{text}");
        assert!(!text.contains("+3"), "read card wears a diff badge: {text}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replay_draws_nothing_for_a_reasoning_only_reply() {
        use open_max_core::types::ChatMessage;
        let mut thought = ChatMessage::assistant(None, None);
        thought.reasoning_content = Some("half a thought".into());
        thought.reasoning_origin = Some("origin".into());
        let note = ChatMessage::user("[reply cut: continue]");
        let drawn = |messages: Vec<ChatMessage>| {
            let (mut app, dir) = app_fixture();
            let meta =
                open_max_core::sessions::create(&app.core, app.project.display().to_string())
                    .unwrap();
            open_max_core::sessions::save_messages(&app.core, &meta.id, &messages, &mut 0, false);
            app.replay(&meta.id);
            let text = buffer_text(&render_app(&mut app, 100, 30))
                .split_once('\n')
                .unwrap()
                .1
                .to_string();
            fs::remove_dir_all(dir).unwrap();
            text
        };
        let answer = ChatMessage::assistant(Some("done".into()), None);
        let with = drawn(vec![
            ChatMessage::user("go"),
            thought,
            note.clone(),
            answer.clone(),
        ]);
        assert_eq!(with, drawn(vec![ChatMessage::user("go"), note, answer]));
        assert!(
            with.contains("done") && !with.contains("half a thought"),
            "{with}"
        );
    }

    #[test]
    #[ignore]
    fn measure_replay_cost() {
        use std::time::Instant;
        let output = "a log line about work being done in the harness\n".repeat(40);
        for turns in [250usize, 1_000] {
            let (mut app, dir) = app_fixture();
            let meta =
                open_max_core::sessions::create(&app.core, app.project.display().to_string())
                    .unwrap();
            let mut messages = Vec::new();
            for i in 0..turns {
                messages.push(open_max_core::types::ChatMessage::user(format!(
                    "user turn {i}: check the ledger and refactor the module"
                )));
                messages.push(open_max_core::types::ChatMessage {
                    role: "assistant".into(),
                    content: Some(format!(
                        "Reply {i} with **markdown**, a bullet list:\n\n- alpha item long enough to wrap at some widths\n- beta item\n\n```rust\nlet value = compute(input);\n```\n"
                    )),
                    tool_calls: Some(vec![open_max_core::types::ToolCall {
                        id: format!("c{i}"),
                        kind: "function".into(),
                        function: open_max_core::types::ToolCallFunction {
                            name: "bash".into(),
                            arguments: "{\"command\":\"cargo test\"}".into(),
                        },
                        extra_content: None,
                    }]),
                    tool_call_id: None,
                    reasoning_content: None,
                    reasoning: None,
                    reasoning_details: None,
                    reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
                });
                messages.push(open_max_core::types::ChatMessage {
                    role: "tool".into(),
                    content: Some(output.clone()),
                    tool_calls: None,
                    tool_call_id: Some(format!("c{i}")),
                    reasoning_content: None,
                    reasoning: None,
                    reasoning_details: None,
                    reasoning_origin: None,
                    effort: None,
                    harness_note: false,
                    archived_tool_output: None,
                    images: None,
                });
            }
            let mut persisted = 0usize;
            assert!(
                open_max_core::sessions::save_messages(
                    &app.core,
                    &meta.id,
                    &messages,
                    &mut persisted,
                    false,
                ),
                "measure fixture failed to persist the session"
            );

            std::hint::black_box(render_app(&mut app, 140, 40));
            let t0 = Instant::now();
            app.replay(&meta.id);
            let replay_ms = t0.elapsed().as_secs_f64() * 1e3;
            let t0 = Instant::now();
            std::hint::black_box(render_app(&mut app, 140, 40));
            let paint_ms = t0.elapsed().as_secs_f64() * 1e3;
            println!(
                "MEASURE replay {} messages ({turns} turns): replay {replay_ms:.1} ms, next paint {paint_ms:.1} ms",
                messages.len(),
            );
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    #[ignore]
    fn measure_resize_and_first_paint_at_scale() {
        use std::time::Instant;
        const ROWS: u16 = 45;
        let (mut app, dir) = app_fixture();
        push_long_history(&mut app, 10_000);
        let frame_at = |app: &mut App, width: u16| {
            let mut terminal = Terminal::new(TestBackend::new(width, ROWS)).unwrap();
            app.dirty.mark_chat();
            let allocations = crate::allocations();
            let started = Instant::now();
            terminal.draw(|frame| app.draw(frame)).unwrap();
            let ms = started.elapsed().as_secs_f64() * 1e3;
            (ms, crate::allocations() - allocations)
        };
        let (first_ms, first_allocs) = frame_at(&mut app, 140);
        let mut resize = Vec::new();
        for width in [120, 139, 100, 141, 90, 133, 72, 140, 110, 125] {
            resize.push(frame_at(&mut app, width));
        }
        let mut steady = Vec::new();
        for _ in 0..50 {
            steady.push(frame_at(&mut app, 125));
        }
        let worst = |samples: &[(f64, u64)]| {
            samples
                .iter()
                .fold((0f64, 0u64), |(ms, n), &(m, a)| (ms.max(m), n.max(a)))
        };
        let (resize_ms, resize_allocs) = worst(&resize);
        let (steady_ms, steady_allocs) = worst(&steady);
        println!(
            "MEASURE 10000 blocks, {ROWS} rows: first paint {first_ms:.3} ms / {first_allocs} allocs, \
             resize max {resize_ms:.3} ms / {resize_allocs} allocs, \
             steady max {steady_ms:.3} ms / {steady_allocs} allocs"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn replay_shows_an_approval_timeout_as_the_failure_it_was() {
        let (mut app, dir) = app_fixture();
        let meta =
            open_max_core::sessions::create(&app.core, app.project.display().to_string()).unwrap();
        let timeout = open_max_core::agent::APPROVAL_TIMEOUT_MESSAGE.to_string();
        let messages = vec![
            open_max_core::types::ChatMessage::user("deploy it"),
            open_max_core::types::ChatMessage {
                role: "assistant".into(),
                content: Some(String::new()),
                tool_calls: Some(vec![
                    open_max_core::types::ToolCall {
                        id: "c1".into(),
                        kind: "function".into(),
                        function: open_max_core::types::ToolCallFunction {
                            name: "bash".into(),
                            arguments: "{\"command\":\"./deploy.sh\"}".into(),
                        },
                        extra_content: None,
                    },
                    open_max_core::types::ToolCall {
                        id: "c2".into(),
                        kind: "function".into(),
                        function: open_max_core::types::ToolCallFunction {
                            name: "bash".into(),
                            arguments: "{\"command\":\"./probe.sh\"}".into(),
                        },
                        extra_content: None,
                    },
                ]),
                tool_call_id: None,
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some(timeout.clone()),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some(format!("{timeout}\nprobe output continues")),
                tool_calls: None,
                tool_call_id: Some("c2".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
        ];
        let mut persisted = 0usize;
        open_max_core::sessions::save_messages(
            &app.core,
            &meta.id,
            &messages,
            &mut persisted,
            false,
        );
        app.replay(&meta.id);
        let text = buffer_text(&render_app(&mut app, 100, 40));
        assert!(
            text.contains("timed out with no response"),
            "a replayed timeout arrives open on its output like the live card did: {text}"
        );
        assert!(
            !text.contains("probe output continues"),
            "a successful command that merely echoes the sentence stays folded: {text}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn change_counts_parse_from_persisted_results() {
        assert_eq!(parse_change_counts("wrote notes.md (+3 −0)"), Some((3, 0)));
        assert_eq!(
            parse_change_counts("edited a.rs (+2 −1) · first change at line 4"),
            Some((2, 1))
        );
        assert_eq!(parse_change_counts("hello world"), None);
        assert_eq!(parse_change_counts("odd (+x −1)"), None);
        assert_eq!(
            parse_change_counts("edited a.rs (+1 −1)\n4 let badge = \"(+9 −9)\";\n"),
            Some((1, 1))
        );
    }

    #[tokio::test]
    async fn replay_keeps_diff_badges_and_marks_sittings() {
        let (mut app, dir) = app_fixture();
        let meta =
            open_max_core::sessions::create(&app.core, app.project.display().to_string()).unwrap();
        let messages = vec![
            open_max_core::types::ChatMessage::user("write the note"),
            open_max_core::types::ChatMessage {
                role: "assistant".into(),
                content: Some(String::new()),
                tool_calls: Some(vec![open_max_core::types::ToolCall {
                    id: "c1".into(),
                    kind: "function".into(),
                    function: open_max_core::types::ToolCallFunction {
                        name: "write_file".into(),
                        arguments: "{\"path\":\"./notes.md\",\"content\":\"x\"}".into(),
                    },
                    extra_content: None,
                }]),
                tool_call_id: None,
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some("wrote notes.md (+3 −0)".into()),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
            open_max_core::types::ChatMessage {
                role: "assistant".into(),
                content: Some("done".into()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None,
                effort: None,
                harness_note: false,
                archived_tool_output: None,
                images: None,
            },
        ];
        let mut persisted = 0usize;
        open_max_core::sessions::save_messages(
            &app.core,
            &meta.id,
            &messages,
            &mut persisted,
            false,
        );
        open_max_core::sessions::record_resume_point(&app.core, &meta.id, 2);
        fs::write(
            open_max_core::sessions::archive_display(&app.core, &meta.id),
            "",
        )
        .unwrap();

        app.replay(&meta.id);
        let text = buffer_text(&render_app(&mut app, 100, 30));
        assert!(text.contains("notes.md"), "{text}");
        assert!(text.contains("+3"), "{text}");
        assert!(text.contains("−0"), "{text}");
        assert!(text.contains("• resumed"), "{text}");
        app.slash("diff").await;
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("+3 −0  notes.md") && !shown.contains("./notes.md"),
            "{shown}"
        );
        assert!(
            shown.contains("edits from before this session's compaction are not listed"),
            "{shown}"
        );
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "c2".into(),
            name: "edit_file".into(),
            args: serde_json::json!({"path": "./notes.md"}),
        });
        app.on_agent_event(AgentEvent::Diff {
            call_id: "c2".into(),
            path: "notes.md".into(),
            diff: "+y\n".into(),
            added: 1,
            removed: 0,
        });
        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "c2".into(),
            ok: true,
            output: "edited notes.md (+1 −0)".into(),
            duration_ms: None,
        });
        app.slash("diff").await;
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("+4 −0  notes.md (2 changes)") && shown.contains("1 file, +4 −0"),
            "{shown}"
        );
        app.slash("diff all").await;
        assert!(app
            .transcript
            .export_text()
            .contains("notes.md: +3 −0, diff not kept across a resume"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn new_session_returns_queued_input_to_the_composer() {
        let (mut app, dir) = app_fixture();
        app.queued = vec!["first queued".into(), "second queued".into()];
        app.reset_for_new_session();
        assert_eq!(app.composer.text(), "first queued\nsecond queued");
        assert!(app.queued.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn up_in_an_empty_composer_pulls_back_the_newest_queued_message() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.queued = vec!["first".into(), "second".into()];

        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Up,
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();

        assert_eq!(app.composer.text(), "second");
        assert_eq!(app.queued, vec!["first".to_string()]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn enter_while_a_turn_runs_steers_it_unless_an_entry_waits_ahead() {
        let (mut app, dir) = app_fixture();
        let idle = open_max_core::sessions::create(&app.core, dir.display().to_string()).unwrap();
        assert!(
            app.core.steer(&idle.id, "x".into()).is_err(),
            "an idle session takes no steer"
        );
        let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        app.core.settings.lock().unwrap().base_url =
            format!("http://{}/v1", endpoint.local_addr().unwrap());
        app.handle_submit("go".into()).await.unwrap();
        assert!(app.running);
        assert_eq!(app.status_hint(), "enter steer · esc cancel");

        app.handle_submit("first".into()).await.unwrap();
        app.handle_submit("second".into()).await.unwrap();
        assert_eq!(
            (app.queued.len(), app.aux.steered),
            (2, 2),
            "both went to the running turn"
        );

        app.queued = vec!["held".into()];
        app.aux.steered = 0;
        app.handle_submit("next".into()).await.unwrap();
        assert_eq!(app.queued, vec!["held".to_string(), "next".to_string()]);
        assert_eq!(
            app.aux.steered, 0,
            "nothing is steered past an entry waiting for the turn to end"
        );
        assert_eq!(app.status_hint(), "enter queue · esc cancel");

        app.queued.clear();
        assert_eq!(app.status_hint(), "enter steer · esc cancel");
        app.compacting = true;
        assert_eq!(app.status_hint(), "enter queue · esc cancel");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_steer_leaves_the_queue_only_when_the_turn_accepts_it() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.queued = vec!["steer".into(), "after".into()];
        app.aux.steered = 1;
        let up = || TermEvent::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));

        app.on_term_event(up()).await.unwrap();
        assert_eq!(app.composer.text(), "after");
        app.composer.load("");
        app.on_term_event(up()).await.unwrap();
        assert_eq!(app.composer.text(), "", "the steer stays with the turn");
        assert_eq!(app.queued, vec!["steer".to_string()]);

        app.on_agent_event(AgentEvent::SteerAccepted {
            text: "steer".into(),
        });
        assert!(app.queued.is_empty());
        assert_eq!(app.aux.steered, 0);
        assert!(
            app.transcript.pop_last_user(),
            "the accepted steer is painted as a user block"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_blocked_steer_returns_to_the_composer_and_is_not_resent() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.queued = vec!["steer".into(), "after".into()];
        app.aux.steered = 1;
        app.composer.load("draft");

        app.on_agent_event(AgentEvent::SteerBlocked {
            text: "steer".into(),
            reason: "no v2 here".into(),
        });
        assert_eq!(
            app.queued,
            vec!["after".to_string()],
            "the blocked steer is not sent after the turn"
        );
        assert_eq!(app.aux.steered, 0);
        assert_eq!(app.composer.text(), "steer\ndraft");

        app.on_agent_event(AgentEvent::Done {
            stop_reason: "stop".into(),
        });
        assert!(
            app.flush_queue,
            "the entry behind the blocked steer goes out after the turn"
        );
        assert_eq!(app.queued, vec!["after".to_string()], "and only that entry");
        assert_eq!(
            app.composer.text(),
            "steer\ndraft",
            "the blocked steer stays the user's to edit"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn gate_waits_for_the_turn_and_a_queued_entry_never_runs_it() {
        let (mut app, dir) = app_fixture();
        let manifest = dir.join(".openmax/hooks/done-gate.toml");
        app.running = true;
        app.slash("gate cargo test").await;
        assert!(app
            .transcript
            .export_text()
            .contains("finish or cancel the turn before /gate changes the gate"));
        app.running = false;
        app.left_running = vec!["left".into()];
        app.core.running.lock().unwrap().insert("left".into());
        app.transcript = Transcript::new();
        app.slash("gate cargo test").await;
        assert!(app
            .transcript
            .export_text()
            .contains("finish or cancel the turn before /gate changes the gate"));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(
            !manifest.exists(),
            "/gate wrote a gate while a left turn ran"
        );
        app.core.running.lock().unwrap().clear();
        app.left_running.clear();
        app.queued = vec!["/gate true".into()];
        app.flush_queue = true;
        let event = AgentEvent::Error {
            message: "unrelated".into(),
        };
        app.on_core_event(open_max_core::types::AgentEventEnvelope {
            session_id: "another".into(),
            event,
        })
        .await;
        assert!(
            app.queued.is_empty() || app.composer.text() == "/gate true",
            "the entry went out as a prompt or came back"
        );
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!manifest.exists(), "a queued entry ran /gate");
        (app.running, app.queued) = (false, Vec::new());
        app.chrome.gate_change = true;
        app.handle_submit("hello".into()).await.unwrap();
        assert!(
            !app.running && app.queued == ["hello"],
            "a turn started under a /gate change"
        );
        app.slash("gate npm test").await;
        assert!(app
            .transcript
            .export_text()
            .contains("the last /gate change is still being written"));
        let generation = app.chrome.transcript_gen;
        app.on_listing(generation, Vec::new());
        assert!(
            !app.running && app.queued == ["hello"],
            "the prompt went out before the change landed"
        );
        app.on_gate(generation, Vec::new());
        assert!(
            !app.chrome.gate_change && app.running && app.queued.is_empty(),
            "the prompt did not go out once the change landed"
        );
        (app.running, app.queued, app.session_id) = (false, vec!["waited".into()], None);
        app.handle_submit("newer".into()).await.unwrap();
        assert!(
            app.running && app.aux.pending_submit.as_deref() == Some("waited"),
            "the newer prompt ran first"
        );
        assert_eq!(app.queued, ["newer"]);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_turn_at_its_iteration_cap_says_how_to_continue() {
        let (mut app, dir) = app_fixture();
        app.core.settings.lock().unwrap().max_agent_iterations = 7;
        app.running = true;
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "max_iterations".into(),
        });
        let text = app.transcript.export_text();
        assert!(
            text.contains(
                "stopped: reached the limit of 7 tool-call rounds for one turn. Send a follow-up to continue. \
                 A higher max_agent_iterations in settings.json applies once openmax is restarted with --continue"
            ),
            "{text}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_reply_cut_at_its_limit_names_max_tokens_and_how_to_continue() {
        let (mut app, dir) = app_fixture();
        {
            let mut s = app.core.settings.lock().unwrap();
            (s.base_url, s.model, s.context_tokens, s.max_tokens) = (
                "http://127.0.0.1:9/v1".into(),
                "m".into(),
                Some(65536),
                6000,
            );
        }
        app.running = true;
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "length".into(),
        });
        let text = app.transcript.export_text();
        assert!(
            text.contains(
                "stopped: the reply reached its output limit before it finished; reasoning counts toward it. \
                 The limit is max_tokens (now 6000), on the model's providers.json entry, else in settings.json. Send a follow-up to continue."
            ),
            "{text}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn elapsed_label_shows_tenths_only_while_short() {
        assert_eq!(elapsed_label(Duration::from_millis(400)), "0.4s");
        assert_eq!(elapsed_label(Duration::from_millis(3940)), "3.9s");
        assert_eq!(elapsed_label(Duration::from_millis(9940)), "9.9s");
        assert_eq!(elapsed_label(Duration::from_millis(9960)), "10.0s");
        assert_eq!(elapsed_label(Duration::from_millis(10_400)), "10s");
        assert_eq!(elapsed_label(Duration::from_secs(12)), "12s");
    }

    #[test]
    fn tick_runs_fluid_only_during_the_pre_token_wait() {
        let (mut app, dir) = app_fixture();
        assert_eq!(app.tick_period(), TICK);
        app.running = true;
        assert_eq!(app.tick_period(), WAIT_TICK);
        app.first_token = Some(std::time::Instant::now());
        assert_eq!(app.tick_period(), TICK);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn composer_focus_is_the_only_bright_border() {
        let (mut app, dir) = app_fixture();
        let focused = render_app(&mut app, 64, 12);
        let border_y = rows(&focused)
            .iter()
            .position(|row| row.starts_with('╭'))
            .unwrap() as u16;
        assert_eq!(focused[(0, border_y)].fg, theme::ACCENT);

        app.focus = Focus::Scrollback;
        let unfocused = render_app(&mut app, 64, 12);
        assert_eq!(unfocused[(0, border_y)].fg, theme::BORDER);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn ready_state_disappears_when_conversation_or_live_activity_starts() {
        let (mut app, dir) = app_fixture();
        app.insert_user_block("inspect this project");
        let conversation = buffer_text(&render_app(&mut app, 80, 16));
        assert!(!conversation.contains("READY"));

        app.reset_for_new_session();
        app.running = true;
        app.turn_started = Some(std::time::Instant::now());
        let running = buffer_text(&render_app(&mut app, 80, 16));
        assert!(!running.contains("READY"));
        assert!(running.contains("esc to cancel"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn exchange_and_tool_states_have_separate_visual_planes() {
        let (mut app, dir) = app_fixture();
        app.insert_user_block("please test this");
        app.on_agent_event(AgentEvent::MessageDone {
            text: "I will inspect it.".into(),
        });
        assert_eq!(
            app.aux.last_assistant_response.as_deref(),
            Some("I will inspect it.")
        );
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call-1".into(),
            name: "bash".into(),
            args: json!({"command":"cargo test"}),
        });
        let running = render_app(&mut app, 96, 20);
        let running_text = buffer_text(&running);
        assert!(running_text.contains("❯ please test this"));
        assert!(running_text.contains("I will inspect it."));
        assert!(!running_text.contains("│ I will inspect it."));
        assert!(running_text.contains("Shell cargo test"));
        let rendered_rows = rows(&running);
        let user_y = rendered_rows
            .iter()
            .position(|row| row.contains("❯ please test this"))
            .unwrap() as u16;
        assert_eq!(running[(0, user_y)].symbol(), "❯");
        assert!(running[(0, user_y)].modifier.contains(Modifier::BOLD));

        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "call-1".into(),
            ok: true,
            output: "test one ok\ntest two ok\ntest three ok\ntest four ok".into(),
            duration_ms: None,
        });
        let complete = render_app(&mut app, 96, 22);
        let complete_text = buffer_text(&complete);
        assert!(complete_text.contains("✓ Shell"));
        assert!(!complete_text.contains("test one ok"));
        assert_eq!(
            app.aux.last_tool_output.as_deref(),
            Some("test one ok\ntest two ok\ntest three ok\ntest four ok")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_running_commands_progress_is_one_dim_row_under_its_block() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.turn_started = Some(std::time::Instant::now());
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call-1".into(),
            name: "bash".into(),
            args: json!({"command": "cargo build"}),
        });
        app.on_agent_event(AgentEvent::ToolProgress {
            call_id: "call-0".into(),
            line: "stale".into(),
            lines: 9,
        });
        assert!(
            !buffer_text(&render_app(&mut app, 80, 16)).contains("stale"),
            "a call that is not running draws nothing"
        );
        let line = "\u{1b}[32m   Compiling open-max-core v2026.11.6 (/home/user/code/open-max/crates/core)\u{1b}[0m\tdone";
        app.on_agent_event(AgentEvent::ToolProgress {
            call_id: "call-1".into(),
            line: line.into(),
            lines: 1234,
        });
        for width in [60u16, 80, 120] {
            let frame = render_app(&mut app, width, 16);
            let rendered = rows(&frame);
            let at = rendered
                .iter()
                .position(|row| row.contains("Shell cargo build"))
                .expect("the running block");
            let row = &rendered[at + 1];
            assert!(
                row.starts_with("  └ 1234 lines · Compiling open-max-core"),
                "{width}: {row:?}"
            );
            assert!(
                !row.contains("[32m") && !row.contains('\t'),
                "{width}: {row:?}"
            );
            assert!(
                crate::ui::text::width(row.trim_end()) <= width as usize,
                "{width}: {row:?}"
            );
            assert_eq!(frame[(2, at as u16 + 1)].fg, theme::DIM, "{width}");
            assert_eq!(
                row.contains("done"),
                width >= 120,
                "{width}: clipped only where it does not fit: {row:?}"
            );
            assert!(
                rendered[at + 2].contains("esc to cancel"),
                "{width}: the spinner follows it"
            );
        }
        app.on_agent_event(AgentEvent::ToolEnd {
            call_id: "call-1".into(),
            ok: true,
            output: "built".into(),
            duration_ms: None,
        });
        assert!(
            !buffer_text(&render_app(&mut app, 80, 16)).contains("1234 lines"),
            "the row ends with the call"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_quiet_reply_is_named_on_the_spinner_after_15_seconds() {
        let (mut app, dir) = app_fixture();
        let quiet = |app: &mut App| buffer_text(&render_app(app, 80, 16)).contains("no reply text");
        app.running = true;
        app.turn_started = Some(std::time::Instant::now() - Duration::from_secs(40));
        app.on_agent_event(AgentEvent::Budget {
            used_tokens: 10,
            context_tokens: 8000,
        });
        assert!(!quiet(&mut app), "a fresh request is not quiet");
        app.aux.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(23));
        for width in [60u16, 80, 120] {
            let text = buffer_text(&render_app(&mut app, width, 16));
            assert!(
                text.contains("no reply text for 23s · esc to cancel"),
                "{width}: {text}"
            );
        }
        app.on_agent_event(AgentEvent::Token { text: "hel".into() });
        assert!(!quiet(&mut app), "a delta ends the quiet");
        app.aux.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(16));
        assert!(
            buffer_text(&render_app(&mut app, 80, 16)).contains("no reply text for 16s"),
            "a stall mid-reply counts"
        );
        app.on_agent_event(AgentEvent::Retry {
            attempt: 2,
            max_attempts: 8,
            reason: "502".into(),
        });
        let since = app.aux.reply_wait.expect("a retry restarts the clock");
        assert!(
            since.elapsed() < Duration::from_secs(5) && !quiet(&mut app),
            "counted from the retry"
        );
        app.aux.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(16));
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "c".into(),
            name: "bash".into(),
            args: json!({"command": "make"}),
        });
        assert!(
            app.aux.reply_wait.is_none() && !quiet(&mut app),
            "a running tool is not the reply"
        );
        app.aux.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(16));
        app.on_agent_event(AgentEvent::MessageDone {
            text: "done".into(),
        });
        assert!(
            app.aux.reply_wait.is_none(),
            "a finished reply stops the clock"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn every_cell_uses_the_terminals_own_colors_or_the_chrome_gray() {
        use ratatui::style::Color;
        fn assert_terminal_colors(buffer: &Buffer, frame: &str) {
            let area = buffer.area;
            let own = |color| matches!(color, Color::Reset | Color::DarkGray);
            let hits: Vec<(u16, u16, &str, Color, Color)> = (area.y..area.bottom())
                .flat_map(|y| (area.x..area.right()).map(move |x| (x, y)))
                .map(|(x, y)| (x, y, &buffer[(x, y)]))
                .filter(|(_, _, cell)| !own(cell.fg) || !own(cell.bg))
                .map(|(x, y, cell)| (x, y, cell.symbol(), cell.fg, cell.bg))
                .collect();
            assert!(
                hits.is_empty(),
                "{frame}: {} cells paint another color, first {:?}",
                hits.len(),
                &hits[..hits.len().min(4)],
            );
        }

        let (mut app, dir) = app_fixture();
        app.insert_user_block("why does the cache miss?");
        app.on_agent_event(AgentEvent::MessageDone {
            text: "## Cause\nThe key is `normalized` twice.\n```rust\nfn key() {}\n```\n- one\n"
                .into(),
        });
        for (call_id, ok) in [("call-1", true), ("call-2", false)] {
            app.on_agent_event(AgentEvent::ToolStart {
                call_id: call_id.into(),
                name: "bash".into(),
                args: json!({"command": "cargo test"}),
            });
            app.on_agent_event(AgentEvent::ToolEnd {
                call_id: call_id.into(),
                ok,
                output: "exit 1\nerror: linking failed".into(),
                duration_ms: None,
            });
        }
        app.composer.load("a draft");
        let conversation = render_app(&mut app, 96, 30);
        let text = buffer_text(&conversation);
        for shown in [
            "❯ why does",
            "Cause",
            "normalized",
            "│ fn key",
            "✓ Shell",
            "✗ Shell",
            "a draft",
        ] {
            assert!(text.contains(shown), "{shown} not rendered:\n{text}");
        }
        assert_terminal_colors(&conversation, "conversation");

        app.composer.load("/");
        app.sync_completion();
        let menu = render_app(&mut app, 96, 30);
        assert!(buffer_text(&menu).contains("/help"));
        assert_terminal_colors(&menu, "completion menu");

        app.composer.load("a draft");
        app.sync_completion();
        let short = render_app(&mut app, 96, 2);
        assert!(buffer_text(&short).contains("a draft"));
        assert_terminal_colors(&short, "borderless composer");

        app.on_agent_event(AgentEvent::ApprovalRequest {
            reason: "gate".into(),
            approval_id: "approval-1".into(),
            name: "bash".into(),
            summary: "install dependencies".into(),
            detail: "cargo fetch".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![],
        });
        for height in [30, 4] {
            let approval = render_app(&mut app, 96, height);
            assert!(buffer_text(&approval).contains("[y] Allow once"));
            assert_terminal_colors(&approval, &format!("approval card, {height} rows"));
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn assistant_code_has_one_structural_edge_without_prose_rails() {
        let (mut app, dir) = app_fixture();
        app.on_agent_event(AgentEvent::MessageDone {
            text: "Plain response.\n```rust\nfn main() {}\n```\nDone.".into(),
        });
        let text = buffer_text(&render_app(&mut app, 64, 12));

        assert!(text.contains("Plain response."));
        assert!(text.contains("│ fn main() {}"));
        assert!(!text.contains("│ Plain response."));
        assert!(!text.contains("│ │"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn non_overflowing_transcript_reclaims_scrollbar_column() {
        let (mut app, dir) = app_fixture();
        let full_width = "1234567890123456789012345678901234";
        app.on_agent_event(AgentEvent::MessageDone {
            text: full_width.into(),
        });
        let rendered = rows(&render_app(&mut app, 34, 8));

        assert!(rendered.iter().any(|row| row == full_width));
        assert!(rendered.iter().all(|row| !row.ends_with('▐')));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn overflowing_transcript_uses_one_position_marker_not_a_rail() {
        let (mut app, dir) = app_fixture();
        for index in 0..8 {
            app.transcript
                .push(vec![Line::from(format!("history line {index}"))]);
        }
        let rendered = rows(&render_app(&mut app, 40, 10));
        let marker_count = rendered
            .iter()
            .map(|row| row.matches('▐').count())
            .sum::<usize>();

        assert_eq!(marker_count, 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn steady_overflow_frames_never_rewrap_history() {
        let (mut app, dir) = app_fixture();
        for index in 0..12 {
            app.transcript
                .push(vec![Line::from(format!("history line {index}"))]);
        }
        let first = rows(&render_app(&mut app, 40, 6));
        assert!(first.iter().any(|row| row.contains('▐')));
        let settled = app.transcript.rewraps;

        for index in 0..5 {
            app.on_agent_event(AgentEvent::MessageDone {
                text: format!("reply {index}"),
            });
            render_app(&mut app, 40, 6);
        }
        assert_eq!(app.transcript.rewraps, settled);
        fs::remove_dir_all(dir).unwrap();
    }

    pub(super) fn push_long_history(app: &mut App, blocks: usize) {
        let output =
            "src/ledger.rs:42: let hash = sha256(&bytes); // a grep or test log line\n".repeat(6);
        for index in 0..blocks {
            match index % 4 {
                0 => app.insert_user_block(&format!(
                    "turn {index}: inspect the ledger reconciliation and fix the failing test"
                )),
                1 => app
                    .transcript
                    .push_assistant(crate::ui::markdown::render(&format!(
                        "Reply {index} with **markdown** long enough to wrap below a hundred \
                     columns, a list:\n\n- alpha item\n- beta item\n\n```rust\nlet value = \
                     compute(input);\n```"
                    ))),
                2 => {
                    let ok = index % 8 == 2;
                    let compact =
                        crate::ui::tool_card::tool_block("bash", "cargo test", ok, &output, None);
                    app.transcript.push_tool(compact, output.clone(), ok);
                }
                _ => app
                    .transcript
                    .push(vec![Line::from(format!("history line {index}"))]),
            }
        }
    }

    #[test]
    fn resize_first_paint_and_replay_wrap_only_the_blocks_in_view() {
        const BLOCKS: usize = 10_000;
        const ROWS: u16 = 40;
        let (mut app, dir) = app_fixture();
        push_long_history(&mut app, BLOCKS);

        let wraps_during = |app: &mut App, width: u16| {
            let before = crate::ui::transcript::block_wraps();
            render_app(app, width, ROWS);
            crate::ui::transcript::block_wraps() - before
        };
        let first_paint = wraps_during(&mut app, 100);
        assert!(
            first_paint <= usize::from(ROWS),
            "the first paint wrapped {first_paint} of {BLOCKS} blocks"
        );
        for width in [72, 130, 99] {
            let resize = wraps_during(&mut app, width);
            assert!(
                resize <= usize::from(ROWS),
                "a resize to {width} columns wrapped {resize} of {BLOCKS} blocks"
            );
        }

        let before = crate::ui::transcript::block_wraps();
        push_long_history(&mut app, BLOCKS);
        let replay = crate::ui::transcript::block_wraps() - before;
        let next_paint = wraps_during(&mut app, 99);
        assert!(
            replay + next_paint <= usize::from(ROWS),
            "a replay wrapped {replay} blocks and its paint {next_paint}"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[derive(Clone, Copy, Debug)]
    enum ViewStep {
        Size(u16, u16),
        Up(usize),
        Down(usize),
        Top,
        Follow,
        Arrive(usize),
        Stream,
        Done,
        Find(usize),
        Prev,
        Fold,
        Expand,
        Pop,
        Focus,
    }

    fn apply_view_step(app: &mut App, step: ViewStep, index: usize) {
        match step {
            ViewStep::Size(..) => {}
            ViewStep::Up(n) => app.transcript.scroll_up(n),
            ViewStep::Down(n) => app.transcript.scroll_down(n),
            ViewStep::Top => app.transcript.select_first(),
            ViewStep::Follow => app.transcript.follow(),
            ViewStep::Arrive(kind) => {
                let text =
                    format!("arrival {index} while scrolled, long enough to wrap at narrow widths");
                match kind % 3 {
                    0 => app
                        .transcript
                        .push_assistant(crate::ui::markdown::render(&text)),
                    1 => app.insert_user_block(&text),
                    _ => {
                        let output = format!("{text}\n").repeat(4);
                        let compact = crate::ui::tool_card::tool_block(
                            "bash",
                            "cargo test",
                            false,
                            &output,
                            None,
                        );
                        app.transcript.push_tool(compact, output, false);
                    }
                }
            }
            ViewStep::Stream => app.on_agent_event(AgentEvent::Token {
                text: format!("streamed line {index} of a reply that wraps when narrow\n"),
            }),
            ViewStep::Done => {
                let text = app.stream_text.clone();
                app.on_agent_event(AgentEvent::MessageDone { text });
            }
            ViewStep::Find(block) => app.transcript.select_find_match(block),
            ViewStep::Prev => app.transcript.select_prev(),
            ViewStep::Fold => {
                app.transcript.toggle_fold_selected();
            }
            ViewStep::Expand => {
                app.transcript.expand_last_tool();
            }
            ViewStep::Pop => {
                app.transcript.pop_last_user();
            }
            ViewStep::Focus => {
                app.focus = match app.focus {
                    Focus::Composer => Focus::Scrollback,
                    Focus::Scrollback => Focus::Composer,
                };
            }
        }
    }

    fn assert_lazy_paints_like_eager(
        history: usize,
        steps: &[ViewStep],
        wrap_budgets: &[Option<usize>],
    ) {
        let (mut eager, eager_dir) = app_fixture();
        eager.transcript.eager = true;
        push_long_history(&mut eager, history);
        let mut lazies: Vec<_> = wrap_budgets
            .iter()
            .map(|&budget| {
                let (mut lazy, dir) = app_fixture();
                lazy.transcript.wrap_budget = budget;
                push_long_history(&mut lazy, history);
                (lazy, dir, budget)
            })
            .collect();
        let painted = |app: &mut App, width: u16, height: u16| -> Vec<String> {
            rows(&render_app(app, width, height))
                .into_iter()
                .skip(1)
                .map(|row| row.replace('▐', " "))
                .collect()
        };
        let (mut width, mut height) = (100, 30);
        for (index, &step) in steps.iter().enumerate() {
            if let ViewStep::Size(w, h) = step {
                (width, height) = (w, h);
            }
            apply_view_step(&mut eager, step, index);
            let expected = painted(&mut eager, width, height);
            for (lazy, _, budget) in &mut lazies {
                apply_view_step(lazy, step, index);
                assert_eq!(
                    painted(lazy, width, height),
                    expected,
                    "{history} blocks, step {index} ({step:?}) painted differently at {width}x{height}, wrap budget {budget:?}"
                );
            }
        }
        for (lazy, dir, budget) in lazies {
            if budget.is_some() {
                assert!(
                    lazy.transcript.dropped_wraps > 0,
                    "the walk never dropped a wrap"
                );
            }
            fs::remove_dir_all(dir).unwrap();
        }
        fs::remove_dir_all(eager_dir).unwrap();
    }

    fn random_view_steps(seed: u64, count: usize, blocks: usize) -> Vec<ViewStep> {
        use ViewStep::*;
        let mut seed = seed;
        let mut roll = |bound: usize| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as usize % bound
        };
        (0..count)
            .map(|_| match roll(22) {
                0 | 1 => Size(20 + roll(121) as u16, 6 + roll(35) as u16),
                2..=5 => Up(1 + roll(80)),
                6..=9 => Down(1 + roll(80)),
                10 => Top,
                11 => Follow,
                12 => Arrive(roll(3)),
                13 | 14 => Stream,
                15 => Done,
                16 => Find(roll(blocks + 20)),
                17 => Prev,
                18 => Fold,
                19 => Expand,
                20 => Pop,
                _ => Focus,
            })
            .collect()
    }

    #[test]
    fn lazy_wrapping_paints_exactly_what_eager_wrapping_paints() {
        use ViewStep::*;
        let scripted = [
            Size(100, 30),
            Up(45),
            Size(40, 30),
            Down(3),
            Down(3),
            Down(3),
            Down(9),
            Up(200),
            Size(72, 24),
            Top,
            Down(7),
            Size(120, 24),
            Down(13),
            Size(50, 24),
            Arrive(0),
            Arrive(1),
            Arrive(2),
            Down(20),
            Down(20),
            Down(20),
            Stream,
            Up(30),
            Stream,
            Size(64, 18),
            Stream,
            Down(5),
            Done,
            Down(40),
            Down(40),
            Follow,
            Size(90, 20),
            Up(100),
            Size(33, 20),
            Down(25),
            Follow,
            Stream,
            Stream,
            Focus,
            Find(37),
            Prev,
            Prev,
            Fold,
            Size(45, 16),
            Find(150),
            Done,
            Follow,
        ];
        assert_lazy_paints_like_eager(400, &scripted, &[None]);
    }

    #[test]
    fn lazy_wrapping_paints_what_eager_wrapping_paints_on_a_short_walk() {
        assert_lazy_paints_like_eager(6, &random_view_steps(1, 300, 6), &[None]);
    }

    #[test]
    fn lazy_wrapping_paints_what_eager_wrapping_paints_on_another_short_walk() {
        assert_lazy_paints_like_eager(6, &random_view_steps(2, 300, 6), &[None]);
    }

    #[test]
    fn lazy_wrapping_paints_what_eager_wrapping_paints_on_a_long_walk() {
        assert_lazy_paints_like_eager(400, &random_view_steps(1, 300, 400), &[None, Some(60)]);
    }

    #[test]
    fn lazy_wrapping_paints_what_eager_wrapping_paints_on_another_long_walk() {
        assert_lazy_paints_like_eager(400, &random_view_steps(2, 300, 400), &[None, Some(60)]);
    }

    #[test]
    fn lazy_wrapping_by_the_chunk_paints_what_eager_wrapping_paints() {
        crate::ui::transcript::set_chunk_lines(Some(3));
        assert_lazy_paints_like_eager(400, &random_view_steps(3, 300, 400), &[None, Some(60)]);
        crate::ui::transcript::set_chunk_lines(None);
    }

    fn repaint_allocations(app: &mut App, width: u16, height: u16) -> u64 {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        for _ in 0..2 {
            terminal.draw(|frame| app.draw(frame)).unwrap();
            app.dirty.clear();
        }
        app.dirty.mark_chat();
        let before = crate::allocations();
        terminal.draw(|frame| app.draw(frame)).unwrap();
        crate::allocations() - before
    }

    #[test]
    fn steady_frames_allocate_nothing_per_visible_row() {
        let (mut app, dir) = app_fixture();
        push_long_history(&mut app, 10_000);
        let short = repaint_allocations(&mut app, 100, 20);
        let tall = repaint_allocations(&mut app, 100, 80);
        assert!(
            tall <= short,
            "80 rows allocated {tall} times per frame, 20 rows {short}"
        );
        assert!(tall < 80, "a frame showing 80 rows allocated {tall} times");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_selection_after_an_unpainted_scroll_takes_the_painted_text() {
        let (mut app, dir) = app_fixture();
        for block in 0..300 {
            let words: Vec<String> = (0..10)
                .map(|word| format!("w{block:04}x{word:02}abcdefg"))
                .collect();
            app.transcript.push_user(vec![Line::from(words.join(" "))]);
        }
        for step in 0u16..12 {
            let painted = render_app(&mut app, 29, 30);
            let area = app.chat_draw_area;
            for _ in 0..1 + step % 3 {
                app.on_term_event(mouse(MouseEventKind::ScrollUp, area.x, area.y))
                    .await
                    .unwrap();
            }
            let row = area.y + 1 + (step * 7) % (area.height - 1);
            let (from, to) = (area.x + 2, area.x + 11);
            for (kind, column) in [
                (MouseEventKind::Down(MouseButton::Left), from),
                (MouseEventKind::Drag(MouseButton::Left), to),
                (MouseEventKind::Up(MouseButton::Left), to),
            ] {
                app.on_term_event(mouse(kind, column, row)).await.unwrap();
            }
            let shown: String = (from..=to).map(|x| painted[(x, row)].symbol()).collect();
            assert_eq!(
                app.transcript.selected_text().unwrap_or_default(),
                shown.trim(),
                "step {step}: the copy is not the text painted on row {row}"
            );
            app.transcript.clear_text_selection();
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_selection_after_a_rejected_prompt_takes_the_painted_notice() {
        let (mut app, dir) = app_fixture();
        app.insert_user_block("a prompt a hook rejects");
        app.aux.pending_submit = Some("a prompt a hook rejects".into());
        for index in 0..3 {
            app.on_agent_event(AgentEvent::HookFailed {
                hook: "lint".into(),
                event: "user_prompt_submit".into(),
                detail: format!("notice {index}"),
            });
        }
        let painted = render_app(&mut app, 80, 20);
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "blocked".into(),
        });
        let shown = rows(&painted);
        let row = shown
            .iter()
            .position(|text| text.contains("notice 0"))
            .unwrap();
        let byte = shown[row].find("notice 0").unwrap();
        let from = shown[row][..byte].chars().count() as u16;
        let (row, to) = (row as u16, from + 7);
        for (kind, column) in [
            (MouseEventKind::Down(MouseButton::Left), from),
            (MouseEventKind::Drag(MouseButton::Left), to),
            (MouseEventKind::Up(MouseButton::Left), to),
        ] {
            app.on_term_event(mouse(kind, column, row)).await.unwrap();
        }
        assert_eq!(app.transcript.selected_text().as_deref(), Some("notice 0"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn growing_taller_releases_the_scrollbar_column_with_one_rewrap() {
        let (mut app, dir) = app_fixture();
        for index in 0..12 {
            app.transcript
                .push(vec![Line::from(format!("history line {index}"))]);
        }
        render_app(&mut app, 40, 6);
        let reserved = app.transcript.rewraps;

        let tall = rows(&render_app(&mut app, 40, 30));
        assert!(tall.iter().all(|row| !row.contains('▐')));
        assert_eq!(app.transcript.rewraps, reserved + 1);
        render_app(&mut app, 40, 30);
        assert_eq!(app.transcript.rewraps, reserved + 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn streaming_appends_keep_a_scrolled_view_pinned() {
        let (mut app, dir) = app_fixture();
        for index in 0..30 {
            app.transcript
                .push(vec![Line::from(format!("history line {index:02}"))]);
        }
        render_app(&mut app, 40, 10);
        app.transcript.scroll_up(12);
        let before = rows(&render_app(&mut app, 40, 10));

        for index in 0..8 {
            app.on_agent_event(AgentEvent::Token {
                text: format!("stream line {index}\n"),
            });
            render_app(&mut app, 40, 10);
        }
        let after = rows(&render_app(&mut app, 40, 10));
        assert_eq!(top_history_row(&before), top_history_row(&after));
        fs::remove_dir_all(dir).unwrap();
    }

    fn top_history_row(rendered: &[String]) -> String {
        rendered
            .iter()
            .find(|row| row.contains("history line"))
            .cloned()
            .expect("no history row visible")
    }

    #[test]
    fn finished_tail_does_not_fling_a_scrolled_view_to_the_top() {
        let (mut app, dir) = app_fixture();
        for index in 0..30 {
            app.transcript
                .push(vec![Line::from(format!("history line {index:02}"))]);
        }
        render_app(&mut app, 40, 10);
        let reply = (0..10)
            .map(|i| format!("reply line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        app.on_agent_event(AgentEvent::Token {
            text: reply.clone(),
        });
        render_app(&mut app, 40, 10);
        app.transcript.scroll_up(20);
        let before = rows(&render_app(&mut app, 40, 10));

        app.on_agent_event(AgentEvent::MessageDone { text: reply });
        let after = rows(&render_app(&mut app, 40, 10));
        assert_eq!(top_history_row(&before), top_history_row(&after));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn resize_keeps_the_scrolled_view_on_the_same_content() {
        let (mut app, dir) = app_fixture();
        for index in 0..30 {
            app.transcript.push(vec![Line::from(format!(
                "history line {index:02} padded so it wraps at the narrow width"
            ))]);
        }
        render_app(&mut app, 40, 10);
        app.transcript.scroll_up(20);
        let before = rows(&render_app(&mut app, 40, 10));

        let after = rows(&render_app(&mut app, 90, 10));
        assert_eq!(bottom_history_label(&before), bottom_history_label(&after));
        fs::remove_dir_all(dir).unwrap();
    }

    fn bottom_history_label(rendered: &[String]) -> String {
        rendered
            .iter()
            .rev()
            .find_map(|row| {
                let start = row.find("history line")?;
                Some(row[start..start + 15].to_string())
            })
            .expect("no history row visible")
    }

    #[tokio::test]
    async fn esc_while_scrolled_follows_the_live_view_instead_of_cancelling() {
        let (mut app, dir) = app_fixture();
        for index in 0..30 {
            app.transcript
                .push(vec![Line::from(format!("history line {index:02}"))]);
        }
        render_app(&mut app, 40, 10);
        app.running = true;
        app.transcript.scroll_up(12);

        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Esc,
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();

        assert_eq!(app.transcript.offset(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scrolled_hint_outranks_the_running_hint() {
        let (mut app, dir) = app_fixture();
        for index in 0..30 {
            app.transcript
                .push(vec![Line::from(format!("history line {index:02}"))]);
        }
        render_app(&mut app, 40, 10);
        app.running = true;
        app.transcript.scroll_up(5);
        assert_eq!(app.status_hint(), "pgup/pgdn scroll · esc follow");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wide_status_keeps_its_tail_under_a_long_model_id() {
        let long = "org/some-preview-model-with-an-extremely-long-identifier-2026-08-26-instruct";
        let right = wide_status_right(long, Some((50_000, 100_000)), Some(93), "auto", 100);
        assert!(
            crate::ui::text::width(&right) <= 100,
            "fits the row: {right}"
        );
        for label in ["ctx 50%", "cache 93%", "auto"] {
            assert!(right.contains(label), "{label} survives: {right}");
        }
        let short = wide_status_right("gpt-x", Some((50_000, 100_000)), Some(93), "auto", 100);
        assert!(short.starts_with("gpt-x  ctx 50%"), "{short}");
    }

    #[test]
    fn wide_status_line_labels_context_and_cache() {
        let (mut app, dir) = app_fixture();
        app.on_agent_event(AgentEvent::Budget {
            used_tokens: 50_000,
            context_tokens: 200_000,
        });
        app.on_agent_event(AgentEvent::Usage {
            prompt_tokens: 10_000,
            completion_tokens: 16_842,
            cached_tokens: Some(8_700),
        });
        let buffer = render_app(&mut app, 120, 12);
        let status = rows(&buffer)
            .into_iter()
            .rev()
            .find(|r| r.contains("ctx"))
            .unwrap();
        assert!(status.contains("ctx 25%"), "status: {status}");
        assert!(status.contains("cache 87%"), "status: {status}");
        assert!(
            !status.contains("10k") && !status.contains("16.8k") && !status.contains(" out "),
            "status: {status}"
        );
        app.on_agent_event(AgentEvent::Usage {
            prompt_tokens: 12_000,
            completion_tokens: 158,
            cached_tokens: Some(12_000),
        });
        let buffer = render_app(&mut app, 120, 12);
        let status = rows(&buffer)
            .into_iter()
            .rev()
            .find(|r| r.contains("ctx"))
            .unwrap();
        assert!(status.contains("cache 100%"), "status: {status}");
        let buffer = render_app(&mut app, 80, 12);
        let narrow = rows(&buffer).concat();
        assert!(!narrow.contains("cache"), "narrow: {narrow}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn slash_export_writes_the_transcript_file() {
        let (mut app, dir) = app_fixture();
        app.transcript.push_user(vec![Line::from("hello there")]);
        let output: String = (1..=100).map(|i| format!("out {i}\n")).collect();
        app.transcript
            .push_tool(vec![Line::from("✓ bash long job")], output, true);

        app.slash("export exported.md").await;

        let written = fs::read_to_string(app.project.join("exported.md")).unwrap();
        assert!(written.contains("## user\n\nhello there\n"));
        assert!(
            written.contains("    out 100\n"),
            "the export carries full tool output"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn p_in_scrollback_quotes_the_block_into_the_prompt() {
        let (mut app, dir) = app_fixture();
        app.transcript
            .push_assistant(vec![Line::from("worth quoting")]);
        render_app(&mut app, 60, 12);
        app.focus = Focus::Scrollback;

        app.on_term_event(TermEvent::Key(KeyEvent::new(
            KeyCode::Char('p'),
            KeyModifiers::NONE,
        )))
        .await
        .unwrap();

        assert_eq!(app.composer.text(), "worth quoting");
        assert!(matches!(app.focus, Focus::Composer));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scrolled_hint_counts_blocks_arriving_below() {
        let (mut app, dir) = app_fixture();
        for index in 0..30 {
            app.transcript
                .push(vec![Line::from(format!("history line {index:02}"))]);
        }
        render_app(&mut app, 40, 10);
        app.transcript.scroll_up(5);
        assert_eq!(app.status_hint(), "pgup/pgdn scroll · esc follow");
        app.note("a note landing below the scrolled view");
        app.note("and another");
        assert_eq!(app.status_hint(), "↓ 2 new · esc follow · pgup/pgdn scroll");
        app.dirty = Dirty::default();
        app.dirty.mark_chat();
        render_app(&mut app, 40, 10);
        assert!(
            app.dirty.chrome,
            "chat dirt with unread must repaint chrome"
        );
        app.transcript.follow();
        app.transcript.scroll_up(3);
        assert_eq!(
            app.status_hint(),
            "pgup/pgdn scroll · esc follow",
            "the count never resurrects for content already seen"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn message_done_falls_back_to_the_provider_text_when_the_stream_differs() {
        let (mut app, dir) = app_fixture();
        app.stream_text = "stale streamed draft".into();
        app.rebuild_tail(40);

        app.on_agent_event(AgentEvent::MessageDone {
            text: "canonical provider response".into(),
        });

        assert_eq!(
            app.transcript.last_assistant_text().as_deref(),
            Some("canonical provider response")
        );
        assert!(app.stream_text.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn approval_replaces_composer_then_restores_its_draft() {
        let (mut app, dir) = app_fixture();
        app.composer.load("keep this draft");
        app.on_agent_event(AgentEvent::ApprovalRequest {
            reason: "gate".into(),
            approval_id: "approval-1".into(),
            name: "bash".into(),
            summary: "install dependencies".into(),
            detail: "cargo fetch".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![],
        });
        let pending = render_app(&mut app, 88, 16);
        let pending_text = buffer_text(&pending);
        assert!(pending_text.contains("Approval"));
        assert!(pending_text.contains("[y] Allow once"));
        assert!(pending_text.contains("[a] Auto for project"));
        assert!(!pending_text.contains("keep this draft"));
        assert!(app.aux.approval_hits.iter().all(Option::is_some));

        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "approval-1".into(),
            outcome: "approved".into(),
        });
        let settled = render_app(&mut app, 88, 16);
        assert!(buffer_text(&settled).contains("keep this draft"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compact_approval_keeps_keyboard_choices_visible() {
        let lines = compact_approval_lines(
            approval_keys::Step::Choose,
            "bash",
            "run tests",
            "cargo test",
            &[],
            64,
            4,
        );
        let text = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(text.contains("Shell"));
        assert!(text.contains("cargo test"));
        assert!(text.contains("[y] Allow once"));
        assert!(text.contains("[a] Auto for project"));
        assert!(text.contains("[n] Deny"));
    }

    #[test]
    fn narrow_approval_card_still_shows_the_env_grant() {
        let (mut app, dir) = app_fixture();
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "approval-env".into(),
            name: "deploy".into(),
            summary: "deploy".into(),
            detail: "runs: ./scripts/deploy.sh --prod --verbose --target=us-east-1".into(),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec!["DEPLOY_TOKEN".into(), "AWS_SECRET_ACCESS_KEY".into()],
        });
        let buffer = render_app(&mut app, 40, 16);
        let text = buffer_text(&buffer);
        assert!(
            text.contains("receives env"),
            "the credential grant must survive a 40-col card: {text}"
        );
        assert!(
            text.contains("DEPLOY_TOKEN"),
            "the first granted secret must be visible: {text}"
        );
        assert!(
            text.contains("AWS_SECRET_ACCESS_KEY"),
            "the second granted secret must not be clipped away: {text}"
        );
        assert!(text.contains("[y] Allow once"));
        assert!(app.aux.approval_hits.iter().all(Option::is_some));
        assert!(
            app.approval_grant_fully_shown,
            "the grant fit, so approval is allowed"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrap_str_preserving_keeps_every_character() {
        let word = "A".repeat(50);
        let lines = wrap_str_preserving(&word, 20);
        let kept: usize = lines
            .iter()
            .map(|l| l.chars().filter(|c| *c == 'A').count())
            .sum();
        assert_eq!(kept, 50, "no character may be dropped: {lines:?}");
        assert!(
            lines.iter().all(|l| l.chars().count() <= 20),
            "no line overflows: {lines:?}"
        );
        let wrapped = wrap_str_preserving("receives env: DEPLOY_TOKEN, AWS_SECRET_ACCESS_KEY", 26);
        assert!(
            wrapped.iter().all(|l| l.chars().count() <= 26),
            "{wrapped:?}"
        );
        assert!(
            wrapped.join(" ").contains("AWS_SECRET_ACCESS_KEY"),
            "{wrapped:?}"
        );
    }

    #[test]
    fn a_single_long_env_name_is_shown_in_full_at_a_narrow_width() {
        let (mut app, dir) = app_fixture();
        let long = "AWS_SESSION_TOKEN_THAT_IS_DELIBERATELY_LONGER_THAN_THE_CARD_IS_WIDE";
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "approval-long".into(),
            name: "deploy".into(),
            summary: "deploy".into(),
            detail: "runs: ./deploy.sh".into(),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![long.into()],
        });
        let buffer = render_app(&mut app, 40, 20);
        let flat = buffer_text(&buffer).replace(['\n', ' ', '│'], "");
        assert!(
            flat.contains(long),
            "the full env name must be on screen: {flat}"
        );
        assert!(
            app.approval_grant_fully_shown,
            "a tall-enough card shows it fully"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_clamped_credential_grant_refuses_keyboard_approval() {
        let (mut app, dir) = app_fixture();
        let many: Vec<String> = (0..40).map(|i| format!("SECRET_NUMBER_{i:02}")).collect();
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "approval-clamp".into(),
            name: "deploy".into(),
            summary: "deploy".into(),
            detail: "runs: ./deploy.sh".into(),
            reason: "gate".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: many,
        });
        let _ = render_app(&mut app, 60, 8);
        app.approval_keys.settle();
        assert!(
            !app.approval_grant_fully_shown,
            "a clamped grant is not fully shown"
        );
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(
            app.pending_approval.is_some(),
            "affirmative approval was refused"
        );
        let text = buffer_text(&render_app(&mut app, 60, 30));
        assert!(
            text.contains("enlarge the terminal"),
            "the refusal must say how to proceed: {text}"
        );
        app.on_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE))
            .await
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn compact_approval_keeps_mouse_targets_aligned_with_choices() {
        let (mut app, dir) = app_fixture();
        app.on_agent_event(AgentEvent::ApprovalRequest {
            reason: "gate".into(),
            approval_id: "approval-compact".into(),
            name: "bash".into(),
            summary: "run tests".into(),
            detail: "cargo test".into(),
            source_path: String::new(),
            source_sha: String::new(),
            env: vec![],
        });
        let buffer = render_app(&mut app, 64, 4);
        let rendered = rows(&buffer);
        let choices_y = rendered
            .iter()
            .position(|row| row.contains("[y] Allow once"))
            .unwrap() as u16;

        assert!(app.aux.approval_hits.iter().all(Option::is_some));
        assert!(app
            .aux
            .approval_hits
            .iter()
            .flatten()
            .all(|region| region.y == choices_y));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn help_columns_always_separate_long_usage_from_description() {
        let line = help_line("/theme dark|light|mono|catppuccin", "switch appearance");
        assert!(line_text(&line).contains("catppuccin switch appearance"));
    }

    #[tokio::test]
    async fn help_lists_the_users_own_templates() {
        let (mut app, dir) = app_fixture();
        app.templates = vec![
            ("deploy".to_string(), "ship it".to_string()),
            ("new".to_string(), "never invocable".to_string()),
        ];
        app.slash("help").await;
        let text = buffer_text(&render_app(&mut app, 100, 90));
        assert!(text.contains("/deploy"));
        assert!(text.contains("ship it"));
        assert!(!text.contains("never invocable"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn completion_popup_and_narrow_layout_render_without_duplicate_hints() {
        let (mut app, dir) = app_fixture();
        app.composer.load("/");
        app.sync_completion();
        let wide = render_app(&mut app, 88, 18);
        let text = buffer_text(&wide);
        assert!(text.contains("/model"));
        assert!(!text.contains("READY"));
        let wide_rows = rows(&wide);
        let selected_y = wide_rows
            .iter()
            .position(|row| row.contains("/help"))
            .unwrap() as u16;
        assert!(wide_rows[selected_y as usize].contains("▸ /help"));

        app.composer.load("/co");
        app.sync_completion();
        let copy_popup = render_app(&mut app, 88, 18);
        assert!(buffer_text(&copy_popup).contains("/copy"));

        app.composer.load("");
        app.sync_completion();
        let narrow = render_app(&mut app, 34, 8);
        let narrow_text = buffer_text(&narrow);
        assert!(narrow_text.contains("openmax-app-render"));
        assert!(narrow_text.contains("READY"));
        assert!(narrow_text.contains("Describe a task"));
        assert!(!narrow_text.contains("small core"));
        assert!(!narrow_text.contains("skills · tools"));
        let tiny = render_app(&mut app, 12, 5);
        assert!(buffer_text(&tiny).contains("READY"));
        assert!(!buffer_text(&tiny).contains("openmax-app-render"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn completion_remains_visible_through_tiny_resize_round_trip() {
        let (mut app, dir) = app_fixture();
        app.composer.load("/");
        app.sync_completion();

        let wide_before = buffer_text(&render_app(&mut app, 96, 18));
        let tiny = buffer_text(&render_app(&mut app, 64, 4));
        let wide_after = buffer_text(&render_app(&mut app, 96, 18));

        assert!(wide_before.contains("/help"));
        assert!(tiny.contains("/help"));
        assert!(wide_after.contains("/help"));
        assert!(app.completion.is_some());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn live_tail_suffix_sync_matches_full_rebuild_across_tokens_and_resize() {
        let (mut incremental, incremental_dir) = app_fixture();
        let (mut oracle, oracle_dir) = app_fixture();
        let samples = [
            ("intro\n```rust\nlet first = 1;", 48),
            ("intro\n```rust\nlet first = 1; let second = 2;", 48),
            (
                "intro\n```rust\nlet first = 1; let second = 2;\nlet third = 3;",
                48,
            ),
            (
                "intro\n```rust\nlet first = 1; let second = 2;\nlet third = 3;",
                28,
            ),
            (
                "intro\n```rust\nlet first = 1; let second = 2;\nlet third = 3;\n```\ndone",
                28,
            ),
        ];

        for (text, width) in samples {
            incremental.stream_text = text.to_string();
            incremental.rebuild_tail(width);

            oracle.stream_text = text.to_string();
            oracle.tail.width = 0; // force the full-rebuild path
            oracle.rebuild_tail(width);

            assert_eq!(incremental.tail.buf, oracle.tail.buf);
            assert_eq!(
                incremental.tail.stable_len,
                incremental.tail.thinking_wrapped.len() + incremental.tail.stream_stable_len
            );
        }

        fs::remove_dir_all(incremental_dir).unwrap();
        fs::remove_dir_all(oracle_dir).unwrap();
    }

    #[test]
    fn counts_read_naturally_in_singular() {
        assert_eq!(plural(1, "skill"), "1 skill");
        assert_eq!(plural(0, "skill"), "0 skills");
        assert_eq!(plural(8, "tool"), "8 tools");
    }

    fn press(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    async fn type_keys(app: &mut App, keys: &[KeyEvent]) {
        for key in keys {
            app.on_key(*key).await.unwrap();
        }
    }

    #[tokio::test]
    async fn scrollback_keys_move_the_block_selection_the_help_screen_names() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(40);
        app.transcript.push_user(vec![Line::from("first question")]);
        app.transcript.push_assistant(vec![Line::from("an answer")]);
        app.transcript
            .push_user(vec![Line::from("second question")]);
        app.transcript.push_tool(
            vec![Line::from("ran a tool")],
            "tool output line".into(),
            true,
        );
        app.transcript.push_user(vec![Line::from("third question")]);
        app.focus = Focus::Scrollback;
        let shift = |code| KeyEvent::new(code, KeyModifiers::SHIFT);
        for (key, selected) in [
            (press(KeyCode::Char('[')), Some(4)),
            (press(KeyCode::Char('[')), Some(2)),
            (press(KeyCode::Char(']')), Some(4)),
            (shift(KeyCode::Up), Some(2)),
            (shift(KeyCode::Up), Some(0)),
            (shift(KeyCode::Down), Some(2)),
            (press(KeyCode::Up), Some(1)),
            (press(KeyCode::Down), Some(2)),
            (press(KeyCode::Char('k')), Some(1)),
            (press(KeyCode::Char('j')), Some(2)),
            (press(KeyCode::Char('g')), Some(0)),
            (shift(KeyCode::Char('G')), None),
        ] {
            app.on_key(key).await.unwrap();
            assert_eq!(app.transcript.selected(), selected, "after {key:?}");
            assert!(app.focus == Focus::Scrollback, "after {key:?}");
        }

        let shows_output =
            |app: &mut App| buffer_text(&render_app(app, 60, 20)).contains("tool output line");
        assert!(!shows_output(&mut app));
        type_keys(&mut app, &[press(KeyCode::Char('o'))]).await;
        assert_eq!(app.transcript.selected(), Some(3));
        assert!(shows_output(&mut app));
        for key in [
            press(KeyCode::Enter),
            press(KeyCode::Right),
            press(KeyCode::Char('l')),
        ] {
            let before = shows_output(&mut app);
            app.on_key(key).await.unwrap();
            assert_ne!(
                shows_output(&mut app),
                before,
                "{key:?} did not toggle the fold"
            );
        }

        app.scroll_search_last = Some("question".into());
        for (key, selected) in [
            (press(KeyCode::Char('n')), Some(4)),
            (press(KeyCode::Char('n')), Some(0)),
            (shift(KeyCode::Char('N')), Some(4)),
            (shift(KeyCode::Char('N')), Some(2)),
        ] {
            app.on_key(key).await.unwrap();
            assert_eq!(app.transcript.selected(), selected, "after {key:?}");
        }

        for key in [press(KeyCode::Esc), press(KeyCode::Char(' '))] {
            app.focus = Focus::Scrollback;
            app.on_key(key).await.unwrap();
            assert!(
                app.focus == Focus::Composer,
                "{key:?} did not return to the prompt"
            );
            assert_eq!(app.transcript.selected(), None);
            assert!(app.composer.is_empty(), "{key:?} reached the composer");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn page_keys_scroll_the_conversation_by_a_page() {
        let (mut app, dir) = app_fixture();
        for index in 0..40 {
            app.transcript
                .push(vec![Line::from(format!("history line {index}"))]);
        }
        render_app(&mut app, 40, 12);
        let page = app.page_h as usize;
        app.on_key(press(KeyCode::PageUp)).await.unwrap();
        assert_eq!(app.transcript.offset(), page);
        app.on_key(press(KeyCode::PageUp)).await.unwrap();
        assert_eq!(app.transcript.offset(), 2 * page);
        app.on_key(press(KeyCode::PageDown)).await.unwrap();
        assert_eq!(app.transcript.offset(), page);
        assert!(app.composer.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_model_picker_moves_filters_and_picks_from_the_keyboard() {
        let (mut app, dir) = app_fixture();
        fs::write(
            dir.join("providers.json"),
            r#"{"providers":{"alpha":{"base_url":"http://127.0.0.1:9/v1",
               "models":[{"id":"one","context_tokens":16384},{"id":"two","context_tokens":16384},{"id":"three","context_tokens":16384}]}}}"#,
        )
        .unwrap();
        app.handle_submit("/provider alpha".into()).await.unwrap();
        app.handle_submit("/model".into()).await.unwrap();
        assert!(app.mode == Mode::ModelPicker);
        let selected = |app: &App| app.model_picker.as_ref().unwrap().selected;
        let start = selected(&app);
        let listed = app.model_picker.as_ref().unwrap().filtered.len();
        assert!(listed > 2, "need a list to step through");
        app.on_key(press(KeyCode::Down)).await.unwrap();
        assert_eq!(selected(&app), (start + 1) % listed);
        app.on_key(press(KeyCode::Tab)).await.unwrap();
        assert_eq!(selected(&app), (start + 2) % listed);
        app.on_key(press(KeyCode::Up)).await.unwrap();
        assert_eq!(selected(&app), (start + 1) % listed);

        type_keys(
            &mut app,
            &[
                press(KeyCode::Char('t')),
                press(KeyCode::Char('h')),
                press(KeyCode::Char('x')),
            ],
        )
        .await;
        assert_eq!(app.model_picker.as_ref().unwrap().query, "thx");
        app.on_key(press(KeyCode::Backspace)).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.model_picker.as_ref().unwrap().query, "th");
        let choice = app
            .model_picker
            .as_ref()
            .unwrap()
            .selected_choice()
            .unwrap()
            .id
            .clone();
        assert_eq!(choice, "three");

        app.on_key(press(KeyCode::Enter)).await.unwrap();
        assert!(app.mode == Mode::Chat);
        assert!(app.model_picker.is_none());
        assert_eq!(app.core.settings.lock().unwrap().model, "three");
        assert!(app.composer.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn history_search_steps_narrows_and_loads_from_the_keyboard() {
        let (mut app, dir) = app_fixture();
        for prompt in ["alpha one", "beta two", "alpha three"] {
            app.composer.load(prompt);
            app.composer.take();
        }
        let ctrl_r = KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL);
        app.on_key(ctrl_r).await.unwrap();
        let selected = |app: &App| app.history_search.as_ref().unwrap().1;
        assert_eq!(selected(&app), 2, "opens on the newest entry");
        for (key, expected) in [
            (KeyCode::Up, 1),
            (KeyCode::Up, 0),
            (KeyCode::Up, 0),
            (KeyCode::Down, 1),
            (KeyCode::Down, 2),
            (KeyCode::Down, 2),
        ] {
            app.on_key(press(key)).await.unwrap();
            assert_eq!(selected(&app), expected, "after {key:?}");
        }

        let typed: Vec<KeyEvent> = "alph".chars().map(|c| press(KeyCode::Char(c))).collect();
        type_keys(&mut app, &typed).await;
        assert_eq!(selected(&app), 1);
        app.on_key(press(KeyCode::Char('x'))).await.unwrap();
        app.on_key(press(KeyCode::Backspace)).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        let (query, selected, matches) = app.history_search.clone().unwrap();
        assert_eq!(query, "alph");
        assert_eq!(matches, ["alpha one", "alpha three"]);
        assert_eq!(selected, 0, "no match left nothing to keep selected");
        assert!(app.composer.is_empty(), "the query took the keys");

        app.on_key(press(KeyCode::Down)).await.unwrap();
        app.on_key(press(KeyCode::Enter)).await.unwrap();
        assert!(app.history_search.is_none());
        assert!(app.focus == Focus::Composer);
        assert_eq!(app.composer.text(), "alpha three");

        app.on_key(ctrl_r).await.unwrap();
        app.on_key(press(KeyCode::Up)).await.unwrap();
        app.on_key(press(KeyCode::Esc)).await.unwrap();
        assert!(app.history_search.is_none());
        assert_eq!(app.composer.text(), "alpha three");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_find_bar_steps_its_matches_and_keeps_its_query() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(40);
        for text in ["needle one", "hay", "needle two", "needle three"] {
            app.transcript.push_user(vec![Line::from(text)]);
        }
        app.on_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert_eq!(app.scroll_search.as_ref().unwrap().1, 3);
        assert_eq!(app.transcript.selected(), Some(3));
        let typed: Vec<KeyEvent> = "needle".chars().map(|c| press(KeyCode::Char(c))).collect();
        type_keys(&mut app, &typed).await;
        assert_eq!(app.scroll_search.as_ref().unwrap().2, [0, 2, 3]);
        for (key, block) in [
            (KeyCode::Up, 2),
            (KeyCode::Up, 0),
            (KeyCode::Up, 3),
            (KeyCode::Down, 0),
        ] {
            app.on_key(press(key)).await.unwrap();
            assert_eq!(app.transcript.selected(), Some(block), "after {key:?}");
        }
        app.on_key(press(KeyCode::Down)).await.unwrap();
        app.on_agent_event(AgentEvent::MessageDone {
            text: "needle four".into(),
        });
        assert_eq!(app.scroll_search.as_ref().unwrap().2, [0, 2, 3, 4]);
        assert_eq!(app.transcript.selected(), Some(2));
        app.on_key(press(KeyCode::Esc)).await.unwrap();
        assert!(app.scroll_search.is_none());
        assert_eq!(app.scroll_search_last.as_deref(), Some("needle"));
        fs::remove_dir_all(dir).unwrap();
    }

    async fn list(app: &mut App, command: &str) {
        app.handle_submit(command.into()).await.unwrap();
        let (generation, lines, _) = app.listing_rx.as_mut().unwrap().recv().await.unwrap();
        app.on_listing(generation, lines);
    }

    #[tokio::test]
    async fn tools_skills_and_context_preview_the_next_session() {
        let (mut app, dir) = app_fixture();
        list(&mut app, "/tools").await;
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("tools (preview of the next new session)"),
            "{shown}"
        );
        assert!(
            shown.contains("read_file") && shown.contains("built-in"),
            "{shown}"
        );
        list(&mut app, "/skills").await;
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("skills (preview of the next new session)"),
            "{shown}"
        );
        assert!(
            shown.contains("(none loaded)") && shown.contains("0 skills"),
            "{shown}"
        );
        app.handle_submit("/context".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("context (preview of the next new session)"),
            "{shown}"
        );
        assert!(!shown.contains("tools (0 built-in)"), "{shown}");
        assert!(!shown.contains("unknown command"), "{shown}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn memory_tools_and_skills_show_recorded_use() {
        let (mut app, dir) = app_fixture();
        list(&mut app, "/memory").await;
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("(none yet) the agent writes one fact per file under .openmax/memory/"),
            "{shown}"
        );
        assert!(shown.contains("openmax --recall"), "{shown}");

        let memory = dir.join(".openmax/memory");
        fs::create_dir_all(&memory).unwrap();
        fs::write(
            memory.join("deploy-port.md"),
            "# The staging deploy port is 7443\nSee infra.\n",
        )
        .unwrap();
        fs::write(memory.join("old-host.md"), "The old build host was ci-3\n").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(40 * 86_400);
        fs::File::options()
            .write(true)
            .open(memory.join("old-host.md"))
            .unwrap()
            .set_modified(old)
            .unwrap();
        let reads = [
            ("deploy-port".to_string(), "read".to_string()),
            ("deploy-port".to_string(), "write".to_string()),
        ];
        open_max_core::memory::record_accesses(&dir, &reads);
        list(&mut app, "/memory").await;
        let shown = app.transcript.export_text();
        let row = |name: &str| {
            shown
                .lines()
                .find(|l| l.contains(name))
                .unwrap_or_default()
                .to_string()
        };
        assert!(
            row("deploy-port").contains("indexed") && row("deploy-port").contains("2 uses"),
            "{shown}"
        );
        assert!(
            row("deploy-port").contains("<2h ago")
                && row("deploy-port").contains("The staging deploy port is 7443"),
            "{shown}"
        );
        assert!(
            row("old-host").contains("faded")
                && row("old-host").contains("0 uses")
                && row("old-host").contains("40d ago"),
            "{shown}"
        );
        assert!(
            shown.contains("2 on disk · 1 indexed · 1 faded (unused for 21 days; still on disk)"),
            "{shown}"
        );

        let tools = dir.join(".openmax/tools");
        fs::create_dir_all(&tools).unwrap();
        for name in ["deploy", "lint"] {
            fs::write(
                tools.join(format!("{name}.toml")),
                format!("name = \"{name}\"\ndescription = \"Run {name}\"\ncommand = \"true\"\n[params]\ntype = \"object\"\n"),
            )
            .unwrap();
        }
        let skill = dir.join(".agents/skills/release");
        fs::create_dir_all(&skill).unwrap();
        fs::write(
            skill.join("SKILL.md"),
            "---\nname: release\ndescription: How to cut a release\n---\nSteps\n",
        )
        .unwrap();
        let delta = open_max_core::sessions::UsageDelta {
            tools: vec![
                ("deploy".into(), true),
                ("deploy".into(), false),
                ("deploy".into(), true),
            ],
            skills: vec!["release".into()],
        };
        open_max_core::sessions::record_extension_usage(&app.core.data_dir, &dir, &delta).unwrap();
        list(&mut app, "/tools").await;
        list(&mut app, "/skills").await;
        let shown = app.transcript.export_text();
        let row = |name: &str| {
            shown
                .lines()
                .find(|l| l.contains(&format!("  {name} ")))
                .unwrap_or_default()
                .to_string()
        };
        assert!(row("deploy").contains("3 calls · 1 failed"), "{shown}");
        assert!(row("lint").contains("no calls recorded"), "{shown}");
        assert!(row("release").contains("1 body read"), "{shown}");
        assert!(
            !row("read_file").contains("calls"),
            "built-ins carry no record: {shown}"
        );
        assert!(
            shown.contains("not a rating · openmax --spec usage"),
            "{shown}"
        );

        for width in [60u16, 80, 120] {
            app.transcript.set_width(width);
            let painted = buffer_text(&render_app(&mut app, width, 200));
            for (name, shows) in [
                ("deploy-port", &["indexed", "2 uses", "<2h ago"][..]),
                ("old-host", &["faded", "0 uses", "40d ago"]),
                ("deploy", &["external", "3 calls · 1 failed"]),
                ("lint", &["external", "no calls recorded"]),
                ("release", &["project", "1 body read"]),
            ] {
                let row = painted
                    .lines()
                    .find(|l| l.starts_with(&format!("  {name} ")))
                    .unwrap_or_default();
                for text in shows {
                    assert!(
                        row.contains(text),
                        "{name} row lacks {text} at {width} columns:\n{painted}"
                    );
                }
            }
            let words = painted.split_whitespace().collect::<Vec<_>>().join(" ");
            for description in [
                "The staging deploy port is 7443",
                "The old build host was ci-3",
                "Run deploy",
                "Run lint",
                "How to cut a release",
            ] {
                assert!(
                    words.contains(description),
                    "{description} at {width} columns:\n{painted}"
                );
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_late_listing_stays_with_its_conversation_and_joins_the_find_bar() {
        let (mut app, dir) = app_fixture();
        app.handle_submit("/memory".into()).await.unwrap();
        let late = app.listing_rx.as_mut().unwrap().recv().await.unwrap();
        app.handle_submit("/new".into()).await.unwrap();
        app.on_listing(late.0, late.1);
        assert!(
            !app.transcript.export_text().contains("(none yet)"),
            "{}",
            app.transcript.export_text()
        );

        app.transcript.push_user(vec![Line::from("hay")]);
        app.handle_submit("/memory".into()).await.unwrap();
        let (generation, lines, _) = app.listing_rx.as_mut().unwrap().recv().await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        let typed: Vec<KeyEvent> = "none yet"
            .chars()
            .map(|c| press(KeyCode::Char(c)))
            .collect();
        type_keys(&mut app, &typed).await;
        assert!(app.scroll_search.as_ref().unwrap().2.is_empty());
        app.on_listing(generation, lines);
        assert_eq!(app.scroll_search.as_ref().unwrap().2.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_command_menu_takes_the_arrow_keys() {
        let (mut app, dir) = app_fixture();
        app.on_key(press(KeyCode::Char('/'))).await.unwrap();
        let selected = |app: &App| app.completion.as_ref().unwrap().selected;
        assert_eq!(selected(&app), 0);
        app.on_key(press(KeyCode::Down)).await.unwrap();
        assert_eq!(selected(&app), 1);
        app.on_key(press(KeyCode::Down)).await.unwrap();
        app.on_key(press(KeyCode::Up)).await.unwrap();
        assert_eq!(selected(&app), 1);
        assert_eq!(app.composer.text(), "/");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn the_mouse_selects_conversation_text_and_pastes_into_the_prompt() {
        let (mut app, dir) = app_fixture();
        app.on_term_event(TermEvent::Paste("pasted words".into()))
            .await
            .unwrap();
        assert_eq!(app.composer.text(), "pasted words");
        app.composer.clear();
        app.transcript
            .push_user(vec![Line::from("alpha beta gamma")]);
        let painted = rows(&render_app(&mut app, 40, 12));
        let row = painted
            .iter()
            .position(|text| text.contains("alpha beta"))
            .unwrap() as u16;
        let shown = &painted[row as usize];
        let from = shown[..shown.find("alpha").unwrap()].chars().count() as u16;
        let event = |kind, column| mouse(kind, column, row);

        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), from))
            .await
            .unwrap();
        app.on_term_event(event(MouseEventKind::Drag(MouseButton::Left), from + 4))
            .await
            .unwrap();
        assert_eq!(
            app.transcript.selected_text().as_deref(),
            Some("alpha"),
            "a drag selects as it moves"
        );
        app.on_term_event(event(MouseEventKind::Up(MouseButton::Left), from + 9))
            .await
            .unwrap();
        assert_eq!(
            app.transcript.selected_text().as_deref(),
            Some("alpha beta"),
            "a release reaches its cell"
        );

        let word = from + 7;
        app.last_click = None;
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), word))
            .await
            .unwrap();
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), word))
            .await
            .unwrap();
        assert_eq!(app.transcript.selected_text().as_deref(), Some("beta"));
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), word))
            .await
            .unwrap();
        assert_eq!(
            app.transcript.selected_text().as_deref(),
            Some("alpha beta gamma")
        );

        app.transcript.clear_text_selection();
        app.mode = Mode::ModelPicker;
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), from))
            .await
            .unwrap();
        app.on_term_event(event(MouseEventKind::Up(MouseButton::Left), from + 4))
            .await
            .unwrap();
        app.on_term_event(event(MouseEventKind::ScrollUp, from))
            .await
            .unwrap();
        assert_eq!(
            app.transcript.selected_text(),
            None,
            "a picker's mouse reached the chat"
        );
        assert_eq!(app.transcript.offset(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
