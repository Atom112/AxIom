//! Tauri v2 adapter: `AgentState` owns the runtime and per-window session ownership.
//!
//! The crate compiles without the optional `tauri` feature (no WebView dependencies). Enabling
//! `tauri` exposes the command functions that forward events through `tauri::ipc::Channel`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axiom_core::event::{
    Event, EventKind, SubagentStartedData, ToolCompletedData, ToolInvocationRequestedData,
};
use axiom_core::{
    AgentProfile, AxiomError, ErrorCode, InvocationId, InvocationId as InvId, Result, SessionConfig,
    SessionId, ToolOutput, TurnId, TurnInput,
};
use axiom_runtime::{EventStream, Runtime};
use serde_json::Value;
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

type Observer = Arc<dyn Fn(&[Event]) + Send + Sync>;

#[derive(Default)]
struct StateInner {
    owners: HashMap<SessionId, String>,
    pending: HashMap<InvocationId, PendingInvocation>,
    subscriptions: HashMap<SessionId, Subscription>,
    active_turns: HashMap<SessionId, TurnId>,
    observer: Option<Observer>,
}

/// Shared Tauri application state. Cloneable cheaply; all maps live behind one short lock.
#[derive(Clone)]
pub struct AgentState {
    runtime: Runtime,
    inner: Arc<Mutex<StateInner>>,
}

type Sink = Arc<dyn Fn(Vec<Event>) -> std::result::Result<(), ()> + Send + Sync>;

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

    /// Submits a turn on a window-owned session.
    pub fn submit_for(&self, window: &str, session_id: SessionId, input: TurnInput) -> Result<TurnId> {
        self.ensure_owner(window, session_id)?;
        self.runtime.session(session_id)?.submit(input)
    }

    /// Cancels a turn on a window-owned session.
    pub fn cancel_for(&self, window: &str, session_id: SessionId, turn_id: TurnId) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.runtime.session(session_id)?.cancel(turn_id)
    }

    /// Exports committed messages of a window-owned session.
    pub fn export_for(&self, window: &str, session_id: SessionId) -> Result<Vec<axiom_core::Message>> {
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
            inner.pending.get(&invocation_id).map(|p| PendingInvocation {
                session_id: p.session_id,
                window: p.window.clone(),
            })
        };
        let info = info.ok_or_else(|| AxiomError::not_found("invocation not found"))?;
        if info.window != window {
            return Err(AxiomError::not_found("invocation not found for this window"));
        }
        let result = self.runtime.complete_tool(invocation_id, output);
        self.lock().pending.remove(&invocation_id);
        result
    }

    /// Deletes an idle window-owned session after stopping its subscription task.
    pub async fn delete_for(&self, window: &str, session_id: SessionId) -> Result<()> {
        self.ensure_owner(window, session_id)?;
        self.stop_subscription(session_id).await;
        self.runtime.delete_session(session_id)?;
        let mut inner = self.lock();
        inner.owners.remove(&session_id);
        inner.pending.retain(|_, p| p.session_id != session_id);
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
        inner.subscriptions.insert(
            session_id,
            Subscription {
                cancel,
                join,
            },
        );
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

    fn observe_events(&self, window: &str, session_id: SessionId, batch: &[Event]) {
        let mut inner = self.lock();
        for event in batch {
            match &event.kind {
                EventKind::TurnStarted(data) => {
                    let _ = data;
                    if let Some(turn_id) = event.turn_id {
                        inner.active_turns.insert(session_id, turn_id);
                    }
                }
                EventKind::TurnCompleted(_) | EventKind::TurnFailed(_) | EventKind::TurnCancelled(_) => {
                    inner.active_turns.remove(&session_id);
                    inner.pending.retain(|_, p| p.session_id != session_id);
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
                _ => {}
            }
        }
    }

    fn revoke_session(&self, session_id: SessionId) {
        let turn = {
            let mut inner = self.lock();
            inner.pending.retain(|_, p| p.session_id != session_id);
            let turn = inner.active_turns.remove(&session_id);
            inner.subscriptions.remove(&session_id);
            turn
        };
        if let (Some(turn), Ok(session)) = (turn, self.runtime.session(session_id)) {
            let _ = session.cancel(turn);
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
        let (sessions, subs) = {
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
            let active: Vec<(SessionId, TurnId)> = owned
                .iter()
                .filter_map(|sid| inner.active_turns.remove(sid).map(|t| (*sid, t)))
                .collect();
            inner.pending.retain(|_, p| p.window != window);
            (active, subs)
        };
        for (sid, turn) in sessions {
            if let Ok(session) = self.runtime.session(sid) {
                let _ = session.cancel(turn);
            }
        }
        for sub in subs {
            sub.cancel.cancel();
            let _ = sub.join.await;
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

#[cfg(feature = "tauri")]
pub mod commands {
    use super::*;
    use tauri::ipc::Channel;
    use tauri::State;

    #[tauri::command]
    pub async fn axiom_create<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        config: SessionConfig,
    ) -> Result<u64> {
        state.create_for(window.label(), config).map(|id| id.get())
    }

    #[tauri::command]
    pub async fn axiom_submit<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        session_id: u64,
        input: TurnInput,
    ) -> Result<u64> {
        let sid = SessionId::new(session_id)?;
        state
            .submit_for(window.label(), sid, input)
            .map(|turn| turn.get())
    }

    #[tauri::command]
    pub async fn axiom_subscribe<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        session_id: u64,
        after_seq: u64,
        channel: Channel<Vec<Event>>,
    ) -> Result<()> {
        let sid = SessionId::new(session_id)?;
        let sink: Sink = Arc::new(move |batch| channel.send(batch).map_err(|_| ()));
        state
            .subscribe_with_sink(window.label(), sid, after_seq, sink)
            .await
    }

    #[tauri::command]
    pub async fn axiom_unsubscribe<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        session_id: u64,
    ) -> Result<()> {
        let sid = SessionId::new(session_id)?;
        state.unsubscribe_for(window.label(), sid).await
    }

    #[tauri::command]
    pub async fn axiom_cancel<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        session_id: u64,
        turn_id: u64,
    ) -> Result<()> {
        let sid = SessionId::new(session_id)?;
        let tid = TurnId::new(turn_id)?;
        state.cancel_for(window.label(), sid, tid)
    }

    #[tauri::command]
    pub async fn axiom_complete_tool<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        invocation_id: u64,
        output: ToolOutput,
    ) -> Result<()> {
        let inv = InvId::new(invocation_id)?;
        state.complete_tool_for(window.label(), inv, output)
    }

    #[tauri::command]
    pub async fn axiom_export_messages<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        session_id: u64,
    ) -> Result<Vec<axiom_core::Message>> {
        let sid = SessionId::new(session_id)?;
        state.export_for(window.label(), sid)
    }

    #[tauri::command]
    pub async fn axiom_delete<R: tauri::Runtime>(
        state: State<'_, AgentState>,
        window: tauri::Window<R>,
        session_id: u64,
    ) -> Result<()> {
        let sid = SessionId::new(session_id)?;
        state.delete_for(window.label(), sid).await
    }
}

#[cfg(feature = "tauri")]
pub use commands::*;

/// Re-exported helper for host setup.
pub fn profile_with_provider(provider_id: impl Into<String>, model: impl Into<String>) -> AgentProfile {
    AgentProfile::new(provider_id, model)
}

#[allow(dead_code)]
fn _type_checks(_: SubagentStartedData, _: ToolInvocationRequestedData, _: ToolCompletedData, _: Value) {}

/// Error helper used by adapters that need a stable code.
pub fn invalid_argument(message: impl Into<String>) -> AxiomError {
    AxiomError::new(ErrorCode::InvalidArgument, message)
}
