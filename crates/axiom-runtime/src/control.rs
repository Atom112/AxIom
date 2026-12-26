//! Outcome-oriented controlled session: internal event pump, approval wiring, and
//! child-stream auto-subscription over one session.
//!
//! A [`ControlledSession`] wraps one [`Session`] and owns its single event-stream
//! subscription, so the host never pumps events manually. [`run`](ControlledSession::run)
//! resolves with a [`TurnOutcome`] when the turn terminates, approvals are answered
//! in-process by an [`ApprovalHandler`] (never through the event stream), and sub-agent
//! child streams are subscribed automatically as `subagent.started` arrives.
//!
//! Lifecycle: the pump runs on the runtime's internal Tokio pool. [`close`] releases the
//! subscription, cancels turns submitted through the wrapper, and settles pending
//! [`run`] futures with [`TurnOutcome::Cancelled`]. The wrapper holds no runtime state of
//! its own; a closed wrapper only denies approvals, and the underlying session keeps its
//! committed history and stays usable through plain [`Runtime`]/[`Session`] calls.
//!
//! [`close`]: ControlledSession::close
//! [`run`]: ControlledSession::run

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use axiom_core::event::{Event, EventKind, TurnCompletedReason};
use axiom_core::{
    AxiomError, InvocationId, Message, Result, SessionId, Tool, ToolSpec, TurnId, TurnInput, Usage,
};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use crate::host::{
    ActionRisk, ApprovalDecision, ApprovalHandler, ApprovalHook, ApprovalPolicy, ApprovalRequest,
};
use crate::runtime::Runtime;
use crate::session::Session;

/// Terminal result of one turn, delivered by [`ControlledSession::run`].
#[derive(Debug, Clone)]
pub enum TurnOutcome {
    /// The turn committed successfully; `final_message` is the last assistant message.
    Completed {
        reason: TurnCompletedReason,
        final_message: Message,
        usage: Usage,
    },
    /// The turn failed; the staged turn history was discarded.
    Failed { error: AxiomError },
    /// The turn was cancelled, either explicitly or because the wrapper was closed.
    Cancelled,
}

/// Options for [`Runtime::controlled_session`].
pub struct ControlOptions {
    /// Risks that execute without consulting [`ControlOptions::approval`]
    /// (default: `[Read]`).
    pub auto_allow: Vec<ActionRisk>,
    /// In-process approval callback. `None` denies every gated call that is not
    /// auto-allowed with `permission_denied` ("denied by user").
    pub approval: Option<Arc<dyn ApprovalHandler>>,
}

impl Default for ControlOptions {
    fn default() -> Self {
        Self {
            auto_allow: vec![ActionRisk::Read],
            approval: None,
        }
    }
}

impl std::fmt::Debug for ControlOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlOptions")
            .field("auto_allow", &self.auto_allow)
            .field("approval", &self.options_approval_debug())
            .finish()
    }
}

impl ControlOptions {
    fn options_approval_debug(&self) -> &'static str {
        if self.approval.is_some() {
            "Some(<handler>)"
        } else {
            "None"
        }
    }
}

/// Event listener callback; invoked on the runtime's internal pool without any lock held.
pub type EventListener = Arc<dyn Fn(&Event) + Send + Sync>;

pub(crate) struct ControlInner {
    pub(crate) state: std::sync::Mutex<ControlState>,
    /// Wakes all pumps when the wrapper closes.
    pub(crate) shutdown: tokio::sync::Notify,
    pub(crate) runtime: Runtime,
    pub(crate) session_id: SessionId,
    pub(crate) options: Arc<ControlOptions>,
}

pub(crate) struct ControlState {
    pub(crate) listeners: Vec<(usize, EventListener)>,
    /// Auto-subscribed child pump tasks, keyed by child session id.
    pub(crate) children: HashMap<SessionId, AbortHandle>,
    pub(crate) main_pump: Option<AbortHandle>,
    /// Terminal outcomes that arrived before their `run` waiter registered.
    pub(crate) outcomes: HashMap<TurnId, TurnOutcome>,
    /// One waiter per in-flight `run` future.
    pub(crate) waiters: HashMap<TurnId, oneshot::Sender<TurnOutcome>>,
    /// Turns submitted through the wrapper whose terminal event the pump has not seen.
    pub(crate) pending: HashSet<TurnId>,
    pub(crate) next_listener_id: usize,
    pub(crate) closed: bool,
}

impl ControlInner {
    /// Dispatches one event: notifies listeners (outside any lock), records terminal
    /// outcomes, and spawns child pumps for `subagent.started`.
    /// Returns `false` when the wrapper is closed and the calling pump must exit.
    pub(crate) fn dispatch(self: &Arc<Self>, event: &Event) -> bool {
        let (listeners, child_to_spawn) = {
            let mut st = self.state.lock().unwrap();
            if st.closed {
                return false;
            }
            let listeners: Vec<EventListener> =
                st.listeners.iter().map(|(_, l)| Arc::clone(l)).collect();
            let mut record = None;
            if let Some(turn_id) = event.turn_id {
                match &event.kind {
                    EventKind::TurnCompleted(data) => {
                        st.pending.remove(&turn_id);
                        record = Some((
                            turn_id,
                            TurnOutcome::Completed {
                                reason: data.reason,
                                final_message: data.final_message.clone(),
                                usage: data.usage,
                            },
                        ));
                    }
                    EventKind::TurnFailed(data) => {
                        st.pending.remove(&turn_id);
                        record = Some((
                            turn_id,
                            TurnOutcome::Failed {
                                error: data.error.clone(),
                            },
                        ));
                    }
                    EventKind::TurnCancelled(_) => {
                        st.pending.remove(&turn_id);
                        record = Some((turn_id, TurnOutcome::Cancelled));
                    }
                    _ => {}
                }
            }
            if let Some((turn_id, outcome)) = record {
                if let Some(tx) = st.waiters.remove(&turn_id) {
                    let _ = tx.send(outcome);
                } else {
                    st.outcomes.insert(turn_id, outcome);
                }
            }
            let mut child_to_spawn = None;
            let mut child_finished = None;
            match &event.kind {
                EventKind::SubagentStarted(data) => {
                    if !st.children.contains_key(&data.child_session_id) {
                        child_to_spawn = Some(data.child_session_id);
                    }
                }
                EventKind::SubagentFinished(data) => {
                    child_finished = Some(data.child_session_id);
                }
                _ => {}
            }
            if let Some(child_id) = child_finished {
                st.children.remove(&child_id);
            }
            (listeners, child_to_spawn)
        };
        for listener in &listeners {
            listener(event);
        }
        if let Some(child_id) = child_to_spawn {
            if let Some(handle) = spawn_child_pump(Arc::clone(self), child_id) {
                self.state.lock().unwrap().children.insert(child_id, handle);
            }
        }
        true
    }

    /// Settles every in-flight `run` future with `Cancelled`; used by close and by the
    /// main pump when the stream closes without a terminal event (runtime shutdown).
    pub(crate) fn settle_all(&self) {
        let mut st = self.state.lock().unwrap();
        for (_, tx) in st.waiters.drain() {
            let _ = tx.send(TurnOutcome::Cancelled);
        }
        st.outcomes.clear();
        st.pending.clear();
    }
}

/// Controlled session handle. Clone is cheap; dropping does not close the wrapper.
#[derive(Clone)]
pub struct ControlledSession {
    pub(crate) session: Session,
    pub(crate) inner: Arc<ControlInner>,
    pub(crate) hook: Arc<ApprovalHook>,
}

impl std::fmt::Debug for ControlledSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let closed = self.inner.state.lock().unwrap().closed;
        f.debug_struct("ControlledSession")
            .field("session_id", &self.session.id())
            .field("closed", &closed)
            .finish()
    }
}

impl ControlledSession {
    pub(crate) fn new(runtime: Runtime, session: Session, options: ControlOptions) -> Result<Self> {
        let inner = Arc::new(ControlInner {
            state: std::sync::Mutex::new(ControlState {
                listeners: Vec::new(),
                children: HashMap::new(),
                main_pump: None,
                outcomes: HashMap::new(),
                waiters: HashMap::new(),
                pending: HashSet::new(),
                next_listener_id: 0,
                closed: false,
            }),
            shutdown: tokio::sync::Notify::new(),
            runtime: runtime.clone(),
            session_id: session.id(),
            options: Arc::new(options),
        });
        let handler = Arc::new(BridgeApprovalHandler {
            shared: Arc::downgrade(&inner),
        });
        let hook = ApprovalHook::new(handler, ApprovalPolicy::default());
        runtime.register_turn_hook(hook.clone())?;
        let this = Self {
            session,
            inner,
            hook,
        };
        // Take the session's single subscription before returning so no other consumer can
        // claim the cursor; retained events are replayed from seq 1.
        let stream = this.session.subscribe(0)?;
        let shared = this.inner.clone();
        let task = this
            .inner
            .runtime
            .inner
            .handle
            .spawn(async move { pump(stream, shared, None).await });
        this.inner.state.lock().unwrap().main_pump = Some(task.abort_handle());
        Ok(this)
    }

    /// The wrapped session id.
    pub fn id(&self) -> SessionId {
        self.session.id()
    }

    /// The wrapped [`Session`] handle (dropping it does not delete the session).
    pub fn session(&self) -> &Session {
        &self.session
    }

    /// Registers a host-tool action: tool spec plus approval metadata on this wrapper's hook.
    ///
    /// Fails with `invalid_argument` on duplicate names; the tool registration rolls back
    /// on metadata failure. A blank `title` falls back to the tool name. Fails with
    /// `invalid_state` after [`close`](Self::close).
    pub fn register_action(&self, tool: ToolSpec, title: &str, risk: ActionRisk) -> Result<()> {
        self.check_open()?;
        self.runtime()
            .register_host_action(&self.hook, tool, title, risk)
    }

    /// Registers a Rust-tool action: tool plus approval metadata on this wrapper's hook.
    ///
    /// Same duplicate, rollback, and close semantics as
    /// [`register_action`](Self::register_action).
    pub fn register_rust_action(
        &self,
        tool: Arc<dyn Tool>,
        title: &str,
        risk: ActionRisk,
    ) -> Result<()> {
        self.check_open()?;
        self.runtime()
            .register_tool_action(&self.hook, tool, title, risk)
    }

    /// Removes approval metadata and the tool registration for one action.
    ///
    /// Missing metadata is tolerated; a missing tool registration returns `not_found`.
    /// Fails with `invalid_state` after [`close`](Self::close).
    pub fn unregister_action(&self, name: &str) -> Result<()> {
        self.check_open()?;
        self.hook.unregister_action(name);
        self.runtime().unregister_tool(name)
    }

    /// Adds an event listener receiving every event from this session and its
    /// auto-subscribed child streams, in `seq` order per session.
    ///
    /// Listeners run on the runtime's internal pool without any lock held; they must not
    /// block, re-enter this wrapper, or hold the event reference beyond the callback.
    /// Returns an id usable with [`remove_listener`](Self::remove_listener).
    pub fn on_event(&self, listener: impl Fn(&Event) + Send + Sync + 'static) -> usize {
        let mut st = self.inner.state.lock().unwrap();
        let id = st.next_listener_id;
        st.next_listener_id += 1;
        st.listeners.push((id, Arc::new(listener)));
        id
    }

    /// Removes a listener; unknown ids are ignored.
    pub fn remove_listener(&self, id: usize) {
        self.inner
            .state
            .lock()
            .unwrap()
            .listeners
            .retain(|(lid, _)| *lid != id);
    }

    /// Submits one turn and resolves with its terminal outcome.
    ///
    /// The wrapper's pump consumes the session stream concurrently; if the terminal event
    /// was already dispatched, the recorded outcome is returned instead of registering a
    /// new waiter, so every call resolves exactly once. Returns `invalid_state` after
    /// [`close`](Self::close) or when the session was deleted; admission errors follow
    /// [`Session::submit`].
    ///
    /// [`Session::submit`]: crate::session::Session::submit
    pub async fn run(&self, input: TurnInput) -> Result<TurnOutcome> {
        let turn_id = self.submit(input)?;
        let rx = {
            let mut st = self.inner.state.lock().unwrap();
            if let Some(outcome) = st.outcomes.remove(&turn_id) {
                return Ok(outcome);
            }
            let (tx, rx) = oneshot::channel();
            st.waiters.insert(turn_id, tx);
            rx
        };
        // A dropped sender means close() settled the waiter or the pump settled on stream
        // close; both surface as cancellation, matching the exactly-one-outcome contract.
        Ok(rx.await.unwrap_or(TurnOutcome::Cancelled))
    }

    /// Submits one turn without waiting for the terminal outcome.
    ///
    /// Fails with `invalid_state` after [`close`](Self::close); other errors follow
    /// [`Session::submit`]. The wrapper's pump still records the outcome, so a subsequent
    /// [`run`] on another turn is unaffected.
    ///
    /// [`Session::submit`]: crate::session::Session::submit
    /// [`run`]: Self::run
    pub fn submit(&self, input: TurnInput) -> Result<TurnId> {
        self.check_open()?;
        let turn_id = self.session.submit(input)?;
        self.inner.state.lock().unwrap().pending.insert(turn_id);
        Ok(turn_id)
    }

    /// Requests cooperative cancellation of one turn (active or queued).
    ///
    /// Cancelled turns deliver [`TurnOutcome::Cancelled`] to their `run` future.
    pub fn cancel(&self, turn_id: TurnId) -> Result<()> {
        self.session.cancel(turn_id)
    }

    /// Requests cancellation of one tool invocation without cancelling the whole turn.
    pub fn cancel_invocation(&self, invocation_id: InvocationId) -> Result<()> {
        self.session.cancel_invocation(invocation_id)
    }

    /// Sets or clears the temporary session-level system context
    /// (see [`Session::set_context`]).
    ///
    /// [`Session::set_context`]: crate::session::Session::set_context
    pub fn set_context(&self, context: Option<String>) -> Result<()> {
        self.session.set_context(context)
    }

    /// Snapshot of the session's committed message history.
    pub fn export_messages(&self) -> Vec<Message> {
        self.session.export_messages()
    }

    /// Closes the wrapper: stops the pump and child pumps, cancels every turn submitted
    /// through the wrapper, and settles in-flight [`run`](Self::run) futures with
    /// [`TurnOutcome::Cancelled`].
    ///
    /// Closing is idempotent. The wrapper's approval hook stays registered on the runtime
    /// (turn hooks cannot be unregistered) but its action metadata is cleared and all
    /// gated calls are denied once closed; the underlying session is not deleted and its
    /// committed history is retained. Keep the wrapper alive (or call
    /// [`unregister_action`](Self::unregister_action)) while its actions are in use.
    pub async fn close(&self) -> Result<()> {
        let (pending, waiters) = {
            let mut st = self.inner.state.lock().unwrap();
            if st.closed {
                return Ok(());
            }
            st.closed = true;
            (
                st.pending.drain().collect::<Vec<TurnId>>(),
                st.waiters
                    .drain()
                    .collect::<Vec<(TurnId, oneshot::Sender<TurnOutcome>)>>(),
            )
        };
        // Cancel first so the driver starts unwinding while waiters are settled.
        for turn_id in pending {
            let _ = self.session.cancel(turn_id);
        }
        for (_, tx) in waiters {
            let _ = tx.send(TurnOutcome::Cancelled);
        }
        self.inner.shutdown.notify_waiters();
        let (children, main_pump) = {
            let mut st = self.inner.state.lock().unwrap();
            (std::mem::take(&mut st.children), st.main_pump.take())
        };
        for (_, child) in children {
            child.abort();
        }
        if let Some(pump) = main_pump {
            pump.abort();
        }
        // Clear this wrapper's approval metadata; the hook stays registered but empty.
        for name in self.hook.action_names() {
            self.hook.unregister_action(&name);
        }
        Ok(())
    }

    fn runtime(&self) -> &Runtime {
        &self.inner.runtime
    }

    fn check_open(&self) -> Result<()> {
        if self.inner.state.lock().unwrap().closed {
            return Err(AxiomError::invalid_state("controlled session closed"));
        }
        Ok(())
    }
}

/// Pumps one event stream, dispatching each event and spawning child pumps for
/// `subagent.started`. Exits when the wrapper closes, the stream closes, or the task is
/// aborted; on a non-close exit it settles outstanding waiters (runtime shutdown).
async fn pump(stream: crate::EventStream, shared: Arc<ControlInner>, is_child: Option<SessionId>) {
    let mut stream = stream;
    loop {
        let batch = tokio::select! {
            biased;
            _ = shared.shutdown.notified() => break,
            batch = stream.next_batch() => match batch {
                Ok(batch) => batch,
                Err(_) => break,
            },
        };
        for event in &batch {
            if !shared.dispatch(event) {
                break;
            }
        }
        // A child pump stops once its session's turn terminates; the child session itself
        // stays available for export and explicit deletion by the host.
        if let Some(child_id) = is_child
            && batch.iter().any(|event| {
                matches!(
                    event.kind,
                    EventKind::TurnCompleted(_)
                        | EventKind::TurnFailed(_)
                        | EventKind::TurnCancelled(_)
                )
            })
        {
            shared.state.lock().unwrap().children.remove(&child_id);
            return;
        }
    }
    if shared.state.lock().unwrap().closed {
        return;
    }
    // Stream closed without the wrapper closing (runtime shutdown): settle in-flight runs.
    shared.settle_all();
}

/// Subscribes to a child session stream and returns the pump task handle.
///
/// Returns `None` when the child cannot be subscribed (unknown session or a second
/// consumer already holds the stream); the `subagent.started` event is then simply not
/// mirrored, which keeps the parent turn running.
fn spawn_child_pump(shared: Arc<ControlInner>, child_id: SessionId) -> Option<AbortHandle> {
    let session = shared.runtime.session(child_id).ok()?;
    let stream = session.subscribe(0).ok()?;
    let task_shared = shared.clone();
    let handle = shared
        .runtime
        .inner
        .handle
        .spawn(async move { pump(stream, task_shared, Some(child_id)).await });
    Some(handle.abort_handle())
}

/// Approval handler backing the wrapper's hook.
///
/// Applies the wrapper's policy to sessions owned by the wrapper (the wrapped session and
/// its sub-agent chain); sessions owned by other wrappers or plain sessions pass through
/// so one wrapper never gates another consumer's tools. A dropped or closed wrapper denies
/// its own gated calls.
struct BridgeApprovalHandler {
    shared: Weak<ControlInner>,
}

#[async_trait]
impl ApprovalHandler for BridgeApprovalHandler {
    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
        let Some(inner) = self.shared.upgrade() else {
            return Ok(ApprovalDecision::Deny);
        };
        let options = inner.options.clone();
        if inner.state.lock().unwrap().closed || !owns_session(&inner, request.session_id) {
            return Ok(ApprovalDecision::Deny);
        }
        if options.auto_allow.contains(&request.risk) {
            return Ok(ApprovalDecision::Allow);
        }
        match options.approval.as_ref() {
            None => Ok(ApprovalDecision::Deny),
            Some(handler) => Ok(handler
                .approve(request)
                .await
                .unwrap_or(ApprovalDecision::Deny)),
        }
    }
}

/// Walks the parent chain from `session_id` to its root and checks that the root is the
/// wrapper's own session. Depth is bounded by `max_subagent_depth` (≤ 3); unknown
/// sessions are treated as foreign.
fn owns_session(inner: &ControlInner, session_id: SessionId) -> bool {
    let mut current = session_id;
    loop {
        let Ok(state) = inner.runtime.inner.session_state(current) else {
            return false;
        };
        match state.parent_session_id {
            Some(parent) => current = parent,
            None => return current == inner.session_id,
        }
    }
}
