use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::time::Instant;
use crate::client::{StreamDelta, Usage};
use crate::state::Core;
use crate::types::AgentEvent;
pub(crate) const FLUSH_INTERVAL: Duration = Duration::from_millis(4);
pub(crate) struct TokenBatcher {
    core: Arc<Core>,
    session_id: String,
    content: String,
    thinking: String,
    last_flush: Instant,
    buffering: Option<tokio::sync::mpsc::Sender<()>>,
    pub(crate) thought_refused: bool,
    pub(crate) resent: Vec<Usage>,
}
impl TokenBatcher {
    pub(crate) fn new(core: Arc<Core>, session_id: String) -> Self {
        Self { core, session_id, content: String::new(), thinking: String::new(), last_flush: Instant::now(), buffering: None, thought_refused: false, resent: Vec::new() }
    }
    fn has_buffered(&self) -> bool { !self.content.is_empty() || !self.thinking.is_empty() }
    pub(crate) fn push(&mut self, delta: StreamDelta) {
        let was_empty = !self.has_buffered();
        match delta {
            StreamDelta::Content(t) => self.content.push_str(&t),
            StreamDelta::Reasoning(t) => self.thinking.push_str(&t),
            StreamDelta::ThoughtRepresentationRefused => return self.thought_refused = true,
            StreamDelta::Usage(u) => return self.resent.push(u),
            StreamDelta::ToolCallReady(_) => return,
            StreamDelta::Retry { attempt, max_attempts, reason } => {
                self.flush();
                let reason = self.core.redactor().redact(&reason).into_owned();
                return self.core.send_agent(&self.session_id, AgentEvent::Retry { attempt, max_attempts, reason });
            }
        }
        let stale = self.last_flush.elapsed() >= FLUSH_INTERVAL;
        if stale { self.flush(); }
        if let Some(wake) = self.buffering.as_ref().filter(|_| stale != was_empty) { let _ = wake.try_send(()); }
    }
    pub(crate) fn flush_if_stale(&mut self) -> Option<Instant> {
        let buffered = self.has_buffered();
        if buffered && self.last_flush.elapsed() >= FLUSH_INTERVAL { self.flush(); return None; }
        buffered.then(|| self.last_flush + FLUSH_INTERVAL)
    }
    pub(crate) fn flush(&mut self) {
        for (buf, is_tok) in [(&mut self.content, true), (&mut self.thinking, false)] {
            if !buf.is_empty() {
                let text = std::mem::take(buf);
                self.core.send_agent(&self.session_id, if is_tok { AgentEvent::Token { text } } else { AgentEvent::Thinking { text } });
            }
        }
        self.last_flush = Instant::now();
    }
}
#[cfg(test)]
thread_local! {
    pub(crate) static IDLE_FIRES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
pub(crate) fn spawn_stale_flusher(batcher: &Arc<StdMutex<TokenBatcher>>) -> tokio::task::JoinHandle<()> {
    let (wake, mut buffering) = tokio::sync::mpsc::channel(1);
    crate::lock(batcher).buffering = Some(wake);
    let batcher = Arc::downgrade(batcher);
    tokio::spawn(async move {
        let mut due = None;
        loop {
            tokio::select! {
                biased;
                woke = buffering.recv() => if woke.is_none() { return },
                _ = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    #[cfg(test)]
                    if let Some(strong) = batcher.upgrade() {
                        let empty = !crate::lock(&strong).has_buffered();
                        IDLE_FIRES.with(|n| n.set(n.get() + usize::from(empty)));
                    }
                }
            }
            let Some(strong) = batcher.upgrade() else { return };
            due = crate::lock(&strong).flush_if_stale();
        }
    })
}
