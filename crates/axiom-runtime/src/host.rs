//! Host control helpers: action metadata, approval hooks, and application context sources.

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use axiom_core::{
    AxiomError, ChatRequest, ErrorCode, InvocationId, IterationContext, Message, PromptSource,
    Result, SessionId, Tool, ToolCall, ToolContext, ToolOutput, ToolSpec, TurnContext, TurnHook,
    TurnId,
};
use serde_json::Value;

use crate::runtime::Runtime;

/// Risk classification of a registered host action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionRisk {
    Read,
    Write,
    Destructive,
}

/// Approval prompt delivered to an [`ApprovalHandler`] before a gated tool executes.
#[derive(Debug, Clone)]
pub struct ApprovalRequest {
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub invocation_id: InvocationId,
    pub tool_call_id: String,
    pub tool_name: String,
    pub title: String,
    pub risk: ActionRisk,
    pub arguments: Value,
}

/// Decision returned by an [`ApprovalHandler`].
#[derive(Debug, Clone, PartialEq)]
pub enum ApprovalDecision {
    Allow,
    Deny,
    /// Allow the call and replace its arguments with the supplied JSON object.
    AllowWithArguments(Value),
    /// Short-circuit the call with the supplied `ToolOutput` (e.g. a custom denial message).
    Output(ToolOutput),
}

/// Host-supplied approval callback; awaited inside the turn's tool phase (cancellable).
#[async_trait]
pub trait ApprovalHandler: Send + Sync {
    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision>;
}

/// Which action risks run without asking the handler.
#[derive(Debug, Clone)]
pub struct ApprovalPolicy {
    pub auto_allow: Vec<ActionRisk>,
}

impl Default for ApprovalPolicy {
    fn default() -> Self {
        Self {
            auto_allow: vec![ActionRisk::Read],
        }
    }
}

/// Turn hook that gates registered tool names through an [`ApprovalHandler`].
///
/// Unregistered tools (including `axiom_spawn_subagent` and plain host/Rust tools) pass through.
pub struct ApprovalHook {
    actions: RwLock<HashMap<String, (String, ActionRisk)>>,
    policy: ApprovalPolicy,
    handler: Arc<dyn ApprovalHandler>,
}

impl ApprovalHook {
    /// Creates a shared approval hook and its policy.
    pub fn new(handler: Arc<dyn ApprovalHandler>, policy: ApprovalPolicy) -> Arc<Self> {
        Arc::new(Self {
            actions: RwLock::new(HashMap::new()),
            policy,
            handler,
        })
    }

    /// Registers action metadata; duplicate names are rejected.
    pub fn register_action(&self, name: &str, title: &str, risk: ActionRisk) -> Result<()> {
        let mut actions = self.actions.write().unwrap_or_else(|e| e.into_inner());
        if actions.contains_key(name) {
            return Err(AxiomError::invalid_argument(format!(
                "duplicate action {name:?}"
            )));
        }
        let title = if title.trim().is_empty() {
            name.to_owned()
        } else {
            title.to_owned()
        };
        actions.insert(name.to_owned(), (title, risk));
        Ok(())
    }

    /// Removes action metadata; returns `true` when an entry was removed.
    pub fn unregister_action(&self, name: &str) -> bool {
        self.actions
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name)
            .is_some()
    }

    /// Returns the registered action names, in unspecified order.
    pub fn action_names(&self) -> Vec<String> {
        self.actions
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .cloned()
            .collect()
    }
}

#[async_trait]
impl TurnHook for ApprovalHook {
    async fn before_iteration(
        &self,
        _ctx: &IterationContext,
        _req: &mut ChatRequest,
    ) -> Result<()> {
        Ok(())
    }

    async fn on_tool_call(
        &self,
        ctx: &ToolContext,
        call: &mut ToolCall,
    ) -> Result<Option<ToolOutput>> {
        let entry = {
            let actions = self.actions.read().unwrap_or_else(|e| e.into_inner());
            actions.get(&call.name).cloned()
        };
        let Some((title, risk)) = entry else {
            return Ok(None);
        };
        if self.policy.auto_allow.contains(&risk) {
            return Ok(None);
        }
        let decision = self
            .handler
            .approve(ApprovalRequest {
                session_id: ctx.session_id,
                turn_id: ctx.turn_id,
                invocation_id: ctx.invocation_id,
                tool_call_id: ctx.tool_call_id.clone(),
                tool_name: call.name.clone(),
                title,
                risk,
                arguments: call.arguments.clone(),
            })
            .await?;
        match decision {
            ApprovalDecision::Allow => Ok(None),
            ApprovalDecision::Deny => Ok(Some(ToolOutput::failure(
                ErrorCode::PermissionDenied,
                "denied by user",
            ))),
            ApprovalDecision::AllowWithArguments(arguments) => {
                if !arguments.is_object() {
                    return Err(AxiomError::invalid_argument(
                        "approval arguments must be a JSON object",
                    ));
                }
                call.arguments = arguments;
                Ok(None)
            }
            ApprovalDecision::Output(output) => {
                output.validate().map_err(|_| {
                    AxiomError::internal("approval handler returned an invalid ToolOutput")
                })?;
                Ok(Some(output))
            }
        }
    }

    async fn after_iteration(&self, _ctx: &IterationContext, _messages: &[Message]) -> Result<()> {
        Ok(())
    }
}

impl Runtime {
    /// Registers an approval hook for the next turn snapshot and returns it for action registration.
    pub fn register_approval_hook(
        &self,
        handler: Arc<dyn ApprovalHandler>,
        policy: ApprovalPolicy,
    ) -> Result<Arc<ApprovalHook>> {
        let hook = ApprovalHook::new(handler, policy);
        self.register_turn_hook(hook.clone())?;
        Ok(hook)
    }

    /// Registers a host-driven tool and its approval metadata; rolls back on metadata failure.
    pub fn register_host_action(
        &self,
        hook: &ApprovalHook,
        tool: ToolSpec,
        title: &str,
        risk: ActionRisk,
    ) -> Result<()> {
        let name = tool.name.clone();
        self.register_host_tool(tool)?;
        if let Err(e) = hook.register_action(&name, title, risk) {
            let _ = self.unregister_tool(&name);
            return Err(e);
        }
        Ok(())
    }

    /// Registers a Rust tool and its approval metadata; rolls back on metadata failure.
    pub fn register_tool_action(
        &self,
        hook: &ApprovalHook,
        tool: Arc<dyn Tool>,
        title: &str,
        risk: ActionRisk,
    ) -> Result<()> {
        let name = tool.spec().name;
        self.register_tool(tool)?;
        if let Err(e) = hook.register_action(&name, title, risk) {
            let _ = self.unregister_tool(&name);
            return Err(e);
        }
        Ok(())
    }
}

/// Host-provided application context snapshot for prompt injection.
#[async_trait]
pub trait AppContext: Send + Sync {
    async fn snapshot(&self, ctx: &TurnContext) -> Result<String>;
}

/// Prompt source that contributes a bounded, optionally truncated system fragment.
pub struct ContextSource {
    provider: Arc<dyn AppContext>,
    header: String,
    max_chars: usize,
}

impl ContextSource {
    /// Creates a context source; `max_chars == 0` is rejected.
    pub fn new(
        provider: Arc<dyn AppContext>,
        header: impl Into<String>,
        max_chars: usize,
    ) -> Result<Self> {
        if max_chars == 0 {
            return Err(AxiomError::invalid_argument("max_chars must be positive"));
        }
        Ok(Self {
            provider,
            header: header.into(),
            max_chars,
        })
    }
}

#[async_trait]
impl PromptSource for ContextSource {
    async fn contribute(&self, ctx: &TurnContext) -> Result<Vec<Message>> {
        let raw = self.provider.snapshot(ctx).await?;
        let total = raw.chars().count();
        let mut body: String = raw.chars().take(self.max_chars).collect();
        if total > self.max_chars {
            body.push_str("\n[context truncated]");
        }
        if body.trim().is_empty() {
            return Ok(Vec::new());
        }
        let text = if self.header.trim().is_empty() {
            body
        } else {
            format!("{}\n{}", self.header, body)
        };
        Ok(vec![Message::system(text)])
    }
}
