use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use crate::client::StreamDelta;
use crate::state::Core;
use crate::types::AgentEvent;
pub(crate) const FLUSH_INTERVAL: Duration = Duration::from_millis(4);
pub(crate) struct TokenBatcher {
    core: Arc<Core>,
    session_id: String,
    content: String,
    thinking: String,
    last_flush: tokio::time::Instant,
    buffering: Option<tokio::sync::mpsc::Sender<()>>,
    pub(crate) thought_refused: bool,
    pub(crate) resent: Vec<crate::client::Usage>,
}
impl TokenBatcher {
    pub(crate) fn new(core: Arc<Core>, session_id: String) -> Self {
        Self {
            core, session_id, content: String::new(), thinking: String::new(),
            last_flush: tokio::time::Instant::now(), buffering: None, thought_refused: false, resent: Vec::new(),
        }
    }
    pub(crate) fn push(&mut self, delta: StreamDelta) {
        let was_empty = self.content.is_empty() && self.thinking.is_empty();
        match delta {
            StreamDelta::Content(t) => self.content.push_str(&t),
            StreamDelta::Reasoning(t) => self.thinking.push_str(&t),
            StreamDelta::ThoughtRepresentationRefused => { self.thought_refused = true; return; }
            StreamDelta::Usage(usage) => return self.resent.push(usage),
            StreamDelta::ToolCallReady(_) => return,
            StreamDelta::Retry { attempt, max_attempts, reason } => {
                self.flush();
                self.core.send_agent(&self.session_id, AgentEvent::Retry { attempt, max_attempts, reason });
                return;
            }
        }
        let stale = self.last_flush.elapsed() >= FLUSH_INTERVAL;
        if stale { self.flush(); }
        if let Some(wake) = self.buffering.as_ref().filter(|_| stale != was_empty) { let _ = wake.try_send(()); }
    }
    pub(crate) fn flush_if_stale(&mut self) -> Option<tokio::time::Instant> {
        let buffered = !self.content.is_empty() || !self.thinking.is_empty();
        if buffered && self.last_flush.elapsed() >= FLUSH_INTERVAL { self.flush(); return None; }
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
    pub(crate) static IDLE_FIRES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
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
