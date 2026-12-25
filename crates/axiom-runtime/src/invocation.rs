//! Active invocation bookkeeping and cancellation cleanup.

use std::sync::Arc;

use axiom_core::event::{
    EventKind, SubagentFinishedData, SubagentFinishedStatus, ToolCompletedData,
};
use axiom_core::{ErrorCode, InvocationId, SessionId, ToolOutput, TurnId};
use tokio_util::sync::CancellationToken;

use crate::runtime::SubagentLink;
use crate::runtime::{ActiveInvocation, RuntimeInner};
use crate::session::{Session, SessionState, emit_terminal_event};

pub(crate) fn register_active(
    inner: &RuntimeInner,
    id: InvocationId,
    session_id: SessionId,
    turn_id: TurnId,
    tool_call_id: String,
    cancel: CancellationToken,
    is_host: bool,
) {
    inner
        .active_invocations
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            id,
            ActiveInvocation {
                session_id,
                turn_id,
                tool_call_id,
                cancel,
                is_host,
            },
        );
}

pub(crate) fn complete_active(inner: &RuntimeInner, id: InvocationId) -> Option<ActiveInvocation> {
    inner
        .active_invocations
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id)
}

/// Emits cancellation terminal events for every incomplete invocation of a turn:
/// for subagent invocations (`subagent.finished` status `cancelled`, child cancellation),
/// then a cancelled `tool.completed` for each invocation in invocation-id order.
pub(crate) async fn cancel_turn_cleanup(
    inner: &Arc<RuntimeInner>,
    session: &Arc<SessionState>,
    turn_id: TurnId,
) {
    let entries: Vec<(InvocationId, ActiveInvocation)> = {
        let mut active = inner
            .active_invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<InvocationId> = active
            .iter()
            .filter(|(_, inv)| inv.session_id == session.id && inv.turn_id == turn_id)
            .map(|(id, _)| *id)
            .collect();
        ids.sort();
        let mut out = Vec::new();
        for id in ids {
            if let Some(inv) = active.remove(&id) {
                out.push((id, inv));
            }
        }
        out
    };

    // Drop pending host senders for this turn so late completions return not_found.
    {
        let mut pending = inner
            .pending_invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pending.retain(|_, inv| inv.session_id != session.id || inv.turn_id != turn_id);
    }

    // Publish every queued progress delta before the cancellation `tool.completed` events: the
    // active entries are gone, so no new delta can be queued for them, and the FIFO worker drains
    // what was queued earlier before acknowledging the barrier.
    crate::progress::flush(&inner.progress_tx).await;

    for (id, inv) in entries {
        let link = {
            inner
                .subagent_links
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id)
        };
        if let Some(link) = link {
            if let Some(child_turn) = link.child_turn_id
                && let Ok(child) = inner.session_state(link.child_session_id)
            {
                let _ = Session { state: child }.cancel(child_turn);
            }
            let _ = emit_terminal_event(
                session,
                turn_id,
                EventKind::SubagentFinished(SubagentFinishedData {
                    parent_session_id: link.parent_session_id,
                    child_session_id: link.child_session_id,
                    invocation_id: id,
                    status: SubagentFinishedStatus::Cancelled,
                }),
            )
            .await;
        }
        let _ = emit_terminal_event(
            session,
            turn_id,
            EventKind::ToolCompleted(ToolCompletedData {
                invocation_id: id,
                tool_call_id: inv.tool_call_id,
                output: ToolOutput::failure(ErrorCode::Cancelled, "cancelled"),
            }),
        )
        .await;
    }

    inner.cleanup_turn_state_silent(session.id, turn_id);
}

/// Emits terminal `subagent.finished` events (status `failed`) for active subagents of a failed
/// turn, cancels their child turns, then clears pending/active records without tool events.
pub(crate) async fn fail_turn_cleanup(
    inner: &Arc<RuntimeInner>,
    session: &Arc<SessionState>,
    turn_id: TurnId,
) {
    let ids: Vec<InvocationId> = {
        let mut active = inner
            .active_invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut ids: Vec<InvocationId> = active
            .iter()
            .filter(|(_, inv)| inv.session_id == session.id && inv.turn_id == turn_id)
            .map(|(id, _)| *id)
            .collect();
        ids.sort();
        for id in &ids {
            active.remove(id);
        }
        ids
    };
    {
        let mut pending = inner
            .pending_invocations
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        pending.retain(|_, inv| inv.session_id != session.id || inv.turn_id != turn_id);
    }
    // No terminal progress may be published after this turn's failure events.
    crate::progress::flush(&inner.progress_tx).await;
    for id in ids {
        let link = {
            inner
                .subagent_links
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id)
        };
        if let Some(link) = link {
            cancel_child(inner, &link);
            let _ = emit_terminal_event(
                session,
                turn_id,
                EventKind::SubagentFinished(SubagentFinishedData {
                    parent_session_id: link.parent_session_id,
                    child_session_id: link.child_session_id,
                    invocation_id: id,
                    status: SubagentFinishedStatus::Failed,
                }),
            )
            .await;
        }
    }
    inner.cleanup_turn_state_silent(session.id, turn_id);
}

/// Helper to cancel a child turn from a subagent link.
pub(crate) fn cancel_child(inner: &RuntimeInner, link: &SubagentLink) {
    if let Some(child_turn) = link.child_turn_id
        && let Ok(child) = inner.session_state(link.child_session_id)
    {
        let _ = Session { state: child }.cancel(child_turn);
    }
}
