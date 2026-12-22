//! Extension registration (`PromptSource`, `TurnHook`, `ToolProvider`).

use std::sync::Arc;

use axiom_core::{AxiomError, PromptSource, Result, ToolProvider, TurnHook};

use crate::runtime::Runtime;

impl Runtime {
    /// Registers a prompt source; it is snapshotted at the start of the next turn.
    pub fn register_prompt_source(&self, source: Arc<dyn PromptSource>) -> Result<()> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        self.inner()
            .prompt_sources
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(source);
        Ok(())
    }

    /// Registers a turn hook; hooks run in registration order.
    pub fn register_turn_hook(&self, hook: Arc<dyn TurnHook>) -> Result<()> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        self.inner()
            .turn_hooks
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(hook);
        Ok(())
    }

    /// Registers a dynamic tool provider; tools are snapshotted per turn.
    pub fn register_tool_provider(&self, provider: Arc<dyn ToolProvider>) -> Result<()> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        self.inner()
            .tool_providers
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .push(provider);
        Ok(())
    }
}
