//! Per-session bounded, lossless event queue with single-consumer cursors.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use axiom_core::event::{Event, EventKind};
use axiom_core::{AxiomError, Result, SessionId, TurnId, check_wire_id};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use crate::util::now_ms;

struct ConsumerCursor {
    next_seq: u64,
}

struct BusState {
    queue: VecDeque<Arc<Event>>,
    next_seq: u64,
    high_water: u64,
    active: Option<ConsumerCursor>,
    closed: bool,
}

impl BusState {
    fn protect_seq(&self) -> u64 {
        match &self.active {
            Some(cursor) => cursor.next_seq,
            None => self.high_water.saturating_add(1),
        }
    }

    fn evict(&mut self, capacity: usize) {
        let protect = self.protect_seq();
        while self.queue.len() >= capacity {
            match self.queue.front() {
                Some(front) if front.seq < protect => {
                    self.queue.pop_front();
                }
                _ => break,
            }
        }
    }

    fn take_batch(&mut self, max: usize) -> Option<Vec<Arc<Event>>> {
        let cursor = self.active.as_mut()?;
        let mut batch = Vec::new();
        for event in self.queue.iter() {
            if event.seq >= cursor.next_seq {
                batch.push(event.clone());
                if batch.len() >= max {
                    break;
                }
            }
        }
        if batch.is_empty() {
            return None;
        }
        let last = batch.last().expect("non-empty batch").seq;
        cursor.next_seq = last.saturating_add(1);
        if last > self.high_water {
            self.high_water = last;
        }
        Some(batch)
    }
}

pub(crate) struct SessionBus {
    state: Mutex<BusState>,
    condvar: Condvar,
    notify: Notify,
}

impl SessionBus {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(BusState {
                queue: VecDeque::new(),
                next_seq: 1,
                high_water: 0,
                active: None,
                closed: false,
            }),
            condvar: Condvar::new(),
            notify: Notify::new(),
        })
    }

    /// Synchronous emit used only when the queue starts empty (e.g. `session.created`).
    pub fn push_initial(
        &self,
        session_id: SessionId,
        turn_id: Option<TurnId>,
        kind: EventKind,
        capacity: usize,
    ) -> Result<Arc<Event>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(AxiomError::invalid_state("session closed"));
        }
        st.evict(capacity);
        if st.queue.len() >= capacity {
            return Err(AxiomError::invalid_state("event buffer full"));
        }
        let seq = st.next_seq;
        check_wire_id(seq, "seq")?;
        st.next_seq = seq.saturating_add(1);
        let event = Arc::new(Event::new(seq, session_id, turn_id, kind, now_ms()));
        st.queue.push_back(event.clone());
        drop(st);
        self.condvar.notify_all();
        self.notify.notify_waiters();
        Ok(event)
    }

    /// Emits an event, pausing production while the bounded queue is full.
    pub async fn emit(
        &self,
        session_id: SessionId,
        turn_id: Option<TurnId>,
        kind: EventKind,
        capacity: usize,
        cancel: Option<&CancellationToken>,
    ) -> Result<Arc<Event>> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.closed {
                    return Err(AxiomError::invalid_state("session closed"));
                }
                st.evict(capacity);
                if st.queue.len() < capacity {
                    let seq = st.next_seq;
                    check_wire_id(seq, "seq")?;
                    st.next_seq = seq.saturating_add(1);
                    let event = Arc::new(Event::new(seq, session_id, turn_id, kind, now_ms()));
                    st.queue.push_back(event.clone());
                    drop(st);
                    self.condvar.notify_all();
                    self.notify.notify_waiters();
                    return Ok(event);
                }
            }
            match cancel {
                Some(token) => {
                    tokio::select! {
                        biased;
                        _ = token.cancelled() => return Err(AxiomError::cancelled("cancelled")),
                        _ = notified => {}
                    }
                }
                None => notified.await,
            }
        }
    }

    /// Emits an event and runs `on_push` while the bus lock is still held after the event is
    /// queued. This lets the runtime release the turn's active slot before any consumer can
    /// observe the terminal event. `on_push` must not await or acquire locks in the reverse order.
    pub async fn emit_then<T: Send>(
        &self,
        session_id: SessionId,
        turn_id: Option<TurnId>,
        kind: EventKind,
        capacity: usize,
        on_push: impl FnOnce() -> T + Send,
    ) -> Result<(Arc<Event>, T)> {
        loop {
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.closed {
                    return Err(AxiomError::invalid_state("session closed"));
                }
                st.evict(capacity);
                if st.queue.len() < capacity {
                    let seq = st.next_seq;
                    check_wire_id(seq, "seq")?;
                    st.next_seq = seq.saturating_add(1);
                    let event = Arc::new(Event::new(seq, session_id, turn_id, kind, now_ms()));
                    st.queue.push_back(event.clone());
                    let value = on_push();
                    drop(st);
                    self.condvar.notify_all();
                    self.notify.notify_waiters();
                    return Ok((event, value));
                }
            }
            notified.await;
        }
    }

    /// Subscribes the single consumer at `after_seq`.
    pub fn subscribe(self: &Arc<Self>, after_seq: u64) -> Result<EventStream> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.closed {
            return Err(AxiomError::invalid_state("session closed"));
        }
        if st.active.is_some() {
            return Err(AxiomError::invalid_state("session already has a consumer"));
        }
        let start = if let Some(oldest) = st.queue.front().map(|e| e.seq) {
            let min_after = oldest.saturating_sub(1);
            let max_after = st.high_water;
            if after_seq < min_after {
                return Err(AxiomError::invalid_state("cursor is too old"));
            }
            if after_seq > max_after {
                return Err(AxiomError::invalid_argument(
                    "cursor would skip unread events",
                ));
            }
            if after_seq == 0 {
                oldest
            } else {
                after_seq + 1
            }
        } else {
            // No events yet: initial cursor range is [0, initial high water = 0].
            if after_seq > st.high_water {
                return Err(AxiomError::invalid_argument(
                    "cursor would skip unread events",
                ));
            }
            after_seq + 1
        };
        st.active = Some(ConsumerCursor { next_seq: start });
        Ok(EventStream { bus: self.clone() })
    }

    fn notify_producers(&self) {
        self.condvar.notify_all();
        self.notify.notify_waiters();
    }

    fn release_consumer(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.active = None;
        }
        self.condvar.notify_all();
        self.notify.notify_waiters();
    }

    pub fn close(&self) {
        {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.closed = true;
        }
        self.condvar.notify_all();
        self.notify.notify_waiters();
    }

    // Retained pending the dead-code audit (plan 012); do not remove here.
    #[allow(dead_code)]
    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).closed
    }
}

/// Single-consumer event stream cursor. Dropping releases consumer ownership but keeps unread
/// events in the bus.
pub struct EventStream {
    bus: Arc<SessionBus>,
}

impl EventStream {
    const MAX_BATCH: usize = 64;

    /// Awaits the next available batch (1..=64 events) in `seq` order.
    pub async fn next_batch(&mut self) -> Result<Vec<Event>> {
        loop {
            let notified = self.bus.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.bus.state.lock().unwrap_or_else(|e| e.into_inner());
                if st.closed {
                    return Err(AxiomError::invalid_state("session closed"));
                }
                if let Some(batch) = st.take_batch(Self::MAX_BATCH) {
                    drop(st);
                    self.bus.notify_producers();
                    return Ok(batch.into_iter().map(|e| (*e).clone()).collect());
                }
            }
            notified.await;
        }
    }

    /// Blocks up to `timeout` for the next batch. `timeout = 0` is non-blocking.
    pub fn poll(&mut self, timeout: Duration) -> Result<Option<Vec<Event>>> {
        let deadline = Instant::now().checked_add(timeout);
        let mut st = self.bus.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if st.closed {
                return Err(AxiomError::invalid_state("session closed"));
            }
            if let Some(batch) = st.take_batch(Self::MAX_BATCH) {
                drop(st);
                self.bus.notify_producers();
                return Ok(Some(batch.into_iter().map(|e| (*e).clone()).collect()));
            }
            if timeout.is_zero() {
                return Ok(None);
            }
            let now = Instant::now();
            let Some(deadline) = deadline else {
                return Ok(None);
            };
            if now >= deadline {
                return Ok(None);
            }
            let remaining = deadline - now;
            let (guard, wait) = self
                .bus
                .condvar
                .wait_timeout(st, remaining)
                .unwrap_or_else(|e| e.into_inner());
            st = guard;
            if wait.timed_out() {
                if st.closed {
                    return Err(AxiomError::invalid_state("session closed"));
                }
                if let Some(batch) = st.take_batch(Self::MAX_BATCH) {
                    drop(st);
                    self.bus.notify_producers();
                    return Ok(Some(batch.into_iter().map(|e| (*e).clone()).collect()));
                }
                return Ok(None);
            }
        }
    }
}

impl std::fmt::Debug for EventStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventStream").finish_non_exhaustive()
    }
}

impl Drop for EventStream {
    fn drop(&mut self) {
        self.bus.release_consumer();
    }
}
