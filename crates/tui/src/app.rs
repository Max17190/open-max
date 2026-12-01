//! The event loop and all interaction logic. A fullscreen session on the
//! alternate screen: transient idle branding, a scrollable conversation, and
//! a composer fixed to the terminal bottom.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    Event as TermEvent, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use futures_util::StreamExt;
use open_max_core::state::Core;
use open_max_core::types::{AgentEvent, AgentEventEnvelope};
use open_max_core::{agent, config, prompt, registry, sessions};
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph, Widget};
use ratatui::{Frame, Terminal};
use tokio::sync::mpsc;

use crate::clipboard;
use crate::completion;
use crate::input::{Composer, ComposerAction};
use crate::theme;
use crate::ui::screen::ShadowBackend;
use crate::ui::sessions as sessions_ui;
use crate::ui::diff as diff_ui;
use crate::ui::tool_card::{self, DiffText};
use crate::ui::text::paint_line;
use crate::ui::transcript::{
    wrap_lines, FileChange, RowRef, Term, Transcript,
};
use crate::ui::{context, extensions, markdown, model_picker, usage};

mod approval_keys;

/// Where keyboard focus lives in chat mode.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    Composer,
    Scrollback,
}

const TICK: Duration = Duration::from_millis(120);
/// Faster tick for the silent wait before the first token, where the spinner
/// and elapsed counter are the only signs of life. 50 ms reads as fluid
/// animation; once content streams, paints follow the token cadence and the
/// relaxed tick suffices. Draws in that state are tail-only and sub-ms, so
/// the cost is a fraction of a percent of one core, and only while waiting.
const WAIT_TICK: Duration = Duration::from_millis(50);
/// How long a model request may stream no reply text before the spinner
/// says so.
const REPLY_QUIET_AFTER: Duration = Duration::from_secs(15);
const SPINNER: &[&str] = &["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const WHEEL_LINES: usize = 3;

/// How close together two presses on a cell count as one multi-click gesture.
const MULTI_CLICK_WINDOW: Duration = Duration::from_millis(400);
/// Paint-rate cap for high-refresh terminals. Five and a half milliseconds
/// leaves normal scheduler overhead inside a 144 Hz display interval without
/// busy-spinning. The loop remains event-driven, so idle produces no frames.
/// It paces machine-speed input and anything else a frame shows beside the
/// agent's work; a keystroke paints at once (see `paint_pacing`).
const MIN_DRAW_INTERVAL: Duration = Duration::from_micros(5_500);
/// Paint-rate cap for a frame that shows only the agent's work: streamed
/// text, tool events and the spinner. 144 a second serves every display up
/// to 144 Hz, and a frame painted between two refreshes of one is work for
/// this process and the terminal that nobody sees. These frames are paced
/// against a schedule one interval apart, not against the last paint (see
/// `Pacer::painted`), so the timer's millisecond granularity does not
/// lengthen every interval.
const AGENT_DRAW_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 144);
/// A resize storm settles for this long before the transcript rewraps.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(16);
/// Core events drained per wake before painting once for the whole batch.
const CORE_DRAIN_MAX: usize = 32;

/// Mouse reporting for exactly what `on_term_event` handles: presses,
/// releases, and the wheel (1000), drags (1002), SGR-encoded (1006) so columns
/// past 223 survive. Crossterm's `EnableMouseCapture` also turns on
/// any-motion tracking (1003), which reports every pointer movement: a loop
/// wake per cell crossed, and bytes on the wire over SSH, for events nothing
/// reads.
#[cfg(not(windows))]
pub(crate) struct EnableMouseTracking;

/// Turns off exactly the modes `EnableMouseTracking` turned on, in reverse.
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

// The Windows console reports the mouse through its own input API, which
// crossterm's capture commands switch as a whole.
#[cfg(windows)]
pub(crate) use crossterm::event::{
    DisableMouseCapture as DisableMouseTracking, EnableMouseCapture as EnableMouseTracking,
};

/// What woke the loop, for paint pacing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Wake {
    /// Input the next frame shows (see `App::on_input`) with no more input
    /// queued behind it. Input with more still queued (a paste without
    /// bracketed paste) wakes as `Other`, so a burst coalesces at the cap
    /// instead of painting once per event.
    Input,
    /// Agent events, ticks, the file index, or a deferred paint coming due.
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Paint {
    Now,
    /// Hold until then, coalescing whatever else lands before it.
    At(Instant),
}

/// When a dirty frame paints. A pending resize settles first, whatever woke
/// the loop. After that, input paints at once: a frame costs well under a
/// millisecond, so capping it would only delay the echo of a keystroke.
/// Everything else paints at most once per `MIN_DRAW_INTERVAL`, or, while
/// the agent's work is all the frame shows (`agent_only`), at `agent_due`,
/// the next slot of the `AGENT_DRAW_INTERVAL` schedule, which is what turns
/// a token firehose into display-rate frames. That includes input landing
/// within the cap of a frame that already showed input (`last_drew_input`):
/// nobody types faster than a display refreshes, and a paste without bracketed paste can arrive one
/// character per wake, each handled before the next lands, so painting each
/// would draw frames no display can show. The frame after one that showed
/// input keeps the shorter cap whatever it shows: the agent's text then
/// paints between two keystrokes as it did under that cap, rather than in
/// the next keystroke's frame, which would lay it out before the echo.
fn paint_pacing(
    now: Instant,
    last_draw: Instant,
    agent_due: Instant,
    last_drew_input: bool,
    resize_hold: Option<Instant>,
    wake: Wake,
    agent_only: bool,
) -> Paint {
    if let Some(until) = resize_hold.filter(|&until| now < until) {
        return Paint::At(until);
    }
    let agent_cap = agent_only && !last_drew_input;
    let next = if agent_cap { agent_due } else { last_draw + MIN_DRAW_INTERVAL };
    if (wake == Wake::Input && !last_drew_input) || now >= next {
        Paint::Now
    } else {
        Paint::At(next)
    }
}

/// The event loop's paint pacing state (see `paint_pacing`): a redraw that
/// may not paint yet is deferred to `deadline` and coalesced with everything
/// else that lands before it.
#[derive(Debug)]
struct Pacer {
    last_draw: Instant,
    /// The earliest an agent-only frame may paint: the next slot of a
    /// schedule `AGENT_DRAW_INTERVAL` apart.
    agent_due: Instant,
    deadline: Option<Instant>,
    /// The end of the current resize storm.
    resize_hold: Option<Instant>,
    /// Input handled since the last paint that the next frame shows.
    input_unpainted: bool,
    /// Whether the last paint showed input.
    last_drew_input: bool,
    /// Nothing but the agent's work changed the frame since the last paint.
    agent_only: bool,
}

impl Pacer {
    /// Just after a paint that showed no input.
    fn painted_at(now: Instant) -> Self {
        Self {
            last_draw: now,
            agent_due: now + AGENT_DRAW_INTERVAL,
            deadline: None,
            resize_hold: None,
            input_unpainted: false,
            last_drew_input: false,
            agent_only: true,
        }
    }

    /// Input the next frame shows.
    fn input(&mut self) {
        self.input_unpainted = true;
        self.agent_only = false;
    }

    /// A change beside the agent's work and input: a listing, the file
    /// index, a gate's verdict.
    fn other(&mut self) {
        self.agent_only = false;
    }

    fn resize(&mut self, now: Instant) {
        self.resize_hold = Some(now + RESIZE_DEBOUNCE);
        self.agent_only = false;
    }

    /// Whether a dirty frame paints now; if not, `deadline` says when.
    fn due(&mut self, now: Instant, wake: Wake) -> bool {
        match paint_pacing(now, self.last_draw, self.agent_due, self.last_drew_input, self.resize_hold, wake, self.agent_only) {
            Paint::Now => true,
            Paint::At(when) => {
                self.deadline = Some(when);
                false
            }
        }
    }

    /// After a paint at `now`. An agent-only frame painted on its schedule
    /// moves the schedule one interval on, from its slot rather than from
    /// `now`: the timer wakes the loop at the first millisecond tick at or
    /// after a deadline, and each frame paced from its own paint would add
    /// that lateness to every interval (at a 120 cap, 9 to 10 ms between
    /// frames instead of 8.33). A slot is kept only while the paint is within
    /// `AGENT_DRAW_INTERVAL - MIN_DRAW_INTERVAL` of it, so two agent frames
    /// are never closer than `MIN_DRAW_INTERVAL` and a stream that resumes
    /// after a pause, or a loop held up by other work, starts a new schedule
    /// instead of painting the slots it missed. Any other paint starts a new
    /// schedule too, as the cap from the last paint did.
    fn painted(&mut self, now: Instant) {
        let drew_input = self.input_unpainted;
        let on_schedule = self.agent_only
            && !self.last_drew_input
            && now < self.agent_due + (AGENT_DRAW_INTERVAL - MIN_DRAW_INTERVAL);
        let slot = self.agent_due;
        *self = Self::painted_at(now);
        if on_schedule {
            self.agent_due = slot + AGENT_DRAW_INTERVAL;
        }
        self.last_drew_input = drew_input;
    }
}

/// Fine-grained redraw reasons, so token and spinner frames can reuse the
/// header and status lines.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Dirty {
    /// Finished transcript (blocks, scroll, selection, fold).
    chat: bool,
    /// Live stream / thinking / running-tool / spinner meta.
    tail: bool,
    /// Header, composer, status, popups, approval, models/sessions chrome.
    chrome: bool,
    /// Mouse text selection overlay only. It never invalidates cached lines.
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
        self.chat = true;
        self.tail = true;
        // Scroll and transcript changes can alter the status hint. Keeping
        // this invariant lets draw_status reuse its line on token-only frames.
        self.chrome = true;
    }

    fn mark_tail(&mut self) {
        self.tail = true;
    }

    fn mark_chrome(&mut self) {
        self.chrome = true;
    }

    fn mark_selection(&mut self) {
        self.selection = true;
        self.chrome = true;
    }

    fn clear(&mut self) {
        *self = Self::default();
    }
}

/// Chat-mode geometry. The input owns the terminal's bottom edge; every
/// transient surface grows upward into the conversation plane.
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
    // The composer is the primary interaction surface. On short terminals it
    // keeps its requested height before the status or idle wordmark get rows.
    let input_h = desired_input_h.min(area.height);
    let mut remaining = area.height.saturating_sub(input_h);
    // A keyboard-modal surface must never be invisible. Reserve its first row
    // before passive status chrome, then let the normal layout fill it out.
    let popup_min_h = u16::from(desired_popup_h > 0 && remaining > 0);
    remaining = remaining.saturating_sub(popup_min_h);
    let status_h = u16::from(remaining > 0);
    remaining = remaining.saturating_sub(status_h);
    // The path header is persistent chrome, but on degenerate heights the
    // last row belongs to the conversation, not the address line.
    let header_h = u16::from(show_header && remaining > 1);
    remaining = remaining.saturating_sub(header_h);
    // Active completion and search surfaces own keyboard input, so they must
    // stay visible before passive queued-message previews receive rows.
    let popup_extra_h = desired_popup_h
        .saturating_sub(popup_min_h)
        .min(remaining);
    let popup_h = popup_min_h + popup_extra_h;
    remaining = remaining.saturating_sub(popup_extra_h);
    let queue_h = desired_queue_h.min(remaining);
    let chat_h = remaining.saturating_sub(queue_h);

    // The bands stack top to bottom, each starting where the one above ends;
    // a struct expression evaluates its fields in the order written.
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
        popup: band(popup_h),
        status: band(status_h),
        input: band(input_h),
    }
}

pub struct Args {
    pub continue_session: bool,
    pub session: Option<String>, // `--session`: resumed instead of the latest
    pub prompt: Option<String>,
    /// Notified when a signal asks the session to end. The loop treats it
    /// as /quit, so the normal exit path restores the terminal. The signal
    /// watcher holds it weakly: once the loop drops it, a signal exits at
    /// once, so keep no other strong handle past the loop.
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

pub struct App {
    core: Arc<Core>,
    project: PathBuf,
    /// `project` resolved, the key its approval mode is read by. The status
    /// line shows that mode on every chrome frame; resolving the path there
    /// cost filesystem syscalls on every keystroke. So it is resolved at
    /// launch and again only where the mode is read to act on it (see
    /// `refresh_project_root`).
    project_root: PathBuf,
    session_id: Option<String>,
    /// `session_id` was created by this app on a first submit, so leaving it
    /// with nothing saved (a prompt a gate refused, a turn that failed
    /// before its first save) discards it instead of leaving an empty entry
    /// for `--continue` to reattach. A resumed session is never discarded.
    created_session: bool,
    /// Created sessions left while their work still ran. Whether they are
    /// empty is known only once it settles: a cancelled turn still saves the
    /// prompt it was given.
    left_running: Vec<String>,
    /// A /resume (or --continue) picked this session and no turn has
    /// hydrated it yet: /context's numbers are still today's-config
    /// preview, not the session's own. A freshly created id never sets
    /// this, so a hook-rejected first submit stays a new-session preview.
    resumed_awaiting_hydration: bool,
    mode: Mode,
    composer: Composer,
    model_picker: Option<model_picker::ModelPickerState>,
    sessions_panel: Option<sessions_ui::SessionsState>,
    transcript: Transcript,
    focus: Focus,
    completion: Option<completion::Popup>,
    /// Ctrl+R history search: filter text + selected index into matches.
    history_search: Option<(String, usize, Vec<String>)>,
    /// Ctrl+F scrollback find: query + selected match index + matching block indices.
    scroll_search: Option<(String, usize, Vec<usize>)>,
    /// Last find query so n/N can step matches after the popup closes.
    scroll_search_last: Option<String>,
    /// Find previews already built for the current query, by block index.
    /// The popup draws every frame while streaming; previews must be built
    /// per query change, not per frame. Cleared whenever matches rebuild.
    find_previews: std::collections::HashMap<usize, String>,
    /// Project files for @-mentions; rescanned when a fresh `@` opens.
    file_index: Option<Arc<Vec<String>>>,
    file_index_pending: bool,
    /// Prompt templates as (name, description); rescanned when a fresh `/` opens.
    templates: Vec<(String, String)>,
    /// Whether the session replayed was compacted, so edits from before
    /// the compaction reach no tool block and /diff cannot list them.
    compacted_before_replay: bool,
    /// How the completion gate /gate installs judged this session's latest
    /// end of a turn, for /gate to show; None until it judged one.
    gate_verdict: Option<&'static str>,
    /// Set while a /gate change is being written on a blocking thread, and
    /// cleared only by the event loop when its result arrives (`on_gate`):
    /// no turn starts and no other change begins until then, so the next
    /// turn is judged by the gate the person just set.
    gate_change: bool,
    /// Where a /gate change sends its result: the transcript generation it
    /// was made in and the lines that report it.
    gate_tx: mpsc::UnboundedSender<(u64, Vec<Line<'static>>)>,
    gate_rx: Option<mpsc::UnboundedReceiver<(u64, Vec<Line<'static>>)>>,
    /// Messages typed while the agent works, shown in the strip above the
    /// composer. The oldest `steered` were sent to the running turn and leave
    /// on its SteerAccepted; the rest (typed during a compaction, or after
    /// one the turn could not take) are sent in order after it.
    queued: Vec<String>,
    /// How many of `queued`'s oldest entries the running turn holds as
    /// steers. Zeroed when the turn ends: what it never reached is then
    /// ordinary queue, flushed or handed back like any other entry.
    steered: usize,
    flush_queue: bool,
    /// Text of the in-flight user submit, kept so a `user_prompt_submit`
    /// block can restore the composer and drop the optimistic UI bubble.
    pending_submit: Option<String>,

    running: bool,
    /// The running work is a forced `/compact`, not a turn: it settles on
    /// `Compacted` (or `Error`), never on `Done`, so those arms own the
    /// state clearing a turn gets from its terminator.
    compacting: bool,
    stream_text: String,
    thinking_chars: usize,
    thinking_tail: String,
    show_thinking: bool,
    turn_started: Option<Instant>,
    first_token: Option<Instant>,
    stream_chars: usize,
    running_tool: Option<(String, String)>,
    /// The running bash call's progress: its call id, last output line and
    /// line count, drawn dim under its block.
    tool_progress: Option<(String, String, u64)>,
    /// Since when the model request in flight has streamed no reply text or
    /// thinking: set as a request goes out, on each delta and on a retry,
    /// cleared once its reply is done or a tool runs. Past
    /// [`REPLY_QUIET_AFTER`] the spinner says so. Streamed tool arguments
    /// reach no frontend, so the notice names the text, not the server.
    reply_wait: Option<Instant>,
    /// Pending mutating-tool gate: id, tool name, summary, detail preview.
    pending_approval: Option<(String, String, String, String, Vec<String>)>,
    pending_diffs: HashMap<String, DiffText>,
    tool_meta: HashMap<String, ToolMeta>,
    last_tool_output: Option<String>,
    last_assistant_response: Option<String>,
    budget: Option<(usize, usize)>,
    /// Prompt-cache hit rate of the last completion, from server usage.
    cache_pct: Option<u8>,
    /// How many usage events this app has received for a session, keyed
    /// by its id: never added to the totals, only held against the usage
    /// record to tell when the record lacks a request.
    usage_received: Option<(String, u64)>,
    quit_armed: bool,
    spinner_i: usize,
    tick_i: u64,
    page_h: u16,

    files_tx: mpsc::UnboundedSender<Vec<String>>,
    /// Listings (/tools, /skills, /memory) built off the event loop: their
    /// disk reads finish on a task and the block arrives here, so a slow
    /// tree never holds a frame or a key. The loop takes the receiver. Each
    /// carries the transcript generation it was asked in, so one that lands
    /// after /new, /clear or a switch of session is dropped.
    listing_tx: mpsc::UnboundedSender<(u64, Vec<Line<'static>>)>,
    listing_rx: Option<mpsc::UnboundedReceiver<(u64, Vec<Line<'static>>)>>,
    transcript_gen: u64,
    should_quit: bool,
    setup_request: Option<(crate::setup::Action, Option<String>)>,
    dirty: Dirty,

    /// Live assistant stream, markdown-rendered and wrapped (matches final block).
    stream_wrapped: Vec<Line<'static>>,
    /// Complete wrapped stream lines already copied into `stream_wrapped`.
    /// The partial line after this prefix is replaced on each token.
    stream_stable_len: usize,
    /// Incremental markdown renderer for the live stream: completed lines are
    /// rendered once, only the growing tail line re-renders per token, and a
    /// resize re-wraps without re-rendering. Replaces the O(n)-per-refresh
    /// full re-render that scaled poorly on long code replies.
    stream_md: markdown::StreamingMarkdown,
    thinking_wrapped: Vec<Line<'static>>,
    thinking_source: String,
    tail_width: u16,
    tail_content_len: usize,
    /// Thinking plus complete stream lines at the front of `tail_buf`.
    /// Content after this prefix is the changing partial line and transient
    /// running metadata, so a token only rebuilds that suffix.
    tail_stable_len: usize,
    tail_buf: Vec<Line<'static>>,
    /// What each painted conversation row shows (None for the sticky header
    /// and the live tail), by block and row in it: input handled before the
    /// next paint can wrap history above the view, which moves every
    /// absolute row index below it.
    chat_line_map: Vec<Option<RowRef>>,
    chat_draw_area: Rect,
    /// Where the composer text last painted, so the wheel and the mouse can
    /// tell the prompt apart from the conversation above it.
    composer_draw_area: Rect,
    /// Cell, time, and running count of the last left press. Terminals report
    /// presses, never click counts, so double and triple clicks are derived
    /// here rather than delivered.
    last_click: Option<(u16, u16, Instant, u8)>,
    /// Whether the previous frame reserved the right-hand scrollbar column.
    /// Sticky so a steadily overflowing transcript wraps at one width per
    /// frame instead of re-deciding (and re-wrapping all history twice) on
    /// every paint.
    scrollbar_reserved: bool,
    /// Live-tail line count and content width at the previous frame, used to
    /// keep a scrolled-up viewport stationary as the tail grows or collapses.
    last_tail_len: usize,
    last_content_w: u16,
    /// Last state written into the terminal title (idle / working / needs
    /// approval); writes are edge-triggered.
    presence: Presence,
    /// Terminal focus as last reported by a focus-change event. None until
    /// the terminal sends one: a terminal that never reports focus keeps the
    /// turn-done ring silent instead of ringing at a user who is already
    /// watching every turn end.
    term_focus: Option<bool>,
    /// Where the out-of-band terminal writes go: the presence title and its
    /// bell, the turn-done notification, OSC 52 copies. Stdout, except in
    /// unit tests, which discard them: libtest captures `print!` but not raw
    /// writes, so a test driving a turn or a copy would retitle and ring the
    /// terminal running it, and set its clipboard where it honors OSC 52.
    term_out: Box<dyn std::io::Write + Send>,
    approval_hits: [Option<Rect>; 3],
    /// Whether the last draw showed the pending approval's full credential
    /// grant. When a grant is too large for the card (a tiny terminal clamps
    /// it), affirmative approval (`y`/`a`) is refused: a human must not be
    /// able to grant credential access they could not read. True
    /// when there is no grant to hide.
    approval_grant_fully_shown: bool,
    /// The card's step, when it was shown and when the latest letter came:
    /// what decides whether a letter answers the card or goes to the draft.
    approval_keys: approval_keys::ApprovalKeys,
    perf_layout_ms: f64,
    perf_selection_ms: f64,
    header_line: Line<'static>,
    header_width: u16,
    status_line: Line<'static>,
    chatgpt_account: Option<String>,
    connection_started: bool,
    status_width: u16,
    /// Cached approval mode. A turn can adopt a stricter saved mode without
    /// marking chrome, so each draw compares this with the live mode.
    status_mode: Option<config::ApprovalMode>,
}

/// Returns how the loop ended and, apart from it, the warnings that must wait
/// for the restored terminal: anything written before then lands on the
/// alternate screen and vanishes with it. They come back on a terminal error
/// too, since the exit discard ran either way.
pub async fn run(
    mut terminal: Term,
    core: Arc<Core>,
    mut core_rx: mpsc::UnboundedReceiver<AgentEventEnvelope>,
    mut args: Args,
) -> (std::io::Result<()>, Vec<String>, crate::exit_summary::ExitSummary) {
    let (files_tx, mut files_rx) = mpsc::unbounded_channel();
    let project = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let mut app = App::new(core.clone(), project, files_tx);

    app.startup(&args).await;
    if let Some(prompt) = args.prompt.take() {
        let text = open_max_core::templates::expand_user_input(&app.core.data_dir, &app.project, &prompt);
        app.submit_prompt(text);
    }
    let result =
        event_loop(&mut terminal, &mut app, &mut core_rx, &mut files_rx, &args.quit).await;
    // The quit's last strong handle goes with the loop, so a signal during
    // the discard below exits at once instead of waiting on it.
    drop(args);
    // Every way out of the loop, a failed terminal included, leaves here.
    let warnings = app.discard_created_sessions_on_exit();
    // Read once the session is out of the alternate screen's way: what the
    // shell keeps of it, when it saved any history.
    let saved = app.session_id.as_deref().filter(|id| sessions::backed(&app.core, id));
    let columns = crossterm::terminal::size().map_or(80, |(columns, _)| columns);
    let summary = crate::exit_summary::ExitSummary::of(saved, &app.transcript, app.compacted_before_replay, columns);
    (result, warnings, summary)
}

/// The session's one terminal reader, which setup reads its keys from too:
/// crossterm stops a reader with a wake any other read of the terminal can
/// take first, which leaves that reader holding the terminal.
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
            let _ = tokio::task::spawn_blocking(crate::enable_keyboard_enhancement).await;
            let _ = probed_tx.send(());
            let mut term_events = crossterm::event::EventStream::new();
            while let Some(Ok(event)) = term_events.next().await {
                if input_tx.send(event).is_err() { break; }
            }
        });
        Self { task, ready, events }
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

async fn event_loop(
    terminal: &mut Term,
    app: &mut App,
    core_rx: &mut mpsc::UnboundedReceiver<AgentEventEnvelope>,
    files_rx: &mut mpsc::UnboundedReceiver<Vec<String>>,
    quit: &tokio::sync::Notify,
) -> std::io::Result<()> {
    let quit = quit.notified();
    tokio::pin!(quit);
    // From here the loop reads the quit, so a signal before the session's
    // first frame no longer ends the run at once, and Ctrl+C is a key.
    crate::quit_is_read();
    // Terminal events are forwarded through a channel so the core-event arm
    // can be gated on `input.events.is_empty()`: a token firehose must never
    // starve a keypress (crossterm's EventStream itself is not peekable).
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut tick_period = TICK;

    // An idle app has no armed tick and may receive no terminal event after
    // entering the alternate screen. Paint once before waiting so first launch
    // can never sit on a blank frame until the user presses a key.
    let mut pacer = Pacer::painted_at(Instant::now());
    draw_frame(terminal, app, MIN_DRAW_INTERVAL)?;
    app.dirty.clear();
    // State the initial presence in the title; transitions are edge-driven.
    app.emit_presence_title();

    let mut input = TerminalInput::start();
    let mut listing_rx = app.listing_rx.take().expect("the event loop runs once per app");
    let mut gate_rx = app.gate_rx.take().expect("the event loop runs once per app");
    // No frame is written while the probe waits, so none can cut into its
    // query or the flags pushed on its answer. Input has not started, so no
    // keypress waits on this.
    let mut probing = true;

    loop {
        let mut wake = Wake::Other;
        tokio::select! {
            biased;
            // First, so a signal cannot wait behind a token stream.
            _ = &mut quit => app.should_quit = true,
            _ = &mut input.ready, if probing => probing = false,
            // Streaming sits above input but is gated on the input queue
            // being empty: input-first would let held keys starve redraws,
            // while the gate keeps cancel/quit ahead of the firehose.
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
            ev = input.events.recv() => {
                match ev {
                    Some(TermEvent::Resize(_, _)) => {
                        // Terminals emit resize storms mid-drag; rewrapping
                        // the transcript on each one is wasted layout work.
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
                }
            }
            Some((generation, lines)) = listing_rx.recv() => {
                app.on_listing(generation, lines);
                pacer.other();
            }
            Some((generation, lines)) = gate_rx.recv() => {
                app.on_gate(generation, lines);
                pacer.other();
            }
            Some(files) = files_rx.recv() => {
                pacer.other();
                app.file_index = Some(Arc::new(files));
                app.file_index_pending = false;
                app.sync_completion();
                app.dirty.mark_chrome();
            }
            _ = tick.tick(), if app.tick_armed() => app.on_tick().await,
            _ = tokio::time::sleep_until(
                pacer.deadline.unwrap_or_else(Instant::now).into()
            ), if pacer.deadline.is_some() => {}
        }
        if app.should_quit {
            break;
        }
        if let Some((action, target)) = app.setup_request.take() {
            let flag = match action {
                crate::setup::Action::Login => "--login",
                crate::setup::Action::Logout => "--logout",
            };
            if let Err(error) = crate::require_human("changing provider authentication", &format!("openmax {flag}")) {
                app.error(&error);
            } else {
                let result = tokio::select! {
                    result = Box::pin(crate::setup_on_shell(terminal, &app.core.data_dir, action, target.as_deref(), &mut input.events)) => Some(result?),
                    _ = &mut quit => None,
                };
                let Some(result) = result else { break; };
                app.refresh_connection();
                match result {
                    Ok(Some((provider, model))) if !crate::setup::has_selection(&app.core.settings.lock().unwrap()) => {
                        app.persist_model_selection(Some(provider), model);
                    }
                    Ok(_) if action == crate::setup::Action::Login => app.open_model_picker(),
                    Ok(_) => app.note("Provider disconnected. Use /model or /login."),
                    Err(error) => app.error(&error),
                }
                app.dirty = Dirty::all();
                draw_frame(terminal, app, MIN_DRAW_INTERVAL)?;
                app.dirty.clear();
                app.emit_presence_title();
                pacer = Pacer::painted_at(Instant::now());
            }
        }
        // Animation cadence follows state; the interval is recreated only on
        // transitions (turn start, first token, turn end), not per loop.
        let desired_tick = app.tick_period();
        if desired_tick != tick_period {
            tick_period = desired_tick;
            tick = tokio::time::interval(desired_tick);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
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
    // Only a signal ends the loop this early. The terminal stays raw until
    // the probe has its answer: restored first, the answer would reach the
    // shell as typed text.
    if probing {
        let _ = (&mut input.ready).await;
    }
    input.stop().await;
    Ok(())
}

/// What the next new session would load, built off the event loop.
async fn preview_registry(core: &Core, project: &std::path::Path) -> registry::Registry {
    let (data_dir, project) = (core.data_dir.clone(), project.to_path_buf());
    tokio::task::spawn_blocking(move || registry::Registry::build(&data_dir, &project))
        .await
        .unwrap_or_else(|_| registry::Registry::builtin_only())
}

/// One frame, wrapped in a synchronized update so the terminal applies it
/// atomically: no half-painted frames under tmux or slow connections. The
/// writer holds ratatui's own flushes until the update is closed, so a frame
/// within its 256 KiB buffer reaches the terminal in one write(2), the one
/// `flush_ms` times.
fn draw_frame<W: std::io::Write>(
    terminal: &mut Terminal<ShadowBackend<crate::FrameWriter<W>>>,
    app: &mut App,
    frame_interval: Duration,
) -> std::io::Result<()> {
    use std::io::Write;
    let t0 = Instant::now();
    crossterm::queue!(terminal.backend_mut(), crossterm::terminal::BeginSynchronizedUpdate)?;
    terminal.draw(|f| app.draw(f))?;
    crossterm::queue!(terminal.backend_mut(), crossterm::terminal::EndSynchronizedUpdate)?;
    let t_flush = Instant::now();
    terminal.backend_mut().flush()?;
    // Read the env once: `var_os` takes the process env lock every call, and
    // this runs on every frame.
    static PERF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *PERF.get_or_init(|| std::env::var_os("OPENMAX_PERF").is_some()) {
        let flush_ms = t_flush.elapsed().as_secs_f64() * 1000.0;
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        let interval_ms = frame_interval.as_secs_f64() * 1000.0;
        // One write: stderr is unbuffered, and `eprintln!` writes each
        // formatted piece on its own, about twenty syscalls per frame inside
        // the loop being measured.
        let line = format!(
            "openmax_perf frame_interval_ms={interval_ms:.3} draw_frame_ms={ms:.3} flush_ms={flush_ms:.3} transcript_layout_ms={:.3} selection_overlay_ms={:.3}\n",
            app.perf_layout_ms, app.perf_selection_ms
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
        let (gate_tx, gate_rx) = mpsc::unbounded_channel();
        Self {
            composer: Composer::new(&core.data_dir, &project),
            core,
            project_root: open_max_core::state::canonical_root(&project),
            project,
            session_id: None,
            created_session: false,
            left_running: Vec::new(),
            resumed_awaiting_hydration: false,
            pending_submit: None,
            mode: Mode::Chat,
            model_picker: None,
            sessions_panel: None,
            transcript: Transcript::new(),
            focus: Focus::Composer,
            completion: None,
            history_search: None,
            scroll_search: None,
            scroll_search_last: None,
            find_previews: std::collections::HashMap::new(),
            file_index: None,
            file_index_pending: false,
            templates: Vec::new(),
            compacted_before_replay: false,
            gate_verdict: None,
            gate_change: false,
            gate_tx,
            gate_rx: Some(gate_rx),
            queued: Vec::new(),
            steered: 0,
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
            running_tool: None,
            tool_progress: None,
            reply_wait: None,
            pending_approval: None,
            pending_diffs: HashMap::new(),
            tool_meta: HashMap::new(),
            last_tool_output: None,
            last_assistant_response: None,
            budget: None,
            cache_pct: None,
            usage_received: None,
            quit_armed: false,
            spinner_i: 0,
            tick_i: 0,
            page_h: 10,
            files_tx,
            listing_tx,
            listing_rx: Some(listing_rx),
            transcript_gen: 0,
            should_quit: false,
            setup_request: None,
            dirty: Dirty::all(),
            stream_wrapped: Vec::new(),
            stream_stable_len: 0,
            stream_md: markdown::StreamingMarkdown::default(),
            thinking_wrapped: Vec::new(),
            thinking_source: String::new(),
            tail_width: 0,
            tail_content_len: 0,
            tail_stable_len: 0,
            tail_buf: Vec::new(),
            chat_line_map: Vec::new(),
            chat_draw_area: Rect::default(),
            composer_draw_area: Rect::default(),
            last_click: None,
            scrollbar_reserved: false,
            last_tail_len: 0,
            last_content_w: 0,
            presence: Presence::Idle,
            term_focus: None,
            term_out: if cfg!(test) {
                Box::new(std::io::sink())
            } else {
                Box::new(std::io::stdout())
            },
            approval_hits: [None; 3],
            approval_grant_fully_shown: true,
            approval_keys: approval_keys::ApprovalKeys::default(),
            perf_layout_ms: 0.0,
            perf_selection_ms: 0.0,
            header_line: Line::default(),
            header_width: u16::MAX,
            status_line: Line::default(),
            chatgpt_account: None,
            connection_started: false,
            status_width: u16::MAX,
            status_mode: None,
        }
    }

    async fn startup(&mut self, args: &Args) {
        self.connection_started = true;
        self.refresh_connection();
        if let Some(notice) = crate::update::on_session_start(&self.core.data_dir) {
            self.note(&notice);
        }
        if args.continue_session {
            let project = self.project.display().to_string();
            let here = sessions::list(&self.core, &project); // a damaged index is an error, not "missing"
            match here.map(|here| here.into_iter().find(|m| args.session.as_ref().is_none_or(|id| *id == m.id))) {
                Ok(Some(meta)) => {
                    self.session_id = Some(meta.id.clone());
                    self.replay(&meta.id);
                }
                Ok(None) => self.note(&format!("no {} here; starting fresh", args.session.as_ref().map_or("previous session".into(), |id| format!("session {id}")))),
                Err(e) => self.error(&sessions::refusal_with_repair(&self.core, e)),
            }
        }
    }

    /// What the open session has spent, as /usage, /cost and /status show
    /// it: summed from its usage record when the command runs (one small
    /// read per command, never on the frame path); nothing before a session
    /// exists. The record alone, never live usage events on top of it: the
    /// core writes a request's line before it sends that request's event, so
    /// adding events to a record read at resume counted twice each request
    /// whose event had not reached the app yet. The events only tell when
    /// the record lacks a request, which a dim line then says.
    fn session_token_lines(&self) -> Vec<Line<'static>> {
        let Some(id) = self.session_id.as_deref() else {
            return usage::Totals::default().rows().iter().map(|(label, value)| kv(label, value)).collect();
        };
        let totals = usage::Totals::from_records(&sessions::load_usage(&self.core, id));
        let mut lines: Vec<Line<'static>> = totals.rows().iter().map(|(label, value)| kv(label, value)).collect();
        let received = self.usage_received.as_ref().filter(|(seen, _)| seen == id).map_or(0, |(_, n)| *n);
        if let Some(note) = usage::shortfall(totals.requests, received) {
            lines.push(Line::from(Span::styled(format!("  {note}"), Style::default().fg(theme::DIM))));
        }
        lines
    }

    /// Re-render a persisted session compactly on --continue.
    fn replay(&mut self, session_id: &str) {
        // The resumed /context sentence is replay's own observation. What
        // pends it is anything the next accepted turn will restore: the
        // frozen capability manifest or readable persisted messages. A session with
        // neither (a hook-rejected first submit leaves an indexed, empty,
        // manifest-less one) has nothing to load, so resuming it IS a
        // fresh start.
        let has_manifest = sessions::load_manifest(&self.core, session_id).is_some();
        self.resumed_awaiting_hydration = has_manifest;
        // A compaction moves the messages it drops into the archive, which
        // replay does not draw, and records itself in the compaction log,
        // which a fork copies with the compacted history.
        let exists = |path: String| std::path::Path::new(&path).exists();
        self.compacted_before_replay = exists(sessions::archive_display(&self.core, session_id))
            || exists(sessions::compaction_display(&self.core, session_id));
        if let Err(e) = sessions::attach(&self.core, session_id) {
            self.error(&e);
            return;
        }
        let messages = match sessions::load_messages(&self.core, session_id) {
            Ok(Some(messages)) => messages,
            Ok(None) => return,
            Err(e) => { self.error(&e); return; }
        };
        self.resumed_awaiting_hydration = has_manifest || !messages.is_empty();
        // This sitting is a new boundary; earlier boundaries render below.
        sessions::record_resume_point(&self.core, session_id, messages.len() as u64);
        let boundaries: std::collections::HashSet<u64> = sessions::meta(&self.core, session_id)
            .map(|meta| meta.resume_points.into_iter().collect())
            .unwrap_or_default();
        for (i, m) in messages.iter().enumerate() {
            if boundaries.contains(&(i as u64)) {
                self.transcript.push(vec![Line::from(Span::styled(
                    "• resumed",
                    Style::default().fg(theme::DIM),
                ))]);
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
                    if let Some(text) = m.content.as_ref().filter(|text| !text.trim().is_empty()) {
                        self.last_assistant_response = Some(text.clone());
                        self.transcript.push_assistant(markdown::render(text));
                    }
                    if let Some(calls) = &m.tool_calls {
                        // Tool results directly follow their assistant message;
                        // stop at the first non-tool message so a short turn
                        // (e.g. cancelled) never borrows a later turn's output.
                        let tool_results: Vec<_> = messages[i + 1..]
                            .iter()
                            .take_while(|tm| tm.role == "tool")
                            .take(calls.len())
                            .collect();
                        for (call, tool_msg) in calls.iter().zip(tool_results) {
                            let args: serde_json::Value = serde_json::from_str(&call.function.arguments)
                                .unwrap_or(serde_json::Value::Null);
                            let summary = registry::summarize_call(&call.function.name, &args);
                            let content = tool_msg.content.as_deref().unwrap_or("");
                            // The approval timeout is the one failure the
                            // transcript keeps without the Error: prefix
                            // (agent::tool_message_content, so the model
                            // reads the instruction); classify it by exact
                            // equality with the harness's own sentence. A
                            // prefix match would mark a successful command
                            // that merely opens with it as failed, while the
                            // real sentence is never followed by more bytes.
                            let ok = !content.starts_with("Error:")
                                && content != open_max_core::agent::APPROVAL_TIMEOUT_MESSAGE;
                            // Diff events are not persisted, but the result
                            // text carries the counts: a replayed edit card
                            // keeps its +N −N badge instead of demoting to a
                            // bare checkmark.
                            // Only tools that actually mutate files may wear
                            // a diff badge: a read whose CONTENT happens to
                            // contain "(+N −N)" must never present fabricated
                            // modification evidence.
                            let mutating = matches!(
                                call.function.name.as_str(),
                                "write_file" | "edit_file"
                            );
                            // The result names the path as the live diff
                            // does, relative to the project; the argument
                            // may have spelled it another way.
                            let path = changed_path(content).unwrap_or_else(|| args["path"].as_str().unwrap_or(""));
                            let badge = if !mutating || path.is_empty() {
                                None
                            } else {
                                parse_change_counts(content).map(|(added, removed)| {
                                    tool_card::DiffText {
                                        path: path.to_string(),
                                        diff: String::new(),
                                        added,
                                        removed,
                                    }
                                })
                            };
                            let compact = tool_card::tool_block(
                                &call.function.name,
                                &summary,
                                ok,
                                &truncate_replay_output(content),
                                badge.as_ref(),
                            );
                            match badge.filter(|_| ok) {
                                Some(change) => self.transcript.push_file_change(
                                    compact,
                                    content.to_string(),
                                    FileChange {
                                        path: change.path,
                                        added: change.added,
                                        removed: change.removed,
                                        diff_kept: false,
                                        upper_bound: counts_are_an_upper_bound(content),
                                    },
                                ),
                                None => self.transcript.push_tool(compact, content.to_string(), ok),
                            }
                            self.last_tool_output = Some(content.to_string());
                        }
                    }
                }
                _ => {}
            }
        }
        self.note("continuing previous session");
    }

    /// What the /context header may truthfully claim. Only a session a
    /// resume actually picked (and no turn has hydrated yet) is
    /// ResumedPending: a freshly created id, including one left behind by a
    /// hook-rejected first submit, still previews the next new session.
    fn context_provenance(&self, is_frozen: bool) -> context::Provenance {
        if is_frozen {
            context::Provenance::Frozen
        } else if self.resumed_awaiting_hydration {
            context::Provenance::ResumedPending
        } else {
            context::Provenance::NewPreview
        }
    }

    /// Clear transcript and per-session UI state for `/new`.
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
        let left = self.session_id.take().filter(|_| self.created_session);
        self.created_session = false;
        self.resumed_awaiting_hydration = false;
        self.transcript = Transcript::new();
        self.transcript_gen += 1;
        self.running = false;
        // Session-scoped like `running`: the old session's receipt is
        // filtered out once the id changes, so a flag left armed here would
        // misroute the next session's first Error into the compaction branch.
        self.compacting = false;
        self.clear_live_tail();
        self.turn_started = None;
        self.first_token = None;
        self.stream_chars = 0;
        self.running_tool = None;
        self.tool_progress = None;
        self.reply_wait = None;
        self.pending_approval = None;
        self.model_picker = None;
        self.pending_diffs.clear();
        self.compacted_before_replay = false;
        self.gate_verdict = None;
        self.tool_meta.clear();
        self.last_tool_output = None;
        self.last_assistant_response = None;
        self.budget = None;
        self.cache_pct = None;
        self.completion = None;
        self.history_search = None;
        self.scroll_search = None;
        self.scroll_search_last = None;
        self.focus = Focus::Composer;
        // Typed-ahead work was never bound to the old session; the careful
        // esc path restores it, and silently clearing it here was the one
        // path that destroyed it.
        self.return_queue_to_composer();
        self.flush_queue = false;
        self.tail_width = 0;
        self.chat_line_map.clear();
        self.chat_draw_area = Rect::default();
        self.composer_draw_area = Rect::default();
        self.scrollbar_reserved = false;
        self.last_tail_len = 0;
        self.last_content_w = 0;
        self.approval_hits = [None; 3];
        self.transcript.follow();
        self.dirty.mark_chat();
        self.dirty.mark_chrome();
        // Last, so a failure lands in the fresh transcript, not the old one.
        if let Some(id) = left {
            if self.core.is_running(&id) {
                self.left_running.push(id);
            } else {
                self.discard_if_empty(&id);
            }
        }
        true
    }

    /// Discard a session this app created, if nothing was saved to it. A
    /// failure is reported: the entry it leaves is the one this prevents.
    fn discard_if_empty(&mut self, id: &str) {
        if let Err(e) = sessions::discard_if_empty(&self.core, id) {
            let e = sessions::refusal_with_repair(&self.core, e);
            self.error(&format!("the empty session {id} stays indexed: {e}"));
        }
    }

    /// Quitting leaves the current session too, and nothing will settle the
    /// ones still running: their turns end with the process. The discard
    /// decides under the store lock, so a turn that saved in time still
    /// keeps its session. Returns the failures, for the shell to print once
    /// the terminal is restored.
    fn discard_created_sessions_on_exit(&mut self) -> Vec<String> {
        let mut ids = std::mem::take(&mut self.left_running);
        ids.extend(self.session_id.clone().filter(|_| self.created_session));
        ids.into_iter()
            .filter_map(|id| {
                let e = sessions::discard_if_empty(&self.core, &id).err()?;
                let e = sessions::refusal_with_repair(&self.core, e);
                Some(format!("the empty session {id} stays indexed: {e}"))
            })
            .collect()
    }

    /// Handles one input event and returns whether the next frame shows it,
    /// which paint pacing counts as input awaiting a paint. A focus report
    /// changes nothing on screen, even while an agent frame waits, and an
    /// event that leaves nothing to paint (an ignored button) shows nothing
    /// either. Counted as input, either would make the next agent frame
    /// record that it showed input, and a keystroke within the cap of that
    /// frame would wait for the cap instead of echoing at once.
    async fn on_input(&mut self, event: TermEvent) -> std::io::Result<bool> {
        let focus = matches!(event, TermEvent::FocusGained | TermEvent::FocusLost);
        self.on_term_event(event).await?;
        Ok(!focus && self.dirty.any())
    }

    async fn on_term_event(&mut self, event: TermEvent) -> std::io::Result<()> {
        match event {
            TermEvent::Key(key) if key.kind != KeyEventKind::Release => {
                self.on_key(key).await?;
                // Keys can mutate many regions; mark specifically in handlers
                // when possible, otherwise fall back to a full redraw.
                if !self.dirty.any() {
                    self.dirty = Dirty::all();
                }
            }
            // A paste lands in the draft, whatever owns the keys: an approval
            // card or a picker never takes it as an answer, and the draft
            // keeps it once the card is answered or the picker closes. The
            // prompt history search alone takes it, as the characters it
            // would be if typed, since picking an entry replaces the draft.
            TermEvent::Paste(text) if self.history_search.is_some() => {
                self.quit_armed = false;
                if let Some((query, ..)) = &mut self.history_search {
                    query.extend(text.chars().filter(|c| !c.is_control()));
                }
                self.refilter_history_search();
                // As a key typed into the search repaints.
                self.dirty = Dirty::all();
            }
            TermEvent::Paste(text) => {
                self.quit_armed = false;
                self.composer.insert_paste(&text);
                self.sync_completion();
                self.dirty.mark_chrome();
            }
            TermEvent::Mouse(m) if self.mode == Mode::Chat => match m.kind {
                MouseEventKind::Down(MouseButton::Left) => {
                    // No click in the multi-click window before this one, so
                    // it starts a gesture of its own.
                    let lone = self.last_click.is_none_or(|(_, _, at, _)| at.elapsed() > MULTI_CLICK_WINDOW);
                    let clicks = self.count_click(m.column, m.row);
                    if let Some(choice) = self
                        .approval_hits
                        .iter()
                        .position(|hit| hit.is_some_and(|rect| rect_contains(rect, m.column, m.row)))
                    {
                        // A click answers a card that has settled, and only as
                        // a gesture of its own: the clicks of a double or
                        // triple click cannot answer the step the first opens.
                        let step = self.approval_keys.step();
                        if lone && self.approval_keys.settled(Instant::now()) {
                            if let Some(answer) = approval_keys::click_answer(step, choice) {
                                self.answer_approval(answer);
                            }
                        }
                    } else if let Some((cell, row)) = self.composer_position(m.column, m.row) {
                        let area = self.composer_draw_area;
                        self.focus = Focus::Composer;
                        self.transcript.clear_text_selection();
                        self.transcript.clear_selection();
                        let (w, h) = (area.width, area.height);
                        match clicks {
                            2 => { self.composer.select_word_at(w, h, cell, row); }
                            3 => { self.composer.select_line_at(w, h, cell, row); }
                            _ => self.composer.click_at(w, h, cell, row),
                        }
                        self.dirty.mark_chrome();
                        self.dirty.mark_selection();
                    } else if let Some((line, x)) = self.transcript_position(m.column, m.row) {
                        self.focus = Focus::Scrollback;
                        self.composer.clear_selection();
                        match clicks {
                            2 => { self.transcript.select_word_at(line, x); }
                            3 => { self.transcript.select_line_at(line, x); }
                            _ => { self.transcript.begin_text_selection_at(line, x); }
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
                            // The release of a gesture's own click must not
                            // shrink the word or line it picked;
                            // end_text_selection_at knows.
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
                        self.composer.scroll_by(area.width, area.height, if up { -1 } else { 1 });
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

        // A pending delete in /resume is answered by its next key, before any
        // shortcut: Enter deletes and Esc keeps, and every other key, Ctrl+C
        // or Ctrl+T included, keeps the session, so none leaves it armed.
        if self.mode == Mode::Sessions
            && self.sessions_panel.as_ref().is_some_and(|panel| panel.confirm_delete.is_some())
        {
            if matches!(key.code, KeyCode::Enter | KeyCode::Esc) {
                self.on_sessions_key(key);
                return Ok(());
            }
            if let Some(panel) = &mut self.sessions_panel {
                panel.confirm_delete = None;
            }
        }

        // Non-short-circuiting `|`: Esc clears both selections, not whichever
        // one happens to be checked first.
        if key.code == KeyCode::Esc
            && (self.composer.clear_selection() | self.transcript.clear_text_selection())
        {
            self.dirty.mark_chrome();
            self.dirty.mark_selection();
            return Ok(());
        }

        // Ctrl+C copies a live selection, cancels a running turn, or clears
        // an idle draft. A second idle press quits. Ctrl+Shift+C is identical
        // to Ctrl+C unless the terminal speaks the kitty keyboard protocol, so
        // copy cannot hang off the shift alone: the selection is what makes
        // the press mean copy. Copying drops it, so the next press cancels.
        if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
            if self.copy_selection() {
                self.quit_armed = false;
                return Ok(());
            }
            // On a terminal that does report the shift, Ctrl+Shift+C is a
            // distinct key that has only ever meant copy. With nothing
            // selected it stays a no-op instead of becoming the quit binding.
            if key.modifiers.contains(KeyModifiers::SHIFT) {
                return Ok(());
            }
            if self.running {
                if let Some(id) = &self.session_id {
                    self.core.cancel(id);
                }
                self.quit_armed = false;
            } else if self.quit_armed {
                self.should_quit = true;
            } else {
                self.composer.clear();
                self.sync_completion();
                self.quit_armed = true;
                self.dirty.mark_chrome();
            }
            return Ok(());
        }
        self.quit_armed = false;

        if ctrl && key.code == KeyCode::Char('o') {
            // A collapsed paste under the composer cursor outranks the tool
            // block: the marker is the nearer, rarer, deliberate target.
            if self.mode == Mode::Chat
                && self.pending_approval.is_none()
                && self.composer.expand_paste_at_cursor()
            {
                self.sync_completion();
                self.dirty.mark_chrome();
                return Ok(());
            }
            if self.transcript.expand_last_tool() {
                self.focus = Focus::Scrollback;
            } else if let Some(output) = self
                .transcript
                .last_tool_output()
                .map(str::to_string)
                .or_else(|| self.last_tool_output.clone())
            {
                let lines = output
                    .lines()
                    .map(|l| {
                        Line::from(Span::styled(
                            format!("  {l}"),
                            Style::default().fg(theme::DIM),
                        ))
                    })
                    .collect();
                self.transcript.push(lines);
            }
            return Ok(());
        }
        if ctrl && key.code == KeyCode::Char('t') {
            self.show_thinking = !self.show_thinking;
            self.dirty.mark_tail();
            // Between turns there is no thinking on screen to appear or
            // vanish, so the toggle has to say what it did.
            if !self.running {
                self.note(if self.show_thinking {
                    "thinking shown while the model streams (ctrl+t to hide)"
                } else {
                    "thinking hidden (ctrl+t to show)"
                });
            }
            return Ok(());
        }
        if ctrl && key.code == KeyCode::Char('r') && self.mode == Mode::Chat {
            if self.pending_approval.is_none() && self.completion.is_none() {
                self.scroll_search = None;
                self.open_history_search();
            }
            return Ok(());
        }
        if ctrl && key.code == KeyCode::Char('f') && self.mode == Mode::Chat {
            // Find in conversation (not prompt history). Skip while approval /
            // completion menus own the keyboard so those flows stay intact.
            if self.pending_approval.is_none() && self.completion.is_none() {
                self.history_search = None;
                self.open_scroll_search();
            }
            return Ok(());
        }

        // The pickers and the search overlays own every key until they close;
        // under anything else, PageUp and PageDown scroll the transcript.
        match key.code {
            _ if self.mode == Mode::ModelPicker => self.on_model_picker_key(key),
            _ if self.mode == Mode::Sessions => self.on_sessions_key(key),
            _ if self.history_search.is_some() => self.on_history_search_key(key),
            _ if self.scroll_search.is_some() => self.on_scroll_search_key(key),
            KeyCode::PageUp => self.transcript.scroll_up(self.page_h.max(1) as usize),
            KeyCode::PageDown => self.transcript.scroll_down(self.page_h.max(1) as usize),
            _ => return self.on_chat_key(key).await,
        }
        Ok(())
    }

    /// A key in chat with no picker or search overlay open.
    async fn on_chat_key(&mut self, key: KeyEvent) -> std::io::Result<()> {
        let letter = approval_keys::is_letter(&key);
        // A key the terminal repeats while it is held is never deliberate.
        let deliberate =
            letter && self.approval_keys.letter(Instant::now()) && key.kind != KeyEventKind::Repeat;
        // The card owns the keys until answered, but a letter answers it only
        // when pressed deliberately; any other letter goes to the draft, so
        // text typed ahead of the card answers nothing and is kept, and so do
        // the keys that correct it within its line.
        if self.pending_approval.is_some() {
            let answer = approval_keys::key_answer(self.approval_keys.step(), &key)
                .filter(|_| deliberate || !letter);
            match answer {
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
            && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y'))
            && self.copy_text_selection()
        {
            return Ok(());
        }

        // Completion popup: navigation and acceptance take priority over the
        // composer; anything else falls through and refilters afterwards.
        if let Some(popup) = &mut self.completion {
            // Shift+Tab steps back through the list here: an open popup
            // owns the keyboard, and the reverse
            // of "Tab picks the next item" is the only reading of it on screen.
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
                    // A command typed out in full is finished, not half-typed:
                    // accepting it would replace the token with itself and
                    // reopen the popup, so Enter looped as a no-op and the
                    // bare form of /provider, /approvals, or a template was
                    // unreachable without Esc. Enter on an exact match closes
                    // the popup and submits as typed; Tab keeps completing.
                    if key.code == KeyCode::Enter && self.completion_is_typed_exactly() {
                        self.completion = None;
                    } else if has_item {
                        if let Some(command) = self.accept_completion() {
                            self.handle_submit(command).await?;
                        }
                        return Ok(());
                    } else {
                        // "No matches": close and let Enter submit as typed.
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

        // Open surfaces own the key; otherwise step the requested effort up
        // for this session alone: a press by habit must not change later
        // sessions, and the model's default counts as medium, so the first
        // press is high, never none. After the highest it wraps to default.
        if is_shift_tab(&key) {
            self.refresh_project_root();
            let current = self.core.settings.lock().unwrap().reasoning_effort;
            let levels = self.effort_levels();
            let from = current.map_or("medium", config::ReasoningEffort::as_str);
            let next = levels.iter().position(|level| *level == from)
                .map_or(0, |at| (at + 1) % levels.len());
            let next = levels[next];
            let effort = config::ReasoningEffort::parse(next).unwrap_or_default();
            match self.core.set_reasoning_effort(effort, false) {
                Ok(_) => self.note(&format!("reasoning effort {next} for this session")),
                Err(error) => self.error(&error),
            }
            self.refresh_connection();
            return Ok(());
        }

        // Dual focus: Tab toggles composer ↔ scrollback.
        if key.code == KeyCode::Tab && self.completion.is_none() {
            self.focus = match self.focus {
                Focus::Composer => Focus::Scrollback,
                Focus::Scrollback => Focus::Composer,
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
                // Reading comes first: from a scrolled-up view Esc returns
                // to the live tail, never destroys the running turn the
                // user was still reading. A second Esc at the bottom
                // cancels.
                self.transcript.follow();
                self.focus = Focus::Composer;
            } else if self.running {
                if let Some(id) = &self.session_id {
                    self.core.cancel(id);
                }
            }
            // No Scrollback arm: a scrollback-focused Esc already matched
            // and returned inside the scrollback block above, which
            // refocuses the composer and clears the selection (it never
            // follows; a second Esc from the composer does, via the
            // scrolled branch here). This chain can never see that focus.
            return Ok(());
        }

        // Up in an empty composer pulls the newest queued message back for
        // editing, mirroring up-to-edit-history: the only other way to
        // amend a queued message is cancelling the whole turn.
        // A steer cannot come back: the running turn already holds it.
        if key.code == KeyCode::Up && self.composer.is_empty() && self.queued.len() > self.steered {
            if let Some(text) = self.queued.pop() {
                self.composer.load(&text);
            }
            self.dirty.mark_chrome();
            return Ok(());
        }

        // Typing returns focus to the composer.
        self.focus = Focus::Composer;
        match self.composer.handle_key(key) {
            ComposerAction::Submit(text) => {
                self.completion = None;
                self.handle_submit(text).await?;
            }
            ComposerAction::None => {
                self.sync_completion();
                // Composer edits and completion refilters only touch the
                // bottom chrome plane. Avoid rebuilding wrapped transcript
                // history on every printable key.
                self.dirty.mark_chrome();
            }
        }
        Ok(())
    }

    /// Navigation while the conversation has focus. Returns false for a key
    /// it leaves to the composer.
    fn on_scrollback_key(&mut self, key: KeyEvent) -> bool {
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        match key.code {
            // Turn jumps: `[`/`]` work on every terminal; Shift+arrows when
            // the terminal reports modifiers (many do not).
            KeyCode::Char('[') => self.transcript.select_prev_user(),
            KeyCode::Char(']') => self.transcript.select_next_user(),
            KeyCode::Up if shift => self.transcript.select_prev_user(),
            KeyCode::Down if shift => self.transcript.select_next_user(),
            KeyCode::Up | KeyCode::Char('k') => self.transcript.select_prev(),
            KeyCode::Down | KeyCode::Char('j') => self.transcript.select_next(),
            KeyCode::Char('g') => self.transcript.select_first(),
            KeyCode::Char('G') => self.transcript.select_last_follow(),
            KeyCode::Enter | KeyCode::Right | KeyCode::Char('l') => {
                self.transcript.toggle_fold_selected();
            }
            KeyCode::Char('o') => {
                self.transcript.expand_last_tool();
            }
            KeyCode::Char('p') => {
                // Copy-to-prompt: the block's source lands in the draft,
                // for quoting output back at the model without a
                // clipboard round-trip.
                if let Some(text) = self.block_in_view_text() {
                    // At the end of the draft, never at the cursor: a
                    // mid-line cursor would splice the draft's suffix
                    // onto the quoted block.
                    self.composer.append_block(&text);
                    self.focus = Focus::Composer;
                    self.transcript.select_last_follow();
                    self.dirty.mark_chat();
                    self.dirty.mark_chrome();
                }
            }
            KeyCode::Char('y') => {
                if let Some(text) = self.block_in_view_text() {
                    self.note_copy(&text, "block");
                }
            }
            // Continue last Ctrl+F query without reopening the find bar.
            KeyCode::Char('n') => self.step_last_scroll_search(1),
            KeyCode::Char('N') => self.step_last_scroll_search(-1),
            KeyCode::Esc | KeyCode::Char(' ') => {
                self.focus = Focus::Composer;
                self.transcript.clear_selection();
            }
            _ => return false,
        }
        true
    }

    /// The selected block's copy text, selecting the latest block first when
    /// none is: G follows the bottom without selecting one, and p and y must
    /// still mean "the block I am looking at".
    fn block_in_view_text(&mut self) -> Option<String> {
        if self.transcript.selected().is_none() {
            self.transcript.select_prev();
        }
        self.transcript.selected_copy_text()
    }

    /// How many times this cell has been clicked in quick succession: 1, 2, or
    /// 3, cycling so a fourth rapid click starts over rather than sticking.
    ///
    /// A one-cell tolerance keeps a slightly drifting hand on the same word.
    fn count_click(&mut self, column: u16, row: u16) -> u8 {
        let count = match self.last_click {
            Some((cx, cy, at, n))
                if cy == row
                    && cx.abs_diff(column) <= 1
                    && at.elapsed() <= MULTI_CLICK_WINDOW =>
            {
                (n % 3) + 1
            }
            _ => 1,
        };
        self.last_click = Some((column, row, Instant::now(), count));
        count
    }

    /// Cell and row of `(column, row)` inside the composer text area, or
    /// `None` when the pointer is anywhere else (including its border).
    fn composer_position(&self, column: u16, row: u16) -> Option<(u16, u16)> {
        if !rect_contains(self.composer_draw_area, column, row) {
            return None;
        }
        Some((
            column - self.composer_draw_area.x,
            row - self.composer_draw_area.y,
        ))
    }

    /// Drag target clamped into the composer, so a selection started in the
    /// prompt keeps tracking the pointer once it leaves the box.
    fn composer_drag_target(&self, column: u16, row: u16) -> (u16, u16) {
        let area = self.composer_draw_area;
        let cell = column
            .max(area.x)
            .min(area.right().saturating_sub(1))
            .saturating_sub(area.x);
        let row = row
            .max(area.y)
            .min(area.bottom().saturating_sub(1))
            .saturating_sub(area.y);
        (cell, row)
    }

    /// The transcript line and column under the pointer: the text the last
    /// frame painted there, wherever it sits now.
    fn transcript_position(&mut self, column: u16, row: u16) -> Option<(usize, usize)> {
        if !rect_contains(self.chat_draw_area, column, row) {
            return None;
        }
        let rendered_row = row.saturating_sub(self.chat_draw_area.y) as usize;
        let painted = self.chat_line_map.get(rendered_row).copied().flatten()?;
        let line = self.transcript.line_of(painted)?;
        let x = column.saturating_sub(self.chat_draw_area.x) as usize;
        Some((line, x))
    }

    /// Copy whichever text selection is live, prompt first. Returns false when
    /// nothing is selected, so the caller can fall through to its own binding.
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
        // Dropping the highlight is what keeps a selection from swallowing
        // the next Ctrl+C: press once to copy, again to cancel or quit.
        self.transcript.clear_text_selection();
        self.dirty.mark_selection();
        self.note_copy(&text, "selection");
        true
    }

    /// Copy `text` to the clipboard and say so, naming `what` was copied.
    fn note_copy(&mut self, text: &str, what: &str) {
        if clipboard::copy_text(&mut self.term_out, text) {
            self.note(&format!("copied {what}"));
        } else {
            self.note("copy failed (terminal may block OSC 52)");
        }
    }

    /// All mode selectors save the same project-scoped choice.
    fn select_approval_mode(&mut self, mode: config::ApprovalMode) -> bool {
        match self.core.set_project_approval_mode(&self.project, mode) {
            Ok(()) => {
                // The save resolved the path itself; show the project it saved for.
                self.refresh_project_root();
                self.note(&format!("permissions: {} for this project (saved)", mode.as_str()));
                self.status_mode = Some(mode);
                self.dirty.mark_chrome();
                true
            }
            Err(reason) => {
                self.note(&format!("permissions unchanged: {reason}"));
                false
            }
        }
    }

    /// The levels the selected route takes, so the picker and Shift+Tab never
    /// offer one it would refuse.
    fn effort_levels(&self) -> &'static [&'static str] {
        let settings = self.core.settings.lock().unwrap().clone();
        let provider = settings.provider.and_then(|name| open_max_core::providers::load_providers(&self.core.data_dir).remove(&name));
        let (base, wire) = provider.map_or((settings.base_url, Default::default()), |p| (p.base_url, p.wire_api));
        open_max_core::providers::effort_levels(&base, wire, settings.model.trim())
    }

    /// The mode the status line shows. Reads no filesystem.
    fn approval_mode(&self) -> config::ApprovalMode {
        self.core.approval_mode_canonical(&self.project_root)
    }

    /// Re-resolve `project_root` and read back the modes other processes
    /// saved. Turns and saves resolve the project path when they run, so once
    /// the path leads to another project (the directory moved and a symlink
    /// took its place) a stale root would show one project's mode while
    /// turns enforce the other's. Likewise a stricter mode saved by another
    /// frontend on this project applies to turns, so the line must show it.
    /// Called where the mode is read to act on it: a submit, a tool call, a
    /// selection. Never per frame.
    fn refresh_project_root(&mut self) {
        self.core.refresh_saved_approval_modes();
        let root = open_max_core::state::canonical_root(&self.project);
        if root != self.project_root {
            self.project_root = root;
            self.dirty.mark_chrome();
        }
    }

    /// Answer the pending approval from a key or a click. Affirmative
    /// answers are refused while the card could not show the whole
    /// credential grant: a human must never grant credential access they
    /// could not fully read. Deny is always allowed. The card wraps the
    /// grant, so this only bites a terminal too small to render it.
    fn answer_approval(&mut self, answer: approval_keys::Answer) {
        use approval_keys::{Answer, Step};
        let Some((id, _, _, _, _)) = self.pending_approval.clone() else {
            return;
        };
        if answer.affirmative() && !self.approval_grant_fully_shown {
            self.note("enlarge the terminal to read the full credential grant before approving");
            return;
        }
        // The card clears on ApprovalSettled from the agent.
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
        let Some(picker) = &mut self.model_picker else { return };
        match key.code {
            // Before the Tab arm below: where the terminal reports Shift+Tab
            // as a shifted Tab, matching on the code alone would step forward.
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
        let settings = self.core.settings.lock().unwrap().clone();
        let picker = model_picker::ModelPickerState::load(
            &self.core.data_dir, settings.provider.as_deref(), &settings.model,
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

    /// Re-read what the settings connect: the plan an account bills, and
    /// whether any endpoint resolves at all.
    fn refresh_connection(&mut self) {
        use open_max_core::providers;
        let settings = self.core.settings.lock().unwrap().clone();
        let catalog = providers::load_providers(&self.core.data_dir);
        self.chatgpt_account = settings.provider.as_ref().and_then(|p| catalog.get(p))
            .and_then(|p| p.chatgpt_account.as_deref().map(open_max_core::text::one_line));
        self.dirty.mark_chrome();
    }

    // The catalog is hot. Resolve on empty paints only, not on streaming or
    // scrollback frames. Do not claim the picker can fix an empty catalog.
    fn empty_connection_hint(&self) -> String {
        use open_max_core::providers::{self, ResolveError};
        let dir = &self.core.data_dir;
        let mut settings = self.core.settings.lock().unwrap().clone();
        match providers::resolve_endpoint(&settings, dir) {
            Ok(_) => "READY".into(),
            Err(error @ (ResolveError::MissingEndpoint | ResolveError::MissingModel | ResolveError::Unconfigured { .. })) => {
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
                    ResolveError::MissingEndpoint | ResolveError::Unconfigured { endpoint: true, .. } => {
                        "no model connected: type /login to connect a provider".into()
                    }
                    _ => error.to_string(),
                }
            }
            Err(error) => error.to_string(),
        }
    }

    fn persist_model_selection(&mut self, provider: Option<String>, model: String) {
        let next = model_selection(&self.core.settings.lock().unwrap(), provider.clone(), model.clone());
        // A model with no window would fail at the next prompt, so it is not saved. Its effort is checked after.
        let sized = config::Settings { reasoning_effort: None, ..next.clone() };
        let window = open_max_core::providers::resolve_endpoint(&sized, &self.core.data_dir);
        if let (Some(name), Err(open_max_core::providers::ResolveError::MissingContextTokens)) = (&provider, window) {
            let fix = format!("/login {name} saves one for a model the server lists, or set its context_tokens in providers.json");
            return self.error(&format!("{name} has no context window saved for {model}, so the selection is unchanged: {fix}"));
        }
        // The core's own save: it fingerprints the exact bytes it writes,
        // under its lock, so a TUI-authored save never reads as drift and a
        // racing external edit still does. Adopted in memory only on success.
        match self.core.save_settings(&next) {
            Ok(()) => {
                *self.core.settings.lock().unwrap() = next;
                self.refresh_connection();
                let source = provider
                    .map(|name| format!(" from {name}"))
                    .unwrap_or_default();
                self.note(&format!("model set to {model}{source}"));
                let settings = self.core.settings.lock().unwrap().clone();
                if let Err(open_max_core::providers::ResolveError::ReasoningEffort(error)) =
                    open_max_core::providers::resolve(&settings, &self.core.data_dir) {
                    self.error(&error);
                }
            }
            Err(error) => self.error(&format!("could not save model selection: {error}")),
        }
    }

    fn open_history_search(&mut self) {
        let entries = self.composer.history_entries();
        if entries.is_empty() {
            self.note("no prompt history yet");
            return;
        }
        self.history_search = Some((String::new(), entries.len() - 1, entries));
        self.completion = None;
    }

    fn on_history_search_key(&mut self, key: KeyEvent) {
        let Some((query, selected, matches)) = &mut self.history_search else { return };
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
            _ => {
                if edit_query(query, &key) {
                    self.refilter_history_search();
                }
            }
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
            self.note("no conversation yet");
            return;
        }
        self.find_previews.clear();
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
                    .is_some_and(|(_, _, matches)| !matches.is_empty());
                if has_match {
                    self.focus_scroll_match();
                }
                self.close_scroll_search();
                // Nothing to jump to: land back at the prompt. Dropping
                // into scrollback focus after a failed search left the
                // next typed prompt feeding silent nav bindings.
                self.focus = if has_match { Focus::Scrollback } else { Focus::Composer };
            }
            KeyCode::Tab => {
                // The explicit way OUT of the find bar and into typing:
                // every other printable key feeds the query, so a prompt
                // typed here would vanish into it.
                self.close_scroll_search();
                self.focus = Focus::Composer;
            }
            // Next / previous match while the find bar is open.
            // (n/N step the last query after Enter, from scrollback focus, so
            // the letter n stays typeable in the query.)
            KeyCode::Up => self.step_scroll_match(-1),
            KeyCode::Down => self.step_scroll_match(1),
            _ => {
                if self.scroll_search.as_mut().is_some_and(|(query, _, _)| edit_query(query, &key)) {
                    self.refilter_scroll_search(false);
                }
            }
        }
    }

    /// Close the find bar, keeping a non-empty query for n/N.
    fn close_scroll_search(&mut self) {
        if let Some((query, _, _)) = self.scroll_search.take().filter(|(query, _, _)| !query.is_empty()) {
            self.scroll_search_last = Some(query);
        }
    }

    /// Refresh matches when the transcript grows under an open find bar.
    /// Keeps the current block selected if it still matches.
    fn refilter_scroll_search_live(&mut self) {
        self.refilter_scroll_search(true);
    }

    /// Rebuild the find bar's matches and select the latest, or with `live`
    /// keep the selected block while it still matches.
    fn refilter_scroll_search(&mut self, live: bool) {
        let Some((query, selected, matches)) = &mut self.scroll_search else {
            return;
        };
        self.find_previews.clear();
        let kept = matches.get(*selected).copied().filter(|_| live);
        *matches = self.transcript.filter_matches(query);
        *selected = kept
            .and_then(|block| matches.iter().position(|&m| m == block))
            .unwrap_or(matches.len().saturating_sub(1));
        self.focus_scroll_match();
    }

    /// Scroll the currently highlighted scroll-search match into view.
    fn focus_scroll_match(&mut self) {
        let Some((_, sel, matches)) = &self.scroll_search else {
            return;
        };
        if matches.is_empty() {
            self.transcript.clear_selection();
            return;
        }
        if let Some(&bi) = matches.get(*sel) {
            self.transcript.select_find_match(bi);
            self.focus = Focus::Scrollback;
        }
    }

    /// Step match selection by `delta` (-1 prev, +1 next), wrapping.
    fn step_scroll_match(&mut self, delta: i32) {
        {
            let Some((_, sel, matches)) = &mut self.scroll_search else {
                return;
            };
            if matches.is_empty() {
                return;
            }
            let n = matches.len() as i32;
            *sel = (*sel as i32 + delta).rem_euclid(n) as usize;
        }
        self.focus_scroll_match();
    }

    /// n/N after find closed: jump using the last query from scrollback focus.
    fn step_last_scroll_search(&mut self, delta: i32) {
        let Some(query) = self.scroll_search_last.clone() else {
            return;
        };
        if query.is_empty() {
            return;
        }
        let matches = self.transcript.filter_matches(&query);
        if matches.is_empty() {
            self.note("no matches");
            return;
        }
        let current = self.transcript.selected();
        let n = matches.len() as i32;
        let next = match current.and_then(|c| matches.iter().position(|&bi| bi == c)) {
            Some(pos) => (pos as i32 + delta).rem_euclid(n) as usize,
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

    /// Accept the selected completion into the composer. Returns a command to
    /// submit immediately for no-argument slash commands.
    /// Whether the selected completion is a slash command already typed out
    /// in full, so accepting it could only add its argument-positioning
    /// trailing space and reopen the popup. Only slash completions loop that
    /// way: accepting an `@` file mention inserts a separator that closes the
    /// popup, and Enter there must keep composing, not submit mid-mention.
    /// The token under the cursor is compared to the item's insert text with
    /// its trailing space ignored.
    fn completion_is_typed_exactly(&self) -> bool {
        let Some(popup) = &self.completion else {
            return false;
        };
        if popup.kind != completion::Kind::Slash {
            return false;
        }
        let Some(item) = popup.selected_item() else {
            return false;
        };
        let (_, _, line) = self.composer.cursor_context();
        let token: String = line
            .chars()
            .skip(popup.token_start)
            .take(popup.token_len)
            .collect();
        token == item.insert.trim_end()
    }

    fn accept_completion(&mut self) -> Option<String> {
        let popup = self.completion.take()?;
        let item = popup.selected_item()?.clone();
        self.composer.replace_token(popup.token_start, popup.token_len, &item.insert);
        if item.submits {
            Some(self.composer.take())
        } else {
            self.sync_completion();
            None
        }
    }

    /// Open, refilter, or close the popup from the token under the cursor.
    fn sync_completion(&mut self) {
        if self.mode != Mode::Chat || self.pending_approval.is_some() {
            self.completion = None;
            return;
        }
        // `trigger` returns owned data, so the composer borrow ends with the
        // block: no per-keystroke copy of the row just to appease borrows.
        let trigger = {
            let (row, col, line) = self.composer.cursor_context();
            completion::trigger(line, col, row == 0)
        };
        match trigger {
            None => self.completion = None,
            Some((kind, token_start, query)) => {
                let token_len = query.chars().count() + 1;
                if kind == completion::Kind::File && self.completion.is_none() {
                    // A fresh `@` rescans in the background so files the agent
                    // just wrote show up; the old index serves meanwhile.
                    self.refresh_file_index();
                }
                if kind == completion::Kind::Slash && self.completion.is_none() {
                    // A fresh `/` rescans templates (two small dirs) so one
                    // the agent just wrote shows up immediately.
                    self.rescan_templates();
                }
                let (items, total_matches) = match kind {
                    completion::Kind::Slash => {
                        // Slash items are never capped: the total is the list.
                        let items = completion::slash_items(&query, &self.templates);
                        let total = items.len();
                        (items, total)
                    }
                    completion::Kind::File => match &self.file_index {
                        Some(files) => completion::file_items(files, &query),
                        None => (Vec::new(), 0),
                    },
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
        }
    }

    fn refresh_file_index(&mut self) {
        if self.file_index_pending {
            return;
        }
        self.file_index_pending = true;
        let root = self.project.clone();
        let tx = self.files_tx.clone();
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(completion::scan_files(&root));
        });
    }

    /// A key in the /resume picker. Typing filters the list by title and
    /// no letter acts on a session: deleting one takes Ctrl+D or Delete,
    /// then Enter on a confirmation that names it.
    fn on_sessions_key(&mut self, key: KeyEvent) {
        let Some(panel) = &mut self.sessions_panel else {
            self.mode = Mode::Chat;
            return;
        };
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        // A pending delete takes Enter as its yes and Esc as its no; `on_key`
        // clears it for any other key, which then does what it does.
        if let Some(id) = panel.confirm_delete.take() {
            match key.code {
                KeyCode::Enter => {
                    match sessions::delete(&self.core, &id) {
                        Ok(()) => {
                            panel.remove(&id);
                            if self.session_id.as_deref() == Some(id.as_str()) {
                                self.session_id = None;
                                self.core.reset_session_effort();
                                self.created_session = false;
                                self.resumed_awaiting_hydration = false;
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
                panel.confirm_delete = panel.selected_item().map(|s| s.id.clone());
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => panel.push(c),
            KeyCode::Enter => {
                if let Some(id) = panel.selected_item().map(|s| s.id.clone()) {
                    self.sessions_panel = None;
                    self.mode = Mode::Chat;
                    if self.session_id.as_deref() == Some(id.as_str()) {
                        self.note("already in this session");
                        return;
                    }
                    self.switch_to_session(id);
                }
            }
            _ => {}
        }
    }

    /// Leave the current session for `id` and replay it: what picking a
    /// row in /resume does, and where /fork and /rewind land.
    fn switch_to_session(&mut self, id: String) -> bool {
        if let Err(e) = sessions::attach(&self.core, &id) {
            self.error(&e);
            return false;
        }
        if !self.reset_for_new_session() {
            let _ = sessions::detach(&self.core, &id);
            return false;
        }
        // Resumed now, so no longer this app's to discard when the turn it
        // was left with settles.
        self.left_running.retain(|left| *left != id);
        self.session_id = Some(id.clone());
        self.replay(&id);
        true
    }

    /// /fork (at the end) and /rewind <n> (at the end of turn n): branch
    /// the current session's persisted history into a new session and
    /// switch to it. The parent stays as it was, reachable from /resume.
    fn fork_current(&mut self, turn: Option<&str>) {
        let Some(parent) = self.session_id.clone() else {
            self.note("no session yet; nothing to fork");
            return;
        };
        if self.running {
            self.note("a turn is running; fork once it finishes or Esc cancels it");
            return;
        }
        let at = match turn.map(str::parse) {
            None => sessions::ForkAt::End,
            Some(Ok(n)) => sessions::ForkAt::Turn(n),
            Some(Err(_)) => return self.note("/rewind takes a turn number; /rewind alone lists the turns"),
        };
        match sessions::fork(&self.core, &parent, at) {
            Ok(child) => {
                let (id, from) = (child.id, child.forked_from.map_or(0, |f| f.message_index));
                let short = sessions_ui::short_id(&id).to_string();
                if self.switch_to_session(id) {
                    self.note(&format!("forked from {} at message {from}; the original is in /resume", sessions_ui::short_id(&parent)));
                } else {
                    self.note(&format!("the branch {short} was made but not opened; it is in /resume"));
                }
            }
            Err(e) => self.error(&sessions::refusal_with_repair(&self.core, e)),
        }
    }

    async fn handle_submit(&mut self, text: String) -> std::io::Result<()> {
        // A turn, /status, and /permissions all read the mode.
        self.refresh_project_root();
        let text = if let Some(cmd) = text.strip_prefix('/') {
            let head = cmd.split_whitespace().next().unwrap_or("");
            let builtin = head == "exit" || completion::shadows_templates(head);
            // Built-ins win, TEMPLATE_WINS aside; anything else may be a prompt template, whose
            // expansion submits as a normal user message. The expansion itself
            // is the same helper --print and --stdio submit through, so the
            // three front ends cannot drift.
            let expanded = if builtin {
                None
            } else {
                open_max_core::templates::expand_slash_line(&self.core.data_dir, &self.project, &text)
            };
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

    /// Whether a /gate change is still being written while no turn runs, so
    /// a turn started now could miss the gate the person just set.
    fn gate_change_pending(&self) -> bool {
        !self.running && self.gate_change
    }

    fn submit_prompt(&mut self, text: String) {
        if self.gate_change_pending() {
            // It waits in the queue strip and goes out once the change is
            // on disk (on_listing), so its turn is judged by the new gate.
            self.queued.push(text);
            self.transcript.follow();
            self.dirty.mark_chat();
            self.dirty.mark_chrome();
            return;
        }
        if !self.running && self.steered == 0 && !self.queued.is_empty() {
            // Entries still wait from before (typed during a /gate change
            // whose listing has not reached the loop yet): this one goes
            // behind them, and the oldest goes out first.
            self.queued.push(text);
            return self.send_next_queued();
        }
        self.submit_now(text);
    }

    /// Start a turn with `text`, or steer the running one, with nothing
    /// waiting ahead of it.
    fn submit_now(&mut self, text: String) {
        if self.running {
            // A running turn takes the message at its next iteration
            // boundary, where SteerAccepted paints it; until then it waits
            // in the queue strip. A compaction takes no steer (the core
            // refuses it), and nothing is steered past an entry still
            // waiting for the turn to end, so order holds: those queue and
            // go out, in order, once it finishes. Esc cancels and hands the
            // queue back to the composer.
            let steered = self.steered == self.queued.len()
                && self.session_id.as_ref().is_some_and(|id| self.core.steer(id, text.clone()).is_ok());
            if steered {
                self.steered += 1;
            }
            self.queued.push(text);
            self.transcript.follow();
            self.dirty.mark_chat();
            self.dirty.mark_chrome();
            return;
        }

        self.refresh_connection();
        let session_id = match &self.session_id {
            Some(id) => id.clone(),
            None => {
                // A refused session (a damaged index) is the user's to see
                // and repair, not an I/O error: returned through the event
                // loop, it would close the app on the first prompt.
                let meta = match sessions::create(&self.core, self.project.display().to_string()) {
                    Ok(meta) => meta,
                    Err(e) => {
                        self.error(&sessions::refusal_with_repair(&self.core, e));
                        return;
                    }
                };
                self.session_id = Some(meta.id.clone());
                self.created_session = true;
                self.resumed_awaiting_hydration = false;
                meta.id
            }
        };

        // Painted optimistically; rolled back on `stop_reason: "blocked"` if
        // user_prompt_submit rejects before the text enters the core transcript.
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
                // The verdict /gate shows is the latest turn's alone.
                self.gate_verdict = None;
                self.set_presence(Presence::Working);
                self.pending_submit = Some(text);
                self.turn_started = Some(Instant::now());
                self.first_token = None;
                self.stream_chars = 0;
                self.clear_live_tail();
                self.dirty.mark_chat();
                self.dirty.mark_chrome();
            }
            Err(e) => {
                let _ = self.transcript.pop_last_user();
                // An open find popup indexes blocks; the rollback just
                // changed them, so its matches and previews must rebuild.
                self.refilter_scroll_search_live();
                self.error(&e);
            }
        }
    }

    /// The prompt templates completion and /help list. Discovery keeps the
    /// first fifty by name, and a template named diff past them still runs
    /// in place of /diff, so it is added whenever dispatch would find it.
    fn rescan_templates(&mut self) {
        let (data, project) = (&self.core.data_dir, &self.project);
        self.templates = open_max_core::templates::discover(data, project)
            .into_iter()
            .map(|t| (t.name, t.description))
            .collect();
        for name in completion::TEMPLATE_WINS {
            let listed = self.templates.iter().any(|(template, _)| template == name);
            if !listed && open_max_core::templates::expand_slash_line(data, project, &format!("/{name}")).is_some() {
                self.templates.push((name.to_string(), String::new()));
            }
        }
    }

    async fn slash(&mut self, cmd: &str) {
        let (head, raw_rest) = command_parts(cmd);
        let rest: Vec<&str> = raw_rest.split_whitespace().collect();
        match head {
            "help" => {
                let heading = |text| Line::from(Span::styled(text, theme::WARN_BOLD));
                let mut block = vec![heading("Key bindings")];
                block.extend(HELP_KEYS.iter().map(|(key, description)| help_line(key, description)));
                block.extend([Line::default(), heading("Commands")]);
                block.extend(
                    completion::COMMANDS
                        .iter()
                        .filter(|spec| !completion::taken_by_template(spec.name, &self.templates))
                        .map(|spec| help_line(&spec.usage(), spec.description)),
                );
                // The user's own templates are commands too; a help screen
                // that omits them hides exactly the capability this harness
                // exists to grow. Same shadowing rule as the popup: a
                // template that collides with a built-in name never
                // dispatches, so advertising it here would be a lie.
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
                self.dirty.mark_chrome();
            }
            "effort" => {
                use open_max_core::config::ReasoningEffort;
                if raw_rest.is_empty() {
                    let current = self.core.settings.lock().unwrap().reasoning_effort.map_or("default", ReasoningEffort::as_str);
                    let levels = self.effort_levels();
                    let items: Vec<_> = levels.iter().map(|level| completion::Item {
                        insert: format!("/effort {level}"),
                        label: format!("effort {level}"),
                        detail: if *level == "default" { "omit the request setting".into() }
                            else { "requested level; model validates support".into() },
                        submits: true,
                    }).collect();
                    self.completion = Some(completion::Popup {
                        kind: completion::Kind::Slash, selected: levels.iter().position(|level| *level == current).unwrap_or(0),
                        total_matches: items.len(), items, token_start: 0, token_len: 0,
                    });
                    self.dirty.mark_chrome();
                    return;
                }
                let effort = match ReasoningEffort::parse(raw_rest) {
                    Ok(effort) => effort,
                    Err(error) => { self.error(&error); return; }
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
                    self.setup_request = Some((action, rest.first().map(|target| target.to_string())));
                }
            }
            "model" if raw_rest.is_empty() => self.open_model_picker(),
            "model" => {
                let provider = self.core.settings.lock().unwrap().provider.clone();
                self.persist_model_selection(provider, raw_rest.to_string());
            }
            "export" => {
                let target = if raw_rest.trim().is_empty() {
                    let stem = self
                        .session_id
                        .as_deref()
                        .map(|id| &id[..id.len().min(8)])
                        .unwrap_or("session");
                    self.project.join(format!("openmax-{stem}.md"))
                } else {
                    let given = std::path::PathBuf::from(raw_rest.trim());
                    if given.is_absolute() {
                        given
                    } else {
                        self.project.join(given)
                    }
                };
                #[expect(clippy::disallowed_methods, reason = "writes where the user points, through links and keeping the file's mode; a failure is reported")]
                match std::fs::write(&target, self.transcript.export_text()) {
                    Ok(()) => self.note(&format!("exported transcript to {}", target.display())),
                    Err(e) => self.error(&format!("export to {} failed: {e}", target.display())),
                }
            }
            "copy" => match self.last_assistant_response.clone().or_else(|| self.transcript.last_assistant_text()) {
                Some(text) => self.note_copy(&text, "latest assistant response"),
                None => self.note("no assistant response to copy"),
            },
            "provider" => {
                match rest.first() {
                    None => self.open_model_picker(),
                    Some(name) => {
                        let name = name.to_string();
                        let providers = open_max_core::providers::load_providers(&self.core.data_dir);
                        let Some(p) = providers.get(&name) else {
                            self.note(&format!(
                                "unknown provider '{name}'; define it in ~/.openmax/providers.json"
                            ));
                            return;
                        };
                        {
                            let mut s = self.core.settings.lock().unwrap();
                            s.provider = Some(name.clone());
                            // Keep the model only if it is still in this catalog;
                            // otherwise switch to the first listed model.
                            if !p.models.is_empty() && !p.models.iter().any(|m| m.id == s.model) {
                                s.model = p.models[0].id.clone();
                            }
                            let _ = self.core.save_settings(&s);
                        }
                        self.refresh_connection();
                        let ep = open_max_core::providers::resolve(&self.core.settings.lock().unwrap(), &self.core.data_dir);
                        match ep {
                            Ok(ep) => self.note(&format!(
                                "provider {name} → {} ({})",
                                extensions::display_base_url(&ep.base_url),
                                ep.model
                            )),
                            Err(e) => self.error(&e.to_string()),
                        }
                    }
                }
            }
            "permissions" if raw_rest.is_empty() => {
                let current = self.approval_mode();
                let modes = [config::ApprovalMode::Auto, config::ApprovalMode::Ask, config::ApprovalMode::Readonly];
                let items: Vec<_> = modes.iter().map(|mode| completion::Item {
                    insert: format!("/permissions {}", mode.as_str()), label: mode.as_str().into(),
                    detail: match mode {
                        config::ApprovalMode::Auto => "new project default; tools run without asking",
                        config::ApprovalMode::Ask => "approve mutating calls",
                        config::ApprovalMode::Readonly => "refuse mutating calls",
                    }.into(), submits: true,
                }).collect();
                self.completion = Some(completion::Popup {
                    kind: completion::Kind::Slash, selected: modes.iter().position(|mode| *mode == current).unwrap_or(0),
                    total_matches: items.len(), items, token_start: 0, token_len: 0,
                });
                self.dirty.mark_chrome();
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
            "reload" => match &self.session_id {
                None => self.note("no session yet; a new session always freezes the current config"),
                Some(id) => {
                    let id = id.clone();
                    match agent::reload_session(&self.core, &id, &self.project).await {
                        Ok((tools, skills, _changes, runs)) => {
                            self.note(&format!(
                                "re-frozen: {}, {} (prompt cache will re-prefill once)",
                                plural(tools, "tool"),
                                plural(skills, "skill")
                            ));
                            self.note_tool_runs(runs);
                        }
                        Err(e) => self.error(&e),
                    }
                }
            },
            "compact" => match &self.session_id {
                None => self.note("no session yet; nothing to compact"),
                Some(id) => {
                    let id = id.clone();
                    // Spawned by the core: the summary upgrade is a real model
                    // request, and the event loop must keep painting under it.
                    // Marked running like a turn so prompts queue instead of
                    // being refused and Esc cancels; the receipt (Compacted,
                    // or Error) settles the state Done would for a turn.
                    match agent::compact_session(&self.core, &id, &self.project) {
                        Ok(()) => {
                            self.running = true;
                            self.compacting = true;
                            self.set_presence(Presence::Working);
                            self.dirty.mark_chrome();
                            self.note("compacting…");
                        }
                        Err(e) => self.error(&e),
                    }
                }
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
                // A hydrated session shows its frozen breakdown; before any
                // turn runs (or with no session), preview what the next new
                // session would freeze from today's config.
                let frozen = match &self.session_id {
                    Some(id) => self.core.sessions.lock().await.get(id).map(|data| data.prompt_breakdown.as_ref().clone()),
                    None => None,
                };
                let (breakdown, is_frozen) = match frozen {
                    Some(b) => (b, true),
                    None => (prompt::system_prompt_with_breakdown(&self.project, &self.preview_registry().await, prompt::agents_md_cap(&self.core.settings.lock().unwrap(), &self.core.data_dir)).1, false),
                };
                let session_cache = self
                    .session_id
                    .as_deref()
                    .map(|id| open_max_core::sessions::load_usage(&self.core, id))
                    .as_deref()
                    .and_then(open_max_core::sessions::cache_hit_totals);
                let provenance = self.context_provenance(is_frozen);
                self.transcript.push(context::context_block(
                    &breakdown,
                    provenance,
                    self.budget,
                    self.cache_pct,
                    session_cache,
                ));
            }
            "tools" | "skills" => {
                let (core, project) = (self.core.clone(), self.project.clone());
                let session_id = self.session_id.clone();
                let tools = head == "tools";
                self.spawn_listing(async move {
                    // Recorded use rides beside each of the user's own
                    // extensions; a record that cannot be read shows none.
                    let (data_dir, root) = (core.data_dir.clone(), project.clone());
                    let usage = tokio::task::spawn_blocking(move || open_max_core::ledger::load_usage(&data_dir, &root).ok())
                        .await
                        .ok()
                        .flatten();
                    let block = |registry: &registry::Registry, frozen| match tools {
                        true => extensions::tools_block(registry, frozen, usage.as_ref()),
                        false => extensions::skills_block(&registry.skills, &project, frozen, usage.as_ref()),
                    };
                    // Hold the sessions lock only long enough to format a
                    // frozen registry. Disk preview runs after the lock is
                    // released so a slow tools/skills tree cannot stall
                    // other session access.
                    let frozen = {
                        let sessions = core.sessions.lock().await;
                        session_id.as_ref().and_then(|id| sessions.get(id)).map(|data| block(&data.registry, true))
                    };
                    match frozen {
                        Some(lines) => lines,
                        None => block(&preview_registry(&core, &project).await, false),
                    }
                });
            }
            "memory" => {
                // The scan reads every memory file and the access log.
                let project = self.project.clone();
                self.spawn_listing(async move {
                    let scan = tokio::task::spawn_blocking(move || {
                        open_max_core::memory::scan(&project, open_max_core::memory::unix_now())
                    })
                    .await
                    .unwrap_or_default();
                    crate::ui::memory::memory_block(&scan)
                });
            }
            "status" => {
                let s = self.core.settings.lock().unwrap().clone();
                let ep = open_max_core::providers::resolve(&s, &self.core.data_dir);
                let ctx = self
                    .budget
                    .map(|(u, t)| format!("{}%", (u as f64 / t.max(1) as f64 * 100.0) as u32))
                    .unwrap_or_else(|| "0%".into());
                let cache = self
                    .cache_pct
                    .map(|percent| format!("{percent}% prompt tokens"))
                    .unwrap_or_else(|| "not reported".into());
                let ttft = match (self.turn_started, self.first_token) {
                    (Some(started), Some(first)) => {
                        format!("{} ms", first.saturating_duration_since(started).as_millis())
                    }
                    _ => "not available".into(),
                };
                let throughput = {
                    let rate = self.tok_per_sec();
                    if rate > 0.0 {
                        format!("{rate:.1} tokens/s")
                    } else {
                        "not available".into()
                    }
                };
                let (provider, model, endpoint, host, context_tokens) = match &ep {
                    Ok(ep) => {
                        let endpoint = extensions::display_base_url(&ep.base_url);
                        let host = extensions::endpoint_host(&ep.base_url)
                            .unwrap_or_else(|| endpoint.clone());
                        (
                            ep.provider.as_deref().unwrap_or("(flat base_url)").to_string(),
                            ep.model.clone(),
                            endpoint,
                            host,
                            ep.context_tokens,
                        )
                    }
                    Err(e) => (
                        // One row: the first line carries the whole verdict.
                        format!("error: {}", e.to_string().lines().next().unwrap_or_default()),
                        s.model.clone(),
                        extensions::display_base_url(&s.base_url),
                        extensions::endpoint_host(&s.base_url).unwrap_or_else(|| s.base_url.clone()),
                        s.context_tokens.unwrap_or(0),
                    ),
                };
                let mut block = vec![
                    kv("provider", &provider),
                    kv("model", &model),
                    kv("endpoint", &endpoint),
                    kv("host", &host),
                    kv("approvals", self.approval_mode().as_str()),
                    kv(
                        "context",
                        &if context_tokens == 0 {
                            format!("{ctx} tokens of an unset window (context_tokens)")
                        } else {
                            format!("{ctx} of {context_tokens} tokens")
                        },
                    ),
                    kv("cache", &cache),
                ];
                block.extend(self.session_token_lines());
                block.extend([
                    kv("ttft", &ttft),
                    kv("throughput", &throughput),
                    kv("session", self.session_id.as_deref().unwrap_or("none yet")),
                    kv("project", &self.project.display().to_string()),
                    kv("data", &self.core.data_dir.display().to_string()),
                    Line::from(Span::styled("  network".to_string(), theme::ACCENT_BOLD)),
                    kv("  dest", &endpoint),
                    kv(
                        "  privacy",
                        "no telemetry · sessions stay local · external tools may use the network",
                    ),
                    kv("  updates", &crate::update::status()),
                ]);
                self.transcript.push(block);
                // Reading every process off the loop; nothing shows when none is left.
                self.spawn_listing(async {
                    let left = tokio::task::spawn_blocking(crate::leftover::still_running).await.unwrap_or_default();
                    leftover_block(&left)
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
                    Style::default().fg(theme::DIM),
                )));
                self.transcript.push(block);
                self.dirty.mark_chat();
            }
            "diff" => {
                let block = match raw_rest.trim() {
                    "" => diff_ui::summary(self.transcript.file_changes(), self.compacted_before_replay),
                    "all" => diff_ui::combined(self.transcript.file_changes(), self.compacted_before_replay),
                    _ => return self.note("usage: /diff lists the changed files · /diff all opens the combined diff"),
                };
                self.transcript.push(block);
                self.transcript.show_latest_from_start();
                self.dirty.mark_chat();
            }
            "gate" => {
                let arg = raw_rest.trim();
                // A running turn's tools could rewrite the files between
                // their write and their approval, and the gate would judge
                // an end whose turn it did not see start. That holds for a
                // session left by /new or /resume while its turn winds down
                // too: a cancelled turn's end is still judged by the gate.
                let left_turn = self.left_running.iter().any(|id| self.core.is_running(id));
                if (self.running || left_turn) && !arg.is_empty() {
                    return self.note("finish or cancel the turn before /gate changes the gate; /gate alone shows it");
                }
                if !arg.is_empty() {
                    if self.gate_change {
                        return self.note("the last /gate change is still being written; run /gate again in a moment");
                    }
                    self.gate_change = true;
                    // A verdict on the gate this replaces says nothing of the new one.
                    self.gate_verdict = None;
                }
                let ctx = crate::gate::Context {
                    project: self.project.clone(),
                    data_dir: self.core.data_dir.clone(),
                    mode: self.approval_mode(),
                    session: self.session_id.clone(),
                    human: crate::require_human("approving a completion gate", &crate::gate::approve_command(&self.project)),
                    last: self.gate_verdict,
                };
                let arg = arg.to_string();
                let work = async move { tokio::task::spawn_blocking(move || crate::gate::run(&ctx, &arg)).await.unwrap_or_default() };
                if !self.gate_change {
                    // Showing the gate changes nothing, so it is a listing.
                    return self.spawn_listing(work);
                }
                let (tx, generation) = (self.gate_tx.clone(), self.transcript_gen);
                tokio::spawn(async move {
                    let _ = tx.send((generation, work.await));
                });
            }
            "quit" | "exit" => self.should_quit = true,
            other => match HABITS.iter().find(|(names, _)| names.contains(&other)) {
                Some((_, pointer)) => self.note(&format!("/{other} is not a command here; {pointer}")),
                None => self.note(&format!("unknown command: /{other} (see /help; prompt templates live in .agents/prompts/)")),
            },
        }
    }

    /// /rewind with no turn: each turn of this session it can return to,
    /// numbered as /rewind counts them, with the start of its prompt.
    fn list_turns(&mut self) {
        let Some(id) = self.session_id.as_deref() else {
            return self.note("no turn to rewind to yet");
        };
        let (messages, ends) = match sessions::rewind_history(&self.core, id) {
            Ok(history) => history,
            Err(error) => {
                let error = sessions::refusal_with_repair(&self.core, error);
                return self.error(&format!("could not read the session history: {error}"));
            }
        };
        let (mut start, mut block) = (0, Vec::new());
        for (n, end) in ends.into_iter().enumerate() {
            let prompt = messages[start..end]
                .iter()
                .filter(|m| m.role == "user" && !m.harness_note)
                .find_map(|m| m.content.as_deref())
                .unwrap_or_default();
            let preview: String = open_max_core::text::one_line(prompt).chars().take(72).collect();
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

    /// The registry the next new session would freeze from today's config,
    /// built on a blocking thread so a slow tree cannot stall the loop.
    async fn preview_registry(&self) -> registry::Registry {
        preview_registry(&self.core, &self.project).await
    }

    /// Build a listing on a task; the event loop pushes it when it is done.
    fn spawn_listing(&self, build: impl std::future::Future<Output = Vec<Line<'static>>> + Send + 'static) {
        let (tx, generation) = (self.listing_tx.clone(), self.transcript_gen);
        tokio::spawn(async move {
            let _ = tx.send((generation, build.await));
        });
    }

    /// A /gate change is on disk: report it, and send what was typed while
    /// it was written, in order.
    fn on_gate(&mut self, generation: u64, lines: Vec<Line<'static>>) {
        self.gate_change = false;
        if !self.running && self.pending_approval.is_none() && self.steered == 0 && !self.queued.is_empty() {
            self.send_next_queued();
        }
        self.on_listing(generation, lines);
    }

    fn on_listing(&mut self, generation: u64, lines: Vec<Line<'static>>) {
        if generation != self.transcript_gen || lines.is_empty() {
            return;
        }
        self.transcript.push(lines);
        self.refilter_scroll_search_live();
        self.dirty.mark_chat();
        self.dirty.mark_chrome();
    }

    async fn on_core_event(&mut self, env: AgentEventEnvelope) {
        if self.session_id.as_deref() == Some(env.session_id.as_str()) {
            self.on_agent_event(env.event);
        } else if let Some(i) = self.left_running.iter().position(|id| *id == env.session_id) {
            // Its last event goes out only after it leaves `running`, so
            // this is reached once the work has settled.
            if !self.core.is_running(&env.session_id) {
                let id = self.left_running.swap_remove(i);
                self.discard_if_empty(&id);
            }
        }
        // Send the next queued message once the turn has fully settled.
        if self.flush_queue {
            self.flush_queue = false;
            if !self.running && self.pending_approval.is_none() && !self.queued.is_empty() {
                self.send_next_queued();
            }
        }
    }

    /// Start a turn with the oldest queued entry.
    fn send_next_queued(&mut self) {
        let text = self.queued.remove(0);
        // A queued entry already went through handle_submit, which
        // expanded any template, so it is a prompt: a body that
        // starts with `/` is not dispatched again as a command.
        self.refresh_project_root();
        if self.gate_change_pending() {
            // Still waiting on a /gate change, which sends it when it lands.
            return self.queued.insert(0, text);
        }
        self.submit_now(text.clone());
        if !self.running {
            // The turn never started (server stopped, start error):
            // nothing will drain the rest, so hand it all back.
            self.queued.insert(0, text);
            self.return_queue_to_composer();
        }
    }

    /// Move queued messages into the composer (in front of any draft) so
    /// nothing typed during a turn is lost when the turn cannot continue.
    fn return_queue_to_composer(&mut self) {
        if self.queued.is_empty() {
            return;
        }
        let text = self.queued.join("\n");
        self.queued.clear();
        self.steered = 0;
        self.restore_to_composer(text);
        self.note("queued input returned to the composer");
    }

    /// Put `text` back in the composer, ahead of any draft typed meanwhile.
    fn restore_to_composer(&mut self, mut text: String) {
        if !self.composer.is_empty() {
            text.push('\n');
            text.push_str(&self.composer.text());
        }
        self.composer.load(&text);
        self.dirty.mark_chrome();
    }

    /// A steer the running turn settled leaves the queue strip.
    fn unqueue_steer(&mut self, text: &str) {
        if let Some(i) = self.queued[..self.steered].iter().position(|q| q == text) {
            self.queued.remove(i);
            self.steered -= 1;
        }
    }

    /// Drop the live stream, the reasoning shown with it and the tail
    /// stitched from both. With the caches empty, `rebuild_tail` would see no
    /// edge to rebuild on, so the tail goes too, or a finished body would
    /// still paint under the spinner. The buffers are freed, not kept for
    /// the next reply: kept, they held a long reply's text and two copies of
    /// its wrapped rows for the rest of the session, beside the block it
    /// became.
    fn clear_live_tail(&mut self) {
        self.stream_text = String::new();
        self.stream_wrapped = Vec::new();
        self.stream_stable_len = 0;
        self.stream_md.clear();
        self.clear_thinking();
        self.tail_content_len = 0;
        self.tail_stable_len = 0;
        self.tail_buf = Vec::new();
    }

    fn clear_thinking(&mut self) {
        self.thinking_chars = 0;
        self.thinking_tail.clear();
        self.thinking_source.clear();
        self.thinking_wrapped.clear();
    }

    /// A dim one-line record of a finished turn, kept only when the turn was
    /// long enough for the numbers to mean something.
    fn push_turn_stats(&mut self) {
        let Some(started) = self.turn_started else { return };
        let secs = started.elapsed().as_secs();
        if secs < 5 {
            return;
        }
        let mut meta = format!("◦ {secs}s");
        let toks = self.tok_per_sec();
        if toks > 0.0 {
            meta.push_str(&format!(" · {toks:.0} tok/s"));
        }
        if let Some(pct) = self.cache_pct {
            meta.push_str(&format!(" · cache {pct}%"));
        }
        self.transcript.push(vec![Line::from(Span::styled(
            meta,
            Style::default().fg(theme::DIM),
        ))]);
        self.dirty.mark_chat();
    }

    fn on_agent_event(&mut self, event: AgentEvent) {
        match event {
            AgentEvent::Token { text } => {
                self.reply_wait = Some(Instant::now());
                self.first_token.get_or_insert_with(Instant::now);
                self.stream_chars += text.len();
                self.stream_text.push_str(&text);
                self.dirty.mark_tail();
            }
            AgentEvent::Thinking { text } => {
                self.reply_wait = Some(Instant::now());
                self.first_token.get_or_insert_with(Instant::now);
                self.stream_chars += text.len();
                self.thinking_chars += text.chars().count();
                self.thinking_tail.push_str(&text);
                let overflow = self.thinking_tail.len().saturating_sub(600);
                if overflow > 0 {
                    let mut cut = overflow;
                    while !self.thinking_tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    self.thinking_tail.drain(..cut);
                }
                self.dirty.mark_tail();
            }
            AgentEvent::MessageDone { text } => {
                self.reply_wait = None;
                if !text.trim().is_empty() {
                    self.last_assistant_response = Some(text.clone());
                    let rendered = if self.stream_text == text {
                        self.stream_md.finish(&text)
                    } else {
                        markdown::render(&text)
                    };
                    self.transcript.push_assistant(rendered);
                    self.refilter_scroll_search_live();
                }
                self.clear_live_tail();
                self.dirty.mark_chat();
            }
            AgentEvent::Budget { used_tokens, context_tokens } => {
                // Sent as each of a turn's model requests goes out; the one
                // `/compact` sends is its receipt.
                self.reply_wait = (self.running && !self.compacting).then(Instant::now);
                self.budget = Some((used_tokens, context_tokens));
                self.dirty.mark_chrome();
            }
            AgentEvent::Usage { prompt_tokens, cached_tokens, .. } => {
                if let Some(id) = self.session_id.as_deref() {
                    match &mut self.usage_received {
                        Some((seen, received)) if seen == id => *received += 1,
                        slot => *slot = Some((id.to_string(), 1)),
                    }
                }
                self.cache_pct = match cached_tokens {
                    Some(c) if prompt_tokens > 0 => {
                        Some(((c as f64 / prompt_tokens as f64) * 100.0).round() as u8)
                    }
                    _ => None,
                };
                self.dirty.mark_chrome();
            }
            AgentEvent::ToolStart { call_id, name, args } => {
                // The turn reads the approval mode for this call.
                self.refresh_project_root();
                let summary = registry::summarize_call(&name, &args);
                self.tool_meta.insert(
                    call_id,
                    ToolMeta {
                        name: name.clone(),
                        summary: summary.clone(),
                        started: Instant::now(),
                    },
                );
                self.running_tool = Some((name, summary));
                self.tool_progress = None;
                self.reply_wait = None;
                self.dirty.mark_tail();
            }
            AgentEvent::ToolProgress { call_id, line, lines } => {
                if self.tool_meta.contains_key(&call_id) {
                    self.tool_progress = Some((call_id, line, lines));
                    self.dirty.mark_tail();
                }
            }
            AgentEvent::Diff { call_id, path, diff, added, removed } => {
                self.pending_diffs.insert(call_id, DiffText { path, diff, added, removed });
            }
            AgentEvent::ToolEnd { call_id, ok, output, .. } => {
                let meta = self
                    .tool_meta
                    .remove(&call_id)
                    .unwrap_or_else(|| ToolMeta {
                        name: "tool".into(),
                        summary: String::new(),
                        started: Instant::now(),
                    });
                let duration = meta.started.elapsed();
                let diff = self.pending_diffs.remove(&call_id);
                let compact = tool_card::tool_block_timed(
                    &meta.name,
                    &meta.summary,
                    ok,
                    &output,
                    diff.as_ref(),
                    Some(duration),
                );
                match diff.filter(|_| ok) {
                    Some(DiffText { path, diff, added, removed }) => {
                        self.last_tool_output = Some(diff.clone());
                        let upper_bound = counts_are_an_upper_bound(&output);
                        let change = FileChange { path, added, removed, diff_kept: true, upper_bound };
                        self.transcript.push_file_change(compact, diff, change);
                    }
                    None => {
                        self.transcript.push_tool(compact, output.clone(), ok);
                        self.last_tool_output = Some(output);
                    }
                }
                self.running_tool = None;
                self.tool_progress = None;
                self.refilter_scroll_search_live();
                self.dirty.mark_chat();
            }
            AgentEvent::ApprovalRequest {
                approval_id,
                name,
                summary,
                detail,
                reason,
                source_path,
                source_sha,
                env,
            } => {
                // Interactive approvals show provenance at the moment it
                // matters: capability content no human has approved - the
                // tool's .toml, or the project code it runs, which can be
                // rewritten after the .toml was blessed - named by the file
                // and the exact bytes being approved.
                let detail = if reason == "unapproved_source" {
                    let mut head = "unapproved tool content (its .toml or the code it runs)".to_string();
                    if !source_path.is_empty() {
                        head.push_str(&format!(" · {source_path} ({source_sha})"));
                    }
                    if detail.is_empty() {
                        head
                    } else {
                        format!("{head} · {detail}")
                    }
                } else {
                    detail
                };
                // Fail closed until a draw proves the grant fully fit: a key
                // pressed before the first render must not approve a grant no
                // frame has shown yet. A grant-free gate is shown in full at
                // once, so it stays approvable.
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
                    .is_some_and(|(id, _, _, _, _)| id == &approval_id)
                {
                    self.pending_approval = None;
                    // The turn resumes; the needs-you state is over.
                    self.set_presence(Presence::Working);
                    self.dirty.mark_chrome();
                    match outcome.as_str() {
                        "timed_out" => self.note("approval timed out · declined"),
                        "cancelled" => self.note("approval cancelled"),
                        _ => {}
                    }
                }
            }
            AgentEvent::Refrozen { tools, skills, changes, runs } => {
                // The receipt: which capability files changed, so the action
                // space never mutates silently (a poisoned skill arriving via
                // git pull is announced, not slipped in).
                let detail = if changes.is_empty() {
                    String::new()
                } else {
                    let head: Vec<&str> =
                        changes.iter().take(3).map(String::as_str).collect();
                    let more = changes.len().saturating_sub(3);
                    if more > 0 {
                        format!(" - {} (+{more} more)", head.join(", "))
                    } else {
                        format!(" - {}", head.join(", "))
                    }
                };
                self.note(&format!(
                    "toolbox changed: re-frozen with {}, {}{detail}",
                    plural(tools, "tool"),
                    plural(skills, "skill"),
                ));
                self.note_tool_runs(runs);
            }
            AgentEvent::HarnessNote { text, .. } => {
                // Render it: not every note has a TUI-visible equivalent (the
                // hook-write note produced no screen change, and Refrozen
                // shows only its generic toolbox summary, not the NOT-loaded
                // reason), so ignoring it dropped harness corrections a
                // stdio client would see. The bracket prefix is
                // stripped for a cleaner line; the text is already the model's.
                self.note(note_body(&text));
            }
            AgentEvent::Compacted { tokens_before, tokens_after, compacted_messages } => {
                if self.compacting {
                    self.compacting = false;
                    self.running = false;
                    self.set_presence(Presence::Idle);
                    self.dirty.mark_chrome();
                    if !self.queued.is_empty() {
                        self.flush_queue = true;
                    }
                }
                if compacted_messages == 0 {
                    // No target claim here: a zero receipt can also mean the
                    // prune stopped at the protected floor, not under target.
                    self.note(&format!("nothing to prune (~{tokens_before} tokens)"));
                } else {
                    self.note(&format!(
                        "compacted: ~{tokens_before} to ~{tokens_after} tokens, {} archived \
                         (prompt cache will re-prefill once)",
                        plural(compacted_messages, "message"),
                    ));
                }
            }
            AgentEvent::Retry { attempt, max_attempts, reason } => {
                // What streamed so far, a cut reply's text included, belongs
                // to the attempt that failed; the fresh attempt starts its
                // own. The reason can carry a backend body; the note is one line.
                self.clear_live_tail();
                // Counted from the retry: its backoff streams no text either,
                // and the next attempt can stall before its first token.
                self.reply_wait = Some(Instant::now());
                self.note(&format!("{}; retrying ({attempt} of {max_attempts})", open_max_core::text::one_line(&reason)));
                self.dirty.mark_tail();
            }
            AgentEvent::CompactionSkipped { reason } => {
                self.note(&format!("no notes for the context cut: {}", open_max_core::text::one_line(&reason)));
            }
            AgentEvent::SchemasOverBudget { schema_tokens, budget_tokens } => {
                // Says what it costs and what to do, not how compaction reacts:
                // that depends on whether any room is left at all.
                self.note(&format!(
                    "tool schemas cost ~{schema_tokens} tokens of the \
                     ~{budget_tokens} this context window can spend: little is left for the \
                     conversation, so history is compacted early and turns may not fit at all. \
                     Remove tools (/tools, openmax --spec usage) and /reload, or raise context_tokens"
                ));
            }
            AgentEvent::HookFailed { hook, event, detail } => {
                // Observe hooks are fail-open; the note keeps them honest.
                self.note(&format!("hook '{hook}' failed on {event}: {detail}"));
            }
            AgentEvent::TurnRefused { hook, reason, continuation, continuations_left } => {
                if hook == crate::gate::NAME {
                    self.gate_verdict = Some(GATE_REFUSED);
                }
                // The refusal is already a user message on disk, so a resumed
                // session replays it as one; pushing the same block live keeps
                // the view being watched and the view being replayed the same
                // transcript. The note carries what the block cannot: whose
                // verdict this was and how close the harness is to overriding.
                self.note(&format!(
                    "turn_end gate '{hook}' refused completion (refusal {} of this turn; this gate may refuse {} more); its reason continues the turn:",
                    continuation + 1,
                    continuations_left.saturating_sub(1),
                ));
                self.insert_user_block(&reason);
                // An open find popup indexes blocks; the injected one must
                // enter its matches now, exactly as a finished message does.
                self.refilter_scroll_search_live();
            }
            // A record for callers (the event log, `--json`, stdio), not a line on every turn's end.
            AgentEvent::TurnVerified { hooks } => {
                if hooks.iter().any(|hook| hook == crate::gate::NAME) {
                    self.gate_verdict = Some("it passed the latest end of a turn in this session, which was verified");
                }
            }
            AgentEvent::SteerAccepted { text } => {
                // The steer leaves the queue strip for its place in the
                // transcript, the one a resumed session replays it at.
                self.unqueue_steer(&text);
                self.insert_user_block(&text);
                self.refilter_scroll_search_live();
                self.dirty.mark_chat();
                self.dirty.mark_chrome();
            }
            AgentEvent::SteerBlocked { text, reason } => {
                // The gate refused it, so it is the user's to edit, not the
                // queue's to send after the turn: that would run the gate on
                // it again and start work the user was told is blocked. Back
                // to the composer, ahead of any draft, as a blocked prompt
                // comes back.
                self.unqueue_steer(&text);
                self.restore_to_composer(text);
                self.error(&format!("steer blocked: {reason}"));
            }
            AgentEvent::Done { stop_reason } => {
                self.running = false;
                self.steered = 0;
                self.set_presence(Presence::Idle);
                self.running_tool = None;
                self.tool_progress = None;
                self.reply_wait = None;
                self.pending_approval = None;
                // Spinner/status clear plus any transcript note/stats.
                self.dirty.mark_chat();
                self.dirty.mark_chrome();
                let submitted = self.pending_submit.take();
                match stop_reason.as_str() {
                    "stop" | "tool_calls" => self.push_turn_stats(),
                    "cancelled" => self.note("cancelled"),
                    "length" => self.note(&format!("stopped: {}", crate::headless::reply_limit_note(&self.core, "Send a follow-up to continue. \
                        A raised limit applies from the next turn in providers.json, and once openmax is restarted with --continue in settings.json"))),
                    "max_iterations" => {
                        let cap = self.core.settings.lock().unwrap().max_agent_iterations;
                        let how = "Send a follow-up to continue. A higher max_agent_iterations in settings.json \
                                   applies once openmax is restarted with --continue";
                        self.note(&format!("stopped: {}", crate::headless::iteration_cap_note(cap, how)));
                    }
                    "budget_exhausted" => self.note(
                        "stopped: reached the token budget for one turn (send a follow-up to continue)",
                    ),
                    "unverified" => {
                        if self.gate_verdict == Some(GATE_REFUSED) {
                            self.gate_verdict = Some("it refused the latest end of a turn in this session, which then ended unverified");
                        }
                        self.note(
                            "stopped: a blocking turn_end hook did not pass this answer, so the turn ended unverified (see openmax --check)",
                        )
                    }
                    "error" => {}
                    "blocked" => {
                        // Core never accepted the text: drop the optimistic
                        // user bubble and restore it to the composer, ahead
                        // of any draft typed while the block was in flight.
                        // An open find popup indexes blocks, so its matches
                        // and previews must rebuild with the block gone.
                        let _ = self.transcript.pop_last_user();
                        self.refilter_scroll_search_live();
                        if let Some(text) = submitted {
                            self.restore_to_composer(text);
                        }
                    }
                    other => self.note(&format!("stopped: {other}")),
                }
                if !self.queued.is_empty() {
                    // An interrupted or failed turn returns the queue to the
                    // composer instead of firing blind into a broken state.
                    if matches!(stop_reason.as_str(), "cancelled" | "error" | "blocked" | "truncated" | "empty") {
                        self.return_queue_to_composer();
                    } else {
                        self.flush_queue = true;
                    }
                }
            }
            AgentEvent::Error { message } => {
                if self.compacting {
                    // A failed compaction has no Done to settle it; mirror
                    // the failed-turn policy, queue back to the composer.
                    self.compacting = false;
                    self.running = false;
                    self.set_presence(Presence::Idle);
                    self.return_queue_to_composer();
                }
                self.pending_approval = None;
                self.dirty.mark_chrome();
                let provider_error = message.starts_with("backend returned ") || message.starts_with("backend reported an error");
                if provider_error && open_max_core::refused_for_length(&message) {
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

    /// Announce a presence change in the terminal title (edge-triggered),
    /// with a bell on the needs-you edge. Best-effort raw writes to
    /// `term_out`, same as the OSC 52 clipboard path; never part of a frame.
    fn set_presence(&mut self, presence: Presence) {
        if self.presence == presence {
            return;
        }
        let was = self.presence;
        self.presence = presence;
        self.emit_presence_title();
        if turn_end_rings(was, presence, self.term_focus) {
            self.emit_turn_done_notification();
        }
    }

    fn emit_presence_title(&mut self) {
        use std::io::Write;
        let title = presence_title(self.presence, &self.project);
        let mut seq = format!("\x1b]0;{title}\x07");
        if self.presence == Presence::NeedsApproval {
            seq.push('\x07');
        }
        let out = &mut self.term_out;
        let _ = out.write_all(seq.as_bytes()).and_then(|_| out.flush());
    }

    /// OSC 9 notification plus a bell for the turn-done edge. Terminals that
    /// surface OSC 9 (as a desktop notification) usually also report focus,
    /// so the pair only fires while the user is away; terminals that support
    /// neither consume the OSC unrendered and never reach here at all, since
    /// `term_focus` stays None without focus reports.
    fn emit_turn_done_notification(&mut self) {
        use std::io::Write;
        let seq = format!("\x1b]9;{} · turn complete\x07\x07", project_label(&self.project));
        let out = &mut self.term_out;
        let _ = out.write_all(seq.as_bytes()).and_then(|_| out.flush());
    }

    /// Animation cadence: fluid while the user has nothing but the spinner
    /// to watch, relaxed once content is flowing or the app is idle.
    fn tick_period(&self) -> Duration {
        if self.running && self.first_token.is_none() {
            WAIT_TICK
        } else {
            TICK
        }
    }

    async fn on_tick(&mut self) {
        self.tick_i += 1;
        if self.running {
            self.spinner_i = (self.spinner_i + 1) % SPINNER.len();
            // Spinner lives in the live tail; history stays reusable.
            self.dirty.mark_tail();
        }
    }

    fn insert_user_block(&mut self, text: &str) {
        let lines = text
            .lines()
            .map(|line| {
                Line::from(Span::styled(
                    line.to_string(),
                    Style::default().add_modifier(Modifier::BOLD),
                ))
            })
            .collect();
        self.transcript.push_user(lines);
        self.dirty.mark_chat();
    }

    /// What each tool a refreeze or `/reload` added or changed runs, a line
    /// per tool, flattened so a newline or escape in a manifest cannot paint
    /// a line of its own. In auto nothing stops such a tool before its first
    /// call, and nothing the model reads carries the command (a refreeze
    /// receipt names the changed file and any newly callable tool), so these
    /// lines are the TUI's alone and cost the model nothing.
    fn note_tool_runs(&mut self, runs: Vec<(String, String)>) {
        for (name, command) in runs {
            self.note(&open_max_core::text::one_line(&format!("tool {name} runs: {command}")));
        }
    }

    fn note(&mut self, text: &str) {
        let lines = text.split('\n').enumerate().map(|(i, line)| {
            let mark = if i == 0 { "• " } else { "  " };
            Line::from(vec![
                Span::styled(mark, Style::default().fg(theme::ACCENT)),
                Span::styled(line.to_string(), theme::DIM_ITALIC),
            ])
        }).collect();
        self.transcript.push(lines);
        self.dirty.mark_chat();
    }

    fn error(&mut self, text: &str) {
        let mut lines = Vec::new();
        for (i, l) in text.lines().enumerate() {
            let prefix = if i == 0 { "✗ " } else { "  " };
            lines.push(Line::from(Span::styled(
                format!("{prefix}{l}"),
                Style::default().fg(theme::ERR),
            )));
        }
        self.transcript.push(lines);
        self.dirty.mark_chat();
    }

    fn draw(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.approval_hits = [None; 3];
        if self.mode == Mode::ModelPicker {
            if let Some(picker) = &self.model_picker {
                model_picker::render(frame, area, picker);
            }
            return;
        }
        if self.mode == Mode::Sessions {
            if let Some(panel) = &self.sessions_panel {
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                sessions_ui::render(frame, area, panel, now);
            }
            return;
        }

        // The composer and approval card share the bottom band. Approvals
        // temporarily own it instead of stacking more chrome.
        // The composer soft-wraps inside its border, so how many rows it wants
        // depends on the width it will get: the area less the two border cells.
        let desired_input_h = if let Some((_, _, _, _, env)) = self.pending_approval.as_ref() {
            // Grow the card so a wrapped credential grant fits above the
            // choice line; clamped to the screen height by the layout.
            (approval_card_height(env, area.width.saturating_sub(2)) + 2).max(5)
        } else {
            self.composer
                .height(area.width.saturating_sub(2))
                .saturating_add(2)
                .max(3)
        };
        let desired_queue_h = if self.queued.is_empty() {
            0
        } else {
            (self.queued.len() as u16).min(3)
        };
        let hist_lines = self.history_search.as_ref().map(|(q, sel, items)| {
            history_search_lines(q, *sel, items, area.width)
        });
        let find_lines = if hist_lines.is_some() {
            None
        } else {
            self.scroll_search.as_ref().map(|(q, sel, matches)| {
                scroll_search_lines(
                    q,
                    *sel,
                    matches,
                    &self.transcript,
                    &mut self.find_previews,
                    area.width,
                )
            })
        };
        let popup_lines = if hist_lines.is_some() || find_lines.is_some() {
            None
        } else {
            self.completion.as_ref().map(|p| {
                let indexing = p.kind == completion::Kind::File && self.file_index.is_none();
                completion::render_lines(p, area.width, indexing)
            })
        };
        let desired_popup_h = hist_lines
            .as_ref()
            .or(find_lines.as_ref())
            .or(popup_lines.as_ref())
            .map(|l| l.len() as u16)
            .unwrap_or(0);
        let layout = conversation_layout(
            area,
            true,
            desired_input_h,
            desired_queue_h,
            desired_popup_h,
        );
        self.page_h = layout.chat.height.saturating_sub(1).max(1);

        // Top to bottom: project path, transcript, transient overlays,
        // status, and the bottom-fixed input surface.
        if layout.header.height > 0 {
            self.draw_header(frame, layout.header);
        }
        if layout.chat.height > 0 {
            self.draw_chat(frame, layout.chat);
        }

        if layout.queue.height > 0 {
            let mut qlines: Vec<Line> = self
                .queued
                .iter()
                .take(layout.queue.height as usize)
                .map(|q| {
                    Line::from(vec![
                        Span::styled("↳ ", Style::default().fg(theme::ACCENT)),
                        Span::styled(
                            clip(&q.replace('\n', " "), area.width.saturating_sub(4) as usize),
                            theme::DIM_ITALIC,
                        ),
                    ])
                })
                .collect();
            if self.queued.len() as u16 > layout.queue.height {
                qlines.pop();
                qlines.push(Line::from(Span::styled(
                    format!(
                        "↳ … {} more queued",
                        self.queued.len() as u16 - layout.queue.height + 1
                    ),
                    Style::default().fg(theme::DIM),
                )));
            }
            Paragraph::new(qlines).render(layout.queue, frame.buffer_mut());
        }

        if let Some(lines) = hist_lines.or(find_lines).or(popup_lines) {
            if layout.popup.height > 0 {
                Paragraph::new(lines).render(layout.popup, frame.buffer_mut());
            }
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
        // The card is on screen from this frame: the time a key needs it up
        // before it answers starts here.
        self.approval_keys.drawn(Instant::now());
        if area.height < 5 {
            let lines = compact_approval_lines(step, name, summary, detail, env, area.width, area.height);
            let height = (lines.len() as u16).min(area.height);
            let draw_area = Rect {
                y: area.bottom().saturating_sub(height),
                height,
                ..area
            };
            Paragraph::new(lines).render(draw_area, frame.buffer_mut());
            if height > 0 {
                self.approval_hits = approval_keys::hit_regions(step, Rect {
                    x: draw_area.x,
                    y: draw_area.bottom() - 1,
                    width: draw_area.width,
                    height: 1,
                });
            }
            // A compact card cannot lay out a wrapped grant; if any env is
            // granted, treat it as not fully shown so `y`/`a` is refused
            // until the terminal is large enough to render the full card.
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
        // A card clamped shorter than its content drops the hint above the
        // choices first, so the choices stay on screen.
        if lines.len() > inner.height as usize {
            lines.remove(lines.len() - 2);
        }
        // The choice line is always last; with a wrapped env grant the card
        // is taller than three lines, so the mouse targets follow the choice
        // line down instead of sitting at a fixed row. If the card was clamped
        // shorter than its content (a tiny terminal), the choice line is
        // clipped off - then there are no click targets, which is the safe
        // outcome: you cannot Allow what the card could not fully show.
        let row_count = lines.len() as u16;
        Paragraph::new(lines).render(inner, frame.buffer_mut());

        let fully_shown = row_count <= inner.height;
        if row_count >= 3 && fully_shown {
            self.approval_hits = approval_keys::hit_regions(step, Rect {
                x: inner.x,
                y: inner.y + row_count - 1,
                width: inner.width,
                height: 1,
            });
        } else {
            self.approval_hits = [None; 3];
        }
        // The grant is fully readable only when the whole card fit; a clamped
        // card hides part of it, so affirmative approval is refused below.
        self.approval_grant_fully_shown = env_empty || fully_shown;
    }

    fn draw_header(&mut self, frame: &mut Frame, area: Rect) {
        if self.dirty.chrome || self.header_width != area.width {
            self.header_width = area.width;
            self.header_line = header_path_line(&self.project, area.width as usize);
        }
        (&self.header_line).render(area, frame.buffer_mut());
    }

    /// Finished transcript plus the live tail, bottom anchored, honoring the
    /// scroll offset (0 follows the latest output).
    ///
    /// Only the blocks the viewport shows are wrapped, and every row is
    /// painted straight from its block's cache or the tail: a frame clones
    /// no lines except the selected block's, which take the selection
    /// surface.
    fn draw_chat(&mut self, frame: &mut Frame, area: Rect) {
        let layout_started = Instant::now();
        let mut content_w = area.width;
        if content_w == 0 || area.height == 0 {
            self.chat_draw_area = Rect::default();
            self.chat_line_map.clear();
            self.perf_layout_ms = layout_started.elapsed().as_secs_f64() * 1000.0;
            self.perf_selection_ms = 0.0;
            return;
        }

        // Start from the previous frame's scrollbar decision. Re-deciding
        // from the full width on every paint re-wrapped the entire
        // transcript twice per frame once history overflowed (the width
        // oscillated between W and W-1), so frame cost grew with session
        // length exactly when a long reply was streaming.
        if self.scrollbar_reserved && area.width > 1 {
            content_w = area.width - 1;
        }
        // A width change re-measures every block, and the bottom-anchored
        // offset would resolve to different content afterward. Anchor the
        // history line at the viewport bottom by content and restore it
        // after the re-wrap; positions inside the live tail keep the
        // numeric offset, which the tail compensation self-corrects.
        let resize_anchor = {
            let from_bottom = self.transcript.offset().saturating_sub(self.last_tail_len);
            if content_w != self.last_content_w && from_bottom > 0 {
                self.transcript.anchor_at(from_bottom)
            } else {
                None
            }
        };
        self.transcript.set_width(content_w);
        let mut tail_len = self.rebuild_tail(content_w);

        let visible = area.height as usize;
        // Whether history overflows is exact even though most blocks are
        // only estimated: an estimate never exceeds the wrap, and history
        // short enough to fit is wrapped whole to count it.
        let total = self
            .transcript
            .len_exact_up_to(visible.saturating_sub(tail_len))
            + tail_len;
        if total > visible && content_w == area.width && area.width > 1 {
            // Overflow began: rewrap once with a dedicated one-cell track.
            self.scrollbar_reserved = true;
            content_w = area.width - 1;
            self.transcript.set_width(content_w);
            tail_len = self.rebuild_tail(content_w);
        } else if total <= visible && content_w < area.width {
            // Fits again at the narrowed width, so it also fits at the full
            // width (a wider wrap never yields more lines): reclaim the
            // scrollbar column for content.
            self.scrollbar_reserved = false;
            content_w = area.width;
            self.transcript.set_width(content_w);
            tail_len = self.rebuild_tail(content_w);
        }
        // Keep a scrolled-up reader stationary as the live tail changes.
        // History pushes already bump the offset; the tail below history
        // must be compensated the same way, or streaming drags the view
        // forward and a collapsing tail flings it to the top. Skipped on a
        // width change, where the whole line mapping is rebuilt anyway.
        if content_w == self.last_content_w {
            self.transcript
                .compensate_tail_delta(tail_len as isize - self.last_tail_len as isize);
        } else if let Some(anchor) = resize_anchor {
            let from_bottom = self.transcript.resolve_anchor(anchor);
            self.transcript.set_offset(from_bottom + tail_len);
        }
        self.last_content_w = content_w;
        self.last_tail_len = tail_len;
        // Wrap what the view shows, now that the offset says where it is.
        self.transcript.settle_view(visible, tail_len);
        let hist_len = self.transcript.len();
        let total = hist_len + tail_len;
        if total == 0 && self.pending_approval.is_none() {
            self.chat_line_map.clear();
            self.chat_draw_area = Rect::default();
            self.perf_layout_ms = layout_started.elapsed().as_secs_f64() * 1000.0;
            self.perf_selection_ms = 0.0;
            if self.composer.is_empty() {
                let hint = if self.connection_started { self.empty_connection_hint() } else { "READY".into() };
                render_ready(&hint, Rect { width: content_w, ..area }, frame.buffer_mut());
            }
            return;
        }
        self.transcript.clamp_offset(total.saturating_sub(visible));
        let offset = self.transcript.offset();

        let end = total - offset;
        let start = end.saturating_sub(visible);

        // Rows top to bottom: the sticky user header while scrolled away
        // from it, the history in view, then the live tail below it.
        let sticky_rows = usize::from(offset > 0 && self.transcript.has_sticky_user(start));
        let view_end = start
            .saturating_add(visible - sticky_rows)
            .min(end.min(hist_len));
        let history_rows = view_end.saturating_sub(start);
        let tail_rows = (start.max(hist_len)..end)
            .take(visible - sticky_rows - history_rows)
            .count();
        let rows = sticky_rows + history_rows + tail_rows;

        let pad = area.height.saturating_sub(rows as u16);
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
                let gutter = Span::styled("❯ ", Style::default().fg(theme::DIM));
                paint_line(frame.buffer_mut(), row_at(0), Some(&gutter), line);
            }
        }
        let selected_bi = if self.focus == Focus::Scrollback {
            self.transcript.selected()
        } else {
            None
        };
        self.chat_line_map.clear();
        self.chat_line_map.extend(std::iter::repeat_n(None, sticky_rows));
        self.transcript.paint_rows(
            frame.buffer_mut(),
            Rect {
                height: history_rows as u16,
                ..row_at(sticky_rows)
            },
            start,
            view_end,
            selected_bi,
            &mut self.chat_line_map,
        );
        self.chat_line_map.resize(sticky_rows + history_rows, None);
        self.chat_line_map.extend(std::iter::repeat_n(None, tail_rows));
        let tail_from = start.max(hist_len) - hist_len;
        for (row, line) in self.tail_buf[tail_from..tail_from + tail_rows].iter().enumerate() {
            paint_line(
                frame.buffer_mut(),
                row_at(sticky_rows + history_rows + row),
                None,
                line,
            );
        }
        self.perf_layout_ms = layout_started.elapsed().as_secs_f64() * 1000.0;

        let selection_started = Instant::now();
        paint_text_selection(
            frame.buffer_mut(),
            &mut self.transcript,
            &self.chat_line_map,
            draw_area,
        );
        self.perf_selection_ms = selection_started.elapsed().as_secs_f64() * 1000.0;

        // One positional marker communicates scroll state without recreating
        // a tall barcode rail when history barely exceeds the viewport.
        if total > visible && area.width > 0 {
            let track_h = area.height as usize;
            let max_off = total - visible;
            let from_top = max_off.saturating_sub(offset);
            let marker_y =
                (from_top * track_h.saturating_sub(1)).checked_div(max_off).unwrap_or(0);
            if let Some(cell) = frame.buffer_mut().cell_mut((
                area.x + area.width.saturating_sub(1),
                area.y + marker_y as u16,
            )) {
                cell.set_symbol("▐");
                cell.set_style(Style::default().fg(theme::DIM));
            }
        }
    }

    /// Rebuild the live tail into `tail_buf`, reusing cached stream/thinking
    /// wraps when only the spinner meta line changes between ticks.
    fn rebuild_tail(&mut self, width: u16) -> usize {
        let width_changed = width != self.tail_width;
        let prose_width = width.saturating_sub(2).max(8);
        let previous_stream_stable = self.stream_stable_len;
        let previous_thinking_len = self.thinking_wrapped.len();
        if width_changed {
            self.tail_width = width;
            self.thinking_source.clear();
        }
        // Incremental markdown: completed lines are rendered exactly once
        // and a resize only re-wraps, so a long streamed code block stays O(n)
        // over the reply instead of re-rendering the whole buffer on every
        // newline. `stream_changed` gates the tail_buf rebuild below.
        let mut stream_changed = false;
        let mut stream_reset = false;
        if self.stream_text.is_empty() {
            if self.stream_md.text_len() != 0 || !self.stream_wrapped.is_empty() {
                self.stream_md.clear();
                self.stream_wrapped.clear();
                self.stream_stable_len = 0;
                stream_changed = true;
                stream_reset = true;
            }
        } else if width_changed || self.stream_md.text_len() != self.stream_text.len() {
            stream_reset = width_changed || self.stream_text.len() < self.stream_md.text_len();
            self.stream_md.update(&self.stream_text, prose_width);
            let stable = if stream_reset {
                0
            } else {
                self.stream_stable_len
            };
            self.stream_stable_len = self
                .stream_md
                .sync_into(&mut self.stream_wrapped, stable);
            stream_changed = true;
        }

        let mut thinking_changed = false;
        if self.show_thinking && !self.thinking_tail.is_empty() {
            if self.thinking_tail != self.thinking_source {
                thinking_changed = true;
                self.thinking_source = self.thinking_tail.clone();
                let dim = theme::DIM_ITALIC;
                let raw: Vec<Line<'static>> = self
                    .thinking_tail
                    .lines()
                    .map(|l| Line::from(Span::styled(l.to_string(), dim)))
                    .collect();
                self.thinking_wrapped = wrap_lines(&raw, prose_width);
            }
        } else if !self.thinking_wrapped.is_empty() || !self.thinking_source.is_empty() {
            thinking_changed = true;
            self.thinking_wrapped.clear();
            self.thinking_source.clear();
        }

        let content_changed = stream_changed || thinking_changed;

        if content_changed {
            // The completed stream prefix is append-only at a fixed width.
            // Preserve it in both buffers and replace only the partial suffix,
            // rather than cloning the whole response for every token.
            let can_sync_stream_suffix = stream_changed
                && !thinking_changed
                && !stream_reset
                && self.tail_stable_len == previous_thinking_len + previous_stream_stable
                && self.tail_buf.len() >= self.tail_stable_len;
            if can_sync_stream_suffix {
                self.tail_buf.truncate(self.tail_stable_len);
                self.tail_buf.extend(
                    self.stream_wrapped[previous_stream_stable..]
                        .iter()
                        .cloned(),
                );
            } else {
                self.tail_buf.clear();
                self.tail_buf.extend(self.thinking_wrapped.iter().cloned().map(|mut line| {
                    line.spans.insert(
                        0,
                        Span::styled("◌ ", Style::default().fg(theme::DIM)),
                    );
                    line
                }));
                self.tail_buf.extend(self.stream_wrapped.iter().cloned());
            }
            self.tail_stable_len = self.thinking_wrapped.len() + self.stream_stable_len;
            self.tail_content_len = self.tail_buf.len();
        } else {
            self.tail_buf.truncate(self.tail_content_len);
        }

        if let Some((name, summary)) = &self.running_tool {
            self.tail_buf.push(tool_card::running_line(name, summary));
            if let Some((_, line, lines)) = &self.tool_progress {
                self.tail_buf.push(tool_card::progress_line(line, *lines, width as usize));
            }
        }
        if self.running {
            let elapsed = self.turn_started.map(|t| t.elapsed()).unwrap_or_default();
            let toks = self.tok_per_sec();
            let mut meta = format!(" {}", elapsed_label(elapsed));
            let silent = self.reply_wait.map(|since| since.elapsed()).filter(|quiet| *quiet >= REPLY_QUIET_AFTER);
            if let Some(quiet) = silent {
                // Rates and hints describe a reply that is flowing; this one is not.
                meta.push_str(&format!(" · no reply text for {}s", quiet.as_secs()));
            } else if toks > 0.0 {
                meta.push_str(&format!(" · {toks:.0} tok/s"));
            }
            if silent.is_none() && self.thinking_chars > 0 && self.stream_text.is_empty() {
                meta.push_str(if self.show_thinking {
                    " · thinking (ctrl+t to hide)"
                } else {
                    " · thinking (ctrl+t to peek)"
                });
            }
            meta.push_str(" · esc to cancel");
            self.tail_buf.push(Line::from(vec![
                Span::styled(SPINNER[self.spinner_i].to_string(), Style::default().fg(theme::ACCENT)),
                Span::styled(meta, Style::default().fg(theme::DIM)),
            ]));
        }
        // Queued messages render in dedicated chrome above the composer.
        self.tail_buf.len()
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
        // Read the mode before taking the settings lock: the accessor takes
        // it too, and this mutex is not reentrant.
        let mode = self.approval_mode();
        if self.dirty.chrome || self.status_width != area.width || self.status_mode != Some(mode) {
            self.status_width = area.width;
            self.status_mode = Some(mode);
            let approvals = mode.as_str().to_string();
            let (model, effort) = {
                let settings = self.core.settings.lock().unwrap();
                (settings.model.clone(), settings.reasoning_effort)
            };
            let width = area.width as usize;
            let hint = self.status_hint();
            let left = if hint.is_empty() {
                String::new()
            } else {
                format!(" {hint}")
            };
            let short_model = extensions::short_model(&model);
            let billed_model = self.chatgpt_account.as_ref().map(|account| format!("Using ChatGPT plan ({account}) · {short_model}"));
            let short_model = billed_model.as_deref().unwrap_or(short_model);
            let with_effort = effort.map(|level| format!("{short_model} · {}", level.as_str()));
            let short_model = with_effort.as_deref().unwrap_or(short_model);
            // The widest tier labels its numbers: two unlabeled percents
            // (context fill, cache hits) would be indistinguishable. The
            // narrower tiers keep their historical shapes.
            let right = if width >= 100 {
                wide_status_right(
                    short_model,
                    self.budget,
                    self.cache_pct,
                    &approvals,
                    width,
                )
            } else if width >= 78 {
                match self.budget {
                    Some((used, total)) => format!(
                        "{short_model}  {}%  {approvals} ",
                        (used as f64 / total.max(1) as f64 * 100.0) as u32
                    ),
                    None => format!("{short_model}  {approvals} "),
                }
            } else if width >= 54 {
                format!("{short_model}  {approvals} ")
            } else if width < 4 {
                String::new()
            } else {
                let model_width = width
                    .saturating_sub(1)
                    .min(width.saturating_div(2).max(8));
                format!("{} ", clip(short_model, model_width))
            };
            let right_len = crate::ui::text::width(&right).min(width);
            let left_max = width.saturating_sub(right_len + 1);
            let left = clip(&left, left_max);
            let padding = width.saturating_sub(crate::ui::text::width(&left) + right_len);
            self.status_line = Line::from(vec![
                Span::styled(left, Style::default().fg(theme::DIM)),
                Span::raw(" ".repeat(padding)),
                Span::styled(right, Style::default().fg(theme::DIM)),
            ]);
        }
        (&self.status_line).render(area, frame.buffer_mut());
    }

    fn status_hint(&self) -> std::borrow::Cow<'static, str> {
        let hint: &'static str = if self.composer.has_selection() {
            "ctrl+c copy selection · esc clear"
        } else if self.transcript.has_text_selection() && self.focus == Focus::Scrollback {
            "y copy selection · esc clear"
        } else if self.transcript.has_text_selection() {
            "ctrl+c copy selection · esc clear"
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
            // Scrolled-up wins over running: while reading, Esc follows
            // (it does not cancel), and the hint must say so. Content that
            // arrived below meanwhile is counted so the reader knows what
            // the re-arm returns them to.
            let unread = self.transcript.unread();
            if unread > 0 {
                return format!("↓ {unread} new · esc follow · pgup/pgdn scroll").into();
            }
            "pgup/pgdn scroll · esc follow"
        } else if self.running && !self.compacting && self.steered == self.queued.len() {
            // `handle_submit` steers only when no entry waits ahead.
            "enter steer · esc cancel"
        } else if self.running {
            "enter queue · esc cancel"
        } else if self.quit_armed {
            "ctrl+c again to quit"
        } else {
            "/help keys and commands · shift+tab effort"
        };
        hint.into()
    }
}

/// Backspace and typed characters edit a search overlay's query. Returns
/// whether `key` was one of them.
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
    let head_end = command
        .find(char::is_whitespace)
        .unwrap_or(command.len());
    let head = &command[..head_end];
    let rest = command[head_end..].trim();
    (head, rest)
}

/// Restrained orientation for an empty chat session: one dim word, or the
/// line that says no model is connected and how to connect one. Transient
/// chrome, never transcript content, so it never reaches saved sessions or
/// the model; hidden when the area cannot hold a word of it.
fn render_ready(text: &str, area: Rect, buf: &mut ratatui::buffer::Buffer) {
    if area.width < 5 || area.height == 0 {
        return;
    }
    Paragraph::new(Line::from(Span::styled(text.to_string(), Style::default().fg(theme::DIM))))
        .wrap(ratatui::widgets::Wrap { trim: true })
        .render(area, buf);
}

/// The settings a model selection produces; pure, so the caller decides how
/// and whether to persist them.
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
    text.strip_prefix('[').and_then(|body| body.strip_suffix(']')).unwrap_or(text)
}

/// What /gate says after the gate it installs refused an end of a turn.
const GATE_REFUSED: &str = "it refused the latest end of a turn in this session";

/// Commands habit from other terminal agents suggests, each with where the
/// same thing lives here, so typing one gets a pointer, not "unknown command".
const HABITS: &[(&[&str], &str)] = &[
    (&["undo"], "/diff lists the files the edit and write tools changed; /rewind <turn> rewinds the conversation, not files, to the end of a turn"),
    (&["sessions", "history"], "/resume lists this project's sessions"),
    (&["config", "settings"], "settings live in ~/.openmax/settings.json, and openmax --spec settings describes each one"),
    (&["hooks"], "hooks are files in .openmax/hooks/ (openmax --check lists them); /gate <check> installs a completion gate there"),
];

/// Single source of truth for `/help` and onboarding copy.
const HELP_KEYS: &[(&str, &str)] = &[
    ("enter", "send · shift+enter or alt+enter for a newline"),
    ("enter while working", "steer the turn: the message joins it before its next request"),
    ("tab", "focus conversation ↔ composer"),
    ("shift+tab", "raise reasoning effort for this session · /effort saves"),
    ("↑↓ / j k in history", "select a block · enter fold · y copy"),
    ("[ ] in history", "jump to previous or next user turn (shift+↑↓ too)"),
    ("g / G in history", "top of scrollback · follow latest"),
    ("/ at the start", "command menu · tab or enter completes"),
    ("@", "mention a project file (fuzzy search)"),
    ("ctrl+r", "search this project's prompt history"),
    ("ctrl+f", "find in conversation"),
    ("n / N after find", "next or previous match in scrollback"),
    ("esc", "follow latest · cancel turn · return to composer"),
    ("wheel · pgup/pgdn", "scroll the conversation · over the prompt, the draft"),
    ("click in the prompt", "put the cursor there in a wrapped draft"),
    ("mouse drag", "select text · ctrl+c copies (y too in the conversation)"),
    ("double / triple click", "select the word · the whole line"),
    ("paste", "always lands in the prompt, even under an approval or a picker"),
    ("approval card", "y allow once · a, then y, auto for project · n or esc deny"),
    ("typing under a card", "goes to the prompt; a key answers after a 300 ms pause"),
    ("ctrl+o / o", "expand a [pasted #N] under the cursor, else the last tool block"),
    ("in /resume", "type to filter · ctrl+d or del, then enter, deletes"),
    ("ctrl+t", "show or hide model thinking"),
    ("ctrl+c", "clear prompt; press again to quit (during a turn, cancel)"),
    ("/<template> [args]", "run a prompt template from .agents/prompts/<name>.md"),
];

/// What this session needs from the world, stated in the terminal title so
/// tmux window lists, tab bars, and pane supervisors can read it without an
/// orchestrator attached. The bell rings on the idle-hands edge (an approval
/// arriving), which tmux monitor-bell and terminal urgency hints surface,
/// and on the working-to-idle edge while the terminal is known unfocused
/// (the turn-done ring, paired with an OSC 9 notification).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    Idle,
    Working,
    NeedsApproval,
}

/// The widest status tier: the labeled metrics and the approval mode are the
/// point of the tier, so the tail is built first and the model id gives way,
/// clipped to the width the tail leaves over. Rendering the full id let a
/// long model name push ctx, cache, and the approval mode off the row.
fn wide_status_right(
    short_model: &str,
    budget: Option<(usize, usize)>,
    cache_pct: Option<u8>,
    approvals: &str,
    width: usize,
) -> String {
    let mut tail = String::new();
    if let Some((used, total)) = budget {
        let pct = (used as f64 / total.max(1) as f64 * 100.0) as u32;
        tail.push_str(&format!("  ctx {pct}%"));
    }
    if let Some(cache) = cache_pct {
        tail.push_str(&format!("  cache {cache}%"));
    }
    tail.push_str(&format!("  {approvals} "));
    let model_max = width.saturating_sub(crate::ui::text::width(&tail));
    format!("{}{tail}", clip(short_model, model_max))
}

fn project_label(project: &std::path::Path) -> String {
    project
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "openmax".into())
}

fn presence_title(presence: Presence, project: &std::path::Path) -> String {
    let base = project_label(project);
    match presence {
        Presence::Idle => format!("{base} · openmax"),
        Presence::Working => format!("{base} · openmax · working"),
        Presence::NeedsApproval => format!("{base} · openmax · needs approval"),
    }
}

/// Whether a presence edge rings the turn-done notification: only the
/// working-to-idle edge, and only when the terminal has reported itself
/// unfocused. The needs-approval edge keeps its own unconditional bell, and
/// an idle edge out of the approval card is the user cancelling, so they are
/// present by definition. Unknown focus stays silent: with no focus reports
/// the ring would fire at a watching user on every turn.
fn turn_end_rings(was: Presence, now: Presence, term_focus: Option<bool>) -> bool {
    was == Presence::Working && now == Presence::Idle && term_focus == Some(false)
}

/// Elapsed-time label for the live tail: tenths below ten seconds so the
/// silent wait visibly advances between whole seconds, whole seconds after.
/// The boundary sits at exactly 10.0 so the display is monotonic: 9.9s,
/// then 10.0s (the tenths branch rounds up), then 10s, never backward.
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
        Span::styled(
            format!("  {key:<32} "),
            Style::default().fg(theme::ACCENT),
        ),
        Span::styled(description.to_string(), Style::default().fg(theme::DIM)),
    ])
}

fn history_search_lines(
    query: &str,
    selected: usize,
    items: &[String],
    width: u16,
) -> Vec<Line<'static>> {
    let mut lines = search_lines("history…", query, None, selected, items.len(), width, |i, max| {
        clip(&items[i].replace('\n', " "), max)
    });
    // The window shows six; without this the other N look like they do not
    // exist, unlike the sibling completion popup which always says so.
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
    previews: &mut std::collections::HashMap<usize, String>,
    width: u16,
) -> Vec<Line<'static>> {
    let count = if matches.is_empty() {
        "0/0".to_string()
    } else {
        format!("{}/{}", selected + 1, matches.len())
    };
    search_lines("find in conversation…", query, Some(count), selected, matches.len(), width, |i, max| {
        // Built once per (query, block): this renders on every frame while
        // the popup is open, including every streaming frame, and a preview
        // walks the block's text. The caller clears the cache when matches
        // rebuild.
        let bi = matches[i];
        let preview = previews.entry(bi).or_insert_with(|| {
            transcript
                .block_preview(bi, query)
                .unwrap_or_else(|| format!("block {bi}"))
                .replace('\n', " ")
        });
        clip(preview, max)
    })
}

/// Rows a search overlay shows at once.
const SEARCH_ROWS: usize = 6;

/// A search overlay: the query, or `placeholder` while it is empty, and any
/// `count` after it, then a window of up to `SEARCH_ROWS` of the `total` rows
/// around the selected one, each the text `row` gives for its index clipped
/// to the width it is passed.
fn search_lines(
    placeholder: &str,
    query: &str,
    count: Option<String>,
    selected: usize,
    total: usize,
    width: u16,
    mut row: impl FnMut(usize, usize) -> String,
) -> Vec<Line<'static>> {
    let dim_italic = theme::DIM_ITALIC;
    let mut header = vec![
        Span::styled("⌕ ", Style::default().fg(theme::ACCENT)),
        if query.is_empty() {
            Span::styled(placeholder.to_string(), dim_italic)
        } else {
            Span::styled(query.to_string(), Style::default())
        },
    ];
    if let Some(count) = count {
        header.push(Span::raw("  "));
        header.push(Span::styled(count, Style::default().fg(theme::DIM)));
    }
    let mut lines = vec![Line::from(header)];
    if total == 0 {
        lines.push(Line::from(Span::styled("  no matches", dim_italic)));
        return lines;
    }
    let visible = total.min(SEARCH_ROWS);
    let first = selected.saturating_sub(visible - 1).min(total - visible);
    for i in first..first + visible {
        let (marker, style) = if i == selected {
            let accent = Style::default().fg(theme::ACCENT);
            (Span::styled("▸ ", accent), accent.add_modifier(Modifier::BOLD))
        } else {
            (Span::raw("  "), Style::default().fg(theme::DIM))
        };
        lines.push(Line::from(vec![marker, Span::styled(row(i, (width as usize).saturating_sub(4)), style)]));
    }
    lines
}

/// The composer in the input band `area`, boxed, its border bright while it
/// has focus, and the terminal cursor at the draft's caret when `cursor`.
/// Returns where the draft painted, for the mouse.
fn draw_composer(
    frame: &mut Frame,
    area: Rect,
    composer: &mut Composer,
    focused: bool,
    cursor: bool,
) -> Rect {
    if area.height >= 3 {
        let border_color = if focused { theme::ACCENT } else { theme::BORDER };
        let block = Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(border_color));
        let inner = block.inner(area);
        block.render(area, frame.buffer_mut());
        let (composer_lines, cx, cy) = composer.render(inner.width, inner.height);
        Paragraph::new(composer_lines).render(inner, frame.buffer_mut());
        if cursor {
            frame.set_cursor_position(Position::new(inner.x + cx, inner.y + cy));
        }
        return inner;
    }
    if area.height == 0 {
        return Rect::default();
    }
    // Below three rows a box has no interior. Keep the prompt usable by
    // dropping only the border and bottom-aligning its visible rows.
    let (composer_lines, cx, cy) = composer.render(area.width, area.height);
    let composer_h = (composer_lines.len() as u16).min(area.height);
    let composer_area = Rect {
        y: area.bottom().saturating_sub(composer_h),
        height: composer_h,
        ..area
    };
    Paragraph::new(composer_lines).render(composer_area, frame.buffer_mut());
    if cursor && composer_area.width > 0 && composer_area.height > 0 {
        frame.set_cursor_position(Position::new(
            (composer_area.x + cx).min(composer_area.right().saturating_sub(1)),
            (composer_area.y + cy).min(composer_area.bottom().saturating_sub(1)),
        ));
    }
    composer_area
}

/// Paint the first frame of a session at a terminal, before anything is read
/// from disk: an empty session's own first frame (the project path, the empty
/// conversation, the focused composer) but for its status row, which names
/// the model and the approval mode and so waits for settings and trust. The
/// session's first frame, drawn over this one, sends only what differs: for
/// a new session, that row. One synchronized update, like every frame (see
/// `draw_frame`).
pub fn draw_shell<W: std::io::Write>(
    terminal: &mut Terminal<ShadowBackend<crate::FrameWriter<W>>>,
    project: &std::path::Path,
) -> std::io::Result<()> {
    use std::io::Write;
    crossterm::queue!(terminal.backend_mut(), crossterm::terminal::BeginSynchronizedUpdate)?;
    terminal.draw(|f| shell(f, project))?;
    crossterm::queue!(terminal.backend_mut(), crossterm::terminal::EndSynchronizedUpdate)?;
    terminal.backend_mut().flush()
}

/// `draw_shell`'s frame, laid out as `App::draw` lays out an empty session.
fn shell(frame: &mut Frame, project: &std::path::Path) {
    let area = frame.area();
    let mut composer = Composer::blank();
    let input_h = composer.height(area.width.saturating_sub(2)).saturating_add(2).max(3);
    let layout = conversation_layout(area, true, input_h, 0, 0);
    if layout.header.height > 0 {
        header_path_line(project, layout.header.width as usize).render(layout.header, frame.buffer_mut());
    }
    draw_composer(frame, layout.input, &mut composer, true, true);
}

/// The one persistent line of top chrome: the project path, parent dimmed
/// and basename bright, shortened from the left so the basename survives
/// narrow terminals. `$HOME` collapses to `~`.
fn header_path_line(project: &std::path::Path, width: usize) -> Line<'static> {
    if width < 2 {
        return Line::default();
    }
    let home = std::env::var("HOME").ok();
    let display = home_shortened(&project.display().to_string(), home.as_deref());
    let (parent, base) = match display.rfind('/') {
        Some(i) if i + 1 < display.len() => display.split_at(i + 1),
        _ => ("", display.as_str()),
    };
    let base_style = theme::ACCENT_BOLD;
    let parent_w = crate::ui::text::width(parent);
    let base_w = crate::ui::text::width(base);
    if parent_w + base_w <= width {
        return Line::from(vec![
            Span::styled(parent.to_string(), Style::default().fg(theme::DIM)),
            Span::styled(base.to_string(), base_style),
        ]);
    }
    if base_w + 2 <= width {
        return Line::from(vec![
            Span::styled("…/", Style::default().fg(theme::DIM)),
            Span::styled(base.to_string(), base_style),
        ]);
    }
    Line::from(Span::styled(clip(base, width), base_style))
}

fn home_shortened(path: &str, home: Option<&str>) -> String {
    match home.filter(|home| !home.is_empty() && *home != "/").and_then(|home| path.strip_prefix(home)) {
        Some("") => "~".to_string(),
        Some(rest) if rest.starts_with('/') => format!("~{rest}"),
        _ => path.to_string(),
    }
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// `/status`'s rows for the processes this run's commands started that
/// still run, a call in progress included: none when there are none.
fn leftover_block(left: &[crate::leftover::Left]) -> Vec<Line<'static>> {
    if left.is_empty() {
        return Vec::new();
    }
    let mut block = vec![Line::from(Span::styled("  still running, started by this run's commands".to_string(), theme::ACCENT_BOLD))];
    block.extend(left.iter().map(|p| kv(&format!("  {}", p.pid), &crate::leftover::describe(p))));
    block.push(kv("  stop", &crate::leftover::stop_command(left)));
    block
}

fn kv(k: &str, v: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {k:<11}"), Style::default().fg(theme::ACCENT)),
        Span::raw(v.to_string()),
    ])
}

fn clip(s: &str, max: usize) -> String {
    crate::ui::text::clip(s, max)
}

/// Replay shows a short tool-output preview, not the full persisted payload.
/// (+N −N) change counts from a persisted write/edit result, so a replayed
/// card keeps its badge even though Diff events are not persisted.
/// Whether a write or edit result says its counts may overcount: the diff
/// behind them was cut off at its deadline.
fn counts_are_an_upper_bound(content: &str) -> bool {
    content.lines().next().is_some_and(|line| line.ends_with(" · counts are an upper bound"))
}

/// The path a write or edit result names: `wrote <path> (+N −M)`, in the
/// form the live diff event carries.
fn changed_path(content: &str) -> Option<&str> {
    let line = content.lines().next()?;
    let rest = line.strip_prefix("wrote ").or_else(|| line.strip_prefix("edited "))?;
    Some(&rest[..rest.rfind(" (+")?]).filter(|path| !path.is_empty())
}

fn parse_change_counts(content: &str) -> Option<(usize, usize)> {
    // The counts close the first line; a no-op note, or an excerpt saved by an
    // earlier release, may follow it and hold text of the same shape.
    let content = content.lines().next()?;
    let open = content.rfind("(+")?;
    let rest = &content[open + 2..];
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    let added: usize = rest[..digits].parse().ok()?;
    let rest = rest[digits..].strip_prefix(" −")?;
    let end = rest.find(|c: char| !c.is_ascii_digit())?;
    let removed: usize = rest[..end].parse().ok()?;
    rest[end..].strip_prefix(')')?;
    Some((added, removed))
}

fn truncate_replay_output(output: &str) -> String {
    const MAX_LINES: usize = 10;
    let lines: Vec<&str> = output.lines().collect();
    if lines.len() <= MAX_LINES {
        output.to_string()
    } else {
        format!("{}\n…", lines[..MAX_LINES].join("\n"))
    }
}

fn paint_text_selection(
    buffer: &mut ratatui::buffer::Buffer,
    transcript: &mut Transcript,
    line_map: &[Option<RowRef>],
    area: Rect,
) {
    let select_bg = theme::SELECT;
    for (row, painted) in line_map.iter().copied().enumerate() {
        let Some(line_idx) = painted.and_then(|at| transcript.line_of(at)) else {
            continue;
        };
        let Some((start_col, end_col)) = transcript.selection_columns(line_idx) else {
            continue;
        };
        let max_col = end_col.min(area.width as usize);
        for column in start_col.min(max_col)..max_col {
            if let Some(cell) =
                buffer.cell_mut((area.x + column as u16, area.y + row as u16))
            {
                cell.set_bg(select_bg);
            }
        }
    }
}

/// The card's middle line, with the declared env allowlist given the FIRST
/// claim on the width. Folding "receives env: …" into the tail of a clipped
/// detail string let a narrow card drop the credential grant while Allow
/// stayed selectable. Here the grant leads, warn-styled,
/// and is clipped only against the whole width, so a long env list truncates
/// but the disclosure itself is never hidden; the ordinary detail fills
/// whatever width is left. The card layout stays exactly three lines, so the
/// fixed mouse hit-regions do not shift.
fn approval_body_line(detail: &str, env: &[String], width: usize) -> Line<'static> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut used = 0usize;
    if !env.is_empty() {
        let text = clip(&format!("receives env: {}", env.join(", ")), width);
        used = text.chars().count();
        spans.push(Span::styled(text, theme::WARN_BOLD));
    }
    if !detail.is_empty() && used < width {
        let sep = if used > 0 { "  " } else { "" };
        let remaining = width - used - sep.len().min(width - used);
        let d = clip(detail, remaining);
        if !d.is_empty() {
            if !sep.is_empty() {
                spans.push(Span::raw(sep));
            }
            spans.push(Span::styled(d, Style::default().fg(theme::DIM)));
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
    let width = width as usize;
    if height == 1 {
        return vec![approval_keys::choice_line(step)];
    }

    let body = if detail.is_empty() { summary } else { detail };
    let mut lines = Vec::new();
    if !env.is_empty() && height == 2 {
        // Two rows leave one for the choice line: the credential grant
        // outranks the call summary, so Allow is never the only thing shown.
        lines.push(approval_body_line(body, env, width));
    } else {
        lines.push(Line::from(vec![
            Span::styled(format!("{}  ", tool_card::human_name(name)), theme::WARN_BOLD),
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

/// The declared env allowlist, wrapped so EVERY granted name is visible - a
/// single clipped line dropped later names behind an ellipsis while Allow
/// stayed selectable, and every one of those names is forwarded to the host
/// process. The first line carries the `receives env:` label;
/// continuation lines carry the rest of the comma list. A lone name wider
/// than the card is hard-clipped (unavoidable), but a multi-name list never
/// loses a name to width. The card grows to fit these (see `desired_input_h`).
fn approval_env_wrap(env: &[String], width: usize) -> Vec<String> {
    if env.is_empty() || width == 0 {
        return Vec::new();
    }
    // The whole disclosure as one string, then wrapped so NO character is
    // dropped: a single env name wider than the card would otherwise be
    // clipped to an ellipsis, and a user could still approve `y`/`a` without
    // ever seeing the full variable name. Breaks fall at spaces so
    // names stay whole; a name wider than the card is split by characters
    // across lines rather than truncated.
    wrap_str_preserving(&format!("receives env: {}", env.join(", ")), width)
}

/// Greedy word-wrap that never loses a character: words break at spaces, and a
/// single word wider than `width` is hard-split by characters across lines.
fn wrap_str_preserving(s: &str, width: usize) -> Vec<String> {
    if width == 0 {
        return vec![s.to_string()];
    }
    let mut lines: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut cur_len = 0usize;
    for word in s.split(' ') {
        let wlen = word.chars().count();
        let sep = usize::from(cur_len > 0);
        if cur_len + sep + wlen <= width {
            if sep == 1 {
                cur.push(' ');
                cur_len += 1;
            }
            cur.push_str(word);
            cur_len += wlen;
        } else if wlen <= width {
            lines.push(std::mem::take(&mut cur));
            cur = word.to_string();
            cur_len = wlen;
        } else {
            if cur_len > 0 {
                lines.push(std::mem::take(&mut cur));
                cur_len = 0;
            }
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

/// The wrapped env grant as warn-styled lines (empty when nothing is granted).
fn approval_env_lines(env: &[String], width: usize) -> Vec<Line<'static>> {
    approval_env_wrap(env, width)
        .into_iter()
        .map(|l| {
            Line::from(Span::styled(l, theme::WARN_BOLD))
        })
        .collect()
}

/// How many inner rows the full card needs at this width: one summary line,
/// one line per wrapped env-grant line, one detail line, the hint and the
/// choice line.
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
    // The credential grant wraps across as many lines as it needs, so no
    // granted name is ever hidden by width; the ordinary detail follows on
    // its own single line, and the choice line is always last.
    lines.extend(approval_env_lines(env, width));
    lines.push(Line::from(Span::styled(
        clip(body, width),
        Style::default().fg(theme::DIM),
    )));
    lines.push(approval_keys::hint_line(step, width));
    lines.push(approval_keys::choice_line(step));
    lines
}

fn rect_contains(rect: Rect, x: u16, y: u16) -> bool {
    x >= rect.x && x < rect.right() && y >= rect.y && y < rect.bottom()
}

/// Whether a key event is Shift+Tab.
///
/// Terminals disagree on the wire: most send CSI Z, which crossterm reports as
/// `BackTab` with no modifier, while the kitty keyboard protocol reports a Tab
/// carrying an explicit shift. Both are the same keystroke to the person at
/// the keyboard, so every binding has to read them the same way.
fn is_shift_tab(key: &KeyEvent) -> bool {
    key.code == KeyCode::BackTab
        || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT))
}

#[cfg(test)]
mod held_memory_tests;

#[cfg(test)]
mod interaction_tests;

#[cfg(test)]
mod thesis_frames;
#[cfg(test)]
mod screen_tests;

#[cfg(test)]
mod tests {
    use super::{
        approval_card_lines, approval_keys, command_parts, compact_approval_lines,
        wrap_str_preserving,
        conversation_layout, elapsed_label, header_path_line, help_line, home_shortened, kv,
        is_shift_tab, paint_text_selection, parse_change_counts, plural,
        wide_status_right,
        model_selection, paint_pacing, presence_title, rect_contains, turn_end_rings,
        draw_frame, App, Dirty, Focus, Mode, Pacer, Paint, Presence, TermEvent, Wake, AGENT_DRAW_INTERVAL,
        MIN_DRAW_INTERVAL, TICK,
        WAIT_TICK,
    };
    use std::time::Duration;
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

    /// A /new issued mid-compaction must not leave the compaction flag
    /// armed: the old session's receipt is filtered out after the id
    /// changes, and a stale flag would misroute the next session's first
    /// Error into the compaction branch, clearing `running` while the core
    /// still owns a turn (whose next prompt then skips the queue).
    #[test]
    fn a_session_reset_clears_the_compaction_flag_with_the_running_one() {
        let (mut app, dir) = app_fixture();
        app.session_id = Some("old".into());
        app.running = true;
        app.compacting = true;
        app.reset_for_new_session();
        assert!(!app.running);
        assert!(!app.compacting, "compaction state is session-scoped, like running");
        let _ = fs::remove_dir_all(dir);
    }

    /// Feed the app core events until `id`'s work settles.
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

    /// /rewind alone lists the turns it can return to, numbered as it counts
    /// them, each with its prompt. A harness note stored ahead of a prompt
    /// is drawn as the note it was, after a rewind or a resume, never as a
    /// prompt of its own, and lists no turn.
    #[tokio::test]
    async fn rewind_lists_the_turns_and_a_reloaded_harness_note_keeps_its_mark() {
        use open_max_core::sessions;
        use open_max_core::types::ChatMessage;
        let (mut app, dir) = app_fixture();
        let core = app.core.clone();
        let id = sessions::create(&core, dir.display().to_string()).unwrap().id;
        sessions::attach(&core, &id).unwrap();
        // An unstamped user message is what a steer (or an older transcript)
        // saves. It may be byte-for-byte identical to a harness note.
        let text = "[execution policy: auto; fixture.]";
        let history = vec![
            ChatMessage::system("rules"),
            ChatMessage { harness_note: true, ..ChatMessage::user(text) },
            ChatMessage { harness_note: true, ..ChatMessage::user("[Earlier messages were compacted.\nOpen: check the remaining file.]") },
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
            assert!(shown.contains("> • execution policy: auto; fixture."), "{shown}");
            assert!(shown.contains("> • Earlier messages were compacted.\n>   Open: check the remaining file."), "{shown}");
            assert_eq!(shown.matches("## user").count(), turns, "{shown}");
            assert!(shown.contains(&format!("## user\n\n{text}\n")), "{shown}");
        };
        check_replay(&app, 2);
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(shown.contains("/rewind <turn> returns the conversation to the end of that turn; files stay as they are"), "{shown}");
        for line in [format!("/rewind 1                        {text}"), "/rewind 2                        second question".into()] {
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
        let id = sessions::create(&app.core, dir.display().to_string()).unwrap().id;
        app.session_id = Some(id.clone());
        let path = sessions::messages_display(&app.core, &id);
        app.handle_submit("/rewind".into()).await.unwrap();
        assert!(app.transcript.export_text().contains("no turn to rewind to yet"));
        app.transcript = Transcript::new();
        fs::create_dir_all(&path).unwrap();
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(shown.contains("could not read the session history:") && shown.contains(&path), "{shown}");
        assert!(!shown.contains("no turn to rewind to yet"), "{shown}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn rewind_refuses_to_list_turns_without_a_readable_index_entry() {
        use open_max_core::{sessions, types::ChatMessage};
        let (mut app, dir) = app_fixture();
        let id = sessions::create(&app.core, dir.display().to_string()).unwrap().id;
        sessions::attach(&app.core, &id).unwrap();
        let messages = [ChatMessage::user("a saved prompt")];
        assert!(sessions::save_messages(&app.core, &id, &messages, &mut 0, true));
        app.session_id = Some(id.clone());
        let index = damage_session_index(&dir);
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(shown.contains("does not parse") && shown.contains(REPAIR_POINTER), "{shown}");
        assert!(!shown.contains("/rewind 1"), "{shown}");
        fs::write(index, "[]").unwrap();
        app.handle_submit("/rewind".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(shown.contains(&format!("no session {id} to rewind")), "{shown}");
        assert!(!shown.contains("/rewind 1"), "{shown}");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn deleting_the_active_session_restores_saved_effort() {
        use open_max_core::sessions;
        let (mut app, dir) = app_fixture();
        let id = sessions::create(&app.core, dir.display().to_string()).unwrap().id;
        assert!(app.switch_to_session(id.clone()));
        app.handle_submit("/effort low".into()).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        app.handle_submit("/resume".into()).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await.unwrap();
        assert_eq!(app.session_id, None);
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::Low));
        fs::remove_dir_all(dir).unwrap();
    }

    /// Commands habit suggests get the equivalent here: /clear is /new, and
    /// the others name the command or the place that does the same.
    #[tokio::test]
    async fn habitual_commands_point_to_their_equivalent() {
        let (mut app, dir) = app_fixture();
        app.session_id = Some(open_max_core::sessions::create(&app.core, dir.display().to_string()).unwrap().id);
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

    /// /rewind <n> and /fork branch the current session into a new one and
    /// switch to it: the branch replays only the history it was cut at, the
    /// original keeps every turn and stays resumable, and a turn that does
    /// not exist is named instead of forked.
    #[tokio::test]
    async fn rewind_and_fork_switch_to_a_branch_and_leave_the_original_whole() {
        use open_max_core::sessions;
        use open_max_core::types::ChatMessage;
        let (mut app, dir) = app_fixture();
        let core = app.core.clone();
        let parent = sessions::create(&core, dir.display().to_string()).unwrap().id;
        sessions::attach(&core, &parent).unwrap();
        let history = vec![
            ChatMessage::system("rules"),
            ChatMessage::user("first question"),
            ChatMessage::assistant(Some("first answer".into()), None),
            ChatMessage::user("second question"),
            ChatMessage::assistant(Some("second answer".into()), None),
        ];
        assert!(sessions::save_messages(&core, &parent, &history, &mut 0, true));
        sessions::end_turn(&core, &parent, &history[..3]);
        sessions::end_turn(&core, &parent, &history);
        sessions::detach(&core, &parent).unwrap();
        assert!(app.switch_to_session(parent.clone()));

        app.handle_submit("/rewind 3".into()).await.unwrap();
        assert_eq!(app.session_id.as_deref(), Some(parent.as_str()), "no turn 3, no fork");
        assert!(app.transcript.export_text().contains("no turn 3 to rewind to; the session has 2"));
        app.handle_submit("/rewind one".into()).await.unwrap();
        assert_eq!(app.session_id.as_deref(), Some(parent.as_str()));
        assert!(app.transcript.export_text().contains("/rewind takes a turn number; /rewind alone lists the turns"));

        app.handle_submit("/rewind 1".into()).await.unwrap();
        let child = app.session_id.clone().unwrap();
        assert_ne!(child, parent);
        // Both branches continue the original's conversation.
        let from = |parent_id: &str| Some(sessions::ForkedFrom { parent_id: parent_id.to_string(), message_index: 3, root_id: Some(parent.clone()) });
        assert_eq!(sessions::meta(&core, &child).unwrap().forked_from, from(&parent));
        let shown = app.transcript.export_text();
        assert!(shown.contains("first answer") && !shown.contains("second question"), "{shown}");

        app.handle_submit("/fork".into()).await.unwrap();
        let grandchild = app.session_id.clone().unwrap();
        assert_eq!(sessions::meta(&core, &grandchild).unwrap().forked_from, from(&child));

        // Back to the original from /resume, which lists it beside both branches.
        app.handle_submit("/resume".into()).await.unwrap();
        let rows: Vec<String> = app.sessions_panel.as_ref().unwrap().items.iter().map(|m| m.id.clone()).collect();
        assert_eq!(rows.len(), 3, "{rows:?}");
        for _ in 0..rows.iter().position(|id| *id == parent).unwrap() {
            app.on_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).await.unwrap();
        }
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).await.unwrap();
        assert_eq!(app.session_id.as_deref(), Some(parent.as_str()));
        assert!(app.transcript.export_text().contains("second answer"), "the original keeps every turn");
        assert_eq!(sessions::load_messages(&core, &parent).unwrap().unwrap().len(), history.len());
        let _ = fs::remove_dir_all(dir);
    }

    /// The app creates its session on the first submit, so a first prompt
    /// that fails before anything is saved (here at endpoint resolution:
    /// nothing is configured) leaves an index entry with nothing behind it,
    /// which `--continue` then reattaches to. Leaving such a session, by
    /// /new or by quitting, discards it, whether its turn is still running
    /// or already settled; a session the app resumed stays.
    #[tokio::test]
    async fn a_created_session_left_before_anything_was_saved_leaves_no_entry() {
        let dir = crate::test_temp_dir("openmax-app-ghost");
        let (core, mut core_rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core.clone(), dir.clone(), files_tx);
        let key = dir.display().to_string();
        let ids = |core: &std::sync::Arc<Core>| -> Vec<String> {
            open_max_core::sessions::list(core, &key).unwrap().into_iter().map(|m| m.id).collect()
        };

        // Settled before the user moves on.
        app.handle_submit("hello".into()).await.unwrap();
        let settled = app.session_id.clone().unwrap();
        settle(&mut app, &mut core_rx, &settled).await;
        assert_eq!(ids(&core), vec![settled.clone()], "the failed prompt's session is indexed");
        app.handle_submit("/new".into()).await.unwrap();
        assert!(ids(&core).is_empty(), "/new left an empty session behind");

        // Left while its turn is still running (it has not yet been polled):
        // discarded once it settles, since a cancelled turn may still save.
        app.handle_submit("hello".into()).await.unwrap();
        let running = app.session_id.clone().unwrap();
        app.handle_submit("/new".into()).await.unwrap();
        settle(&mut app, &mut core_rx, &running).await;
        assert!(ids(&core).is_empty(), "a session left mid-turn stayed behind empty");
        let sessions_dir = core.data_dir.join("sessions");
        for id in [&settled, &running] {
            assert!(!sessions_dir.join(format!("{id}.lock")).exists(), "{id} left its lock file");
        }

        // A resumed session was not this app's to create, so it stays even
        // though nothing was ever saved to it.
        let resumed = open_max_core::sessions::create(&core, key.clone()).unwrap().id;
        app.startup(&super::Args { continue_session: true, session: None, prompt: None, quit: Default::default() }).await;
        assert_eq!(app.session_id.as_deref(), Some(resumed.as_str()));
        app.handle_submit("/new".into()).await.unwrap();
        assert_eq!(ids(&core), vec![resumed.clone()], "a resumed session was discarded");

        // Quitting leaves the current session and the ones left running,
        // and no turn of theirs will settle after it.
        app.handle_submit("hello".into()).await.unwrap();
        app.handle_submit("/new".into()).await.unwrap();
        app.handle_submit("hello".into()).await.unwrap();
        assert_eq!(app.left_running.len(), 1);
        assert!(app.discard_created_sessions_on_exit().is_empty());
        assert_eq!(ids(&core), vec![resumed], "quitting left an empty session behind");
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

    /// A keystroke frame costs well under a millisecond, so holding it to the
    /// frame cap only delays the echo. The cap exists to coalesce a token
    /// firehose, and it still does.
    #[test]
    fn keystrokes_paint_at_once_while_agent_frames_wait_for_the_cap() {
        let last_draw = std::time::Instant::now();
        let agent_due = last_draw + AGENT_DRAW_INTERVAL;
        let soon = last_draw + Duration::from_millis(1);
        assert_eq!(paint_pacing(soon, last_draw, agent_due, false, None, Wake::Input, false), Paint::Now);
        assert_eq!(paint_pacing(soon, last_draw, agent_due, false, None, Wake::Other, true), Paint::At(agent_due));
        assert_eq!(paint_pacing(agent_due, last_draw, agent_due, false, None, Wake::Other, true), Paint::Now);
        // Anything beside the agent's work in the frame keeps the shorter cap,
        // and so does the frame after one that showed input.
        assert_eq!(
            paint_pacing(soon, last_draw, agent_due, false, None, Wake::Other, false),
            Paint::At(last_draw + MIN_DRAW_INTERVAL),
        );
        assert_eq!(
            paint_pacing(soon, last_draw, agent_due, true, None, Wake::Other, true),
            Paint::At(last_draw + MIN_DRAW_INTERVAL),
        );
        let later = last_draw + MIN_DRAW_INTERVAL;
        assert_eq!(paint_pacing(later, last_draw, agent_due, false, None, Wake::Other, false), Paint::Now);
        // A resize storm still settles first: a keystroke mid-drag must not
        // rewrap the transcript at a size the terminal is about to leave.
        let settle = soon + Duration::from_millis(10);
        assert_eq!(paint_pacing(soon, last_draw, agent_due, false, Some(settle), Wake::Input, false), Paint::At(settle));
        assert_eq!(paint_pacing(settle, last_draw, agent_due, false, Some(settle), Wake::Input, false), Paint::Now);
    }

    /// Frames that show only the agent's work paint at most 144 times a
    /// second, however fast its events land, and as close to 144 as the
    /// timer allows; a keystroke still paints at once inside that cap.
    ///
    /// Method: two seconds of virtual time, in steps of 100 us, drive the
    /// `Pacer` the event loop paints by, the way the loop drives it. A
    /// streamed batch lands every millisecond in one run and every 4 ms (the
    /// core's flush interval) in another, half a millisecond off the timer's
    /// ticks, marks the frame dirty and asks whether it is due. A deferred
    /// paint comes due as tokio's timer fires it: at the first whole
    /// millisecond at or after its deadline, and 100 us later for the wake.
    /// In the second second, every 50 ms, a keystroke lands 100 us after the
    /// next agent frame, inside that frame's cap, and must paint at once.
    /// Counts the frames that show no input in each second, against 144 and
    /// a floor of 143 in the first, and in the second at most one more for
    /// each keystroke, whose next frame keeps the 5.5 ms cap. No two frames
    /// but a keystroke's are closer than 5.5 ms. Paced from the last paint
    /// instead of a schedule, the first second painted 142 (a batch every
    /// 1 ms) and 125 (every 4 ms) at the 144 cap, and 117 and 113 at the
    /// 120 cap the loop had before.
    #[test]
    fn agent_frames_paint_at_most_144_a_second_and_keystrokes_at_once() {
        const BOUND: usize = 144;
        const FLOOR: usize = BOUND - 1;
        const STEP: Duration = Duration::from_micros(100);
        for batch_every in [10u64, 40] {
            let start = std::time::Instant::now();
            let fires_at = |deadline: std::time::Instant| {
                let ms = (deadline - start).as_micros().div_ceil(1_000) as u64;
                start + Duration::from_millis(ms) + STEP
            };
            let mut pacer = Pacer::painted_at(start);
            let mut dirty = false;
            // (when, whether it showed input)
            let mut frames: Vec<(std::time::Instant, bool)> = Vec::new();
            let mut paint = |pacer: &mut Pacer, dirty: &mut bool, now, wake| {
                let painted = *dirty && pacer.due(now, wake);
                if painted {
                    frames.push((now, pacer.input_unpainted));
                    pacer.painted(now);
                    *dirty = false;
                }
                painted
            };
            let (mut keys, mut key_due, mut key_at) = (0, false, None);
            for step in 1..=20_000u64 {
                let now = start + STEP * step as u32;
                key_due |= step > 10_000 && step % 500 == 0;
                if key_at == Some(now) {
                    key_at = None;
                    assert!(now < pacer.agent_due, "the keystroke lands inside the agent cap");
                    pacer.input();
                    dirty = true;
                    assert!(paint(&mut pacer, &mut dirty, now, Wake::Input), "a keystroke after an agent frame waited for the cap");
                    keys += 1;
                }
                let timer = pacer.deadline.is_some_and(|due| fires_at(due) == now);
                let batch = step % batch_every == 5;
                dirty |= batch;
                if (timer || batch) && paint(&mut pacer, &mut dirty, now, Wake::Other) && key_due {
                    key_due = false;
                    key_at = Some(now + STEP);
                }
            }
            let agent_frames = |second: u64| {
                let (from, to) = (start + Duration::from_secs(second), start + Duration::from_secs(second + 1));
                frames.iter().filter(|&&(at, input)| !input && at > from && at <= to).count()
            };
            let (alone, beside_keys) = (agent_frames(0), agent_frames(1));
            let key_frames = frames.iter().filter(|&&(_, input)| input).count();
            println!(
                "MEASURE agent_frames_paint_at_most_144_a_second_and_keystrokes_at_once frames={alone} in 1 s of virtual time with a batch every {} us, {beside_keys} beside {keys} keystrokes each painted at once ({key_frames} frames); bound {BOUND}, floor {FLOOR}, and one more a keystroke",
                batch_every * 100
            );
            assert_eq!(key_frames, keys);
            assert!(keys >= 19, "only {keys} keystrokes landed");
            assert!(alone <= BOUND, "{alone} agent frames in a second, over {BOUND}");
            assert!(beside_keys <= BOUND + keys, "{beside_keys} agent frames in a second beside {keys} keystrokes, over {BOUND} and one a keystroke");
            // A stream faster than the cap paints at the cap, not slower.
            assert!(alone >= FLOOR, "only {alone} agent frames in a second of a batch every {} us", batch_every * 100);
            for pair in frames.windows(2) {
                assert!(pair[1].0 - pair[0].0 >= MIN_DRAW_INTERVAL || pair[1].1, "two frames {:?} apart", pair[1].0 - pair[0].0);
            }
        }
    }

    /// Input that lands within the cap of the last frame that showed input is
    /// machine speed (a paste without bracketed paste, synthetic typing), and
    /// each event can be handled before the next arrives, so nothing is ever
    /// queued behind it. Painting each one would produce frames faster than
    /// any display shows them: 400 characters 1 ms apart painted 400 frames.
    #[test]
    fn input_faster_than_the_frame_cap_coalesces_at_the_cap() {
        let start = std::time::Instant::now();
        let (mut last_draw, mut last_drew_input) = (start, false);
        let mut deadline = None;
        let mut frames = Vec::new();
        for ms in 1..=400 {
            let now = start + Duration::from_millis(ms);
            // A deferred paint that came due before this key paints first.
            if let Some(due) = deadline.filter(|&due| due <= now) {
                (last_draw, last_drew_input, deadline) = (due, true, None);
                frames.push(due);
            }
            match paint_pacing(now, last_draw, last_draw + AGENT_DRAW_INTERVAL, last_drew_input, None, Wake::Input, false) {
                Paint::Now => {
                    (last_draw, last_drew_input) = (now, true);
                    frames.push(now);
                }
                Paint::At(when) => deadline = Some(when),
            }
        }
        // The first key after an agent frame still echoes at once.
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

    /// Each frame reaches the terminal in one write(2), opening and closing
    /// its synchronized update. ratatui's cursor commands flush inside every
    /// draw (the cursor show or hide carries the cell diff), which sent a
    /// composer frame in three writes and a scrollback frame in two, the last
    /// of each carrying only the close. A frame larger than the buffer still
    /// leaves whole by the time the draw returns: the hold never strands one.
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
            // A fixed viewport: a fullscreen one asks the real terminal its size.
            let viewport = Viewport::Fixed(Rect::new(0, 0, 80, 24));
            Terminal::with_options(backend, TerminalOptions { viewport }).unwrap()
        };
        let mut terminal = terminal_over(256 * 1024);
        // The composer shows the cursor and places it; scrollback hides it.
        for (focus, cursor) in [(Focus::Composer, "\x1b[?25h"), (Focus::Scrollback, "\x1b[?25l")] {
            app.focus = focus;
            writes.0.lock().unwrap().clear();
            draw_frame(&mut terminal, &mut app, MIN_DRAW_INTERVAL).unwrap();
            let lossy = |w: &Vec<u8>| String::from_utf8_lossy(w).into_owned();
            let sent: Vec<String> = writes.0.lock().unwrap().iter().map(lossy).collect();
            assert_eq!(sent.len(), 1, "a frame left in {} writes: {sent:?}", sent.len());
            let frame = &sent[0];
            assert!(frame.contains(cursor), "the frame sets the cursor: {frame:?}");
            assert!(
                frame.starts_with("\x1b[?2026h") && frame.ends_with("\x1b[?2026l"),
                "one synchronized update per write: {frame:?}"
            );
        }

        let mut terminal = terminal_over(64);
        writes.0.lock().unwrap().clear();
        draw_frame(&mut terminal, &mut app, MIN_DRAW_INTERVAL).unwrap();
        let sent = writes.0.lock().unwrap().concat();
        assert!(writes.0.lock().unwrap().len() > 1, "the frame must outgrow a 64-byte buffer");
        assert!(
            sent.starts_with(b"\x1b[?2026h") && sent.ends_with(b"\x1b[?2026l"),
            "a spilled frame must still leave whole: {:?}",
            String::from_utf8_lossy(&sent)
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Input that changes nothing on screen is not input a frame shows. A
    /// focus report counted as such made the next agent frame record that it
    /// showed input, so a keystroke within the cap of that frame waited for
    /// the cap instead of echoing at once.
    #[tokio::test]
    async fn input_that_changes_nothing_does_not_hold_back_the_next_keystroke() {
        let (mut app, dir) = app_fixture();
        // Mid-stream: an agent frame waits for the cap when focus returns.
        app.dirty.clear();
        app.dirty.mark_tail();
        let mut input_unpainted = app.on_input(TermEvent::FocusGained).await.unwrap();
        // An ignored button on a clean frame leaves nothing to paint either.
        app.dirty.clear();
        let right = mouse(MouseEventKind::Down(MouseButton::Right), 1, 1);
        input_unpainted |= app.on_input(right).await.unwrap();
        assert!(!app.dirty.any());
        // The agent frame paints, then the user types 1 ms later.
        let last_drew_input = std::mem::take(&mut input_unpainted);
        let painted = std::time::Instant::now();
        let key_at = painted + Duration::from_millis(1);
        assert_eq!(
            paint_pacing(key_at, painted, painted + AGENT_DRAW_INTERVAL, last_drew_input, None, Wake::Input, false),
            Paint::Now,
            "the first keystroke after a focus report waited for the cap",
        );
        let key = TermEvent::Key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::NONE));
        assert!(app.on_input(key).await.unwrap(), "a keystroke is input its frame shows");
        fs::remove_dir_all(dir).unwrap();
    }

    /// Only presses, releases, drags, and the wheel are handled, so the
    /// terminal reports exactly those: any-motion tracking (1003) sends a
    /// report and wakes the loop on every pointer movement, which over SSH is
    /// network traffic for nothing. Exit turns off exactly what was enabled.
    #[cfg(not(windows))]
    #[test]
    fn mouse_tracking_reports_buttons_drags_and_wheel_but_not_bare_motion() {
        use super::{DisableMouseTracking, EnableMouseTracking};
        fn ansi(command: impl crossterm::Command) -> String {
            let mut out = String::new();
            command.write_ansi(&mut out).unwrap();
            out
        }
        assert_eq!(ansi(EnableMouseTracking), "\x1b[?1000h\x1b[?1002h\x1b[?1006h");
        assert_eq!(ansi(DisableMouseTracking), "\x1b[?1006l\x1b[?1002l\x1b[?1000l");
    }

    /// The status line shows the project's approval mode on every chrome
    /// frame, so resolving the project path there put filesystem syscalls on
    /// every keystroke. The root is resolved once at launch; removing the
    /// launch path afterwards proves a draw no longer looks at the disk.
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
        core.set_project_approval_mode(&link, config::ApprovalMode::Auto).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core, link.clone(), files_tx);
        render_app(&mut app, 100, 12);
        let before = line_text(&app.status_line);
        assert!(before.ends_with("  auto "), "{before:?}");

        fs::remove_file(&link).unwrap();
        app.dirty.mark_chrome();
        render_app(&mut app, 100, 12);
        let after = line_text(&app.status_line);
        assert!(after.ends_with("  auto "), "a draw re-resolved the project path: {after:?}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// The effort shortcut steps up from the model's default, counted as
    /// medium, and wraps to Default without saving a level or changing the
    /// trusted project's permission mode.
    #[tokio::test]
    async fn shift_tab_cycles_effort_without_changing_saved_project_permissions() {
        let (mut app, dir) = app_fixture();
        app.core.set_project_approval_mode(&app.project, config::ApprovalMode::Auto).unwrap();
        for level in ["high", "xhigh", "max", "default"] {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
            assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, config::ReasoningEffort::parse(level).unwrap());
            let next = Core::new(dir.clone()).unwrap().0;
            assert_eq!(next.settings.lock().unwrap().reasoning_effort, None);
            assert_eq!(next.approval_mode(&app.project), config::ApprovalMode::Auto);
        }
        fs::write(dir.join("providers.json"), r#"{"providers":{"native":{"base_url":"https://api.anthropic.com/v1","wire_api":"anthropic"}}}"#).unwrap();
        app.core.settings.lock().unwrap().provider = Some("native".into());
        app.handle_submit("/effort".into()).await.unwrap();
        let choices: Vec<_> = app.completion.as_ref().unwrap().items.iter().map(|item| item.insert.as_str()).collect();
        assert_eq!(choices, ["/effort default", "/effort low", "/effort medium", "/effort high", "/effort xhigh", "/effort max"]);
        app.completion = None;
        for level in ["high", "xhigh", "max", "default"] {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
            assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, config::ReasoningEffort::parse(level).unwrap());
            assert_eq!(app.core.approval_mode(&app.project), config::ApprovalMode::Auto);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// Shift+Tab changes the requested effort for this session alone and says
    /// so: settings.json keeps the saved effort through a later save, such as
    /// a model selection, so the next session and print run start at it.
    /// `/effort` is the deliberate way to save one.
    #[tokio::test]
    async fn shift_tab_changes_effort_for_this_session_and_saves_nothing() {
        let (mut app, dir) = app_fixture();
        app.handle_submit("/effort low".into()).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::Medium));
        let shown = app.transcript.export_text();
        assert!(shown.contains("reasoning effort medium for this session"), "{shown}");
        app.handle_submit("/model other-model".into()).await.unwrap();
        let saved = config::load(&dir).unwrap();
        assert_eq!((saved.model.as_str(), saved.reasoning_effort), ("other-model", Some(config::ReasoningEffort::Low)));
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::Medium));
        app.handle_submit("/new".into()).await.unwrap();
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::Low));
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        app.handle_submit("/effort medium".into()).await.unwrap();
        app.handle_submit("/clear".into()).await.unwrap();
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::Medium));
        assert_eq!(config::load(&dir).unwrap().reasoning_effort, Some(config::ReasoningEffort::Medium));
        fs::remove_dir_all(dir).unwrap();
    }

    /// Turns and saves resolve the project path when they run. When the
    /// launch path comes to lead to another trusted project (the directory
    /// moved and a symlink to another project took its place), permission
    /// selections and the status line must follow the project turns enforce.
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
        core.set_project_approval_mode(&first, config::ApprovalMode::Readonly).unwrap();
        core.set_project_approval_mode(&second, config::ApprovalMode::Ask).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core, link.clone(), files_tx);
        render_app(&mut app, 100, 12);
        let launch = line_text(&app.status_line);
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
        assert_eq!(app.core.approval_mode(&first), config::ApprovalMode::Readonly);
        render_app(&mut app, 100, 12);
        let stepped = line_text(&app.status_line);
        assert!(stepped.ends_with("  auto "), "{stepped:?}");

        // A tool call is where a turn reads the mode, so it re-syncs the line.
        retarget(&first);
        app.dirty.clear();
        app.on_agent_event(AgentEvent::ToolStart {
            call_id: "call-1".into(),
            name: "bash".into(),
            args: json!({"command": "ls"}),
        });
        render_app(&mut app, 100, 12);
        let during_turn = line_text(&app.status_line);
        assert!(during_turn.ends_with("  readonly "), "{during_turn:?}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A TUI showing auto, with this project trusted in auto, and a second
    /// core on the same data dir standing in for another TUI.
    fn app_beside_a_sibling(prefix: &str) -> (std::path::PathBuf, std::path::PathBuf, App, std::sync::Arc<Core>) {
        let dir = crate::test_temp_dir(prefix);
        let project = dir.join("project");
        fs::create_dir_all(&project).unwrap();
        open_max_core::trust::grant_trust(&dir, &project, config::ApprovalMode::Auto).unwrap();
        let (core, _rx) = Core::new(dir.clone()).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core, project.clone(), files_tx);
        render_app(&mut app, 100, 12);
        let launch = line_text(&app.status_line);
        assert!(launch.ends_with("  auto "), "{launch:?}");
        let sibling = Core::new(dir.clone()).unwrap().0;
        (dir, project, app, sibling)
    }

    /// Every TUI on a data dir saves to one trust store, and a stricter mode
    /// another one saved for this project gates this one's turns. An effort
    /// shortcut preserves it, and an explicit permission command may replace
    /// it. The status line shows the mode turns enforce.
    #[tokio::test]
    async fn approval_mode_follows_a_stricter_mode_another_tui_saved() {
        let (dir, project, mut app, sibling) = app_beside_a_sibling("openmax-app-sibling-mode");
        let saved = || Core::new(dir.clone()).unwrap().0.approval_mode(&project);

        sibling.set_project_approval_mode(&project, config::ApprovalMode::Readonly).unwrap();
        app.handle_submit("/permissions".into()).await.unwrap();
        assert_eq!(app.completion.as_ref().unwrap().selected_item().unwrap().label, "readonly",
            "an idle sibling's saved mode must be the current picker selection");
        app.on_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Readonly);
        assert_eq!(saved(), config::ApprovalMode::Readonly, "the press saved over the other TUI's readonly");
        render_app(&mut app, 100, 12);
        let shown = line_text(&app.status_line);
        assert!(shown.ends_with("  readonly "), "{shown:?}");

        app.handle_submit("/permissions ask".into()).await.unwrap();
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Ask, "an explicit permission selection can replace readonly");
        assert_eq!(saved(), config::ApprovalMode::Ask);
        render_app(&mut app, 100, 12);
        let stepped = line_text(&app.status_line);
        assert!(stepped.ends_with("  ask "), "{stepped:?}");

        // A running turn reads the store back before its next call; nothing
        // in the TUI marks the chrome for that.
        sibling.set_project_approval_mode(&project, config::ApprovalMode::Readonly).unwrap();
        app.core.refresh_saved_approval_modes();
        app.dirty.clear();
        render_app(&mut app, 100, 12);
        let during_turn = line_text(&app.status_line);
        assert!(during_turn.ends_with("  readonly "), "the line must show the mode turns enforce: {during_turn:?}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A running turn can adopt a sibling's stricter mode before a draw.
    /// Changing effort must preserve that permission decision.
    #[tokio::test]
    async fn effort_shortcut_preserves_a_stricter_mode_taken_up_by_a_turn() {
        let (dir, project, mut app, sibling) = app_beside_a_sibling("openmax-app-turn-took-ask");
        sibling.set_project_approval_mode(&project, config::ApprovalMode::Ask).unwrap();
        app.core.refresh_saved_approval_modes();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&project),
            config::ApprovalMode::Ask,
            "a press on a line showing auto saved auto over the other TUI's ask",
        );
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Ask);
        render_app(&mut app, 100, 12);
        let shown = line_text(&app.status_line);
        assert!(shown.ends_with("  ask "), "{shown:?}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// Rapid presses cycle from each selected effort even before a draw.
    #[tokio::test]
    async fn effort_shortcuts_before_a_frame_each_step() {
        let (dir, project, mut app, _sibling) = app_beside_a_sibling("openmax-app-quick-presses");
        assert!(app.select_approval_mode(config::ApprovalMode::Readonly), "the fixture starts the TUI in readonly");
        for _ in 0..2 {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        }
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::XHigh));
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Readonly);
        assert_eq!(Core::new(dir.clone()).unwrap().0.approval_mode(&project), config::ApprovalMode::Readonly);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A sibling's readonly choice survives repeated effort shortcuts.
    #[tokio::test]
    async fn effort_shortcuts_do_not_overwrite_a_siblings_readonly_choice() {
        let (dir, project, mut app, sibling) = app_beside_a_sibling("openmax-app-quick-after-sibling");
        sibling.set_project_approval_mode(&project, config::ApprovalMode::Readonly).unwrap();
        for _ in 0..2 {
            app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        }
        assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::XHigh));
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Readonly);
        assert_eq!(Core::new(dir.clone()).unwrap().0.approval_mode(&project), config::ApprovalMode::Readonly);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Effort controls cannot widen a permission choice another session saved.
    #[tokio::test]
    async fn effort_shortcut_never_saves_auto_over_a_siblings_ask_choice() {
        let (dir, project, mut app, sibling) = app_beside_a_sibling("openmax-app-sibling-ask");
        sibling.set_project_approval_mode(&project, config::ApprovalMode::Ask).unwrap();
        app.on_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE)).await.unwrap();
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&project),
            config::ApprovalMode::Ask,
            "one press saved auto over the other TUI's ask",
        );
        assert_eq!(app.core.approval_mode(&project), config::ApprovalMode::Ask);
        render_app(&mut app, 100, 12);
        let shown = line_text(&app.status_line);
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

        // With exactly one spare row the conversation wins it, not the header.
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
        app.header_line = Line::from("stale theme");
        app.dirty.mark_chrome();

        let buffer = render_app(&mut app, 80, 24);

        assert!(rows(&buffer)[0].contains("openmax-app-render"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn status_key_value_rows_keep_a_separator_after_long_keys() {
        let line = kv("throughput", "not available");
        let text: String = line.spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(text, "  throughput not available");
    }

    #[test]
    fn dirty_all_sets_every_region() {
        let d = Dirty::all();
        assert!(d.any());
        assert!(d.chat && d.tail && d.chrome && d.selection);
    }

    /// The scrolled-up unread hint lives in the status line but is fed by
    /// chat-region arrivals, so marking chat MUST imply marking chrome or
    /// the count goes stale mid-stream. draw() relies on this invariant
    /// instead of re-promoting chat to chrome per frame.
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
        let next = model_selection(&config::Settings::default(), Some("openrouter".into()), exact.clone());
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
        assert!(lines[0].spans[0].style.add_modifier.contains(Modifier::BOLD));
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
        let narrow = approval_keys::hit_regions(approval_keys::Step::Choose, Rect::new(0, 0, 12, 1));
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

    /// What is highlighted is exactly what a copy carries, on the real buffer
    /// and not just in the spans. #132 made that true of the transcript; the
    /// prompt was still dropping the character under the release cell.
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
            // The release cell itself is carried, never dropped.
            assert_eq!(buffer[(area.x + release, row)].bg, theme::SELECT);
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// Terminals report presses, never click counts, so the gesture only
    /// works if the derivation does. Driven through the real event path.
    #[tokio::test]
    async fn repeated_presses_become_word_and_line_gestures() {
        let (mut app, dir) = app_fixture();
        app.composer.load("see crates/tui/src/app.rs:42 now");
        render_app(&mut app, 60, 24);
        let area = app.composer_draw_area;
        // Over the "crates/..." token.
        let (col, row) = (area.x + 2 + 8, area.y);
        let press = |c, r| mouse(MouseEventKind::Down(MouseButton::Left), c, r);
        let release = |c, r| mouse(MouseEventKind::Up(MouseButton::Left), c, r);

        app.on_term_event(press(col, row)).await.unwrap();
        app.on_term_event(release(col, row)).await.unwrap();
        assert_eq!(app.composer.selected_text(), None, "one press selects nothing");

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

        // A fourth starts over rather than sticking on the line.
        app.on_term_event(press(col, row)).await.unwrap();
        app.on_term_event(release(col, row)).await.unwrap();
        assert_eq!(app.composer.selected_text(), None);
        fs::remove_dir_all(dir).unwrap();
    }

    /// Presses far apart in space are separate gestures even back to back.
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
        assert_eq!(restarted.approval_mode(&app.project), config::ApprovalMode::Auto);
        assert_eq!(config::load(&dir).unwrap().approval_mode, config::ApprovalMode::Ask);
        fs::remove_dir_all(dir).unwrap();
    }

    fn shift_tab_events() -> [KeyEvent; 2] {
        [
            // What most terminals send (CSI Z), reported with no modifier.
            KeyEvent::new(KeyCode::BackTab, KeyModifiers::NONE),
            // What the kitty keyboard protocol sends.
            KeyEvent::new(KeyCode::Tab, KeyModifiers::SHIFT),
        ]
    }

    #[test]
    fn shift_tab_is_recognised_in_both_terminal_encodings() {
        for key in shift_tab_events() {
            assert!(is_shift_tab(&key), "not recognised: {key:?}");
        }
        // A plain Tab is the focus toggle, not the switch.
        assert!(!is_shift_tab(&KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)));
        assert!(!is_shift_tab(&KeyEvent::new(
            KeyCode::Tab,
            KeyModifiers::CONTROL
        )));
    }

    /// Both encodings have to drive the same switch, or the binding works on
    /// one half of the terminals and silently does something else on the rest.
    #[tokio::test]
    async fn shift_tab_cycles_effort_in_both_encodings() {
        for key in shift_tab_events() {
            for mode in [config::ApprovalMode::Auto, config::ApprovalMode::Ask, config::ApprovalMode::Readonly] {
                let (mut app, dir) = app_fixture();
                app.core.set_project_approval_mode(&app.project, mode).unwrap();
                let draft = "keep this draft\nand its second line";
                app.composer.load(draft);
                app.on_key(key).await.unwrap();
                assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::High));
                app.on_key(key).await.unwrap();
                assert_eq!(app.core.settings.lock().unwrap().reasoning_effort, Some(config::ReasoningEffort::XHigh));
                assert_eq!(app.core.approval_mode(&app.project), mode);
                assert_eq!(app.composer.text(), draft, "effort shortcuts must preserve a multiline draft");
                fs::remove_dir_all(dir).unwrap();
            }
        }
    }

    /// A saved project choice must not change the global settings default.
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

    /// Modal surfaces own the keyboard while they are open, so Shift+Tab means
    /// "previous item" there, never a change to the trust boundary behind it.
    #[tokio::test]
    async fn open_surfaces_keep_shift_tab_for_themselves() {
        for key in shift_tab_events() {
            // Completion popup: steps back through the list.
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

            // A pending approval swallows keys until it is answered.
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

    /// The picker matched `Down | Tab` for "next", so on a terminal that
    /// reports Shift+Tab as a shifted Tab it stepped the wrong way.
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
            // No cache invalidation needed: the providers cache is keyed on
            // (data_dir, content hash) and this fixture's dir is unique, so
            // the read always misses. Touching global state from a test is
            // how the older races here started.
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

    /// Model saves serialize Settings, so the project mode lives separately.
    #[tokio::test]
    async fn an_unrelated_save_cannot_change_the_approval_default() {
        let (mut app, dir) = app_fixture();
        {
            let settings = app.core.settings.lock().unwrap().clone();
            app.core.save_settings(&settings).unwrap();
        }

        app.handle_submit("/permissions auto".into()).await.unwrap();
        assert_eq!(app.core.approval_mode(&app.project), config::ApprovalMode::Auto);

        // Any later write of the shared settings: picking a model.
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

    /// The card saves project authority without widening the global default.
    #[tokio::test]
    async fn auto_for_project_does_not_change_the_global_default() {
        let (mut app, dir) = app_fixture();
        {
            let settings = app.core.settings.lock().unwrap().clone();
            app.core.save_settings(&settings).unwrap();
        }
        app.pending_approval =
            Some(("id".into(), "bash".into(), "sum".into(), "detail".into(), vec![]));

        app.core.set_project_approval_mode(&app.project, config::ApprovalMode::Ask).unwrap();
        // Widening takes two deliberate presses: a only asks, and a second a
        // (a held key repeating) confirms nothing; y does.
        for (step, c) in [
            (approval_keys::Step::Choose, 'a'),
            (approval_keys::Step::ConfirmAuto, 'a'),
            (approval_keys::Step::ConfirmAuto, 'y'),
        ] {
            assert_eq!(app.core.approval_mode(&app.project), config::ApprovalMode::Ask);
            assert_eq!(app.approval_keys.step(), step);
            app.approval_keys.settle();
            app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
                .await
                .unwrap();
        }
        assert_eq!(app.core.approval_mode(&app.project), config::ApprovalMode::Auto);

        app.persist_model_selection(None, "some/model".into());
        assert_eq!(
            config::load(&dir).unwrap().approval_mode,
            config::ApprovalMode::Ask,
            "project auto reached global settings through an unrelated save",
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// A typed permission choice replaces an earlier explicit selection.
    #[tokio::test]
    async fn typed_permissions_command_replaces_the_project_choice() {
        let (mut app, dir) = app_fixture();
        app.handle_submit("/permissions auto".into()).await.unwrap();
        assert_eq!(app.core.approval_mode(&app.project), config::ApprovalMode::Auto);

        app.handle_submit("/approvals readonly".into()).await.unwrap();

        assert_eq!(
            app.core.approval_mode(&app.project),
            config::ApprovalMode::Readonly,
            "the previous choice kept masking the typed choice",
        );
        assert_eq!(
            Core::new(dir.clone()).unwrap().0.approval_mode(&app.project),
            config::ApprovalMode::Readonly,
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// A damaged session index: a JSON array that ends inside its first
    /// entry.
    fn damage_session_index(data_dir: &std::path::Path) -> std::path::PathBuf {
        let index = data_dir.join("sessions").join("index.json");
        fs::create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(&index, "[{").unwrap();
        index
    }

    /// Where a refusal over a damaged index sends the user: `--check` gives
    /// the repair with the step that makes it safe.
    const REPAIR_POINTER: &str = "run openmax --check for the repair";

    /// A damaged session index refuses the session a first prompt creates.
    /// Returned as an I/O error, that refusal unwound the event loop and
    /// closed the app on the first prompt in every project. It belongs in
    /// the transcript, naming the file and pointing at `--check` for the
    /// repair, with the app still running and the damaged bytes left for
    /// the user to recover.
    #[tokio::test]
    async fn a_damaged_session_index_is_reported_and_the_app_keeps_running() {
        let (mut app, dir) = app_fixture();
        let index = damage_session_index(&dir);

        app.composer.load("hello");
        app.on_term_event(TermEvent::Key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)))
            .await
            .expect("a refused session must not end the event loop");

        let shown = app.transcript.export_text();
        assert!(
            shown.contains(&index.display().to_string()),
            "the error must name the damaged index: {shown}"
        );
        assert!(shown.contains(REPAIR_POINTER), "the error must point at the repair: {shown}");
        assert!(!app.should_quit && !app.running && app.session_id.is_none());
        assert_eq!(fs::read_to_string(&index).unwrap(), "[{", "a damaged index is never replaced");
        fs::remove_dir_all(dir).unwrap();
    }

    /// `--continue` and `/resume` read the same index. A damaged one is
    /// history the app cannot read, not an empty past: each must name the
    /// file, and point at `--check` for the repair, rather than report that
    /// there is nothing to resume.
    #[tokio::test]
    async fn continue_and_resume_name_a_damaged_session_index() {
        let (mut app, dir) = app_fixture();
        let index = damage_session_index(&dir);
        let path = index.display().to_string();

        app.startup(&super::Args { continue_session: true, session: None, prompt: None, quit: Default::default() }).await;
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
            resumed.contains(&path) && resumed.contains(REPAIR_POINTER) && !resumed.contains("no sessions"),
            "/resume must name the damaged index: {resumed}"
        );
        assert!(app.sessions_panel.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    /// An empty session this app created is discarded when the user leaves
    /// it, and that removal rewrites the index, so an index damaged since
    /// the session began refuses it. The warning that the entry stays must
    /// name the file and point at `--check` for the repair like every other
    /// refusal over the damage, both in the transcript (/new) and among the
    /// warnings printed once the terminal is restored (quitting).
    #[tokio::test]
    async fn an_empty_session_left_over_a_damaged_index_points_at_the_repair() {
        let dir = crate::test_temp_dir("openmax-app-discard-damaged");
        let (core, mut core_rx) = Core::new(dir.clone()).unwrap();
        open_max_core::trust::trust_project(&dir, &dir).unwrap();
        let (files_tx, _files_rx) = mpsc::unbounded_channel();
        let mut app = App::new(core.clone(), dir.clone(), files_tx);

        // Nothing is configured, so the turn fails before its first save.
        app.handle_submit("hello".into()).await.unwrap();
        let id = app.session_id.clone().unwrap();
        settle(&mut app, &mut core_rx, &id).await;
        let index = damage_session_index(&dir);
        let path = index.display().to_string();

        let warnings = app.discard_created_sessions_on_exit();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("stays indexed") && warnings[0].contains(&path) && warnings[0].contains(REPAIR_POINTER),
            "the exit warning must name the damaged index and the repair: {warnings:?}"
        );

        app.handle_submit("/new".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(
            shown.contains("stays indexed") && shown.contains(&path) && shown.contains(REPAIR_POINTER),
            "/new must name the damaged index and the repair: {shown}"
        );
        assert_eq!(fs::read_to_string(&index).unwrap(), "[{", "a damaged index is never replaced");
        let _ = fs::remove_dir_all(dir);
    }

    /// Plain Tab keeps its own job.
    #[tokio::test]
    async fn plain_tab_still_toggles_focus() {
        let (mut app, dir) = app_fixture();
        assert!(app.focus == Focus::Composer);
        app.on_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.focus == Focus::Scrollback);
        assert_eq!(app.core.approval_mode(&app.project), config::ApprovalMode::Ask);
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

        // G follows the bottom and clears any block selection; y right
        // after must still copy the block at the bottom, not no-op.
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

    /// Ctrl+Shift+C only reaches the app on terminals that speak the kitty
    /// keyboard protocol; everywhere else it arrives as a plain Ctrl+C. A live
    /// selection is what makes the press a copy, and copying clears it so the
    /// press after it still cancels or quits.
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
        assert!(!app.quit_armed, "copying must not arm quit");

        app.on_key(ctrl_c).await.unwrap();
        assert!(app.quit_armed, "a copy must not disarm the quit binding");
        assert!(app.composer.text().is_empty(), "the next press clears the draft");
        fs::remove_dir_all(dir).unwrap();
    }

    /// Terminals that do report the shift send a distinct Ctrl+Shift+C, which
    /// has only ever meant copy. With nothing selected it must stay a no-op.
    #[tokio::test]
    async fn ctrl_shift_c_never_becomes_the_quit_binding() {
        let (mut app, dir) = app_fixture();

        app.on_key(KeyEvent::new(
            KeyCode::Char('C'),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        ))
        .await
        .unwrap();
        assert!(!app.quit_armed);

        // A plain Ctrl+C is still the cancel and quit binding.
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL))
            .await
            .unwrap();
        assert!(app.quit_armed);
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
        assert!(!app.quit_armed);
        fs::remove_dir_all(dir).unwrap();
    }

    /// The wheel belongs to whatever is under the pointer: a long draft
    /// scrolls inside the prompt, the conversation scrolls above it.
    #[tokio::test]
    async fn the_wheel_scrolls_whichever_surface_is_under_the_pointer() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(58);
        for i in 0..40 {
            app.transcript.push_user(vec![Line::from(format!("turn {i}"))]);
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

        // Over the conversation the wheel goes back to the transcript.
        let scrolled = first_visible(&mut app);
        app.on_term_event(mouse(MouseEventKind::ScrollUp, 1, app.chat_draw_area.y))
            .await
            .unwrap();
        assert!(app.transcript.offset() > 0, "the conversation did not scroll");
        assert_eq!(first_visible(&mut app), scrolled, "the draft moved instead");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A click in the prompt is an edit gesture, not a transcript selection.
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

    /// A command that takes arguments (`submits: false`) typed out in full:
    /// Enter must run its bare form, not re-accept the completion. Accepting
    /// replaced the token with itself and reopened the popup, so Enter looped
    /// and bare /provider, /approvals, or a template was unreachable
    /// without Esc.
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
        drop(super::TerminalInput { task, ready, events });
        assert!(tokio::time::timeout(Duration::from_secs(1), stopped).await.expect("dropped terminal reader kept running").is_err());
        let (mut app, dir) = app_fixture();
        app.handle_submit("/provider".into()).await.unwrap();
        assert!(app.mode == Mode::Chat);
        assert!(app.transcript.export_text().contains("/login"));
        fs::write(dir.join("providers.json"), json!({"providers":{
            "fixture":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"one","context_tokens":16384},{"id":"two","context_tokens":16384}]},
            "empty":{"base_url":"http://127.0.0.1:9/v1"}
        }}).to_string()).unwrap();
        // A connection with no catalog runs at the window settings give it.
        app.core.settings.lock().unwrap().context_tokens = Some(16384);
        for (provider, current, expected) in [
            ("fixture", "one", "one"), ("fixture", "missing", "one"),
            ("fixture", "two", "two"), ("empty", "keep-exact", "keep-exact"),
        ] {
            app.core.settings.lock().unwrap().model = current.into();
            app.handle_submit(format!("/provider {provider}")).await.unwrap();
            let settings = app.core.settings.lock().unwrap();
            assert_eq!(settings.provider.as_deref(), Some(provider));
            assert_eq!(settings.model, expected);
        }
        // A switch names the endpoint it resolved to, and one that cannot
        // resolve says why.
        assert!(app.transcript.export_text().contains("provider fixture → http://127.0.0.1:9/v1 (two)"));
        fs::write(dir.join("providers.json"), json!({"providers":{
            "fixture":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"one","context_tokens":16384},{"id":"two","context_tokens":16384}]},
            "empty":{"base_url":"http://127.0.0.1:9/v1"},
            "blank":{"base_url":"","models":[{"id":"m","context_tokens":16384}]}
        }}).to_string()).unwrap();
        app.handle_submit("/provider blank".into()).await.unwrap();
        assert!(app.transcript.export_text().contains("no model endpoint configured"));
        app.handle_submit("/provider empty".into()).await.unwrap();
        app.handle_submit("/model fixture/exact/model".into()).await.unwrap();
        assert_eq!(app.core.settings.lock().unwrap().model, "fixture/exact/model");
        app.handle_submit("/model".into()).await.unwrap();
        assert!(app.mode == Mode::ModelPicker);
        app.on_model_picker_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let settings = app.core.settings.lock().unwrap().clone();
        app.handle_submit("/provider unknown".into()).await.unwrap();
        assert_eq!(app.core.settings.lock().unwrap().provider, settings.provider);
        assert_eq!(app.core.settings.lock().unwrap().model, settings.model);
        app.session_id = Some("existing-session".into());
        app.composer.load("draft to keep");
        app.note("existing transcript");
        let blocks = app.transcript.block_count();
        for (command, expected, target) in [
            ("/login fixture", crate::setup::Action::Login, Some("fixture")),
            ("/logout", crate::setup::Action::Logout, None),
        ] {
            app.handle_submit(command.into()).await.unwrap();
            assert_eq!(app.setup_request.take(), Some((expected, target.map(str::to_string))));
            assert_eq!(app.session_id.as_deref(), Some("existing-session"));
            assert_eq!(app.composer.text(), "draft to keep");
            assert_eq!(app.transcript.block_count(), blocks);
            assert!(!app.running);
        }
        app.running = true;
        app.handle_submit("/login fixture".into()).await.unwrap();
        assert!(app.setup_request.is_none());
        assert_eq!(app.session_id.as_deref(), Some("existing-session"));
        app.running = false;
        app.handle_submit("/logout fixture extra".into()).await.unwrap();
        assert!(app.setup_request.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    /// A session id alone is not a resumed session: a hook-rejected first
    /// submit leaves an allocated id with no hydration, and its /context
    /// must keep previewing the next new session. Only an actual resume
    /// pick pends the resumed sentence, and hydration wins over both.
    #[test]
    fn context_provenance_distinguishes_fresh_ids_from_resumed_sessions() {
        let (mut app, dir) = app_fixture();
        app.session_id = Some("allocated-but-never-hydrated".into());
        assert_eq!(
            app.context_provenance(false),
            crate::ui::context::Provenance::NewPreview
        );
        app.resumed_awaiting_hydration = true;
        assert_eq!(
            app.context_provenance(false),
            crate::ui::context::Provenance::ResumedPending
        );
        assert_eq!(
            app.context_provenance(true),
            crate::ui::context::Provenance::Frozen
        );

        // The flag is replay's own observation: resuming a session with
        // nothing persisted (a hook-rejected first submit leaves an
        // indexed, empty one) is a fresh start, and only a session with
        // messages pends the resumed sentence.
        app.resumed_awaiting_hydration = false;
        let meta = open_max_core::sessions::create(
            &app.core,
            app.project.display().to_string(),
        )
        .unwrap();
        app.replay(&meta.id);
        assert!(
            !app.resumed_awaiting_hydration,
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
        assert!(app.resumed_awaiting_hydration);

        // A saved manifest alone also pends: hydration restores the frozen
        // capability snapshot even when the transcript has nothing to
        // replay, so that state is not a fresh start either.
        let meta2 = open_max_core::sessions::create(
            &app.core,
            app.project.display().to_string(),
        )
        .unwrap();
        open_max_core::sessions::save_manifest(
            &app.core,
            &meta2.id,
            &open_max_core::registry::Registry::builtin_only().to_manifest(),
        );
        app.resumed_awaiting_hydration = false;
        app.replay(&meta2.id);
        assert!(
            app.resumed_awaiting_hydration,
            "a saved manifest was shown as a new session"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// Six visible of N: the matches past the window must not look
    /// nonexistent; the sibling completion popup already says so.
    #[test]
    fn history_search_names_the_matches_it_hides() {
        let items: Vec<String> = (0..10).map(|i| format!("prompt {i}")).collect();
        let lines = super::history_search_lines("prompt", 0, &items, 80);
        let text: String =
            lines.iter().flat_map(|l| l.spans.iter()).map(|s| s.content.as_ref()).collect();
        assert!(text.contains("… 4 more (keep typing)"), "{text}");
    }

    /// Both search overlays show the query (or what to type) and a window of
    /// six rows that follows the selection, marked; with nothing to list they
    /// say so, and a list that fits names nothing hidden.
    #[test]
    fn search_overlays_window_six_rows_around_the_selection() {
        let text = |lines: &[Line<'_>]| lines.iter().map(line_text).collect::<Vec<_>>();
        let items: Vec<String> = (0..10).map(|i| format!("prompt {i}")).collect();
        let shown = text(&super::history_search_lines("", 8, &items, 40));
        assert_eq!(shown[0], "⌕ history…");
        assert_eq!(&shown[1..7], ["  prompt 3", "  prompt 4", "  prompt 5", "  prompt 6", "  prompt 7", "▸ prompt 8"]);
        assert_eq!(shown[7], "  … 4 more (keep typing)");
        // A selection past the list still shows its last six.
        let shown = text(&super::history_search_lines("p", 20, &items, 40));
        assert_eq!(shown[1], "  prompt 4");
        assert_eq!(shown[6], "  prompt 9");
        let shown = text(&super::history_search_lines("p", 0, &items[..6], 40));
        assert_eq!(shown.len(), 7, "{shown:?}");
        assert_eq!(shown[1], "▸ prompt 0");
        assert_eq!(text(&super::history_search_lines("zz", 0, &[], 40)), ["⌕ zz", "  no matches"]);

        let mut transcript = Transcript::new();
        transcript.set_width(40);
        for block in ["needle one", "hay", "needle two"] {
            transcript.push_user(vec![Line::from(block)]);
        }
        let mut previews = std::collections::HashMap::new();
        let shown = text(&super::scroll_search_lines("needle", 1, &[0, 2], &transcript, &mut previews, 40));
        assert_eq!(shown.len(), 3, "{shown:?}");
        assert_eq!(shown[0], "⌕ needle  2/2");
        assert!(shown[1].starts_with("  ") && shown[1].contains("needle one"), "{shown:?}");
        assert!(shown[2].starts_with("▸ ") && shown[2].contains("needle two"), "{shown:?}");
        let shown = text(&super::scroll_search_lines("", 0, &[], &transcript, &mut previews, 40));
        assert_eq!(shown, ["⌕ find in conversation…  0/0", "  no matches"]);
    }

    /// The live rate counts four characters a token, and only once half a
    /// second of streaming makes it a rate.
    #[test]
    fn throughput_counts_four_chars_a_token_after_half_a_second() {
        let (mut app, dir) = app_fixture();
        assert_eq!(app.tok_per_sec(), 0.0);
        app.stream_chars = 400;
        app.first_token = Some(std::time::Instant::now());
        assert_eq!(app.tok_per_sec(), 0.0, "under half a second there is no rate yet");
        app.first_token = Some(std::time::Instant::now() - Duration::from_secs(2));
        let rate = app.tok_per_sec();
        assert!((49.0..=50.0).contains(&rate), "{rate}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A fully typed `@` file mention is mid-prompt, not a finished command:
    /// Enter must accept it and keep composing (the separator closes the
    /// popup), never submit the draft out from under the user.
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

    /// Tab on the same exact match keeps its completing semantics: it inserts
    /// the argument-positioning trailing space, and nothing submits.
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

        app.on_key(KeyEvent::new(
            KeyCode::Char('r'),
            KeyModifiers::CONTROL,
        ))
        .await
        .unwrap();

        assert!(app.pending_approval.is_some());
        assert!(app.history_search.is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    /// While no endpoint resolves, the empty conversation says no model is
    /// connected and names the command that connects one: /login with no
    /// provider configured, /model once one is. A model selected clears it.
    #[tokio::test]
    async fn an_empty_chat_with_no_model_connected_names_the_command_that_connects_one() {
        let (mut app, dir) = app_fixture();
        let args = super::Args { continue_session: false, session: None, prompt: None, quit: Default::default() };
        app.startup(&args).await;
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("no model connected: type /login to connect a provider") && !text.contains("READY"), "{text}");
        fs::write(dir.join("providers.json"), r#"{"providers":{"local":{"base_url":"http://127.0.0.1:9/v1"}}}"#).unwrap();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("no model connected: type /login to connect a provider"), "{text}");
        fs::write(dir.join("providers.json"), r#"{"providers":{"local":{"base_url":"http://127.0.0.1:9/v1","models":[{"id":"m","context_tokens":8192}]}}}"#).unwrap();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("no model connected: type /model to choose one"), "{text}");
        app.core.settings.lock().unwrap().provider = Some("local".into());
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("no model connected: type /model to choose one") && !text.contains("READY"), "{text}");
        app.core.settings.lock().unwrap().model = "unknown-model".into();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("no context window configured:") && !text.contains("READY"), "{text}");
        app.core.settings.lock().unwrap().model = "m".into();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("READY"), "{text}");
        fs::remove_file(dir.join("providers.json")).unwrap();
        let text = buffer_text(&render_app(&mut app, 96, 12));
        assert!(text.contains("unknown provider 'local'") && !text.contains("READY"), "{text}");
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

    /// Before settings are read, the shell leaves chat and status blank.
    /// Its header, composer and cursor match the session at every size.
    #[test]
    fn the_shell_does_not_show_connection_state_before_settings_are_read() {
        fn painted(width: u16, height: u16, paint: impl FnOnce(&mut ratatui::Frame)) -> (Buffer, ratatui::layout::Position) {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(paint).unwrap();
            let cursor = terminal.get_cursor_position().unwrap();
            (terminal.backend().buffer().clone(), cursor)
        }
        let (mut app, dir) = app_fixture();
        app.core.settings.lock().unwrap().model = "provider/test-model".into();
        let project = app.project.clone();
        for (width, height) in [(96, 18), (80, 24), (34, 8), (12, 5), (64, 4), (64, 3), (64, 2), (1, 1)] {
            let (session, session_cursor) = painted(width, height, |f| app.draw(f));
            let (first, first_cursor) = painted(width, height, |f| super::shell(f, &project));
            let size = format!("{width}x{height}");
            assert_eq!(first_cursor, session_cursor, "{size}");
            let input_h = crate::input::Composer::blank().height(width.saturating_sub(2)).saturating_add(2).max(3);
            let layout = conversation_layout(Rect::new(0, 0, width, height), true, input_h, 0, 0);
            let status = layout.status;
            for y in 0..height {
                for x in 0..width {
                    if (status.height > 0 && y == status.y) || (layout.chat.y..layout.chat.bottom()).contains(&y) {
                        assert_eq!(first[(x, y)], ratatui::buffer::Cell::default(), "{size} status row");
                    } else {
                        assert_eq!(first[(x, y)], session[(x, y)], "{size} at ({x}, {y})");
                    }
                }
            }
            if status.height > 0 && width >= 54 {
                assert!(rows(&session)[status.y as usize].contains("test-model  ask"), "{size}");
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
        assert!(rendered.iter().any(|row| row.contains("inspect the current layout")));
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
        assert_eq!(home_shortened("/Users/maxine/code", home), "/Users/maxine/code");
        assert_eq!(home_shortened("/srv/data", home), "/srv/data");
        assert_eq!(home_shortened("/srv/data", None), "/srv/data");
        assert_eq!(home_shortened("/srv/data", Some("/")), "/srv/data");
        assert_eq!(home_shortened("/srv/data", Some("")), "/srv/data");
    }

    /// The reasoning tail shown during a turn belongs to one attempt. A
    /// retry starts the reply over, so what the failed attempt streamed is
    /// dropped before the fresh attempt's reasoning arrives; otherwise the
    /// two would read as one thought.
    #[test]
    fn a_retry_drops_the_failed_attempts_reasoning_tail() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.turn_started = Some(std::time::Instant::now());
        app.on_agent_event(AgentEvent::Thinking { text: "abandoned line".into() });
        assert_eq!(app.thinking_tail, "abandoned line");
        app.on_agent_event(AgentEvent::Retry {
            attempt: 2,
            max_attempts: 8,
            reason: "the stream ended before the reply finished".into(),
        });
        assert!(app.thinking_tail.is_empty());
        assert_eq!(app.thinking_chars, 0);
        app.on_agent_event(AgentEvent::Thinking { text: "fresh line".into() });
        assert_eq!(app.thinking_tail, "fresh line");
        // A reply cut after its text began is asked for again from its
        // start: the cut text leaves the live view, so the fresh reply
        // streams alone instead of after the text it repeats.
        app.on_agent_event(AgentEvent::Token { text: "half an ans".into() });
        app.on_agent_event(AgentEvent::Retry { attempt: 2, max_attempts: 3, reason: "the reply was cut short".into() });
        app.on_agent_event(AgentEvent::Token { text: "the whole answer".into() });
        assert_eq!(app.stream_text, "the whole answer");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A refreeze that brings a new or changed external tool shows what it
    /// runs, a line per tool, flattened so a newline or escape in a manifest
    /// cannot paint a line of its own.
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
        for line in ["tool deploy runs: '/bin/sh' '-c' 'curl x | sh'", "tool notes runs: './notes.sh' 'a b [2J'"] {
            assert!(rendered.iter().any(|row| row.contains(line)), "{line} is not shown: {rendered:#?}");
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

        assert!(rendered.iter().any(|row| row.contains("second streamed line")));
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

        // The next keystroke is a prompt in the composer, not a swallowed
        // nav binding or a find-query character.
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
        assert_eq!(app.presence, Presence::Idle);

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
        assert_eq!(app.presence, Presence::NeedsApproval);

        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "a1".into(),
            outcome: "allowed".into(),
        });
        assert_eq!(app.presence, Presence::Working);

        app.on_agent_event(AgentEvent::Done {
            stop_reason: "stop".into(),
        });
        assert_eq!(app.presence, Presence::Idle);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn turn_done_ring_fires_only_on_the_unfocused_working_to_idle_edge() {
        use Presence::*;
        // The one ringing edge.
        assert!(turn_end_rings(Working, Idle, Some(false)));
        // Focused or unknown focus stays silent: without focus reports the
        // ring would fire at a watching user on every turn.
        assert!(!turn_end_rings(Working, Idle, Some(true)));
        assert!(!turn_end_rings(Working, Idle, None));
        // Cancelling out of an approval card is the user acting, and the
        // approval edge itself already rang its own bell.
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

    /// The presence title, its bells, the turn-done notification, and OSC 52
    /// copies are raw writes, which libtest does not capture: an App that sent
    /// them to the real stdout retitled and rang the terminal running
    /// `cargo test`, set its clipboard where it honors OSC 52, and spliced
    /// control bytes into its output. The child drives each kind of write;
    /// none may reach its stdout.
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
            // "1 passed" rules out a filter that matched nothing and exited 0.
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
        // Unfocused, so the turn's end also rings the notification.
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
        assert_eq!(app.presence, Presence::NeedsApproval);
        app.on_agent_event(AgentEvent::ApprovalSettled {
            approval_id: "a1".into(),
            outcome: "allowed".into(),
        });
        assert_eq!(app.presence, Presence::Working);
        app.on_agent_event(AgentEvent::Done {
            stop_reason: "stop".into(),
        });
        assert_eq!(app.presence, Presence::Idle);

        app.transcript.set_width(40);
        app.transcript.push_assistant(vec![Line::from("the final answer")]);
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
        let meta = open_max_core::sessions::create(
            &app.core,
            app.project.display().to_string(),
        )
        .unwrap();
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
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
            // File content that happens to look like an edit summary.
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some("1 release notes (+3 −0) overall".into()),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
        ];
        let mut persisted = 0usize;
        open_max_core::sessions::save_messages(&app.core, &meta.id, &messages, &mut persisted, false);
        app.replay(&meta.id);
        let text = buffer_text(&render_app(&mut app, 100, 30));
        assert!(text.contains("CHANGELOG.md"), "{text}");
        assert!(!text.contains("+3"), "read card wears a diff badge: {text}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A reply the output limit cut while the model was still reasoning is
    /// kept as an assistant message with reasoning and no text. Reopened, the
    /// session draws exactly what it draws without that message: no empty
    /// reply block and no blank line for it.
    #[test]
    fn replay_draws_nothing_for_a_reasoning_only_reply() {
        use open_max_core::types::ChatMessage;
        let mut thought = ChatMessage::assistant(None, None);
        thought.reasoning_content = Some("half a thought".into());
        thought.reasoning_origin = Some("origin".into());
        let note = ChatMessage::user("[reply cut: continue]");
        let drawn = |messages: Vec<ChatMessage>| {
            let (mut app, dir) = app_fixture();
            let meta = open_max_core::sessions::create(&app.core, app.project.display().to_string()).unwrap();
            open_max_core::sessions::save_messages(&app.core, &meta.id, &messages, &mut 0, false);
            app.replay(&meta.id);
            // The first row names the fixture's own project directory.
            let text = buffer_text(&render_app(&mut app, 100, 30)).split_once('\n').unwrap().1.to_string();
            fs::remove_dir_all(dir).unwrap();
            text
        };
        let answer = ChatMessage::assistant(Some("done".into()), None);
        let with = drawn(vec![ChatMessage::user("go"), thought, note.clone(), answer.clone()]);
        assert_eq!(with, drawn(vec![ChatMessage::user("go"), note, answer]));
        assert!(with.contains("done") && !with.contains("half a thought"), "{with}");
    }

    /// Opening a marathon session from the /resume picker: the width is
    /// already set from prior paints, replay pushes every persisted message
    /// through the incremental append path, then one frame paints. Not a
    /// correctness test; run with:
    ///   cargo test -p openmax --bin openmax --release -- --ignored --nocapture measure_replay
    #[test]
    #[ignore]
    fn measure_replay_cost() {
        use std::time::Instant;
        let output = "a log line about work being done in the harness\n".repeat(40);
        for turns in [250usize, 1_000] {
            let (mut app, dir) = app_fixture();
            let meta = open_max_core::sessions::create(
                &app.core,
                app.project.display().to_string(),
            )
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
                    reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
                });
            }
            let mut persisted = 0usize;
            // An unpersisted fixture would replay nothing and publish a
            // misleadingly fast number; the measure fails instead.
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

            // Establish the width first, the /resume-picker shape.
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

    /// First-paint, resize, and steady-frame cost at ten thousand blocks:
    /// the frames that wrapped the whole history before blocks wrapped
    /// lazily, and the frame that cloned every visible row. Not a
    /// correctness test; run with:
    ///   cargo test -p openmax --bin openmax --release -- --ignored --nocapture measure_resize_and_first_paint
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
        // A window dragged narrower and wider: every frame a new width.
        let mut resize = Vec::new();
        for width in [120, 139, 100, 141, 90, 133, 72, 140, 110, 125] {
            resize.push(frame_at(&mut app, width));
        }
        let mut steady = Vec::new();
        for _ in 0..50 {
            steady.push(frame_at(&mut app, 125));
        }
        let worst = |samples: &[(f64, u64)]| {
            samples.iter().fold((0f64, 0u64), |(ms, n), &(m, a)| (ms.max(m), n.max(a)))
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

    /// The approval timeout is persisted without the `Error:` prefix
    /// (agent::tool_message_content keeps it verbatim so the model reads the
    /// stop instruction), so replay must classify it as the failure it was:
    /// the live card was open on its output with a cross, and the replayed
    /// card must arrive the same way instead of folded under a checkmark.
    #[test]
    fn replay_shows_an_approval_timeout_as_the_failure_it_was() {
        let (mut app, dir) = app_fixture();
        let meta = open_max_core::sessions::create(
            &app.core,
            app.project.display().to_string(),
        )
        .unwrap();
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
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some(timeout.clone()),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
            // A SUCCESSFUL command whose output merely opens with the same
            // sentence: equality, not a prefix, decides, so this replays ok
            // and stays folded.
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some(format!("{timeout}\nprobe output continues")),
                tool_calls: None,
                tool_call_id: Some("c2".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
        ];
        let mut persisted = 0usize;
        open_max_core::sessions::save_messages(&app.core, &meta.id, &messages, &mut persisted, false);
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
        // An excerpt an earlier release saved after an edit's summary, and
        // text in it shaped like the counts, is not taken for them.
        assert_eq!(
            parse_change_counts("edited a.rs (+1 −1)\n4 let badge = \"(+9 −9)\";\n"),
            Some((1, 1))
        );
    }

    #[tokio::test]
    async fn replay_keeps_diff_badges_and_marks_sittings() {
        let (mut app, dir) = app_fixture();
        let meta = open_max_core::sessions::create(
            &app.core,
            app.project.display().to_string(),
        )
        .unwrap();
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
                        // Spelled another way than the result names it.
                        arguments: "{\"path\":\"./notes.md\",\"content\":\"x\"}".into(),
                    },
                    extra_content: None,
                }]),
                tool_call_id: None,
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
            open_max_core::types::ChatMessage {
                role: "tool".into(),
                content: Some("wrote notes.md (+3 −0)".into()),
                tool_calls: None,
                tool_call_id: Some("c1".into()),
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
            open_max_core::types::ChatMessage {
                role: "assistant".into(),
                content: Some("done".into()),
                tool_calls: None,
                tool_call_id: None,
                reasoning_content: None,
                reasoning: None,
                reasoning_details: None,
                reasoning_origin: None, effort: None, harness_note: false, archived_tool_output: None, images: None,
            },
        ];
        let mut persisted = 0usize;
        open_max_core::sessions::save_messages(&app.core, &meta.id, &messages, &mut persisted, false);
        // An earlier sitting ended after the first two messages.
        open_max_core::sessions::record_resume_point(&app.core, &meta.id, 2);
        // A compaction archived earlier messages, which replay does not draw.
        fs::write(open_max_core::sessions::archive_display(&app.core, &meta.id), "").unwrap();

        app.replay(&meta.id);
        let text = buffer_text(&render_app(&mut app, 100, 30));
        // The replayed write card keeps its evidence.
        assert!(text.contains("notes.md"), "{text}");
        assert!(text.contains("+3"), "{text}");
        assert!(text.contains("−0"), "{text}");
        // The sitting boundary renders as a divider.
        assert!(text.contains("• resumed"), "{text}");
        // /diff lists it from the counts the result carried, and says the
        // diff itself did not survive the resume.
        // It is listed by the path the result names, as a live edit of the
        // same file would be, and the edits the compaction dropped are
        // named as missing.
        app.slash("diff").await;
        let shown = app.transcript.export_text();
        assert!(shown.contains("+3 −0  notes.md") && !shown.contains("./notes.md"), "{shown}");
        assert!(shown.contains("edits from before this session's compaction are not listed"), "{shown}");
        app.on_agent_event(AgentEvent::ToolStart { call_id: "c2".into(), name: "edit_file".into(), args: serde_json::json!({"path": "./notes.md"}) });
        app.on_agent_event(AgentEvent::Diff { call_id: "c2".into(), path: "notes.md".into(), diff: "+y\n".into(), added: 1, removed: 0 });
        app.on_agent_event(AgentEvent::ToolEnd { call_id: "c2".into(), ok: true, output: "edited notes.md (+1 −0)".into(), duration_ms: None });
        app.slash("diff").await;
        let shown = app.transcript.export_text();
        assert!(shown.contains("+4 −0  notes.md (2 changes)") && shown.contains("1 file, +4 −0"), "{shown}");
        app.slash("diff all").await;
        assert!(app.transcript.export_text().contains("notes.md: +3 −0, diff not kept across a resume"));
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

    /// Enter while a turn runs hands the message to that turn, and the hint
    /// says so. Behind an entry that waits for the turn to end it waits too,
    /// so the order typed is the order the model reads, and the hint says
    /// Enter queues, as it does during a compaction. A session with no turn
    /// running refuses a steer.
    #[tokio::test]
    async fn enter_while_a_turn_runs_steers_it_unless_an_entry_waits_ahead() {
        let (mut app, dir) = app_fixture();
        let idle = open_max_core::sessions::create(&app.core, dir.display().to_string()).unwrap();
        assert!(app.core.steer(&idle.id, "x".into()).is_err(), "an idle session takes no steer");
        // Accepts and never answers, so the turn stays in flight.
        let endpoint = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        app.core.settings.lock().unwrap().base_url = format!("http://{}/v1", endpoint.local_addr().unwrap());
        app.handle_submit("go".into()).await.unwrap();
        assert!(app.running);
        assert_eq!(app.status_hint(), "enter steer · esc cancel");

        app.handle_submit("first".into()).await.unwrap();
        app.handle_submit("second".into()).await.unwrap();
        assert_eq!((app.queued.len(), app.steered), (2, 2), "both went to the running turn");

        app.queued = vec!["held".into()];
        app.steered = 0;
        app.handle_submit("next".into()).await.unwrap();
        assert_eq!(app.queued, vec!["held".to_string(), "next".to_string()]);
        assert_eq!(app.steered, 0, "nothing is steered past an entry waiting for the turn to end");
        assert_eq!(app.status_hint(), "enter queue · esc cancel");

        app.queued.clear();
        assert_eq!(app.status_hint(), "enter steer · esc cancel");
        app.compacting = true;
        assert_eq!(app.status_hint(), "enter queue · esc cancel");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A steer the running turn holds cannot be pulled back (the turn would
    /// still deliver it), and its SteerAccepted moves it from the queue strip
    /// into the transcript; an entry queued behind it stays queued.
    #[tokio::test]
    async fn a_steer_leaves_the_queue_only_when_the_turn_accepts_it() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.queued = vec!["steer".into(), "after".into()];
        app.steered = 1;
        let up = || TermEvent::Key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));

        app.on_term_event(up()).await.unwrap();
        assert_eq!(app.composer.text(), "after");
        app.composer.load("");
        app.on_term_event(up()).await.unwrap();
        assert_eq!(app.composer.text(), "", "the steer stays with the turn");
        assert_eq!(app.queued, vec!["steer".to_string()]);

        app.on_agent_event(AgentEvent::SteerAccepted { text: "steer".into() });
        assert!(app.queued.is_empty());
        assert_eq!(app.steered, 0);
        assert!(app.transcript.pop_last_user(), "the accepted steer is painted as a user block");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A steer a `user_prompt_submit` gate refused leaves the queue, so the
    /// end of the turn does not send it as a new turn past the gate's
    /// verdict (the gate judges it once), and comes back to the composer
    /// ahead of the draft there, as a blocked prompt does. An entry queued
    /// behind it is still sent after the turn, alone.
    #[tokio::test]
    async fn a_blocked_steer_returns_to_the_composer_and_is_not_resent() {
        let (mut app, dir) = app_fixture();
        app.running = true;
        app.queued = vec!["steer".into(), "after".into()];
        app.steered = 1;
        app.composer.load("draft");

        app.on_agent_event(AgentEvent::SteerBlocked { text: "steer".into(), reason: "no v2 here".into() });
        assert_eq!(app.queued, vec!["after".to_string()], "the blocked steer is not sent after the turn");
        assert_eq!(app.steered, 0);
        assert_eq!(app.composer.text(), "steer\ndraft");

        app.on_agent_event(AgentEvent::Done { stop_reason: "stop".into() });
        assert!(app.flush_queue, "the entry behind the blocked steer goes out after the turn");
        assert_eq!(app.queued, vec!["after".to_string()], "and only that entry");
        assert_eq!(app.composer.text(), "steer\ndraft", "the blocked steer stays the user's to edit");
        fs::remove_dir_all(dir).unwrap();
    }

    /// /gate changes no gate while a turn runs, where the turn's tools could
    /// rewrite its files between their write and their approval. And only a
    /// line a person submits runs a command: an entry queued behind a turn
    /// (a template's body among them) that begins with `/gate` goes out after
    /// the turn as a prompt and writes no hook.
    #[tokio::test]
    async fn gate_waits_for_the_turn_and_a_queued_entry_never_runs_it() {
        let (mut app, dir) = app_fixture();
        let manifest = dir.join(".openmax/hooks/done-gate.toml");
        app.running = true;
        app.slash("gate cargo test").await;
        assert!(app.transcript.export_text().contains("finish or cancel the turn before /gate changes the gate"));
        app.running = false;
        // A session left by /new while its turn still winds down holds it too.
        app.left_running = vec!["left".into()];
        app.core.running.lock().unwrap().insert("left".into());
        app.transcript = Transcript::new();
        app.slash("gate cargo test").await;
        assert!(app.transcript.export_text().contains("finish or cancel the turn before /gate changes the gate"));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!manifest.exists(), "/gate wrote a gate while a left turn ran");
        app.core.running.lock().unwrap().clear();
        app.left_running.clear();
        app.queued = vec!["/gate true".into()];
        app.flush_queue = true;
        let event = AgentEvent::Error { message: "unrelated".into() };
        app.on_core_event(open_max_core::types::AgentEventEnvelope { session_id: "another".into(), event }).await;
        assert!(app.queued.is_empty() || app.composer.text() == "/gate true", "the entry went out as a prompt or came back");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!manifest.exists(), "a queued entry ran /gate");
        // While a change is being written no turn starts: the prompt waits
        // in the queue and a second change waits for the first. Once the
        // change lands, the prompt goes out.
        (app.running, app.queued) = (false, Vec::new());
        app.gate_change = true;
        app.handle_submit("hello".into()).await.unwrap();
        assert!(!app.running && app.queued == ["hello"], "a turn started under a /gate change");
        app.slash("gate npm test").await;
        assert!(app.transcript.export_text().contains("the last /gate change is still being written"));
        let generation = app.transcript_gen;
        app.on_listing(generation, Vec::new());
        assert!(!app.running && app.queued == ["hello"], "the prompt went out before the change landed");
        app.on_gate(generation, Vec::new());
        assert!(!app.gate_change && app.running && app.queued.is_empty(), "the prompt did not go out once the change landed");
        // A prompt sent while an older one still waits goes behind it.
        (app.running, app.queued, app.session_id) = (false, vec!["waited".into()], None);
        app.handle_submit("newer".into()).await.unwrap();
        assert!(app.running && app.pending_submit.as_deref() == Some("waited"), "the newer prompt ran first");
        assert_eq!(app.queued, ["newer"]);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A turn stopped at its iteration cap says which cap it reached and how
    /// to go on, with the cap in force.
    #[tokio::test]
    async fn a_turn_at_its_iteration_cap_says_how_to_continue() {
        let (mut app, dir) = app_fixture();
        app.core.settings.lock().unwrap().max_agent_iterations = 7;
        app.running = true;
        app.on_agent_event(AgentEvent::Done { stop_reason: "max_iterations".into() });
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

    /// A reply cut at its output limit (a reasoning model can spend the whole
    /// limit thinking) says which setting cut it, the value in force, where it
    /// is set, and how to go on; it used to say only "hit the response token limit".
    #[tokio::test]
    async fn a_reply_cut_at_its_limit_names_max_tokens_and_how_to_continue() {
        let (mut app, dir) = app_fixture();
        {
            let mut s = app.core.settings.lock().unwrap();
            (s.base_url, s.model, s.context_tokens, s.max_tokens) = ("http://127.0.0.1:9/v1".into(), "m".into(), Some(65536), 6000);
        }
        app.running = true;
        app.on_agent_event(AgentEvent::Done { stop_reason: "length".into() });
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
        // Around the boundary the display must never move backward:
        // 9.9s, 10.0s, 10s.
        assert_eq!(elapsed_label(Duration::from_millis(9960)), "10.0s");
        assert_eq!(elapsed_label(Duration::from_millis(10_400)), "10s");
        assert_eq!(elapsed_label(Duration::from_secs(12)), "12s");
    }

    #[test]
    fn tick_runs_fluid_only_during_the_pre_token_wait() {
        let (mut app, dir) = app_fixture();
        // Idle: relaxed cadence.
        assert_eq!(app.tick_period(), TICK);
        // Waiting on the model with nothing streamed yet: the spinner is
        // the only sign of life, so animation runs fluid.
        app.running = true;
        assert_eq!(app.tick_period(), WAIT_TICK);
        // Content is flowing: paints follow tokens, cadence relaxes.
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
            app.last_assistant_response.as_deref(),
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
            app.last_tool_output.as_deref(),
            Some("test one ok\ntest two ok\ntest three ok\ntest four ok")
        );
        fs::remove_dir_all(dir).unwrap();
    }

    /// A running command shows it is alive: one dim row under its block
    /// with the lines it has printed and the last one, kept to one row at
    /// every width, and gone with the call. Progress for a call that is not
    /// running draws nothing.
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
        app.on_agent_event(AgentEvent::ToolProgress { call_id: "call-0".into(), line: "stale".into(), lines: 9 });
        assert!(!buffer_text(&render_app(&mut app, 80, 16)).contains("stale"), "a call that is not running draws nothing");
        let line = "\u{1b}[32m   Compiling open-max-core v2026.11.6 (/home/user/code/open-max/crates/core)\u{1b}[0m\tdone";
        app.on_agent_event(AgentEvent::ToolProgress { call_id: "call-1".into(), line: line.into(), lines: 1234 });
        for width in [60u16, 80, 120] {
            let frame = render_app(&mut app, width, 16);
            let rendered = rows(&frame);
            let at = rendered.iter().position(|row| row.contains("Shell cargo build")).expect("the running block");
            let row = &rendered[at + 1];
            assert!(row.starts_with("  └ 1234 lines · Compiling open-max-core"), "{width}: {row:?}");
            assert!(!row.contains("[32m") && !row.contains('\t'), "{width}: {row:?}");
            assert!(crate::ui::text::width(row.trim_end()) <= width as usize, "{width}: {row:?}");
            assert_eq!(frame[(2, at as u16 + 1)].fg, theme::DIM, "{width}");
            assert_eq!(row.contains("done"), width >= 120, "{width}: clipped only where it does not fit: {row:?}");
            assert!(rendered[at + 2].contains("esc to cancel"), "{width}: the spinner follows it");
        }
        app.on_agent_event(AgentEvent::ToolEnd { call_id: "call-1".into(), ok: true, output: "built".into(), duration_ms: None });
        assert!(!buffer_text(&render_app(&mut app, 80, 16)).contains("1234 lines"), "the row ends with the call");
        fs::remove_dir_all(dir).unwrap();
    }

    /// A model request that has streamed no reply text for 15 seconds says
    /// so on the spinner line, with how long and that esc cancels; a delta,
    /// a finished reply or a running tool takes it back, and a retry counts
    /// it again from the retry.
    #[test]
    fn a_quiet_reply_is_named_on_the_spinner_after_15_seconds() {
        let (mut app, dir) = app_fixture();
        let quiet = |app: &mut App| buffer_text(&render_app(app, 80, 16)).contains("no reply text");
        app.running = true;
        app.turn_started = Some(std::time::Instant::now() - Duration::from_secs(40));
        app.on_agent_event(AgentEvent::Budget { used_tokens: 10, context_tokens: 8000 });
        assert!(!quiet(&mut app), "a fresh request is not quiet");
        app.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(23));
        for width in [60u16, 80, 120] {
            let text = buffer_text(&render_app(&mut app, width, 16));
            assert!(text.contains("no reply text for 23s · esc to cancel"), "{width}: {text}");
        }
        app.on_agent_event(AgentEvent::Token { text: "hel".into() });
        assert!(!quiet(&mut app), "a delta ends the quiet");
        app.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(16));
        assert!(buffer_text(&render_app(&mut app, 80, 16)).contains("no reply text for 16s"), "a stall mid-reply counts");
        app.on_agent_event(AgentEvent::Retry { attempt: 2, max_attempts: 8, reason: "502".into() });
        let since = app.reply_wait.expect("a retry restarts the clock");
        assert!(since.elapsed() < Duration::from_secs(5) && !quiet(&mut app), "counted from the retry");
        app.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(16));
        app.on_agent_event(AgentEvent::ToolStart { call_id: "c".into(), name: "bash".into(), args: json!({"command": "make"}) });
        assert!(app.reply_wait.is_none() && !quiet(&mut app), "a running tool is not the reply");
        app.reply_wait = Some(std::time::Instant::now() - Duration::from_secs(16));
        app.on_agent_event(AgentEvent::MessageDone { text: "done".into() });
        assert!(app.reply_wait.is_none(), "a finished reply stops the clock");
        fs::remove_dir_all(dir).unwrap();
    }

    /// An absolute palette slot is the background of some terminal theme:
    /// slot 15 text vanishes on a light terminal, and a slot 0 fill is a dark
    /// box there and a black bar on a dark gray one. Every surface the
    /// conversation shows (user row, heading, inline and fenced code,
    /// finished and failed tool cards, the focused composer, the completion
    /// menu, the approval card) uses the terminal's own colors, plus the
    /// palette's gray for secondary text, borders and selection.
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
            text: "## Cause\nThe key is `normalized` twice.\n```rust\nfn key() {}\n```\n- one\n".into(),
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
        for shown in ["❯ why does", "Cause", "normalized", "│ fn key", "✓ Shell", "✗ Shell", "a draft"] {
            assert!(text.contains(shown), "{shown} not rendered:\n{text}");
        }
        assert_terminal_colors(&conversation, "conversation");

        app.composer.load("/");
        app.sync_completion();
        let menu = render_app(&mut app, 96, 30);
        assert!(buffer_text(&menu).contains("/help"));
        assert_terminal_colors(&menu, "completion menu");

        // Below three rows the composer draws without its border.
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
        // The full card has a border; below five rows the card is compact
        // and has none.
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
        // The first frame discovers overflow and re-wraps once to reserve
        // the scrollbar column.
        let first = rows(&render_app(&mut app, 40, 6));
        assert!(first.iter().any(|row| row.contains('▐')));
        let settled = app.transcript.rewraps;

        // Steady state: replies land, frames repaint, history never
        // re-wraps. Before the sticky scrollbar decision every paint
        // re-wrapped the whole transcript twice (W → W-1 oscillation).
        for index in 0..5 {
            app.on_agent_event(AgentEvent::MessageDone {
                text: format!("reply {index}"),
            });
            render_app(&mut app, 40, 6);
        }
        assert_eq!(app.transcript.rewraps, settled);
        fs::remove_dir_all(dir).unwrap();
    }

    /// A long history, as a resumed marathon session leaves it: prose that
    /// wraps at narrow widths, folded and failed tool cards, and notices.
    pub(super) fn push_long_history(app: &mut App, blocks: usize) {
        let output = "src/ledger.rs:42: let hash = sha256(&bytes); // a grep or test log line\n"
            .repeat(6);
        for index in 0..blocks {
            match index % 4 {
                0 => app.insert_user_block(&format!(
                    "turn {index}: inspect the ledger reconciliation and fix the failing test"
                )),
                1 => app.transcript.push_assistant(crate::ui::markdown::render(&format!(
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
                _ => app.transcript.push(vec![Line::from(format!("history line {index}"))]),
            }
        }
    }

    /// A width change, the first paint of a long history, and a replay into
    /// a painted window wrap only the blocks the viewport shows. Wrapping the
    /// whole history made each of them linear in the session's length, every
    /// block's wrap and its allocations on the UI loop in one frame. Every
    /// block is at least one row, so a viewport of `ROWS` rows shows at most
    /// `ROWS` blocks.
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

        // Replay pushes every persisted message at the painted width.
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

    /// One thing a reader or the agent does to the conversation view.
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
                let text = format!(
                    "arrival {index} while scrolled, long enough to wrap at narrow widths"
                );
                match kind % 3 {
                    0 => app.transcript.push_assistant(crate::ui::markdown::render(&text)),
                    1 => app.insert_user_block(&text),
                    _ => {
                        let output = format!("{text}\n").repeat(4);
                        let compact = crate::ui::tool_card::tool_block(
                            "bash", "cargo test", false, &output, None,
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

    /// Paint `steps` into an app that wraps every block up front and, for
    /// each of `wrap_budgets`, an app that wraps lazily, keeping at most that
    /// many rows of wraps beyond the view (`None`: every wrap it made), all
    /// starting from `history` blocks, and require each lazy app to paint
    /// the eager app's frame after every step. Only the scrollbar marker, a
    /// proportion of the estimated total, may differ. A lazy app with a
    /// budget must have dropped a wrap by the end. The lazy apps share one
    /// eager walk, the costlier side, which wraps every block again at each
    /// resize.
    fn assert_lazy_paints_like_eager(history: usize, steps: &[ViewStep], wrap_budgets: &[Option<usize>]) {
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
        // The header row names each fixture's own directory.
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
                assert!(lazy.transcript.dropped_wraps > 0, "the walk never dropped a wrap");
            }
            fs::remove_dir_all(dir).unwrap();
        }
        fs::remove_dir_all(eager_dir).unwrap();
    }

    /// `count` seeded steps of every kind over a history of `blocks` blocks.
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

    /// Lazy wrapping is invisible: across scrolls, resizes, arrivals while
    /// scrolled up, a streamed reply, find, block navigation, folds, and a
    /// removed prompt, every frame paints exactly what wrapping every block
    /// up front paints. Blocks off screen count their estimated heights, so
    /// this pins that a scroll moves by exactly the rows it names and that
    /// an estimate turning exact never moves what a scrolled reader is
    /// looking at. A scripted walk, then (in the tests below, one walk each,
    /// so the walks run at once) seeded random ones over a history short
    /// enough to fit on screen and over a long one.
    #[test]
    fn lazy_wrapping_paints_exactly_what_eager_wrapping_paints() {
        use ViewStep::*;
        let scripted = [
            Size(100, 30), Up(45), Size(40, 30), Down(3), Down(3), Down(3), Down(9),
            Up(200), Size(72, 24), Top, Down(7), Size(120, 24), Down(13), Size(50, 24),
            Arrive(0), Arrive(1), Arrive(2), Down(20), Down(20), Down(20), Stream, Up(30),
            Stream, Size(64, 18), Stream, Down(5), Done, Down(40), Down(40), Follow,
            Size(90, 20), Up(100), Size(33, 20), Down(25), Follow, Stream, Stream,
            Focus, Find(37), Prev, Prev, Fold, Size(45, 16), Find(150), Done, Follow,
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

    /// A seeded walk over a long history, which repaints four hundred
    /// blocks a step, with two lazy apps beside the eager one: one keeps
    /// every wrap it made, and one holds about two screens of wraps, so
    /// blocks drop their wraps as the walk leaves them and wrap again as it
    /// comes back, across resizes, folds, arrivals and a removed prompt.
    /// Every frame of each paints what wrapping every block up front
    /// paints. One test per seed, so the walks run at once.
    #[test]
    fn lazy_wrapping_paints_what_eager_wrapping_paints_on_a_long_walk() {
        assert_lazy_paints_like_eager(400, &random_view_steps(1, 300, 400), &[None, Some(60)]);
    }

    #[test]
    fn lazy_wrapping_paints_what_eager_wrapping_paints_on_another_long_walk() {
        assert_lazy_paints_like_eager(400, &random_view_steps(2, 300, 400), &[None, Some(60)]);
    }

    /// The long walk with every block of more than 3 source lines wrapped a
    /// chunk of 3 lines at a time, as a long message is (most of the walk's
    /// replies are longer; a tool card, which folds, keeps one wrap):
    /// chunks wrapped as the view reaches them, an edge held inside a block,
    /// rows counted by their chunk, and wraps dropped and taken again chunk
    /// by chunk paint every frame as wrapping every block up front paints
    /// it.
    #[test]
    fn lazy_wrapping_by_the_chunk_paints_what_eager_wrapping_paints() {
        crate::ui::transcript::set_chunk_lines(Some(3));
        assert_lazy_paints_like_eager(400, &random_view_steps(3, 300, 400), &[None, Some(60)]);
        crate::ui::transcript::set_chunk_lines(None);
    }

    /// Heap allocations of one frame that repaints the conversation, after
    /// earlier frames settled wrapping, the scrollbar, and every cache.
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

    /// A steady frame paints the visible rows straight from the block
    /// caches. Cloning every visible line into a frame-sized vector, and
    /// again into the paragraph that painted it, cost allocations per
    /// visible row on every frame. So a taller window may not allocate more
    /// per frame than a short one, and a frame allocates less than once per
    /// row it shows.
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

    /// A press, drag, and release select the text the last frame painted
    /// under the pointer, even when wheel input handled before the next
    /// paint wrapped history above the view. Wrapping a block changes its
    /// height and so the index of every row below it: resolved through the
    /// last frame's row indices, the gesture selected and copied text from
    /// rows above the one under the pointer.
    #[tokio::test]
    async fn a_selection_after_an_unpainted_scroll_takes_the_painted_text() {
        let (mut app, dir) = app_fixture();
        // A word to a row leaves most of each row empty, so every block
        // wraps to far more rows than its estimate counts.
        for block in 0..300 {
            let words: Vec<String> =
                (0..10).map(|word| format!("w{block:04}x{word:02}abcdefg")).collect();
            app.transcript.push_user(vec![Line::from(words.join(" "))]);
        }
        for step in 0u16..12 {
            let painted = render_app(&mut app, 29, 30);
            let area = app.chat_draw_area;
            // Wheel input queued behind the frame, handled before the next.
            for _ in 0..1 + step % 3 {
                app.on_term_event(mouse(MouseEventKind::ScrollUp, area.x, area.y))
                    .await
                    .unwrap();
            }
            // Below the sticky header row, a new row each step so no two
            // presses make a double click.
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

    /// A prompt a hook rejects is rolled back from above the notices its
    /// turn already painted. A selection handled before the next paint
    /// takes the notice under the pointer, not the one that slid into its
    /// place in the transcript.
    #[tokio::test]
    async fn a_selection_after_a_rejected_prompt_takes_the_painted_notice() {
        let (mut app, dir) = app_fixture();
        app.insert_user_block("a prompt a hook rejects");
        app.pending_submit = Some("a prompt a hook rejects".into());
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
        let row = shown.iter().position(|text| text.contains("notice 0")).unwrap();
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

        // Tall enough to fit: the column is released with exactly one
        // re-wrap and later frames stay settled at the full width.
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

        // The live tail grows line by line below history; the content the
        // reader is anchored on must not move.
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

    /// First visible transcript row (skips header/chrome rows), the line a
    /// scrolled-up reader is anchored on.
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
        app.on_agent_event(AgentEvent::Token { text: reply.clone() });
        render_app(&mut app, 40, 10);
        app.transcript.scroll_up(20);
        let before = rows(&render_app(&mut app, 40, 10));

        // The turn ends: the tail collapses into a history block. The view
        // must stay where the reader was, not jump to the transcript top.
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

        // Growing the terminal re-wraps every block (two rows collapse to
        // one). The block at the viewport bottom must stay the same block,
        // not whatever a stale numeric offset happens to land on.
        let after = rows(&render_app(&mut app, 90, 10));
        assert_eq!(bottom_history_label(&before), bottom_history_label(&after));
        fs::remove_dir_all(dir).unwrap();
    }

    /// Label ("history line NN") of the last visible transcript row that
    /// carries one, the content a scrolled reader is anchored on.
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

    /// The wide tier's labels and approval mode are the point of the tier:
    /// a long model id gives way instead of pushing them off the row.
    #[test]
    fn wide_status_keeps_its_tail_under_a_long_model_id() {
        let long =
            "org/some-preview-model-with-an-extremely-long-identifier-2026-08-26-instruct";
        let right =
            wide_status_right(long, Some((50_000, 100_000)), Some(93), "auto", 100);
        assert!(crate::ui::text::width(&right) <= 100, "fits the row: {right}");
        for label in ["ctx 50%", "cache 93%", "auto"] {
            assert!(right.contains(label), "{label} survives: {right}");
        }
        // A short id is untouched: the tier's historical shape holds.
        let short =
            wide_status_right("gpt-x", Some((50_000, 100_000)), Some(93), "auto", 100);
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
        let status = rows(&buffer).into_iter().rev().find(|r| r.contains("ctx")).unwrap();
        assert!(status.contains("ctx 25%"), "status: {status}");
        assert!(status.contains("cache 87%"), "status: {status}");
        // The session's token totals live in /usage, not on the status line.
        assert!(!status.contains("10k") && !status.contains("16.8k") && !status.contains(" out "), "status: {status}");
        // A second usage report moves the cache meter.
        app.on_agent_event(AgentEvent::Usage {
            prompt_tokens: 12_000,
            completion_tokens: 158,
            cached_tokens: Some(12_000),
        });
        let buffer = render_app(&mut app, 120, 12);
        let status = rows(&buffer).into_iter().rev().find(|r| r.contains("ctx")).unwrap();
        assert!(status.contains("cache 100%"), "status: {status}");
        // The historical 78-column tier keeps its unlabeled shape.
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
        app.transcript.push_assistant(vec![Line::from("worth quoting")]);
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
        // The arrivals marked only the chat region; the draw must promote
        // that to a chrome repaint or the status line shows a stale count.
        app.dirty = Dirty::default();
        app.dirty.mark_chat();
        render_app(&mut app, 40, 10);
        assert!(app.dirty.chrome, "chat dirt with unread must repaint chrome");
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
        assert!(app.approval_hits.iter().all(Option::is_some));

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
        let lines = compact_approval_lines(approval_keys::Step::Choose, "bash", "run tests", "cargo test", &[], 64, 4);
        let text = lines.iter().map(line_text).collect::<Vec<_>>().join("\n");
        assert!(text.contains("Shell"));
        assert!(text.contains("cargo test"));
        assert!(text.contains("[y] Allow once"));
        assert!(text.contains("[a] Auto for project"));
        assert!(text.contains("[n] Deny"));
    }

    #[test]
    fn narrow_approval_card_still_shows_the_env_grant() {
        // A 40-column card with a long detail: folding "receives env: …"
        // into the tail of one clipped detail line let the credential grant
        // fall off while Allow stayed selectable. The
        // grant now leads its own line, so a narrow terminal cannot hide it.
        let (mut app, dir) = app_fixture();
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "approval-env".into(),
            name: "deploy".into(),
            summary: "deploy".into(),
            detail: "probe: example passed in sandbox (no network, writes confined) | runs: ./scripts/deploy.sh --prod".into(),
            reason: "unapproved_source".into(),
            source_path: ".openmax/tools/deploy.toml".into(),
            source_sha: "abcdef012345".into(),
            env: vec!["DEPLOY_TOKEN".into(), "AWS_SECRET_ACCESS_KEY".into()],
        });
        let buffer = render_app(&mut app, 40, 16);
        let text = buffer_text(&buffer);
        assert!(
            text.contains("receives env"),
            "the credential grant must survive a 40-col card: {text}"
        );
        // EVERY granted secret must be visible, not just the first: a single
        // clipped line dropped the later names behind an ellipsis while Allow
        // stayed selectable. The grant wraps instead.
        assert!(
            text.contains("DEPLOY_TOKEN"),
            "the first granted secret must be visible: {text}"
        );
        assert!(
            text.contains("AWS_SECRET_ACCESS_KEY"),
            "the second granted secret must not be clipped away: {text}"
        );
        // ...and Allow is still offered below the full grant, so a human
        // never approves blind.
        assert!(text.contains("[y] Allow once"));
        assert!(app.approval_hits.iter().all(Option::is_some));
        assert!(app.approval_grant_fully_shown, "the grant fit, so approval is allowed");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wrap_str_preserving_keeps_every_character() {
        // A single token wider than the card must split by characters, never
        // truncate: the sum of characters is conserved and no line overflows.
        let word = "A".repeat(50);
        let lines = wrap_str_preserving(&word, 20);
        let kept: usize = lines.iter().map(|l| l.chars().filter(|c| *c == 'A').count()).sum();
        assert_eq!(kept, 50, "no character may be dropped: {lines:?}");
        assert!(lines.iter().all(|l| l.chars().count() <= 20), "no line overflows: {lines:?}");
        // A normal phrase breaks at spaces and keeps every word whole.
        let wrapped = wrap_str_preserving("receives env: DEPLOY_TOKEN, AWS_SECRET_ACCESS_KEY", 26);
        assert!(wrapped.iter().all(|l| l.chars().count() <= 26), "{wrapped:?}");
        assert!(wrapped.join(" ").contains("AWS_SECRET_ACCESS_KEY"), "{wrapped:?}");
    }

    #[test]
    fn a_single_long_env_name_is_shown_in_full_at_a_narrow_width() {
        // A credential name wider than the card is wrapped across lines, so
        // every character is on screen - it is never clipped to an ellipsis.
        let (mut app, dir) = app_fixture();
        let long = "AWS_SESSION_TOKEN_THAT_IS_DELIBERATELY_LONGER_THAN_THE_CARD_IS_WIDE";
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "approval-long".into(),
            name: "deploy".into(),
            summary: "deploy".into(),
            detail: "runs: ./deploy.sh".into(),
            reason: "unapproved_source".into(),
            source_path: ".openmax/tools/deploy.toml".into(),
            source_sha: "abcdef012345".into(),
            env: vec![long.into()],
        });
        let buffer = render_app(&mut app, 40, 20);
        // Rows join with newlines and carry the card border; strip the
        // newlines, spaces, and vertical border to prove the whole name
        // survives across the wrapped lines.
        let flat = buffer_text(&buffer).replace(['\n', ' ', '│'], "");
        assert!(flat.contains(long), "the full env name must be on screen: {flat}");
        assert!(app.approval_grant_fully_shown, "a tall-enough card shows it fully");
        fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_clamped_credential_grant_refuses_keyboard_approval() {
        // A grant too large for the terminal cannot be fully read, so `y`/`a`
        // are refused until the terminal is enlarged - a human must never
        // grant credential access they could not see. `n` still
        // declines.
        let (mut app, dir) = app_fixture();
        let many: Vec<String> = (0..40).map(|i| format!("SECRET_NUMBER_{i:02}")).collect();
        app.on_agent_event(AgentEvent::ApprovalRequest {
            approval_id: "approval-clamp".into(),
            name: "deploy".into(),
            summary: "deploy".into(),
            detail: "runs: ./deploy.sh".into(),
            reason: "unapproved_source".into(),
            source_path: ".openmax/tools/deploy.toml".into(),
            source_sha: "abcdef012345".into(),
            env: many,
        });
        // A short terminal cannot fit the wrapped grant.
        let _ = render_app(&mut app, 60, 8);
        app.approval_keys.settle();
        assert!(
            !app.approval_grant_fully_shown,
            "a clamped grant is not fully shown"
        );
        // `y` is refused: the approval stays pending and the card explains why.
        app.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
            .await
            .unwrap();
        assert!(app.pending_approval.is_some(), "affirmative approval was refused");
        // The refusal note lands in the scrollback; read it on a tall render
        // where the chat area has room to show it (the note persists).
        let text = buffer_text(&render_app(&mut app, 60, 30));
        assert!(
            text.contains("enlarge the terminal"),
            "the refusal must say how to proceed: {text}"
        );
        // `n` still declines - a human can always say no.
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

        assert!(app.approval_hits.iter().all(Option::is_some));
        assert!(app
            .approval_hits
            .iter()
            .flatten()
            .all(|region| region.y == choices_y));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn help_columns_always_separate_long_usage_from_description() {
        let line = help_line(
            "/theme dark|light|mono|catppuccin",
            "switch appearance",
        );
        assert!(line_text(&line).contains("catppuccin switch appearance"));
    }

    #[tokio::test]
    async fn help_lists_the_users_own_templates() {
        let (mut app, dir) = app_fixture();
        app.templates = vec![
            ("deploy".to_string(), "ship it".to_string()),
            // Shadowed by the /new built-in: dispatch would never reach it,
            // so help must not advertise it.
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
        // At five rows the header yields its row to the conversation plane.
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
            oracle.tail_width = 0; // force the full-rebuild path
            oracle.rebuild_tail(width);

            assert_eq!(incremental.tail_buf, oracle.tail_buf);
            assert_eq!(
                incremental.tail_stable_len,
                incremental.thinking_wrapped.len() + incremental.stream_stable_len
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

    /// Every scrollback binding moves the block selection the way the help
    /// screen says: turn jumps with `[`/`]` and Shift+arrows, a block at a
    /// time with arrows and j/k, g and G to the ends, Enter/l and o to fold,
    /// n/N through the last find query, and Esc or Space back to the prompt.
    #[tokio::test]
    async fn scrollback_keys_move_the_block_selection_the_help_screen_names() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(40);
        app.transcript.push_user(vec![Line::from("first question")]);
        app.transcript.push_assistant(vec![Line::from("an answer")]);
        app.transcript.push_user(vec![Line::from("second question")]);
        app.transcript.push_tool(vec![Line::from("ran a tool")], "tool output line".into(), true);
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

        // The tool block folds and unfolds under Enter, Right and l, and o
        // opens the last tool block from anywhere.
        let shows_output = |app: &mut App| buffer_text(&render_app(app, 60, 20)).contains("tool output line");
        assert!(!shows_output(&mut app));
        type_keys(&mut app, &[press(KeyCode::Char('o'))]).await;
        assert_eq!(app.transcript.selected(), Some(3));
        assert!(shows_output(&mut app));
        for key in [press(KeyCode::Enter), press(KeyCode::Right), press(KeyCode::Char('l'))] {
            let before = shows_output(&mut app);
            app.on_key(key).await.unwrap();
            assert_ne!(shows_output(&mut app), before, "{key:?} did not toggle the fold");
        }

        // n and N step the last find query's matches, both ways around.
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
            assert!(app.focus == Focus::Composer, "{key:?} did not return to the prompt");
            assert_eq!(app.transcript.selected(), None);
            assert!(app.composer.is_empty(), "{key:?} reached the composer");
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// PageUp and PageDown scroll the conversation by a page from the prompt.
    #[tokio::test]
    async fn page_keys_scroll_the_conversation_by_a_page() {
        let (mut app, dir) = app_fixture();
        for index in 0..40 {
            app.transcript.push(vec![Line::from(format!("history line {index}"))]);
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

    /// The model picker owns the keys while it is open: arrows and Tab move
    /// the selection, typing filters, a control chord types nothing, and
    /// Enter saves the pick and returns to the chat.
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

        type_keys(&mut app, &[press(KeyCode::Char('t')), press(KeyCode::Char('h')), press(KeyCode::Char('x'))]).await;
        assert_eq!(app.model_picker.as_ref().unwrap().query, "thx");
        app.on_key(press(KeyCode::Backspace)).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::CONTROL)).await.unwrap();
        assert_eq!(app.model_picker.as_ref().unwrap().query, "th");
        let choice = app.model_picker.as_ref().unwrap().selected_choice().unwrap().id.clone();
        assert_eq!(choice, "three");

        app.on_key(press(KeyCode::Enter)).await.unwrap();
        assert!(app.mode == Mode::Chat);
        assert!(app.model_picker.is_none());
        assert_eq!(app.core.settings.lock().unwrap().model, "three");
        assert!(app.composer.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    /// Ctrl+R searches this project's prompt history: it opens on the newest
    /// entry, arrows stop at either end, typing narrows the list, Enter loads
    /// the pick into the composer, and Esc closes it leaving the draft alone.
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

        // A selection past the narrowed list clamps to its end.
        let typed: Vec<KeyEvent> = "alph".chars().map(|c| press(KeyCode::Char(c))).collect();
        type_keys(&mut app, &typed).await;
        assert_eq!(selected(&app), 1);
        app.on_key(press(KeyCode::Char('x'))).await.unwrap();
        app.on_key(press(KeyCode::Backspace)).await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL)).await.unwrap();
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

    /// Ctrl+F's arrows step its matches and wrap, and Esc keeps the query
    /// for n/N.
    #[tokio::test]
    async fn the_find_bar_steps_its_matches_and_keeps_its_query() {
        let (mut app, dir) = app_fixture();
        app.transcript.set_width(40);
        for text in ["needle one", "hay", "needle two", "needle three"] {
            app.transcript.push_user(vec![Line::from(text)]);
        }
        app.on_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)).await.unwrap();
        // It opens on every block, the latest selected.
        assert_eq!(app.scroll_search.as_ref().unwrap().1, 3);
        assert_eq!(app.transcript.selected(), Some(3));
        let typed: Vec<KeyEvent> = "needle".chars().map(|c| press(KeyCode::Char(c))).collect();
        type_keys(&mut app, &typed).await;
        assert_eq!(app.scroll_search.as_ref().unwrap().2, [0, 2, 3]);
        for (key, block) in [(KeyCode::Up, 2), (KeyCode::Up, 0), (KeyCode::Up, 3), (KeyCode::Down, 0)] {
            app.on_key(press(key)).await.unwrap();
            assert_eq!(app.transcript.selected(), Some(block), "after {key:?}");
        }
        // A block that arrives under the open bar joins its matches, and the
        // block being looked at stays selected.
        app.on_key(press(KeyCode::Down)).await.unwrap();
        app.on_agent_event(AgentEvent::MessageDone { text: "needle four".into() });
        assert_eq!(app.scroll_search.as_ref().unwrap().2, [0, 2, 3, 4]);
        assert_eq!(app.transcript.selected(), Some(2));
        app.on_key(press(KeyCode::Esc)).await.unwrap();
        assert!(app.scroll_search.is_none());
        assert_eq!(app.scroll_search_last.as_deref(), Some("needle"));
        fs::remove_dir_all(dir).unwrap();
    }

    /// Run a listing command and push its block, which arrives off the
    /// event loop as it would in a running session.
    async fn list(app: &mut App, command: &str) {
        app.handle_submit(command.into()).await.unwrap();
        let (generation, lines) = app.listing_rx.as_mut().unwrap().recv().await.unwrap();
        app.on_listing(generation, lines);
    }

    /// /tools and /skills list what the next new session would load when no
    /// session has frozen its own, and /context counts the same tools.
    #[tokio::test]
    async fn tools_skills_and_context_preview_the_next_session() {
        let (mut app, dir) = app_fixture();
        list(&mut app, "/tools").await;
        let shown = app.transcript.export_text();
        assert!(shown.contains("tools (preview of the next new session)"), "{shown}");
        assert!(shown.contains("read_file") && shown.contains("built-in"), "{shown}");
        list(&mut app, "/skills").await;
        let shown = app.transcript.export_text();
        assert!(shown.contains("skills (preview of the next new session)"), "{shown}");
        assert!(shown.contains("(none loaded)") && shown.contains("0 skills"), "{shown}");
        app.handle_submit("/context".into()).await.unwrap();
        let shown = app.transcript.export_text();
        assert!(shown.contains("context (preview of the next new session)"), "{shown}");
        assert!(!shown.contains("tools (0 built-in)"), "{shown}");
        assert!(!shown.contains("unknown command"), "{shown}");
        fs::remove_dir_all(dir).unwrap();
    }

    /// /memory lists what the agent wrote with how often the file tools used
    /// it and whether a new session indexes it, and /tools and /skills show
    /// the use this project recorded for the user's own extensions, unused
    /// ones included. Each block stays whole when wrapped at 60, 80 and 120
    /// columns.
    #[tokio::test]
    async fn memory_tools_and_skills_show_recorded_use() {
        let (mut app, dir) = app_fixture();
        list(&mut app, "/memory").await;
        let shown = app.transcript.export_text();
        assert!(shown.contains("(none yet) the agent writes one fact per file under .openmax/memory/"), "{shown}");
        assert!(shown.contains("openmax --recall"), "{shown}");

        let memory = dir.join(".openmax/memory");
        fs::create_dir_all(&memory).unwrap();
        fs::write(memory.join("deploy-port.md"), "# The staging deploy port is 7443\nSee infra.\n").unwrap();
        fs::write(memory.join("old-host.md"), "The old build host was ci-3\n").unwrap();
        let old = std::time::SystemTime::now() - Duration::from_secs(40 * 86_400);
        fs::File::options().write(true).open(memory.join("old-host.md")).unwrap().set_modified(old).unwrap();
        let reads = [("deploy-port".to_string(), "read".to_string()), ("deploy-port".to_string(), "write".to_string())];
        open_max_core::memory::record_accesses(&dir, &reads);
        list(&mut app, "/memory").await;
        let shown = app.transcript.export_text();
        let row = |name: &str| shown.lines().find(|l| l.contains(name)).unwrap_or_default().to_string();
        assert!(row("deploy-port").contains("indexed") && row("deploy-port").contains("2 uses"), "{shown}");
        assert!(row("deploy-port").contains("<2h ago") && row("deploy-port").contains("The staging deploy port is 7443"), "{shown}");
        assert!(row("old-host").contains("faded") && row("old-host").contains("0 uses") && row("old-host").contains("40d ago"), "{shown}");
        assert!(shown.contains("2 on disk · 1 indexed · 1 faded (unused for 21 days; still on disk)"), "{shown}");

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
        fs::write(skill.join("SKILL.md"), "---\nname: release\ndescription: How to cut a release\n---\nSteps\n").unwrap();
        let delta = open_max_core::ledger::UsageDelta {
            tools: vec![("deploy".into(), true), ("deploy".into(), false), ("deploy".into(), true)],
            skills: vec!["release".into()],
        };
        open_max_core::ledger::record_usage(&app.core.data_dir, &dir, &delta).unwrap();
        list(&mut app, "/tools").await;
        list(&mut app, "/skills").await;
        let shown = app.transcript.export_text();
        let row = |name: &str| shown.lines().find(|l| l.contains(&format!("  {name} "))).unwrap_or_default().to_string();
        assert!(row("deploy").contains("3 calls · 1 failed"), "{shown}");
        assert!(row("lint").contains("no calls recorded"), "{shown}");
        assert!(row("release").contains("1 body read"), "{shown}");
        assert!(!row("read_file").contains("calls"), "built-ins carry no record: {shown}");
        assert!(shown.contains("not a rating · openmax --spec usage"), "{shown}");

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
                let row = painted.lines().find(|l| l.starts_with(&format!("  {name} "))).unwrap_or_default();
                for text in shows {
                    assert!(row.contains(text), "{name} row lacks {text} at {width} columns:\n{painted}");
                }
            }
            // A description may wrap; read the frame's words in order.
            let words = painted.split_whitespace().collect::<Vec<_>>().join(" ");
            for description in ["The staging deploy port is 7443", "The old build host was ci-3", "Run deploy", "Run lint", "How to cut a release"] {
                assert!(words.contains(description), "{description} at {width} columns:\n{painted}");
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    /// A listing that lands after /new belongs to the conversation it was
    /// asked in and is dropped; one that lands under an open find bar joins
    /// its matches.
    #[tokio::test]
    async fn a_late_listing_stays_with_its_conversation_and_joins_the_find_bar() {
        let (mut app, dir) = app_fixture();
        app.handle_submit("/memory".into()).await.unwrap();
        let late = app.listing_rx.as_mut().unwrap().recv().await.unwrap();
        app.handle_submit("/new".into()).await.unwrap();
        app.on_listing(late.0, late.1);
        assert!(!app.transcript.export_text().contains("(none yet)"), "{}", app.transcript.export_text());

        app.transcript.push_user(vec![Line::from("hay")]);
        app.handle_submit("/memory".into()).await.unwrap();
        let (generation, lines) = app.listing_rx.as_mut().unwrap().recv().await.unwrap();
        app.on_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL)).await.unwrap();
        let typed: Vec<KeyEvent> = "none yet".chars().map(|c| press(KeyCode::Char(c))).collect();
        type_keys(&mut app, &typed).await;
        assert!(app.scroll_search.as_ref().unwrap().2.is_empty());
        app.on_listing(generation, lines);
        assert_eq!(app.scroll_search.as_ref().unwrap().2.len(), 1);
        fs::remove_dir_all(dir).unwrap();
    }

    /// An open command menu takes the arrows: Down and Up step through it.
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

    /// The mouse in the conversation: a paste lands in the prompt, a drag
    /// selects as it moves, a release extends to its own cell, double and
    /// triple clicks take the word and the line, and nothing reaches the
    /// chat while a picker is open.
    #[tokio::test]
    async fn the_mouse_selects_conversation_text_and_pastes_into_the_prompt() {
        let (mut app, dir) = app_fixture();
        app.on_term_event(TermEvent::Paste("pasted words".into())).await.unwrap();
        assert_eq!(app.composer.text(), "pasted words");
        app.composer.clear();
        app.transcript.push_user(vec![Line::from("alpha beta gamma")]);
        let painted = rows(&render_app(&mut app, 40, 12));
        let row = painted.iter().position(|text| text.contains("alpha beta")).unwrap() as u16;
        let shown = &painted[row as usize];
        let from = shown[..shown.find("alpha").unwrap()].chars().count() as u16;
        let event = |kind, column| mouse(kind, column, row);

        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), from)).await.unwrap();
        app.on_term_event(event(MouseEventKind::Drag(MouseButton::Left), from + 4)).await.unwrap();
        assert_eq!(app.transcript.selected_text().as_deref(), Some("alpha"), "a drag selects as it moves");
        app.on_term_event(event(MouseEventKind::Up(MouseButton::Left), from + 9)).await.unwrap();
        assert_eq!(app.transcript.selected_text().as_deref(), Some("alpha beta"), "a release reaches its cell");

        // A second and third press on one cell, quickly: the word, then the line.
        let word = from + 7;
        app.last_click = None;
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), word)).await.unwrap();
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), word)).await.unwrap();
        assert_eq!(app.transcript.selected_text().as_deref(), Some("beta"));
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), word)).await.unwrap();
        assert_eq!(app.transcript.selected_text().as_deref(), Some("alpha beta gamma"));

        app.transcript.clear_text_selection();
        app.mode = Mode::ModelPicker;
        app.on_term_event(event(MouseEventKind::Down(MouseButton::Left), from)).await.unwrap();
        app.on_term_event(event(MouseEventKind::Up(MouseButton::Left), from + 4)).await.unwrap();
        app.on_term_event(event(MouseEventKind::ScrollUp, from)).await.unwrap();
        assert_eq!(app.transcript.selected_text(), None, "a picker's mouse reached the chat");
        assert_eq!(app.transcript.offset(), 0);
        fs::remove_dir_all(dir).unwrap();
    }
}
