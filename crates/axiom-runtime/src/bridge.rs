//! Host-driven provider bridge channels and non-blocking emit/complete control.

use std::collections::HashMap;
use std::sync::Mutex;

use async_stream::stream;
use axiom_core::{
    AxiomError, ChunkStream, FinishReason, ProviderError, RequestId, Result, SessionId,
    StreamChunk, TurnId,
};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

pub(crate) struct BridgeRequest {
    pub data_tx: mpsc::Sender<StreamChunk>,
    pub completion_tx: Option<oneshot::Sender<Option<ProviderError>>>,
    pub finished: bool,
    pub session_id: SessionId,
    pub turn_id: TurnId,
}

pub(crate) type BridgeMap = Mutex<HashMap<RequestId, BridgeRequest>>;

pub(crate) fn register_bridge_request(
    map: &BridgeMap,
    id: RequestId,
    session_id: SessionId,
    turn_id: TurnId,
    capacity: usize,
) -> Result<(
    mpsc::Receiver<StreamChunk>,
    oneshot::Receiver<Option<ProviderError>>,
)> {
    let (data_tx, data_rx) = mpsc::channel(capacity.max(1));
    let (completion_tx, completion_rx) = oneshot::channel();
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if guard.contains_key(&id) {
        return Err(AxiomError::invalid_state("duplicate bridge request id"));
    }
    guard.insert(
        id,
        BridgeRequest {
            data_tx,
            completion_tx: Some(completion_tx),
            finished: false,
            session_id,
            turn_id,
        },
    );
    Ok((data_rx, completion_rx))
}

pub(crate) fn emit_bridge_chunk(map: &BridgeMap, id: RequestId, chunk: StreamChunk) -> Result<()> {
    if matches!(chunk, StreamChunk::AnthropicBlocks(_)) {
        return Err(AxiomError::invalid_argument(
            "anthropic_blocks is internal and cannot be emitted over a bridge",
        ));
    }
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    let Some(req) = guard.get_mut(&id) else {
        return Err(AxiomError::not_found("bridge request not found"));
    };
    if req.finished {
        return Err(AxiomError::invalid_state(
            "provider stream already finished",
        ));
    }
    let is_finish = matches!(chunk, StreamChunk::Finish { .. });
    match req.data_tx.try_send(chunk) {
        Ok(()) => {
            if is_finish {
                req.finished = true;
            }
            Ok(())
        }
        Err(mpsc::error::TrySendError::Full(_)) => {
            Err(AxiomError::invalid_state("provider_queue_full"))
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            Err(AxiomError::not_found("bridge request no longer active"))
        }
    }
}

pub(crate) fn complete_bridge_request(
    map: &BridgeMap,
    id: RequestId,
    error: Option<ProviderError>,
) -> Result<()> {
    let req = {
        let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&id)
    };
    let Some(mut req) = req else {
        return Err(AxiomError::not_found("bridge request not found"));
    };
    if let Some(tx) = req.completion_tx.take() {
        let _ = tx.send(error);
    }
    Ok(())
}

/// Removes all bridge requests belonging to a turn (cancellation/panic cleanup).
pub(crate) fn remove_turn_bridge_requests(map: &BridgeMap, session_id: SessionId, turn_id: TurnId) {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, req| req.session_id != session_id || req.turn_id != turn_id);
}

pub(crate) fn remove_bridge_request(map: &BridgeMap, id: RequestId) {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    guard.remove(&id);
}

/// Creates the runtime-side stream that drains bridge chunks and settles on `provider_complete`.
pub(crate) fn bridge_chunk_stream(
    mut data_rx: mpsc::Receiver<StreamChunk>,
    mut completion_rx: oneshot::Receiver<Option<ProviderError>>,
    cancel: CancellationToken,
) -> ChunkStream {
    let stream = stream! {
        let mut pending_finish: Option<FinishReason> = None;
        // Outer None = completion not resolved yet; Some(None) = success; Some(Some(e)) = error.
        let mut completion: Option<Option<ProviderError>> = None;
        let mut data_open = true;
        loop {
            if let Some(settled) = completion {
                // Drain chunks already accepted by the bounded channel before settling.
                while let Ok(chunk) = data_rx.try_recv() {
                    match chunk {
                        StreamChunk::Finish { reason } => pending_finish = Some(reason),
                        StreamChunk::AnthropicBlocks(_) => {
                            yield Err(ProviderError::new("anthropic_blocks is not allowed over bridge"));
                            return;
                        }
                        other => yield Ok(other),
                    }
                }
                match settled {
                    Some(error) => yield Err(error),
                    None => match pending_finish {
                        Some(reason) => yield Ok(StreamChunk::Finish { reason }),
                        None => yield Err(ProviderError::new(
                            "bridge stream completed without a finish chunk",
                        )),
                    },
                }
                return;
            }
            if pending_finish.is_some() {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        yield Err(ProviderError::new("cancelled"));
                        return;
                    }
                    res = &mut completion_rx => {
                        completion = Some(match res {
                            Ok(Some(error)) => Some(error),
                            Ok(None) => None,
                            Err(_) => Some(ProviderError::new("bridge request cancelled")),
                        });
                    }
                }
                continue;
            }
            if data_open {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        yield Err(ProviderError::new("cancelled"));
                        return;
                    }
                    res = &mut completion_rx => {
                        completion = Some(match res {
                            Ok(Some(error)) => Some(error),
                            Ok(None) => None,
                            Err(_) => Some(ProviderError::new("bridge request cancelled")),
                        });
                    }
                    chunk = data_rx.recv() => match chunk {
                        Some(StreamChunk::Finish { reason }) => pending_finish = Some(reason),
                        Some(StreamChunk::AnthropicBlocks(_)) => {
                            yield Err(ProviderError::new("anthropic_blocks is not allowed over bridge"));
                            return;
                        }
                        Some(other) => yield Ok(other),
                        None => data_open = false,
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        yield Err(ProviderError::new("cancelled"));
                        return;
                    }
                    res = &mut completion_rx => {
                        completion = Some(match res {
                            Ok(Some(error)) => Some(error),
                            Ok(None) => None,
                            Err(_) => Some(ProviderError::new("bridge request cancelled")),
                        });
                    }
                }
            }
        }
    };
    Box::pin(stream)
}
