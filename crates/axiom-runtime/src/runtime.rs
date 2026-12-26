//! Runtime shell, background manager thread, registries, sessions, and control APIs.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use axiom_core::config::validate_provider_config;
use axiom_core::event::DiagnosticLevel;
use axiom_core::{
    AgentProfile, AxiomError, BridgeConfig, HookId, HookRequestId, InvocationId, Message,
    PromptSource, Provider, ProviderError, RequestId, Result, RetryConfig, RuntimeConfig,
    SessionConfig, SessionId, SessionStore, StreamChunk, Tool, ToolOutput, ToolProvider, ToolSpec,
    TurnHook, TurnId,
};
use axiom_providers::RetryPolicy;
use serde_json::Value;
use tokio::runtime::Handle;
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::bridge::{self, BridgeMap};
use crate::control::{ControlOptions, ControlledSession};
use crate::hooks::{HostHookEntry, PendingHookRequest, remove_turn_hook_requests};
use crate::progress::{self, ProgressCommand};
use crate::session::{Session, SessionState, TurnOutcome, allocate_id, emit_session_created};
use crate::store::{MemorySessionStore, run_on_internal};
use crate::telemetry::{LogRecord, LogSink, Telemetry};
use crate::tool::{RegisteredTool, ToolKind};

#[derive(Clone)]
pub(crate) enum ProviderEntry {
    Native {
        id: String,
        provider: Arc<dyn Provider>,
    },
    Bridge {
        id: String,
    },
}

impl ProviderEntry {
    pub fn id(&self) -> &str {
        match self {
            ProviderEntry::Native { id, .. } => id,
            ProviderEntry::Bridge { id } => id,
        }
    }
}

pub(crate) struct PendingInvocation {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    // Retained pending the dead-code audit (plan 012); do not remove here.
    #[allow(dead_code)]
    pub tool_call_id: String,
    pub tx: oneshot::Sender<ToolOutput>,
}

pub(crate) struct ActiveInvocation {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub tool_call_id: String,
    /// Per-invocation cancellation token (child of the turn token).
    pub cancel: CancellationToken,
    /// Whether the invocation is a host tool awaiting `complete_tool`.
    pub is_host: bool,
}

pub(crate) struct SubagentLink {
    pub parent_session_id: SessionId,
    pub child_session_id: SessionId,
    pub child_turn_id: Option<TurnId>,
}

pub(crate) struct Manager {
    shutdown_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    join: Mutex<Option<JoinHandle<()>>>,
}

pub(crate) struct RuntimeInner {
    pub config: RuntimeConfig,
    pub handle: Handle,
    pub manager: Manager,
    pub host_refs: AtomicUsize,
    pub shutdown: AtomicBool,
    pub providers: RwLock<Vec<ProviderEntry>>,
    pub tools: RwLock<Vec<Arc<RegisteredTool>>>,
    pub prompt_sources: RwLock<Vec<Arc<dyn PromptSource>>>,
    pub turn_hooks: RwLock<Vec<Arc<dyn TurnHook>>>,
    pub tool_providers: RwLock<Vec<Arc<dyn ToolProvider>>>,
    pub sessions: Mutex<HashMap<SessionId, Arc<SessionState>>>,
    pub restoring: Mutex<HashSet<SessionId>>,
    pub next_session_id: AtomicU64,
    pub next_turn_id: AtomicU64,
    pub next_invocation_id: AtomicU64,
    pub next_request_id: AtomicU64,
    pub next_hook_id: AtomicU64,
    pub next_hook_request_id: AtomicU64,
    pub store: Arc<dyn SessionStore>,
    pub memory_store: Option<Arc<MemorySessionStore>>,
    pub pending_invocations: Mutex<HashMap<InvocationId, PendingInvocation>>,
    pub pending_hooks: Mutex<HashMap<HookRequestId, PendingHookRequest>>,
    pub host_hooks: Mutex<HashMap<HookId, HostHookEntry>>,
    pub host_actions: Mutex<HashMap<String, (String, crate::host::ActionRisk)>>,
    pub active_invocations: Mutex<HashMap<InvocationId, ActiveInvocation>>,
    /// Bounded queue feeding the single `tool.progress` worker.
    pub progress_tx: mpsc::Sender<ProgressCommand>,
    pub subagent_links: Mutex<HashMap<InvocationId, SubagentLink>>,
    pub bridge: BridgeMap,
    pub subagent_semaphore: Arc<Semaphore>,
    pub retry: RetryPolicy,
    pub telemetry: Telemetry,
}

impl RuntimeInner {
    pub fn is_shutdown(&self) -> bool {
        self.shutdown.load(Ordering::SeqCst)
    }

    pub fn provider_entry(&self, id: &str) -> Option<ProviderEntry> {
        self.providers
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|p| p.id() == id)
            .cloned()
    }

    pub fn tools_snapshot(&self) -> Vec<Arc<RegisteredTool>> {
        self.tools.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn log(
        &self,
        level: DiagnosticLevel,
        target: &str,
        message: &str,
        fields: impl IntoIterator<Item = (&'static str, Value)>,
    ) {
        self.telemetry.emit(level, target, message, fields);
    }

    fn begin_shutdown(&self, wait: bool) {
        self.shutdown.store(true, Ordering::SeqCst);
        let sessions: Vec<Arc<SessionState>> = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect();
        let mut cancelled_outcomes = Vec::new();
        for session in sessions {
            {
                let mut st = session.inner.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(active) = st.active.as_ref() {
                    active.cancel.cancel();
                }
                let queued = std::mem::take(&mut st.queue);
                for q in queued {
                    q.cancel.cancel();
                    if let Some(tx) = st.outcomes.remove(&q.turn_id) {
                        cancelled_outcomes.push(tx);
                    }
                }
            }
            session.bus.close();
        }
        for tx in cancelled_outcomes {
            let _ = tx.send(TurnOutcome::Cancelled);
        }
        self.pending_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        let sender = self
            .manager
            .shutdown_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(sender) = sender {
            let _ = sender.send(());
        }
        if wait {
            let handle = self
                .manager
                .join
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(handle) = handle {
                let _ = handle.join();
            }
        }
    }

    /// Removes pending/active invocation and subagent state for a turn without emitting events.
    pub(crate) fn cleanup_turn_state_silent(&self, session_id: SessionId, turn_id: TurnId) {
        let ids: Vec<InvocationId> = {
            let mut active = self
                .active_invocations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let ids: Vec<InvocationId> = active
                .iter()
                .filter(|(_, inv)| inv.session_id == session_id && inv.turn_id == turn_id)
                .map(|(id, _)| *id)
                .collect();
            for id in &ids {
                active.remove(id);
            }
            ids
        };
        {
            let mut pending = self
                .pending_invocations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            pending.retain(|_, inv| inv.session_id != session_id || inv.turn_id != turn_id);
        }
        let mut links = self
            .subagent_links
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for id in ids {
            if let Some(link) = links.remove(&id)
                && let Some(child_turn) = link.child_turn_id
                && let Ok(child) = self.session_state(link.child_session_id)
            {
                let _ = Session { state: child }.cancel(child_turn);
            }
        }
        bridge::remove_turn_bridge_requests(&self.bridge, session_id, turn_id);
        remove_turn_hook_requests(&self.pending_hooks, session_id, turn_id);
    }

    pub(crate) fn session_state(&self, id: SessionId) -> Result<Arc<SessionState>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| AxiomError::not_found("session not found"))
    }
}

/// Cloneable runtime shell. All clones share one runtime instance.
pub struct Runtime {
    pub(crate) inner: Arc<RuntimeInner>,
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Runtime").finish_non_exhaustive()
    }
}

impl Runtime {
    /// Creates a runtime with the default in-memory session store.
    pub fn new(config: RuntimeConfig) -> Result<Runtime> {
        config.validate()?;
        let memory = Arc::new(MemorySessionStore::new());
        let store: Arc<dyn SessionStore> = memory.clone();
        Self::build(config, store, Some(memory))
    }

    /// Creates a runtime backed by a custom persistent `SessionStore`.
    pub fn with_store(config: RuntimeConfig, store: Arc<dyn SessionStore>) -> Result<Runtime> {
        config.validate()?;
        Self::build(config, store, None)
    }

    fn build(
        config: RuntimeConfig,
        store: Arc<dyn SessionStore>,
        memory_store: Option<Arc<MemorySessionStore>>,
    ) -> Result<Runtime> {
        let mut entries = Vec::new();
        for provider_config in &config.providers {
            validate_provider_config(provider_config)?;
            let provider = axiom_providers::build_provider(provider_config.clone())?;
            entries.push(ProviderEntry::Native {
                id: provider_config.id.clone(),
                provider,
            });
        }
        let workers = config.worker_threads.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|n| n.get().min(4))
                .unwrap_or(1)
        });
        let (handle, shutdown_tx, join) = spawn_manager(workers.max(1))?;
        let retry: RetryPolicy = RetryConfig::clone(&config.retry).into();
        let semaphore = Arc::new(Semaphore::new(config.max_concurrent_subagents.max(1)));
        let (progress_tx, progress_rx) = mpsc::channel(config.event_capacity.max(1));
        let inner = Arc::new(RuntimeInner {
            config,
            handle,
            manager: Manager {
                shutdown_tx: Mutex::new(Some(shutdown_tx)),
                join: Mutex::new(Some(join)),
            },
            host_refs: AtomicUsize::new(1),
            shutdown: AtomicBool::new(false),
            providers: RwLock::new(entries),
            tools: RwLock::new(Vec::new()),
            prompt_sources: RwLock::new(Vec::new()),
            turn_hooks: RwLock::new(Vec::new()),
            tool_providers: RwLock::new(Vec::new()),
            sessions: Mutex::new(HashMap::new()),
            restoring: Mutex::new(HashSet::new()),
            next_session_id: AtomicU64::new(0),
            next_turn_id: AtomicU64::new(0),
            next_invocation_id: AtomicU64::new(0),
            next_request_id: AtomicU64::new(0),
            next_hook_id: AtomicU64::new(0),
            next_hook_request_id: AtomicU64::new(0),
            store,
            memory_store,
            pending_invocations: Mutex::new(HashMap::new()),
            pending_hooks: Mutex::new(HashMap::new()),
            host_hooks: Mutex::new(HashMap::new()),
            host_actions: Mutex::new(HashMap::new()),
            active_invocations: Mutex::new(HashMap::new()),
            progress_tx,
            subagent_links: Mutex::new(HashMap::new()),
            bridge: Mutex::new(HashMap::new()),
            subagent_semaphore: semaphore,
            retry,
            telemetry: Telemetry::default(),
        });
        let subagent = crate::subagent::SubagentTool::new(Arc::downgrade(&inner));
        let spec = subagent.spec();
        let compiled = match RegisteredTool::compile(spec, ToolKind::Rust(Arc::new(subagent))) {
            Ok(t) => t,
            Err(e) => {
                inner.begin_shutdown(false);
                return Err(e);
            }
        };
        inner
            .tools
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(compiled);
        inner
            .handle
            .spawn(progress::run_progress_worker(progress_rx));
        Ok(Runtime { inner })
    }

    pub(crate) fn inner(&self) -> &Arc<RuntimeInner> {
        &self.inner
    }

    /// Registers a native provider implementation.
    pub fn register_provider(&self, provider: Arc<dyn Provider>) -> Result<()> {
        if self.inner.is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        let id = provider.id().to_owned();
        if id.trim().is_empty() || id.trim() != id {
            return Err(AxiomError::invalid_argument(
                "provider id must not be empty",
            ));
        }
        let mut providers = self
            .inner
            .providers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if providers.iter().any(|p| p.id() == id) {
            return Err(AxiomError::invalid_argument(format!(
                "duplicate provider id {id:?}"
            )));
        }
        providers.push(ProviderEntry::Native { id, provider });
        Ok(())
    }

    /// Registers a host-driven provider bridge.
    pub fn register_provider_bridge(&self, config: BridgeConfig) -> Result<()> {
        if self.inner.is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        if config.id.trim().is_empty() || config.id.trim() != config.id {
            return Err(AxiomError::invalid_argument("bridge id must not be empty"));
        }
        let mut providers = self
            .inner
            .providers
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if providers.iter().any(|p| p.id() == config.id) {
            return Err(AxiomError::invalid_argument(format!(
                "duplicate provider id {:?}",
                config.id
            )));
        }
        providers.push(ProviderEntry::Bridge { id: config.id });
        Ok(())
    }

    /// Registers a Rust tool implementation. Duplicate names are rejected.
    pub fn register_tool(&self, tool: Arc<dyn Tool>) -> Result<()> {
        if self.inner.is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        let spec = tool.spec();
        let name = spec.name.clone();
        let compiled = RegisteredTool::compile(spec, ToolKind::Rust(tool))?;
        self.push_tool(compiled, &name)
    }

    /// Registers a host-driven tool; calls are delivered via `tool.invocation_requested`.
    pub fn register_host_tool(&self, spec: ToolSpec) -> Result<()> {
        if self.inner.is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        let name = spec.name.clone();
        let compiled = RegisteredTool::compile(spec, ToolKind::Host)?;
        self.push_tool(compiled, &name)
    }

    fn push_tool(&self, compiled: Arc<RegisteredTool>, name: &str) -> Result<()> {
        let mut tools = self.inner.tools.write().unwrap_or_else(|e| e.into_inner());
        if tools.iter().any(|t| t.spec.name == name) {
            return Err(AxiomError::invalid_argument(format!(
                "duplicate tool name {name:?}"
            )));
        }
        tools.push(compiled);
        Ok(())
    }

    /// Removes a registered tool by name.
    pub fn unregister_tool(&self, name: &str) -> Result<()> {
        if name.trim().is_empty() {
            return Err(AxiomError::invalid_argument("tool name must not be empty"));
        }
        let mut tools = self.inner.tools.write().unwrap_or_else(|e| e.into_inner());
        let before = tools.len();
        tools.retain(|t| t.spec.name != name);
        if tools.len() == before {
            return Err(AxiomError::not_found(format!("tool {name:?} not found")));
        }
        Ok(())
    }

    /// Creates a session after validating its profile, history, and provider.
    pub fn create_session(&self, config: SessionConfig) -> Result<SessionId> {
        if self.inner.is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        config.validate()?;
        if self
            .inner
            .provider_entry(&config.profile.provider_id)
            .is_none()
        {
            return Err(AxiomError::not_found(format!(
                "provider {:?} not found",
                config.profile.provider_id
            )));
        }
        let raw = allocate_id(&self.inner.next_session_id)?;
        let id = SessionId::new(raw)?;
        let initial = config.initial_messages;
        let history = initial.clone();
        let state = SessionState::new(
            id,
            None,
            None,
            0,
            config.profile,
            history,
            initial,
            false,
            Arc::downgrade(&self.inner),
        );
        emit_session_created(&state, self.inner.config.event_capacity)?;
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, state.clone());
        self.inner.log(
            DiagnosticLevel::Info,
            "axiom.session",
            "session created",
            [
                ("session_id", Value::from(id.get())),
                (
                    "provider_id",
                    Value::from(state.profile.provider_id.clone()),
                ),
                ("model", Value::from(state.profile.model.clone())),
            ],
        );
        Ok(id)
    }

    /// Registers a restored session after loading and validating its history from the store.
    pub fn restore_session(&self, id: SessionId, profile: AgentProfile) -> Result<SessionId> {
        if self.inner.is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        axiom_core::check_wire_id(id.get(), "session_id")?;
        profile.validate()?;
        if self.inner.provider_entry(&profile.provider_id).is_none() {
            return Err(AxiomError::not_found(format!(
                "provider {:?} not found",
                profile.provider_id
            )));
        }
        if self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id)
        {
            return Err(AxiomError::invalid_state("session already exists"));
        }
        {
            let mut restoring = self
                .inner
                .restoring
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !restoring.insert(id) {
                return Err(AxiomError::invalid_state(
                    "session is already being restored",
                ));
            }
        }
        let store = self.inner.store.clone();
        let handle = self.inner.handle.clone();
        let loaded = run_on_internal(&handle, async move { store.load(id).await });
        let validated = match loaded {
            Ok(Ok(msgs)) => axiom_core::model::validate_history_bounded(&msgs).map(|_| msgs),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(e),
        };
        let history = match validated {
            Ok(history) => history,
            Err(e) => {
                self.inner
                    .restoring
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return Err(e);
            }
        };
        let state = SessionState::new(
            id,
            None,
            None,
            0,
            profile,
            history,
            Vec::new(),
            true,
            Arc::downgrade(&self.inner),
        );
        if let Err(e) = emit_session_created(&state, self.inner.config.event_capacity) {
            self.inner
                .restoring
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(e);
        }
        {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if sessions.contains_key(&id) {
                self.inner
                    .restoring
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                return Err(AxiomError::invalid_state("session already exists"));
            }
            sessions.insert(id, state.clone());
        }
        self.inner
            .restoring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        self.inner
            .next_session_id
            .fetch_max(id.get(), Ordering::SeqCst);
        self.inner.log(
            DiagnosticLevel::Info,
            "axiom.session",
            "session restored",
            [
                ("session_id", Value::from(id.get())),
                (
                    "provider_id",
                    Value::from(state.profile.provider_id.clone()),
                ),
                ("model", Value::from(state.profile.model.clone())),
            ],
        );
        Ok(id)
    }

    /// Imports a session with a preserved ID and inline committed history into the default
    /// in-memory store. Rejects custom stores: those use `restore_session` + `store.load`.
    ///
    /// Validates the profile, provider, and history; rejects duplicate IDs; advances the
    /// session-ID high-water mark so imported IDs are never reused; and emits `session.created`
    /// as the first event on the session's stream. `initial_written = true` means the imported
    /// history is not re-appended on the next turn.
    pub fn import_session(
        &self,
        id: SessionId,
        profile: AgentProfile,
        history: Vec<Message>,
    ) -> Result<SessionId> {
        if self.inner.is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        axiom_core::check_wire_id(id.get(), "session_id")?;
        profile.validate()?;
        if self.inner.provider_entry(&profile.provider_id).is_none() {
            return Err(AxiomError::not_found(format!(
                "provider {:?} not found",
                profile.provider_id
            )));
        }
        let Some(memory_store) = self.inner.memory_store.clone() else {
            return Err(AxiomError::invalid_state(
                "runtime uses a custom SessionStore; use restore_session to load from the store",
            ));
        };
        if self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&id)
        {
            return Err(AxiomError::invalid_state("session already exists"));
        }
        {
            let mut restoring = self
                .inner
                .restoring
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !restoring.insert(id) {
                return Err(AxiomError::invalid_state(
                    "session is already being restored",
                ));
            }
        }
        if let Err(e) = axiom_core::model::validate_history_bounded(&history) {
            self.inner
                .restoring
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(e);
        }
        let state = SessionState::new(
            id,
            None,
            None,
            0,
            profile,
            history.clone(),
            Vec::new(),
            true,
            Arc::downgrade(&self.inner),
        );
        memory_store.put_sync(id, history);
        if let Err(e) = emit_session_created(&state, self.inner.config.event_capacity) {
            self.inner
                .restoring
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            memory_store.remove_sync(id);
            return Err(e);
        }
        {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if sessions.contains_key(&id) {
                self.inner
                    .restoring
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                memory_store.remove_sync(id);
                return Err(AxiomError::invalid_state("session already exists"));
            }
            sessions.insert(id, state.clone());
        }
        self.inner
            .restoring
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        self.inner
            .next_session_id
            .fetch_max(id.get(), Ordering::SeqCst);
        self.inner.log(
            DiagnosticLevel::Info,
            "axiom.session",
            "session imported",
            [
                ("session_id", Value::from(id.get())),
                (
                    "provider_id",
                    Value::from(state.profile.provider_id.clone()),
                ),
                ("model", Value::from(state.profile.model.clone())),
            ],
        );
        Ok(id)
    }

    /// Creates a controlled session: an outcome-oriented wrapper with an internal event
    /// pump, in-process approvals, and automatic sub-agent stream subscription.
    ///
    /// The wrapper takes the session's single event-stream subscription immediately, so
    /// `subscribe` on the returned session fails with `invalid_state` until the wrapper is
    /// closed. Session validation and provider checks are the same as
    /// [`create_session`](Self::create_session).
    pub fn controlled_session(
        &self,
        config: SessionConfig,
        options: ControlOptions,
    ) -> Result<ControlledSession> {
        let id = self.create_session(config)?;
        let session = self.session(id)?;
        ControlledSession::new(self.clone(), session, options)
    }

    /// Returns a handle to an existing session.
    pub fn session(&self, id: SessionId) -> Result<Session> {
        let state = self.inner.session_state(id)?;
        if state.is_deleted() {
            return Err(AxiomError::not_found("session not found"));
        }
        Ok(Session { state })
    }

    /// Lists session IDs in ascending order.
    pub fn list_sessions(&self) -> Vec<SessionId> {
        let mut ids: Vec<SessionId> = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .copied()
            .collect();
        ids.sort();
        ids
    }

    /// Returns `(session_id, profile)` pairs for all registered sessions, sorted by ascending ID.
    ///
    /// The snapshot is taken under a single lock on the sessions table, so a concurrent delete
    /// cannot make the listing fail part-way through.
    pub fn list_session_infos(&self) -> Vec<(SessionId, AgentProfile)> {
        let sessions = self
            .inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut infos: Vec<(SessionId, AgentProfile)> = sessions
            .iter()
            .map(|(id, state)| (*id, state.profile.clone()))
            .collect();
        infos.sort_by_key(|(id, _)| *id);
        infos
    }

    fn check_idle_for_delete(state: &Arc<SessionState>) -> Result<()> {
        let st = state.inner.lock().unwrap_or_else(|e| e.into_inner());
        if st.deleted {
            return Err(AxiomError::not_found("session not found"));
        }
        if st.deleting {
            return Err(AxiomError::session_busy("session is being deleted"));
        }
        if st.active.is_some() || !st.queue.is_empty() {
            return Err(AxiomError::session_busy(
                "session has an active or queued turn",
            ));
        }
        Ok(())
    }

    /// Deletes an idle session using the default in-memory store (synchronous).
    pub fn delete_session(&self, id: SessionId) -> Result<()> {
        if self.inner.memory_store.is_none() {
            return Err(AxiomError::invalid_state(
                "custom store requires delete_session_async",
            ));
        }
        let state = self.inner.session_state(id)?;
        {
            let mut st = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.deleted {
                return Err(AxiomError::not_found("session not found"));
            }
            if st.deleting {
                return Err(AxiomError::session_busy("session is being deleted"));
            }
            if st.active.is_some() || !st.queue.is_empty() {
                return Err(AxiomError::session_busy(
                    "session has an active or queued turn",
                ));
            }
            st.deleted = true;
        }
        self.inner
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        if let Some(memory) = &self.inner.memory_store {
            memory.remove_sync(id);
        }
        state.bus.close();
        self.inner.log(
            DiagnosticLevel::Info,
            "axiom.session",
            "session deleted",
            [("session_id", Value::from(id.get()))],
        );
        Ok(())
    }

    /// Deletes an idle session using any `SessionStore`, running store I/O on the internal pool.
    pub fn delete_session_async(&self, id: SessionId) -> Result<()> {
        let state = self.inner.session_state(id)?;
        Self::check_idle_for_delete(&state)?;
        {
            let mut st = state.inner.lock().unwrap_or_else(|e| e.into_inner());
            if st.deleted {
                return Err(AxiomError::not_found("session not found"));
            }
            if st.deleting {
                return Err(AxiomError::session_busy("session is being deleted"));
            }
            if st.active.is_some() || !st.queue.is_empty() {
                return Err(AxiomError::session_busy(
                    "session has an active or queued turn",
                ));
            }
            st.deleting = true;
        }
        let store = self.inner.store.clone();
        let handle = self.inner.handle.clone();
        let res = run_on_internal(&handle, async move { store.delete(id).await });
        let res = match res {
            Ok(inner) => inner,
            Err(e) => Err(e),
        };
        match res {
            Ok(()) => {
                {
                    let mut st = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                    st.deleting = false;
                    st.deleted = true;
                }
                self.inner
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                state.bus.close();
                self.inner.log(
                    DiagnosticLevel::Info,
                    "axiom.session",
                    "session deleted",
                    [("session_id", Value::from(id.get()))],
                );
                Ok(())
            }
            Err(e) => {
                {
                    let mut st = state.inner.lock().unwrap_or_else(|e| e.into_inner());
                    st.deleting = false;
                }
                Err(e)
            }
        }
    }

    /// Completes a pending host tool invocation. Late, duplicate, or unknown IDs return `not_found`.
    pub fn complete_tool(&self, id: InvocationId, output: ToolOutput) -> Result<()> {
        output.validate()?;
        let pending = {
            let mut map = self
                .inner
                .pending_invocations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.remove(&id)
        };
        let Some(pending) = pending else {
            return Err(AxiomError::not_found("invocation not found"));
        };
        pending
            .tx
            .send(output)
            .map_err(|_| AxiomError::not_found("invocation is no longer active"))
    }

    /// Emits a `tool.progress` delta for an active invocation.
    ///
    /// Progress is only accepted while the invocation is active; after completion this returns
    /// `not_found`. For a host invocation, progress is accepted only while its result is still
    /// pending, so a delta submitted after `complete_tool` returns `not_found` even before the
    /// turn driver processes the result. Deltas are validated (`invalid_argument` when empty or
    /// larger than `MAX_TOOL_PROGRESS_DELTA_BYTES`) before the invocation lookup. A full progress
    /// queue returns `invalid_state` with message `tool_progress_queue_full`; the caller must
    /// yield and resend the same delta. Progress events for an invocation always precede that
    /// invocation's `tool.completed` because the active-entry lookup and the `Emit` enqueue happen
    /// under the same lock that the turn driver holds when removing the entry, and the driver
    /// flushes the progress queue after removal and before emitting `tool.completed`.
    pub fn tool_progress(&self, invocation_id: InvocationId, delta: &str) -> Result<()> {
        progress::validate_delta(delta)?;
        // Hold the active-invocation lock across the pending check and the non-blocking enqueue
        // so `Emit` and the driver's `complete_active` + `Flush` are serialized: an invocation
        // either enqueues before the barrier or observes the removed entry and returns not_found.
        let active = self
            .inner
            .active_invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let inv = active
            .get(&invocation_id)
            .ok_or_else(|| AxiomError::not_found("invocation not found"))?;
        if inv.is_host {
            let pending = self
                .inner
                .pending_invocations
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !pending.contains_key(&invocation_id) {
                return Err(AxiomError::not_found("invocation not found"));
            }
        }
        let session = self.inner.session_state(inv.session_id)?;
        self.inner
            .progress_tx
            .try_send(ProgressCommand::Emit {
                session,
                turn_id: inv.turn_id,
                invocation_id,
                tool_call_id: inv.tool_call_id.clone(),
                delta: delta.to_owned(),
            })
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(_) => {
                    AxiomError::invalid_state("tool_progress_queue_full")
                }
                mpsc::error::TrySendError::Closed(_) => {
                    AxiomError::invalid_state("runtime is shut down")
                }
            })
    }

    /// Cancels one active invocation without cancelling its turn.
    ///
    /// The invocation yields exactly one cancellation-form `tool.completed` (`is_error: true`,
    /// `error.code: "cancelled"`) and the turn continues so the model sees the cancelled result.
    /// Unknown, completed, or other-session invocations return `not_found`. A result that was
    /// already submitted and processed wins over the cancellation (the call then reports
    /// success but the original result stands; the driver's cancelled branch only runs when the
    /// token fired before the result was accepted).
    ///
    /// Lock ordering: the active-invocation lock is released before the pending-invocation lock
    /// is touched, so no two maps are ever locked together.
    pub fn cancel_invocation(
        &self,
        session_id: SessionId,
        invocation_id: InvocationId,
    ) -> Result<()> {
        cancel_invocation_inner(&self.inner, session_id, invocation_id)
    }

    /// Emits a chunk for an active bridge request. Full queue returns `invalid_state` with
    /// message `provider_queue_full`; the host must yield and resend the same chunk.
    pub fn provider_emit(&self, id: RequestId, chunk: StreamChunk) -> Result<()> {
        bridge::emit_bridge_chunk(&self.inner.bridge, id, chunk)
    }

    /// Completes a bridge request (`None` = success, `Some(error)` = failure).
    pub fn provider_complete(&self, id: RequestId, error: Option<ProviderError>) -> Result<()> {
        bridge::complete_bridge_request(&self.inner.bridge, id, error)
    }

    /// Installs or removes the structured log sink. The sink is invoked without internal locks.
    // The sink signature is fixed by the public logging contract; factoring a type alias adds
    // indirection without simplifying the boundary.
    #[allow(clippy::type_complexity)]
    pub fn set_log_sink(&self, sink: Option<Arc<dyn Fn(&LogRecord) + Send + Sync>>) {
        self.inner.telemetry.set_sink(sink as Option<LogSink>);
    }

    /// Idempotently stops accepting work, cancels all sessions, wakes waiters, and reaps the
    /// background manager thread.
    pub fn shutdown(&self) -> Result<()> {
        self.inner.begin_shutdown(true);
        Ok(())
    }
}

/// Cancels one active invocation; shared by `Runtime::cancel_invocation` and
/// `Session::cancel_invocation`.
///
/// Lock ordering: the active-invocation lock is released before the pending-invocation lock is
/// touched, so no two maps are ever locked together.
pub(crate) fn cancel_invocation_inner(
    inner: &RuntimeInner,
    session_id: SessionId,
    invocation_id: InvocationId,
) -> Result<()> {
    let (cancel, is_host) = {
        let active = inner
            .active_invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let inv = active
            .get(&invocation_id)
            .filter(|inv| inv.session_id == session_id)
            .ok_or_else(|| AxiomError::not_found("invocation not found"))?;
        (inv.cancel.clone(), inv.is_host)
    };
    // Cancel the token BEFORE dropping the pending sender: the driver's `rx` resolves `Err` as
    // soon as the sender is dropped, and its handler checks `ctx.cancel.is_cancelled()` to map
    // that to a cancelled `ToolOutput`. If the sender were dropped first, the driver could
    // observe `rx Err` with the token still unset and fail the turn with `not_found`.
    cancel.cancel();
    if is_host {
        let removed = inner
            .pending_invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&invocation_id);
        // The driver's cancellation branch removes the pending entry after the token fires, so
        // the entry may already be gone by the time we reach here. The token above is cancelled
        // and the active entry was present when we started, so the cancellation has already
        // taken effect: report success instead of racing the driver for the entry.
        if removed.is_none() {
            return Ok(());
        }
    }
    Ok(())
}

impl Clone for Runtime {
    fn clone(&self) -> Self {
        self.inner.host_refs.fetch_add(1, Ordering::SeqCst);
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if self.inner.host_refs.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.inner.begin_shutdown(false);
        }
    }
}

fn spawn_manager(
    worker_threads: usize,
) -> Result<(Handle, std::sync::mpsc::Sender<()>, JoinHandle<()>)> {
    let (init_tx, init_rx) = std::sync::mpsc::channel::<std::result::Result<Handle, ()>>();
    let (shutdown_tx, shutdown_rx) = std::sync::mpsc::channel::<()>();
    let join = std::thread::Builder::new()
        .name("axiom-manager".into())
        .spawn(move || {
            let built = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(worker_threads)
                .enable_all()
                .build();
            match built {
                Ok(rt) => {
                    let handle = rt.handle().clone();
                    if init_tx.send(Ok(handle)).is_err() {
                        drop(rt);
                        return;
                    }
                    let _ = shutdown_rx.recv();
                    drop(rt);
                }
                Err(_) => {
                    let _ = init_tx.send(Err(()));
                }
            }
        })
        .map_err(|_| AxiomError::internal("failed to spawn runtime manager thread"))?;
    match init_rx.recv() {
        Ok(Ok(handle)) => Ok((handle, shutdown_tx, join)),
        Ok(Err(())) => {
            let _ = join.join();
            Err(AxiomError::internal("failed to create tokio runtime"))
        }
        Err(_) => {
            let _ = join.join();
            Err(AxiomError::internal("runtime manager thread exited early"))
        }
    }
}

/// Helper for the subagent tool: create a child session sharing this runtime.
pub(crate) fn create_child_session(
    inner: &Arc<RuntimeInner>,
    parent: &SessionState,
    profile: AgentProfile,
    parent_invocation_id: InvocationId,
) -> Result<Arc<SessionState>> {
    if inner.is_shutdown() {
        return Err(AxiomError::invalid_state("runtime is shut down"));
    }
    profile.validate()?;
    if inner.provider_entry(&profile.provider_id).is_none() {
        return Err(AxiomError::not_found("provider not found"));
    }
    let raw = allocate_id(&inner.next_session_id)?;
    let id = SessionId::new(raw)?;
    let depth = parent.depth.saturating_add(1);
    let state = SessionState::new(
        id,
        Some(parent.id),
        Some(parent_invocation_id),
        depth,
        profile,
        Vec::new(),
        Vec::new(),
        true,
        Arc::downgrade(inner),
    );
    emit_session_created(&state, inner.config.event_capacity)?;
    inner
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(id, state.clone());
    Ok(state)
}

/// Removes a child session that never started a turn (start event failed or submit failed).
pub(crate) fn discard_child_session(inner: &RuntimeInner, child: &SessionState) {
    {
        let mut st = child.inner.lock().unwrap_or_else(|e| e.into_inner());
        st.deleted = true;
    }
    inner
        .sessions
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&child.id);
    child.bus.close();
}

/// Internal helper used by tool execution to allocate invocation IDs.
pub(crate) fn allocate_invocation_id(inner: &RuntimeInner) -> Result<InvocationId> {
    let raw = allocate_id(&inner.next_invocation_id)?;
    InvocationId::new(raw)
}

pub(crate) fn allocate_request_id(inner: &RuntimeInner) -> Result<RequestId> {
    let raw = allocate_id(&inner.next_request_id)?;
    RequestId::new(raw)
}
