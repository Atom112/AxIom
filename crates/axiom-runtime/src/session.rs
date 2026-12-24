//! Session state, handles, turn admission, cancellation, and subscription.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, Weak};

use axiom_core::event::{
    DeltaData, EventKind, SessionCreatedData, TurnCancelledData, TurnCompletedData, TurnFailedData,
    TurnStartedData,
};
use axiom_core::{
    AgentProfile, AxiomError, Event, InvocationId, Message, Result, SessionId, TurnId, TurnInput,
    TurnPolicy, Usage,
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use crate::event_bus::{EventStream, SessionBus};
use crate::runtime::RuntimeInner;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TurnPhase {
    Running,
    Committing,
}

pub(crate) struct ActiveTurn {
    pub turn_id: TurnId,
    pub cancel: CancellationToken,
    pub phase: TurnPhase,
}

pub(crate) struct QueuedTurn {
    pub turn_id: TurnId,
    pub input: TurnInput,
    pub cancel: CancellationToken,
    pub cancelled: bool,
}

pub(crate) struct TurnRequest {
    pub turn_id: TurnId,
    pub input: TurnInput,
    pub cancel: CancellationToken,
    pub cancelled_before_start: bool,
}

pub(crate) enum TurnOutcome {
    Completed {
        reason: axiom_core::event::TurnCompletedReason,
        final_message: Message,
        // Retained pending the dead-code audit (plan 012); do not remove here.
        #[allow(dead_code)]
        usage: Usage,
    },
    Failed {
        error: AxiomError,
    },
    Cancelled,
}

pub(crate) struct SessionInner {
    pub history: Vec<Message>,
    pub initial_messages: Vec<Message>,
    pub initial_written: bool,
    pub active: Option<ActiveTurn>,
    pub queue: VecDeque<QueuedTurn>,
    pub deleting: bool,
    pub deleted: bool,
    pub outcomes: HashMap<TurnId, oneshot::Sender<TurnOutcome>>,
    pub context: Option<String>,
}

pub(crate) struct SessionState {
    pub id: SessionId,
    pub parent_session_id: Option<SessionId>,
    pub parent_invocation_id: Option<InvocationId>,
    pub depth: u32,
    pub profile: AgentProfile,
    pub bus: Arc<SessionBus>,
    pub inner: Mutex<SessionInner>,
    pub runtime: Weak<RuntimeInner>,
}

impl SessionState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        id: SessionId,
        parent_session_id: Option<SessionId>,
        parent_invocation_id: Option<InvocationId>,
        depth: u32,
        profile: AgentProfile,
        history: Vec<Message>,
        initial_messages: Vec<Message>,
        initial_written: bool,
        runtime: Weak<RuntimeInner>,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            parent_session_id,
            parent_invocation_id,
            depth,
            profile,
            bus: SessionBus::new(),
            inner: Mutex::new(SessionInner {
                history,
                initial_messages,
                initial_written,
                active: None,
                queue: VecDeque::new(),
                deleting: false,
                deleted: false,
                outcomes: HashMap::new(),
                context: None,
            }),
            runtime,
        })
    }

    pub fn is_deleted(&self) -> bool {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).deleted
    }
}

/// Public session handle. Cloning is cheap; dropping does not delete the session.
#[derive(Clone)]
pub struct Session {
    pub(crate) state: Arc<SessionState>,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.state.id)
            .finish()
    }
}

impl Session {
    pub fn id(&self) -> SessionId {
        self.state.id
    }

    /// Submits one user turn. Returns immediately after atomically reserving the turn slot.
    pub fn submit(&self, input: TurnInput) -> Result<TurnId> {
        let (turn_id, _) = submit_inner(&self.state, input, false)?;
        Ok(turn_id)
    }

    pub(crate) fn submit_with_outcome(
        &self,
        input: TurnInput,
    ) -> Result<(TurnId, oneshot::Receiver<TurnOutcome>)> {
        let (turn_id, rx) = submit_inner(&self.state, input, true)?;
        Ok((turn_id, rx.expect("outcome receiver requested")))
    }

    /// Requests cooperative cancellation of an active or queued turn.
    pub fn cancel(&self, turn_id: TurnId) -> Result<()> {
        let mut st = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.deleted {
            return Err(AxiomError::not_found("turn not found"));
        }
        if let Some(active) = st.active.as_ref()
            && active.turn_id == turn_id
        {
            if active.phase == TurnPhase::Committing {
                return Err(AxiomError::invalid_state("turn commit has already started"));
            }
            active.cancel.cancel();
            return Ok(());
        }
        for queued in st.queue.iter_mut() {
            if queued.turn_id == turn_id {
                queued.cancelled = true;
                queued.cancel.cancel();
                return Ok(());
            }
        }
        Err(AxiomError::not_found("turn not found"))
    }

    /// Cancels one active tool invocation without cancelling the turn.
    ///
    /// Unknown, completed, or other-session invocations return `not_found`.
    pub fn cancel_invocation(&self, invocation_id: InvocationId) -> Result<()> {
        let runtime = self
            .state
            .runtime
            .upgrade()
            .ok_or_else(|| AxiomError::invalid_state("runtime is no longer available"))?;
        {
            let st = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.deleted {
                return Err(AxiomError::not_found("invocation not found"));
            }
        }
        crate::runtime::cancel_invocation_inner(&runtime, self.state.id, invocation_id)
    }

    /// Sets or clears the temporary session-level system context.
    ///
    /// The context is injected into requests as a system message for turns that start after this
    /// call and is never persisted to history. Whitespace-only text clears it; no event is emitted.
    pub fn set_context(&self, context: Option<String>) -> Result<()> {
        let mut st = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.deleted {
            return Err(AxiomError::invalid_state("session was deleted"));
        }
        if let Some(text) = context.as_deref()
            && !text.trim().is_empty()
            && text.len() > axiom_core::config::MAX_SESSION_CONTEXT_BYTES
        {
            return Err(AxiomError::invalid_argument(
                "session context exceeds maximum size",
            ));
        }
        st.context = context.filter(|text| !text.trim().is_empty());
        Ok(())
    }

    /// Subscribes the single event consumer starting after `after_seq` (0 = from the first retained event).
    pub fn subscribe(&self, after_seq: u64) -> Result<EventStream> {
        let st = self.state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.deleted {
            return Err(AxiomError::invalid_state("session was deleted"));
        }
        drop(st);
        self.state.bus.subscribe(after_seq)
    }

    /// Returns a snapshot of the session's profile.
    pub fn profile(&self) -> AgentProfile {
        self.state.profile.clone()
    }

    /// Returns a snapshot of the committed message history (including imported initial messages).
    pub fn export_messages(&self) -> Vec<Message> {
        self.state
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .history
            .clone()
    }
}

fn submit_inner(
    session: &Arc<SessionState>,
    input: TurnInput,
    want_outcome: bool,
) -> Result<(TurnId, Option<oneshot::Receiver<TurnOutcome>>)> {
    input.validate()?;
    let runtime = session
        .runtime
        .upgrade()
        .ok_or_else(|| AxiomError::invalid_state("runtime is no longer available"))?;
    if runtime.is_shutdown() {
        return Err(AxiomError::invalid_state("runtime is shut down"));
    }
    let mut spawn_req = None;
    let mut outcome_rx = None;
    let turn_id;
    {
        let mut st = session.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.deleted {
            return Err(AxiomError::invalid_state("session was deleted"));
        }
        if st.deleting {
            return Err(AxiomError::session_busy("session is being deleted"));
        }
        let busy = st.active.is_some() || !st.queue.is_empty();
        if busy && session.profile.turn_policy == TurnPolicy::Reject {
            return Err(AxiomError::session_busy(
                "session already has an active turn",
            ));
        }
        let raw = allocate_id(&runtime.next_turn_id)?;
        turn_id = TurnId::new(raw)?;
        let cancel = CancellationToken::new();
        if want_outcome {
            let (tx, rx) = oneshot::channel();
            st.outcomes.insert(turn_id, tx);
            outcome_rx = Some(rx);
        }
        if !busy {
            st.active = Some(ActiveTurn {
                turn_id,
                cancel: cancel.clone(),
                phase: TurnPhase::Running,
            });
            spawn_req = Some(TurnRequest {
                turn_id,
                input,
                cancel,
                cancelled_before_start: false,
            });
        } else {
            st.queue.push_back(QueuedTurn {
                turn_id,
                input,
                cancel,
                cancelled: false,
            });
        }
    }
    if let Some(req) = spawn_req {
        crate::turn::spawn_turn(runtime, session.clone(), req);
    }
    Ok((turn_id, outcome_rx))
}

/// Allocates the next positive ID from a runtime-global counter; never reuses IDs.
pub(crate) fn allocate_id(counter: &std::sync::atomic::AtomicU64) -> Result<u64> {
    let mut current = counter.load(Ordering::SeqCst);
    loop {
        if current >= axiom_core::MAX_SAFE_ID {
            return Err(AxiomError::internal("id space exhausted"));
        }
        match counter.compare_exchange(current, current + 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return Ok(current + 1),
            Err(actual) => current = actual,
        }
    }
}

pub(crate) fn release_and_pick_next(
    runtime: &RuntimeInner,
    session: &SessionState,
    turn_id: TurnId,
) -> Option<TurnRequest> {
    let mut st = session.inner.lock().unwrap_or_else(|e| e.into_inner());
    if st.active.as_ref().map(|a| a.turn_id) != Some(turn_id) {
        return None;
    }
    st.active = None;
    if runtime.is_shutdown() {
        return None;
    }
    let next = st.queue.pop_front()?;
    st.active = Some(ActiveTurn {
        turn_id: next.turn_id,
        cancel: next.cancel.clone(),
        phase: TurnPhase::Running,
    });
    Some(TurnRequest {
        turn_id: next.turn_id,
        input: next.input,
        cancel: next.cancel,
        cancelled_before_start: next.cancelled,
    })
}

pub(crate) fn finish_active(
    runtime: &Arc<RuntimeInner>,
    session: &Arc<SessionState>,
    turn_id: TurnId,
) {
    let mut next_request = None;
    let mut cancelled_outcomes = Vec::new();
    {
        let mut st = session.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.active.as_ref().map(|a| a.turn_id) != Some(turn_id) {
            return;
        }
        st.active = None;
        if runtime.is_shutdown() {
            let queued = std::mem::take(&mut st.queue);
            for q in queued {
                if let Some(tx) = st.outcomes.remove(&q.turn_id) {
                    cancelled_outcomes.push(tx);
                }
            }
        } else {
            let next = st.queue.pop_front();
            if let Some(q) = next {
                st.active = Some(ActiveTurn {
                    turn_id: q.turn_id,
                    cancel: q.cancel.clone(),
                    phase: TurnPhase::Running,
                });
                next_request = Some(TurnRequest {
                    turn_id: q.turn_id,
                    input: q.input,
                    cancel: q.cancel,
                    cancelled_before_start: q.cancelled,
                });
            }
        }
    }
    for tx in cancelled_outcomes {
        let _ = tx.send(TurnOutcome::Cancelled);
    }
    if let Some(req) = next_request {
        crate::turn::spawn_turn(runtime.clone(), session.clone(), req);
    }
}

/// Enqueues a turn terminal event and atomically releases the active slot (and activates the
/// next queued turn, if any) before consumers can observe the terminal event.
pub(crate) async fn emit_turn_terminal(
    runtime: &Arc<RuntimeInner>,
    session: &Arc<SessionState>,
    turn_id: TurnId,
    kind: EventKind,
) -> Result<()> {
    let rt = runtime.clone();
    let sess = session.clone();
    let result = session
        .bus
        .emit_then(
            session.id,
            Some(turn_id),
            kind,
            runtime.config.event_capacity,
            move || release_and_pick_next(&rt, &sess, turn_id),
        )
        .await;
    match result {
        Ok((_event, next_request)) => {
            if let Some(req) = next_request {
                crate::turn::spawn_turn(runtime.clone(), session.clone(), req);
            }
            Ok(())
        }
        Err(e) => {
            finish_active(runtime, session, turn_id);
            Err(e)
        }
    }
}

pub(crate) fn send_outcome(session: &SessionState, turn_id: TurnId, outcome: TurnOutcome) {
    let tx = session
        .inner
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .outcomes
        .remove(&turn_id);
    if let Some(tx) = tx {
        let _ = tx.send(outcome);
    }
}

/// Emits the session-created event for a just-created session (bus starts empty).
pub(crate) fn emit_session_created(session: &SessionState, capacity: usize) -> Result<Arc<Event>> {
    let data = SessionCreatedData {
        session_id: session.id,
        parent_session_id: session.parent_session_id,
        profile: session.profile.clone(),
    };
    session
        .bus
        .push_initial(session.id, None, EventKind::SessionCreated(data), capacity)
}

/// Helper used by the turn driver to emit turn events.
pub(crate) async fn emit_turn_event(
    session: &SessionState,
    turn_id: TurnId,
    kind: EventKind,
    cancel: Option<&CancellationToken>,
) -> Result<Arc<Event>> {
    let runtime = session
        .runtime
        .upgrade()
        .ok_or_else(|| AxiomError::invalid_state("runtime is no longer available"))?;
    session
        .bus
        .emit(
            session.id,
            Some(turn_id),
            kind,
            runtime.config.event_capacity,
            cancel,
        )
        .await
}

pub(crate) async fn emit_terminal_event(
    session: &SessionState,
    turn_id: TurnId,
    kind: EventKind,
) -> Result<()> {
    emit_turn_event(session, turn_id, kind, None)
        .await
        .map(|_| ())
}

pub(crate) fn make_turn_started(turn_id: TurnId) -> EventKind {
    EventKind::TurnStarted(TurnStartedData { turn_id })
}

pub(crate) fn make_turn_cancelled(turn_id: TurnId) -> EventKind {
    EventKind::TurnCancelled(TurnCancelledData { turn_id })
}

pub(crate) fn make_turn_completed(
    reason: axiom_core::event::TurnCompletedReason,
    final_message: Message,
    usage: Usage,
) -> EventKind {
    EventKind::TurnCompleted(TurnCompletedData {
        reason,
        final_message,
        usage,
    })
}

pub(crate) fn make_turn_failed(error: AxiomError) -> EventKind {
    EventKind::TurnFailed(TurnFailedData { error })
}

pub(crate) fn make_text_delta(delta: String) -> EventKind {
    EventKind::TextDelta(DeltaData { delta })
}

pub(crate) fn make_reasoning_delta(delta: String) -> EventKind {
    EventKind::ReasoningDelta(DeltaData { delta })
}
