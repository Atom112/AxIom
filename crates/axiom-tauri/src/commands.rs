//! Tauri v2 command surface, gated behind the optional `tauri` feature.

use std::sync::Arc;

use axiom_core::event::Event;
use axiom_core::{
    ActionConfig, AgentProfile, HookConfig, HookId, HookRequestId, HookResponse, InvocationId,
    Message, Result, SessionConfig, SessionId, ToolOutput, TurnId, TurnInput,
};
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::{State, Window};

use crate::state::{AgentState, Sink};

/// Creates a session owned by the calling window.
#[tauri::command]
pub async fn axiom_create<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    config: SessionConfig,
) -> Result<u64> {
    state.create_for(window.label(), config).map(|id| id.get())
}

/// Restore payload for `axiom_restore`: preserved ID, profile, and committed history.
#[derive(serde::Deserialize)]
pub struct SessionRestoreInput {
    pub session_id: u64,
    pub profile: AgentProfile,
    pub messages: Vec<Message>,
}

/// Restores a session with a preserved ID and inline history, owned by the calling window.
#[tauri::command]
pub async fn axiom_restore<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    restore_json: SessionRestoreInput,
) -> Result<u64> {
    let id = SessionId::new(restore_json.session_id)?;
    state
        .restore_for(
            window.label(),
            id,
            restore_json.profile,
            restore_json.messages,
        )
        .map(|id| id.get())
}

/// Lists `{session_id, profile}` entries for sessions owned by the calling window.
#[tauri::command]
pub async fn axiom_list_sessions<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
) -> Result<Vec<serde_json::Value>> {
    Ok(state.list_for(window.label()))
}

/// Submits a turn on a window-owned session and returns its turn ID.
#[tauri::command]
pub async fn axiom_submit<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
    input: TurnInput,
) -> Result<u64> {
    let sid = SessionId::new(session_id)?;
    state
        .submit_for(window.label(), sid, input)
        .map(|turn| turn.get())
}

/// Installs the single event consumer for a window-owned session and forwards ordered batches.
#[tauri::command]
pub async fn axiom_subscribe<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
    after_seq: u64,
    on_event: Channel<InvokeResponseBody>,
) -> Result<()> {
    let sid = SessionId::new(session_id)?;
    // Serialize here (Arc batches are not `Serialize`) — byte-identical to sending the Vec directly.
    let sink: Sink = Arc::new(move |batch| {
        let refs: Vec<&Event> = batch.iter().map(|e| &**e).collect();
        let json = serde_json::to_string(&refs).map_err(|_| ())?;
        on_event
            .send(InvokeResponseBody::Json(json))
            .map_err(|_| ())
    });
    state
        .subscribe_with_sink(window.label(), sid, after_seq, sink)
        .await
}

/// Stops the subscription task for a window-owned session.
#[tauri::command]
pub async fn axiom_unsubscribe<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
) -> Result<()> {
    let sid = SessionId::new(session_id)?;
    state.unsubscribe_for(window.label(), sid).await
}

/// Cancels an active or queued turn on a window-owned session.
#[tauri::command]
pub async fn axiom_cancel<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
    turn_id: u64,
) -> Result<()> {
    let sid = SessionId::new(session_id)?;
    let tid = TurnId::new(turn_id)?;
    state.cancel_for(window.label(), sid, tid)
}

/// Sets or clears the temporary system context for a window-owned session.
#[tauri::command]
pub async fn axiom_set_context<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
    context: Option<String>,
) -> Result<()> {
    let sid = SessionId::new(session_id)?;
    state.set_context_for(window.label(), sid, context)
}

/// Completes a host-tool invocation only when it belongs to the calling window.
#[tauri::command]
pub async fn axiom_complete_tool<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    invocation_id: u64,
    output: ToolOutput,
) -> Result<()> {
    let inv = InvocationId::new(invocation_id)?;
    state.complete_tool_for(window.label(), inv, output)
}

/// Emits a `tool.progress` delta for an invocation owned by the calling window.
#[tauri::command]
pub async fn axiom_tool_progress<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    invocation_id: u64,
    delta: String,
) -> Result<()> {
    let inv = InvocationId::new(invocation_id)?;
    state.tool_progress_for(window.label(), inv, &delta)
}

/// Cancels one active invocation on a window-owned session.
#[tauri::command]
pub async fn axiom_cancel_invocation<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
    invocation_id: u64,
) -> Result<()> {
    let sid = SessionId::new(session_id)?;
    let inv = InvocationId::new(invocation_id)?;
    state.cancel_invocation_for(window.label(), sid, inv)
}

/// Exports committed messages for a window-owned session.
#[tauri::command]
pub async fn axiom_export_messages<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
) -> Result<Vec<axiom_core::Message>> {
    let sid = SessionId::new(session_id)?;
    state.export_for(window.label(), sid)
}

/// Deletes an idle window-owned session after stopping its subscription.
#[tauri::command]
pub async fn axiom_delete<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
) -> Result<()> {
    let sid = SessionId::new(session_id)?;
    state.delete_for(window.label(), sid).await
}

/// Registers a host hook owned by the calling window.
#[tauri::command]
pub async fn axiom_hook_register<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    config: HookConfig,
) -> Result<u64> {
    state
        .hook_register_for(window.label(), config)
        .map(|id| id.get())
}

/// Unregisters a host hook owned by the calling window.
#[tauri::command]
pub async fn axiom_hook_unregister<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    hook_id: u64,
) -> Result<()> {
    let id = HookId::new(hook_id)?;
    state.hook_unregister_for(window.label(), id)
}

/// Answers a pending `hook.request` owned by the calling window.
#[tauri::command]
pub async fn axiom_hook_respond<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    request_id: u64,
    response: HookResponse,
) -> Result<()> {
    let id = HookRequestId::new(request_id)?;
    state.hook_respond_for(window.label(), id, response)
}

/// Submits a turn and resolves with its terminal outcome
/// (`{status: "completed"|"failed"|"cancelled", ...}`) instead of requiring the
/// frontend to watch for the terminal event.
#[tauri::command]
pub async fn axiom_run<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    session_id: u64,
    input: TurnInput,
) -> Result<serde_json::Value> {
    let sid = SessionId::new(session_id)?;
    state.run_for(window.label(), sid, input).await
}

/// Registers the single shared approval hook (idempotent) and returns its id.
#[tauri::command]
pub async fn axiom_ensure_approval_hook<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
) -> Result<u64> {
    state
        .ensure_approval_hook(window.label())
        .map(|id| id.get())
}

/// Registers a host action (host tool plus approval metadata) owned by the calling
/// window. Calls to gated tools trigger approval `hook.request`s unless their risk
/// is auto-allowed (see `axiom_set_auto_allow`).
#[tauri::command]
pub async fn axiom_register_action<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    action: ActionConfig,
) -> Result<()> {
    state.register_action_for(window.label(), action)
}

/// Unregisters a host action owned by the calling window.
#[tauri::command]
pub async fn axiom_unregister_action<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    name: String,
) -> Result<()> {
    state.unregister_action_for(window.label(), &name)
}

/// Replaces the auto-allow risk list for the shared approval hook (default `["read"]`).
#[tauri::command]
pub async fn axiom_set_auto_allow<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    risks: Vec<String>,
) -> Result<()> {
    state.set_auto_allow_for(window.label(), risks)
}

/// Installs the approval channel: approval `hook.request`s that are not auto-allowed
/// are forwarded here as serialized event batches; answer them with
/// `axiom_hook_respond`. Without a channel, non-auto-allowed calls are denied with
/// `permission_denied`.
#[tauri::command]
pub async fn axiom_set_approval_channel<R: tauri::Runtime>(
    state: State<'_, AgentState>,
    window: Window<R>,
    on_approval: Channel<InvokeResponseBody>,
) -> Result<()> {
    let sink: Sink = Arc::new(move |batch| {
        let refs: Vec<&Event> = batch.iter().map(|e| &**e).collect();
        let json = serde_json::to_string(&refs).map_err(|_| ())?;
        on_approval
            .send(InvokeResponseBody::Json(json))
            .map_err(|_| ())
    });
    state.set_approval_sink(window.label(), Some(sink))
}
