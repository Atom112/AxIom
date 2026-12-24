//! Bounded per-invocation tool progress channel.
//!
//! Host tools and Rust tools submit progress deltas through a single FIFO worker that owns the
//! `tool.progress` event emission, so progress events for an invocation are published in
//! submission order and always precede that invocation's `tool.completed` (the turn driver awaits
//! [`flush`] before completing an invocation).

use std::sync::Arc;

use axiom_core::config::MAX_TOOL_PROGRESS_DELTA_BYTES;
use axiom_core::event::{EventKind, ToolProgressData};
use axiom_core::{AxiomError, InvocationId, ProgressSink, Result, ToolProgress, TurnId};
use tokio::sync::{mpsc, oneshot};

use crate::session::{SessionState, emit_turn_event};

/// Commands processed in FIFO order by the single progress worker.
pub(crate) enum ProgressCommand {
    Emit {
        session: Arc<SessionState>,
        turn_id: TurnId,
        invocation_id: InvocationId,
        tool_call_id: String,
        delta: String,
    },
    Flush {
        ack: oneshot::Sender<()>,
    },
}

/// Validates a progress delta before queueing. Non-empty and bounded by
/// `MAX_TOOL_PROGRESS_DELTA_BYTES`.
pub(crate) fn validate_delta(delta: &str) -> Result<()> {
    if delta.is_empty() {
        return Err(AxiomError::invalid_argument("tool progress delta is empty"));
    }
    if delta.len() > MAX_TOOL_PROGRESS_DELTA_BYTES {
        return Err(AxiomError::invalid_argument(
            "tool progress delta exceeds maximum size",
        ));
    }
    Ok(())
}

/// `ProgressSink` backed by the runtime progress queue for one active invocation.
pub(crate) struct InvocationProgress {
    tx: mpsc::Sender<ProgressCommand>,
    session: Arc<SessionState>,
    turn_id: TurnId,
    invocation_id: InvocationId,
    tool_call_id: String,
}

impl InvocationProgress {
    /// Builds a progress handle for a Rust tool invocation.
    pub(crate) fn handle(
        tx: mpsc::Sender<ProgressCommand>,
        session: Arc<SessionState>,
        turn_id: TurnId,
        invocation_id: InvocationId,
        tool_call_id: String,
    ) -> ToolProgress {
        ToolProgress::new(Arc::new(Self {
            tx,
            session,
            turn_id,
            invocation_id,
            tool_call_id,
        }))
    }
}

impl ProgressSink for InvocationProgress {
    fn emit(&self, delta: &str) -> Result<()> {
        validate_delta(delta)?;
        self.tx
            .try_send(ProgressCommand::Emit {
                session: self.session.clone(),
                turn_id: self.turn_id,
                invocation_id: self.invocation_id,
                tool_call_id: self.tool_call_id.clone(),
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
}

/// Runs until every sender is dropped. Emission errors are ignored: the session may have been
/// deleted or closed while the delta was queued.
pub(crate) async fn run_progress_worker(mut rx: mpsc::Receiver<ProgressCommand>) {
    while let Some(command) = rx.recv().await {
        match command {
            ProgressCommand::Emit {
                session,
                turn_id,
                invocation_id,
                tool_call_id,
                delta,
            } => {
                let event = EventKind::ToolProgress(ToolProgressData {
                    invocation_id,
                    tool_call_id,
                    delta,
                });
                let _ = emit_turn_event(&session, turn_id, event, None).await;
            }
            ProgressCommand::Flush { ack } => {
                let _ = ack.send(());
            }
        }
    }
}

/// Best-effort ordering barrier: resolves after every delta queued before this call has been
/// published by the worker (or immediately when the worker is gone).
pub(crate) async fn flush(tx: &mpsc::Sender<ProgressCommand>) {
    let (ack_tx, ack_rx) = oneshot::channel();
    if tx
        .send(ProgressCommand::Flush { ack: ack_tx })
        .await
        .is_ok()
    {
        let _ = ack_rx.await;
    }
}
