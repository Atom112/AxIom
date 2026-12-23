//! In-memory `SessionStore` and internal store helpers.

use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use axiom_core::{AxiomError, Message, Result, SessionId, SessionStore};

/// Default per-session in-memory store. Sessions are isolated by ID.
#[derive(Default)]
pub struct MemorySessionStore {
    sessions: Mutex<HashMap<SessionId, Vec<Message>>>,
}

impl MemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn remove_sync(&self, id: SessionId) {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    // Retained pending the dead-code audit (plan 012); do not remove here.
    #[allow(dead_code)]
    pub(crate) fn snapshot(&self, id: SessionId) -> Option<Vec<Message>> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
    }
}

#[async_trait]
impl SessionStore for MemorySessionStore {
    async fn load(&self, id: SessionId) -> std::result::Result<Vec<Message>, AxiomError> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| AxiomError::not_found("session not found in store"))
    }

    async fn append(&self, id: SessionId, msgs: &[Message]) -> std::result::Result<(), AxiomError> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(id)
            .or_default()
            .extend_from_slice(msgs);
        Ok(())
    }

    async fn delete(&self, id: SessionId) -> std::result::Result<(), AxiomError> {
        self.sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
        Ok(())
    }
}

/// Runs an I/O future on the runtime's own Tokio pool from a synchronous host call.
pub(crate) fn run_on_internal<F, T>(handle: &tokio::runtime::Handle, future: F) -> Result<T>
where
    F: std::future::Future<Output = T> + Send + 'static,
    T: Send + 'static,
{
    let (tx, rx) = std::sync::mpsc::channel();
    let handle = handle.clone();
    let join = std::thread::Builder::new()
        .name("axiom-store-io".into())
        .spawn(move || {
            let out = handle.block_on(future);
            let _ = tx.send(out);
        })
        .map_err(|_| AxiomError::internal("failed to spawn internal I/O worker"))?;
    let result = rx
        .recv()
        .map_err(|_| AxiomError::internal("internal I/O worker failed"))?;
    let _ = join.join();
    Ok(result)
}
