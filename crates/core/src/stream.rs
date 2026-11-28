//! Streamed deltas, batched into frontend events at display rate.

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use crate::client::StreamDelta;
use crate::state::Core;
use crate::types::AgentEvent;

/// Hold a streamed delta at most this long before it goes to the UI: under
/// one frame of a 240 Hz display, so streamed text keeps up with the screen,
/// while a fast provider's deltas still coalesce into a few hundred events a
/// second rather than one per delta. A longer window caps text below display
/// rate whatever the UI's own pacing allows: 25 ms means 40 updates a second.
pub(crate) const FLUSH_INTERVAL: Duration = Duration::from_millis(4);

/// Buffers streamed deltas and flushes them as batched events. Flushes on
/// push once the batch window has elapsed, and via [`spawn_stale_flusher`]
/// when the stream goes quiet with a batch still buffered.
pub(crate) struct TokenBatcher {
    core: Arc<Core>,
    session_id: String,
    content: String,
    thinking: String,
    /// On the runtime clock, which the stale flusher's deadline sleeps on.
    last_flush: tokio::time::Instant,
    /// Wakes the stale flusher when a batch starts buffering.
    buffering: Option<tokio::sync::mpsc::Sender<()>>,
    /// What replies the client asked for again cost, for the caller to charge.
    pub(crate) thought_refused: bool,
    pub(crate) resent: Vec<crate::client::Usage>,
}

impl TokenBatcher {
    pub(crate) fn new(core: Arc<Core>, session_id: String) -> Self {
        Self {
            core,
            session_id,
            content: String::new(),
            thinking: String::new(),
            last_flush: tokio::time::Instant::now(),
            buffering: None,
            thought_refused: false,
            resent: Vec::new(),
        }
    }

    pub(crate) fn push(&mut self, delta: StreamDelta) {
        let was_empty = self.content.is_empty() && self.thinking.is_empty();
        match delta {
            StreamDelta::Content(t) => self.content.push_str(&t),
            StreamDelta::Reasoning(t) => self.thinking.push_str(&t),
            StreamDelta::ThoughtRepresentationRefused => { self.thought_refused = true; return; }
            StreamDelta::Usage(usage) => return self.resent.push(usage),
            // Flush first so the wire keeps the order the client saw: the
            // reasoning already streamed, then the notice that it is void.
            StreamDelta::Retry { attempt, max_attempts, reason } => {
                self.flush();
                self.core.send_agent(&self.session_id, AgentEvent::Retry { attempt, max_attempts, reason });
                return;
            }
        }
        let stale = self.last_flush.elapsed() >= FLUSH_INTERVAL;
        if stale {
            self.flush();
        }
        // A new batch arms the flusher's deadline, and a flush voids it. Full
        // means a wake is already pending, which covers this one.
        if let Some(wake) = self.buffering.as_ref().filter(|_| stale != was_empty) {
            let _ = wake.try_send(());
        }
    }

    /// Flush a batch the stream went quiet on. Pushes only flush when the
    /// next delta arrives, so without this a tail buffered just before the
    /// deltas stop - the model switching to tool-call arguments (which emit
    /// no deltas), or a stalled endpoint - stays invisible until the whole
    /// response ends: for a large write_file call, many seconds after the
    /// text was received. Returns when the batch still buffered goes stale.
    pub(crate) fn flush_if_stale(&mut self) -> Option<tokio::time::Instant> {
        let buffered = !self.content.is_empty() || !self.thinking.is_empty();
        if buffered && self.last_flush.elapsed() >= FLUSH_INTERVAL {
            self.flush();
            return None;
        }
        buffered.then(|| self.last_flush + FLUSH_INTERVAL)
    }

    pub(crate) fn flush(&mut self) {
        if !self.content.is_empty() {
            self.core.send_agent(&self.session_id, AgentEvent::Token { text: std::mem::take(&mut self.content) });
        }
        if !self.thinking.is_empty() {
            self.core.send_agent(&self.session_id, AgentEvent::Thinking { text: std::mem::take(&mut self.thinking) });
        }
        self.last_flush = tokio::time::Instant::now();
    }
}

#[cfg(test)]
thread_local! {
    /// The stale flusher's timer fires on this thread that found no batch
    /// to flush: a test holds the flusher to firing only for work with it.
    pub(crate) static IDLE_FIRES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Flush each buffered batch when its window ends, for the lifetime of one
/// streaming request; the caller aborts the task as soon as the stream
/// returns. Abort can only land at an await point, so it never interrupts a
/// flush half way, and a wake racing the caller's final flush finds the
/// buffers already drained and does nothing.
///
/// The task sleeps toward a deadline only while a batch is buffered, and a
/// push that flushes the batch first takes it away. Most of a request has
/// nothing to show (the model thinking before its first token, or streaming
/// tool-call arguments), and a fixed tick at the batch window would wake the
/// process 250 times a second through all of it.
///
/// The task holds the batcher weakly: a panicking turn unwinds past the
/// caller's abort, and dropping a JoinHandle detaches rather than aborts, so
/// a strong reference would leave a task parked (and pinning `Core`) for the
/// process lifetime. When the turn's own references drop, the batcher's
/// sender drops with them and the task exits.
pub(crate) fn spawn_stale_flusher(batcher: &Arc<StdMutex<TokenBatcher>>) -> tokio::task::JoinHandle<()> {
    let (wake, mut buffering) = tokio::sync::mpsc::channel(1);
    batcher.lock().unwrap().buffering = Some(wake);
    let batcher = Arc::downgrade(batcher);
    tokio::spawn(async move {
        let mut due = None;
        loop {
            tokio::select! {
                biased;
                woke = buffering.recv() => if woke.is_none() { return },
                _ = tokio::time::sleep_until(due.unwrap_or_else(tokio::time::Instant::now)), if due.is_some() => {
                    #[cfg(test)]
                    if let Some(strong) = batcher.upgrade() {
                        let batch = strong.lock().unwrap();
                        IDLE_FIRES.with(|n| n.set(n.get() + usize::from(batch.content.is_empty() && batch.thinking.is_empty())));
                    }
                }
            }
            let Some(strong) = batcher.upgrade() else { return };
            due = strong.lock().unwrap().flush_if_stale();
        }
    })
}
