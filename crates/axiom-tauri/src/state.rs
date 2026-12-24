//! Shared Tauri application state: runtime ownership, window/session ownership, subscriptions,
//! pending host-tool invocations, and window cleanup.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use axiom_core::event::{Event, EventKind};
use axiom_core::{
    AgentProfile, AxiomError, ErrorCode, HookConfig, HookId, HookRequestId, HookResponse,
    InvocationId, Message, Result, SessionConfig, SessionId, ToolOutput, TurnId, TurnInput,
};
use axiom_runtime::{EventStream, Runtime};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

struct Subscription {
    cancel: CancellationToken,
    join: JoinHandle<()>,
}

struct PendingInvocation {
    session_id: SessionId,
    window: String,
}

struct PendingHook {
    session_id: SessionId,
    window: String,
}

/// Observer invoked synchronously while the single consumer task forwards a batch.
pub type Observer = Arc<dyn Fn(&[Arc<Event>]) + Send + Sync>;

/// Event batch sink used by the Tauri `Channel` adapter (or test sinks).
pub type Sink = Arc<dyn Fn(Vec<Arc<Event>>) -> std::result::Result<(), ()> + Send + Sync>;

#[derive(Default)]
struct StateInner {
    owners: HashMap<SessionId, String>,
    pending: HashMap<InvocationId, PendingInvocation>,
    hook_owners: HashMap<HookId, String>,
    pending_hooks: HashMap<HookRequestId, PendingHook>,
    subscriptions: HashMap<SessionId, Subscription>,
    active_turns: HashMap<SessionId, HashSet<TurnId>>,
    observer: Option<Observer>,
}

/// Shared Tauri application state. Cloneable cheaply; all maps live behind one short lock.
#[derive(Clone)]
pub struct AgentState {
    runtime: Runtime,
    inner: Arc<Mutex<StateInner>>,
}

impl AgentState {
    /// Creates state backed by an already constructed runtime.
    pub fn new(runtime: Runtime) -> Self {
        Self {
            runtime,
            inner: Arc::new(Mutex::new(StateInner::default())),
        }
    }

    /// Returns the wrapped runtime (used by host setup code for tool/provider registration).
    pub fn runtime(&self) -> &Runtime {
        &self.runtime
    }

    /// Installs an optional synchronous observer called while the single consumer task forwards a
    /// batch. The observer must not block; examples use it to asynchronously answer bridge requests
    /// without creating a second subscription.
    pub fn set_event_observer(&self, observer: Option<Observer>) {
        self.lock().observer = observer;
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StateInner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ensure_owner(&self, window: &str, session_id: SessionId) -> Result<()> {
        let inner = self.lock();
        match inner.owners.get(&session_id) {
            Some(owner) if owner == window => Ok(()),
            _ => Err(AxiomError::not_found("session not found for this window")),
        }
    }

    /// Creates a session owned by the given window label.
    pub fn create_for(&self, window: &str, config: SessionConfig) -> Result<SessionId> {
        let id = self.runtime.create_session(config)?;
        self.lock().owners.insert(id, window.to_owned());
        Ok(id)
    }

    /// Restores a session with a preserved ID and inline history, owned by the given window.
    pub fn restore_for(
        &self,
        window: &str,
        id: SessionId,
        profile: AgentProfile,
        messages: Vec<Message>,
    ) -> Result<SessionId> {
        let id = self.runtime.import_session(id, profile, messages)?;
        self.lock().owners.insert(id, window.to_owned());
        Ok(id)
    }

    /// Lists `{session_id, profile}` entries for sessions owned by the given window, sorted by ID.
    pub fn list_for(&self, window: &str) -> Vec<serde_json::Value> {
        let ids: Vec<SessionId> = {
            let inner = self.lock();
            let mut ids: Vec<SessionId> = inner
                .owners
                .iter()
                .filter(|(_, owner)| owner.as_str() == window)
                .map(|(id, _)| *id)
                .collect();
            ids.sort();
            ids
        };
        ids.into_iter()
            .filter_map(|id| {
                let profile = self.runtime.session(id).ok()?.profile();
                Some(serde_json::json!({
                    "session_id": id.get(),
                    "profile": profile,
                }))
            })
            .collect()
    }

    /// Submits a turn on a window-owned session.
    pub fn submit_for(
        &self,
        window: &str,
        session_id: SessionId,
        input: TurnInput,
    ) -> Result<TurnId> {
        self.ensure_owner(window, session_id)?;
        let session = self.runtime.session(session_id)?;
        let turn_id = session.submit(input)?;
        let owned = {
            let mut inner = self.lock();
            let owned = inner
                .owners
                .get(&session_id)
                .is_some_and(|owner| owner == window);
            if owned {
                inner
                    .active_turns
                    .entry(session_id)
                    .or_default()
                    .insert(turn_id);
            }
            owned
        };
        if !owned {
            if let Err(err) = session.cancel(turn_id)
                && !matches!(err.code, ErrorCode::NotFound | ErrorCode::InvalidState)
            {
                return Err(err);
            }
            return Err(AxiomError::not_found("session not found for this window"));
        }
        Ok(turn_id)
    }

    /// Cancels a turn on a window-owned session.
    pub fn cancel_for(&self, window: &str, session_id: SessionId, turn_id: TurnId) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.runtime.session(session_id)?.cancel(turn_id)
    }

    /// Sets or clears the temporary session context for a window-owned session.
    pub fn set_context_for(
        &self,
        window: &str,
        session_id: SessionId,
        context: Option<String>,
    ) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.runtime.session(session_id)?.set_context(context)
    }

    /// Exports committed messages of a window-owned session.
    pub fn export_for(&self, window: &str, session_id: SessionId) -> Result<Vec<Message>> {
        self.ensure_owner(window, session_id)?;
        Ok(self.runtime.session(session_id)?.export_messages())
    }

    /// Completes a pending host-tool invocation only if it belongs to this window.
    pub fn complete_tool_for(
        &self,
        window: &str,
        invocation_id: InvocationId,
        output: ToolOutput,
    ) -> Result<()> {
        output.validate()?;
        let info = {
            let inner = self.lock();
            inner
                .pending
                .get(&invocation_id)
                .map(|p| PendingInvocation {
                    session_id: p.session_id,
                    window: p.window.clone(),
                })
        };
        let info = info.ok_or_else(|| AxiomError::not_found("invocation not found"))?;
        if info.window != window {
            return Err(AxiomError::not_found(
                "invocation not found for this window",
            ));
        }
        let result = self.runtime.complete_tool(invocation_id, output);
        self.lock().pending.remove(&invocation_id);
        result
    }

    /// Emits a `tool.progress` delta for an invocation owned by this window.
    pub fn tool_progress_for(
        &self,
        window: &str,
        invocation_id: InvocationId,
        delta: &str,
    ) -> Result<()> {
        let info = {
            let inner = self.lock();
            inner
                .pending
                .get(&invocation_id)
                .map(|p| PendingInvocation {
                    session_id: p.session_id,
                    window: p.window.clone(),
                })
        };
        let info = info.ok_or_else(|| AxiomError::not_found("invocation not found"))?;
        if info.window != window {
            return Err(AxiomError::not_found(
                "invocation not found for this window",
            ));
        }
        self.runtime.tool_progress(invocation_id, delta)
    }

    /// Cancels one active invocation on a window-owned session.
    pub fn cancel_invocation_for(
        &self,
        window: &str,
        session_id: SessionId,
        invocation_id: InvocationId,
    ) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.runtime.cancel_invocation(session_id, invocation_id)
    }

    /// Registers a host hook owned by the given window.
    pub fn hook_register_for(&self, window: &str, config: HookConfig) -> Result<HookId> {
        let id = self.runtime.register_host_hook(config)?;
        self.lock().hook_owners.insert(id, window.to_owned());
        Ok(id)
    }

    /// Unregisters a host hook only when it belongs to the calling window.
    pub fn hook_unregister_for(&self, window: &str, hook_id: HookId) -> Result<()> {
        {
            let mut inner = self.lock();
            match inner.hook_owners.get(&hook_id) {
                Some(owner) if owner == window => {
                    inner.hook_owners.remove(&hook_id);
                }
                _ => return Err(AxiomError::not_found("hook not found for this window")),
            }
        }
        self.runtime.unregister_host_hook(hook_id)
    }

    /// Answers a pending `hook.request` only when it belongs to the calling window.
    pub fn hook_respond_for(
        &self,
        window: &str,
        request_id: HookRequestId,
        response: HookResponse,
    ) -> Result<()> {
        let info = {
            let inner = self.lock();
            inner
                .pending_hooks
                .get(&request_id)
                .map(|p| (p.session_id, p.window.clone()))
        };
        let (_, owner) = info.ok_or_else(|| AxiomError::not_found("hook request not found"))?;
        if owner != window {
            return Err(AxiomError::not_found(
                "hook request not found for this window",
            ));
        }
        let result = self.runtime.hook_respond(request_id, response);
        let keep_pending = matches!(&result, Err(e) if e.code == ErrorCode::InvalidArgument);
        if !keep_pending {
            self.lock().pending_hooks.remove(&request_id);
        }
        result
    }

    /// Deletes an idle window-owned session, then stops its subscription task.
    pub async fn delete_for(&self, window: &str, session_id: SessionId) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.runtime.delete_session(session_id)?;
        self.stop_subscription(session_id).await;
        let mut inner = self.lock();
        inner.owners.remove(&session_id);
        inner.pending.retain(|_, p| p.session_id != session_id);
        inner
            .pending_hooks
            .retain(|_, p| p.session_id != session_id);
        inner.active_turns.remove(&session_id);
        Ok(())
    }

    async fn stop_subscription(&self, session_id: SessionId) {
        let sub = self.lock().subscriptions.remove(&session_id);
        if let Some(sub) = sub {
            sub.cancel.cancel();
            let _ = sub.join.await;
        }
    }

    /// Starts (or replaces) the single consumer task for a session and forwards batches to `sink`.
    ///
    /// The task uses `next_batch().await` and is driven by the async runtime; it never blocks a
    /// UI thread and never mirrors child session events into the parent stream.
    pub async fn subscribe_with_sink(
        &self,
        window: &str,
        session_id: SessionId,
        after_seq: u64,
        sink: Sink,
    ) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.stop_subscription(session_id).await;
        let stream = self.runtime.session(session_id)?.subscribe(after_seq)?;
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let state = self.clone();
        let window_label = window.to_owned();
        let sink_for_task = sink.clone();
        let join = tokio::spawn(async move {
            state
                .pump_session(window_label, session_id, stream, task_cancel, sink_for_task)
                .await;
        });
        let mut inner = self.lock();
        inner
            .subscriptions
            .insert(session_id, Subscription { cancel, join });
        Ok(())
    }

    async fn pump_session(
        &self,
        window: String,
        session_id: SessionId,
        mut stream: EventStream,
        cancel: CancellationToken,
        sink: Sink,
    ) {
        loop {
            let batch = tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                res = stream.next_batch() => match res {
                    Ok(batch) => batch,
                    Err(_) => break,
                },
            };
            self.observe_events(&window, session_id, &batch);
            let observer = self.lock().observer.clone();
            if let Some(observer) = observer {
                observer(&batch);
            }
            if sink(batch.clone()).is_err() {
                // Delivery failed (window destroyed / channel closed): stop and revoke pending calls.
                self.revoke_session(session_id);
                break;
            }
        }
        drop(stream);
    }

    fn observe_events(&self, window: &str, session_id: SessionId, batch: &[Arc<Event>]) {
        let mut inner = self.lock();
        for event in batch {
            match &event.kind {
                EventKind::TurnStarted(data) => {
                    let _ = data;
                    if let Some(turn_id) = event.turn_id {
                        inner
                            .active_turns
                            .entry(session_id)
                            .or_default()
                            .insert(turn_id);
                    }
                }
                EventKind::TurnCompleted(_)
                | EventKind::TurnFailed(_)
                | EventKind::TurnCancelled(_) => {
                    match event.turn_id {
                        Some(turn_id) => {
                            if let Some(turns) = inner.active_turns.get_mut(&session_id) {
                                turns.remove(&turn_id);
                                if turns.is_empty() {
                                    inner.active_turns.remove(&session_id);
                                }
                            }
                        }
                        None => {
                            inner.active_turns.remove(&session_id);
                        }
                    }
                    inner.pending.retain(|_, p| p.session_id != session_id);
                    inner
                        .pending_hooks
                        .retain(|_, p| p.session_id != session_id);
                }
                EventKind::SubagentStarted(data) => {
                    inner
                        .owners
                        .entry(data.child_session_id)
                        .or_insert_with(|| window.to_owned());
                }
                EventKind::ToolInvocationRequested(data) => {
                    inner.pending.insert(
                        data.invocation_id,
                        PendingInvocation {
                            session_id,
                            window: window.to_owned(),
                        },
                    );
                }
                EventKind::ToolCompleted(data) => {
                    inner.pending.remove(&data.invocation_id);
                }
                EventKind::HookRequest(data) => {
                    inner.pending_hooks.insert(
                        data.request_id,
                        PendingHook {
                            session_id,
                            window: window.to_owned(),
                        },
                    );
                }
                _ => {}
            }
        }
    }

    fn revoke_session(&self, session_id: SessionId) {
        let turns = {
            let mut inner = self.lock();
            inner.pending.retain(|_, p| p.session_id != session_id);
            inner
                .pending_hooks
                .retain(|_, p| p.session_id != session_id);
            let turns = inner.active_turns.remove(&session_id).unwrap_or_default();
            inner.subscriptions.remove(&session_id);
            turns
        };
        if let Ok(session) = self.runtime.session(session_id) {
            for turn in turns {
                let _ = session.cancel(turn);
            }
        }
    }

    /// Stops the subscription task of a window-owned session.
    pub async fn unsubscribe_for(&self, window: &str, session_id: SessionId) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.stop_subscription(session_id).await;
        Ok(())
    }

    /// Stops every task and cancels active turns owned by a destroyed window.
    pub async fn cleanup_window(&self, window: &str) {
        let (owned, sessions, subs, hooks) = {
            let mut inner = self.lock();
            let owned: Vec<SessionId> = inner
                .owners
                .iter()
                .filter_map(|(sid, owner)| (owner == window).then_some(*sid))
                .collect();
            let mut subs = Vec::new();
            for sid in &owned {
                if let Some(sub) = inner.subscriptions.remove(sid) {
                    subs.push(sub);
                }
            }
            let active: Vec<(SessionId, TurnId)> = {
                let mut active = Vec::new();
                for sid in &owned {
                    if let Some(turns) = inner.active_turns.remove(sid) {
                        for turn in turns {
                            active.push((*sid, turn));
                        }
                    }
                }
                active
            };
            for sid in &owned {
                inner.owners.remove(sid);
            }
            inner.pending.retain(|_, p| p.window != window);
            inner.pending_hooks.retain(|_, p| p.window != window);
            let hooks: Vec<HookId> = inner
                .hook_owners
                .iter()
                .filter_map(|(id, owner)| (owner == window).then_some(*id))
                .collect();
            for id in &hooks {
                inner.hook_owners.remove(id);
            }
            (owned, active, subs, hooks)
        };
        let _ = owned;
        for (sid, turn) in sessions {
            if let Ok(session) = self.runtime.session(sid) {
                let _ = session.cancel(turn);
            }
        }
        for sub in subs {
            sub.cancel.cancel();
            let _ = sub.join.await;
        }
        for hook_id in hooks {
            let _ = self.runtime.unregister_host_hook(hook_id);
        }
    }

    /// Shuts the underlying runtime down (cancels sessions, wakes streams, reaps the manager).
    pub async fn shutdown(&self) -> Result<()> {
        let subs: Vec<Subscription> = {
            let mut inner = self.lock();
            inner.subscriptions.drain().map(|(_, sub)| sub).collect()
        };
        for sub in subs {
            sub.cancel.cancel();
            let _ = sub.join.await;
        }
        self.runtime.shutdown()
    }
}

/// Error helper used by adapters that need a stable code.
pub fn invalid_argument(message: impl Into<String>) -> AxiomError {
    AxiomError::new(ErrorCode::InvalidArgument, message)
}

/// Re-exported helper for host setup.
pub fn profile_with_provider(
    provider_id: impl Into<String>,
    model: impl Into<String>,
) -> AgentProfile {
    AgentProfile::new(provider_id, model)
}
