//! Host hook bridge (phase 1): `prompt_source` and `on_tool_call` (including approval policy)
//! delivered as `hook.request` events and answered out-of-band with `hook_respond`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;
use axiom_core::config::{
    ActionConfig, ActionRiskConfig, ApprovalPolicyConfig, HookConfig, HookKind, HookResponse,
};
use axiom_core::event::{EventKind, HookRequestData};
use axiom_core::{
    AxiomError, ChatRequest, ErrorCode, HookId, HookRequestId, IterationContext, Message, Result,
    SessionId, ToolCall, ToolContext, ToolOutput, TurnContext, TurnHook, TurnId,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::host::{
    ActionRisk, ApprovalDecision, ApprovalHandler, ApprovalHook, ApprovalPolicy, ApprovalRequest,
};
use crate::runtime::{Runtime, RuntimeInner};
use crate::session::{allocate_id, emit_turn_event};

pub(crate) struct PendingHookRequest {
    pub kind: HookKind,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    pub tx: oneshot::Sender<Result<Value>>,
}

pub(crate) enum HostHookEntry {
    PromptSource(Arc<HostPromptSource>),
    TurnHook(Arc<HostTurnHook>),
}

pub(crate) struct HostPromptSource {
    inner: Weak<RuntimeInner>,
    hook_id: HookId,
}

pub(crate) struct HostTurnHook {
    inner: Weak<RuntimeInner>,
    hook_id: HookId,
    /// Present when the registration carried `approval_policy`. The approval hook owns policy and
    /// action metadata; this adapter only delegates to it.
    approval: Option<Arc<ApprovalHook>>,
}

struct HostApprovalHandler {
    inner: Weak<RuntimeInner>,
    hook_id: HookId,
}

fn action_risk(risk: ActionRiskConfig) -> ActionRisk {
    match risk {
        ActionRiskConfig::Read => ActionRisk::Read,
        ActionRiskConfig::Write => ActionRisk::Write,
        ActionRiskConfig::Destructive => ActionRisk::Destructive,
    }
}

fn risk_name(risk: ActionRisk) -> &'static str {
    match risk {
        ActionRisk::Read => "read",
        ActionRisk::Write => "write",
        ActionRisk::Destructive => "destructive",
    }
}

fn remove_pending(inner: &RuntimeInner, request_id: HookRequestId) {
    inner
        .pending_hooks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&request_id);
}

/// Sends one `hook.request` event and awaits its one-shot reply.
///
/// The pending map lock is held only to check the bound and insert/remove; no lock is held while
/// emitting or awaiting.
async fn request_hook(
    inner: &Arc<RuntimeInner>,
    hook_id: HookId,
    kind: HookKind,
    session_id: SessionId,
    turn_id: TurnId,
    cancel: Option<&tokio_util::sync::CancellationToken>,
    payload: Value,
) -> Result<Value> {
    let raw = allocate_id(&inner.next_hook_request_id)?;
    let request_id = HookRequestId::new(raw)?;
    let (tx, rx) = oneshot::channel();
    {
        let mut pending = inner
            .pending_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if pending.len() >= inner.config.event_capacity {
            return Err(AxiomError::invalid_state("hook_queue_full"));
        }
        pending.insert(
            request_id,
            PendingHookRequest {
                kind,
                session_id,
                turn_id,
                tx,
            },
        );
    }
    let session = match inner.session_state(session_id) {
        Ok(session) => session,
        Err(error) => {
            remove_pending(inner, request_id);
            return Err(error);
        }
    };
    let event = EventKind::HookRequest(HookRequestData {
        hook_id,
        request_id,
        kind,
        payload,
    });
    if let Err(error) = emit_turn_event(&session, turn_id, event, cancel).await {
        remove_pending(inner, request_id);
        return Err(
            if error.code == ErrorCode::Cancelled
                || cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled)
            {
                AxiomError::cancelled("cancelled")
            } else {
                error
            },
        );
    }
    match rx.await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            remove_pending(inner, request_id);
            if cancel.is_some_and(tokio_util::sync::CancellationToken::is_cancelled) {
                Err(AxiomError::cancelled("cancelled"))
            } else {
                Err(AxiomError::invalid_state(
                    "hook request is no longer active",
                ))
            }
        }
    }
}

fn parse_on_tool_call_result(value: &Value) -> Result<(Option<Value>, Option<ToolOutput>)> {
    let object = value
        .as_object()
        .ok_or_else(|| AxiomError::invalid_argument("on_tool_call result must be an object"))?;
    let arguments = match object.get("arguments") {
        None => None,
        Some(Value::Object(map)) => Some(Value::Object(map.clone())),
        Some(_) => {
            return Err(AxiomError::invalid_argument(
                "on_tool_call arguments must be a JSON object",
            ));
        }
    };
    let output = match object.get("output") {
        None => None,
        Some(raw) => Some(
            serde_json::from_value::<ToolOutput>(raw.clone())
                .map_err(|_| AxiomError::internal("turn hook returned an invalid ToolOutput"))?,
        ),
    };
    Ok((arguments, output))
}

fn validate_on_tool_call_shape(value: &Value) -> Result<()> {
    let object = value
        .as_object()
        .ok_or_else(|| AxiomError::invalid_argument("on_tool_call result must be an object"))?;
    if let Some(key) = object
        .keys()
        .find(|key| key.as_str() != "arguments" && key.as_str() != "output")
    {
        return Err(AxiomError::invalid_argument(format!(
            "unknown on_tool_call result field {key:?}"
        )));
    }
    if let Some(arguments) = object.get("arguments")
        && !arguments.is_object()
    {
        return Err(AxiomError::invalid_argument(
            "on_tool_call arguments must be a JSON object",
        ));
    }
    if let Some(output) = object.get("output")
        && !output.is_object()
    {
        return Err(AxiomError::invalid_argument(
            "on_tool_call output must be a JSON object",
        ));
    }
    Ok(())
}

#[async_trait]
impl ApprovalHandler for HostApprovalHandler {
    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| AxiomError::invalid_state("runtime is no longer available"))?;
        let payload = json!({
            "invocation_id": request.invocation_id.get(),
            "tool_call_id": request.tool_call_id,
            "call": {
                "id": request.tool_call_id,
                "name": request.tool_name,
                "arguments": request.arguments,
            },
            "approval": {
                "title": request.title,
                "risk": risk_name(request.risk),
            },
        });
        let value = request_hook(
            &inner,
            self.hook_id,
            HookKind::OnToolCall,
            request.session_id,
            request.turn_id,
            None,
            payload,
        )
        .await?;
        let (arguments, output) = parse_on_tool_call_result(&value)?;
        if let Some(output) = output {
            output
                .validate()
                .map_err(|_| AxiomError::internal("turn hook returned an invalid ToolOutput"))?;
            return Ok(ApprovalDecision::Output(output));
        }
        if let Some(arguments) = arguments {
            return Ok(ApprovalDecision::AllowWithArguments(arguments));
        }
        Ok(ApprovalDecision::Allow)
    }
}

#[async_trait]
impl axiom_core::PromptSource for HostPromptSource {
    async fn contribute(&self, ctx: &TurnContext) -> Result<Vec<Message>> {
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| AxiomError::invalid_state("runtime is no longer available"))?;
        let value = request_hook(
            &inner,
            self.hook_id,
            HookKind::PromptSource,
            ctx.session_id,
            ctx.turn_id,
            Some(&ctx.cancel),
            json!({}),
        )
        .await?;
        let object = value.as_object().ok_or_else(|| {
            AxiomError::invalid_argument("prompt_source result must be an object")
        })?;
        let fragments = object.get("fragments").ok_or_else(|| {
            AxiomError::invalid_argument("prompt_source result requires fragments")
        })?;
        serde_json::from_value::<Vec<Message>>(fragments.clone()).map_err(|e| {
            AxiomError::invalid_argument(format!("invalid prompt_source fragments: {e}"))
        })
    }
}

#[async_trait]
impl TurnHook for HostTurnHook {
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
        if let Some(approval) = &self.approval {
            return approval.on_tool_call(ctx, call).await;
        }
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| AxiomError::invalid_state("runtime is no longer available"))?;
        let payload = json!({
            "invocation_id": ctx.invocation_id.get(),
            "tool_call_id": ctx.tool_call_id,
            "call": call,
        });
        let value = request_hook(
            &inner,
            self.hook_id,
            HookKind::OnToolCall,
            ctx.session_id,
            ctx.turn_id,
            Some(&ctx.cancel),
            payload,
        )
        .await?;
        let (arguments, output) = parse_on_tool_call_result(&value)?;
        if let Some(arguments) = arguments {
            call.arguments = arguments;
        }
        if let Some(output) = output {
            output
                .validate()
                .map_err(|_| AxiomError::internal("turn hook returned an invalid ToolOutput"))?;
            return Ok(Some(output));
        }
        Ok(None)
    }

    async fn after_iteration(&self, _ctx: &IterationContext, _messages: &[Message]) -> Result<()> {
        Ok(())
    }
}

fn validate_result_for_kind(kind: HookKind, value: &Value) -> Result<()> {
    let object = value
        .as_object()
        .ok_or_else(|| AxiomError::invalid_argument("hook result must be a JSON object"))?;
    match kind {
        HookKind::PromptSource => {
            if let Some(key) = object.keys().find(|key| key.as_str() != "fragments") {
                return Err(AxiomError::invalid_argument(format!(
                    "unknown prompt_source result field {key:?}"
                )));
            }
            let fragments = object.get("fragments").ok_or_else(|| {
                AxiomError::invalid_argument("prompt_source result requires fragments")
            })?;
            serde_json::from_value::<Vec<Message>>(fragments.clone()).map_err(|e| {
                AxiomError::invalid_argument(format!("invalid prompt_source fragments: {e}"))
            })?;
            Ok(())
        }
        HookKind::OnToolCall => validate_on_tool_call_shape(value),
        _ => Ok(()),
    }
}

fn approval_hooks(inner: &RuntimeInner) -> Vec<Arc<ApprovalHook>> {
    inner
        .host_hooks
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .filter_map(|entry| match entry {
            HostHookEntry::TurnHook(hook) => hook.approval.clone(),
            HostHookEntry::PromptSource(_) => None,
        })
        .collect()
}

impl Runtime {
    /// Registers a host hook from a [`HookConfig`]. Phase 1 accepts `prompt_source` and
    /// `on_tool_call`; the other kinds fail with `invalid_argument`.
    pub fn register_host_hook(&self, config: HookConfig) -> Result<HookId> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        if config.approval_policy.is_some() && config.kind != HookKind::OnToolCall {
            return Err(AxiomError::invalid_argument(
                "approval_policy is only valid for kind on_tool_call",
            ));
        }
        match config.kind {
            HookKind::PromptSource => {
                let raw = allocate_id(&self.inner().next_hook_id)?;
                let hook_id = HookId::new(raw)?;
                let source = Arc::new(HostPromptSource {
                    inner: Arc::downgrade(self.inner()),
                    hook_id,
                });
                {
                    let mut hooks = self
                        .inner()
                        .host_hooks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    hooks.insert(hook_id, HostHookEntry::PromptSource(source.clone()));
                }
                self.inner()
                    .prompt_sources
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(source);
                Ok(hook_id)
            }
            HookKind::OnToolCall => {
                let raw = allocate_id(&self.inner().next_hook_id)?;
                let hook_id = HookId::new(raw)?;
                let approval = config.approval_policy.map(|policy: ApprovalPolicyConfig| {
                    let handler = Arc::new(HostApprovalHandler {
                        inner: Arc::downgrade(self.inner()),
                        hook_id,
                    });
                    ApprovalHook::new(
                        handler,
                        ApprovalPolicy {
                            auto_allow: policy.auto_allow.into_iter().map(action_risk).collect(),
                        },
                    )
                });
                if let Some(approval) = &approval {
                    let actions = self
                        .inner()
                        .host_actions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    for (name, (title, risk)) in actions {
                        approval.register_action(&name, &title, risk)?;
                    }
                }
                let hook = Arc::new(HostTurnHook {
                    inner: Arc::downgrade(self.inner()),
                    hook_id,
                    approval,
                });
                {
                    let mut hooks = self
                        .inner()
                        .host_hooks
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    hooks.insert(hook_id, HostHookEntry::TurnHook(hook.clone()));
                }
                self.inner()
                    .turn_hooks
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(hook);
                Ok(hook_id)
            }
            other => Err(AxiomError::invalid_argument(format!(
                "hook kind {} is not supported in this version",
                other.as_str()
            ))),
        }
    }

    /// Unregisters a host hook. Future turn snapshots no longer include it; already-issued
    /// `hook.request`s remain answerable.
    pub fn unregister_host_hook(&self, hook_id: HookId) -> Result<()> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        let entry = self
            .inner()
            .host_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&hook_id)
            .ok_or_else(|| AxiomError::not_found("hook not found"))?;
        match entry {
            HostHookEntry::PromptSource(source) => {
                let target: Arc<dyn axiom_core::PromptSource> = source;
                self.inner()
                    .prompt_sources
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|existing| !Arc::ptr_eq(existing, &target));
            }
            HostHookEntry::TurnHook(hook) => {
                let target: Arc<dyn TurnHook> = hook;
                self.inner()
                    .turn_hooks
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .retain(|existing| !Arc::ptr_eq(existing, &target));
            }
        }
        Ok(())
    }

    /// Answers a pending `hook.request`. Structural validation happens before the entry is
    /// consumed; an invalid response returns `invalid_argument` and leaves the request pending.
    pub fn hook_respond(&self, request_id: HookRequestId, response: HookResponse) -> Result<()> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        if response.result.is_some() == response.error.is_some() {
            return Err(AxiomError::invalid_argument(
                "hook response must contain exactly one of result or error",
            ));
        }
        let (kind, tx) = {
            let mut pending = self
                .inner()
                .pending_hooks
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let kind = pending
                .get(&request_id)
                .map(|entry| entry.kind)
                .ok_or_else(|| AxiomError::not_found("hook request not found"))?;
            if let Some(result) = &response.result
                && let Err(error) = validate_result_for_kind(kind, result)
            {
                return Err(error);
            }
            let entry = pending
                .remove(&request_id)
                .ok_or_else(|| AxiomError::not_found("hook request not found"))?;
            (kind, entry.tx)
        };
        let _ = kind;
        let outcome = match response.error {
            Some(error) => Err(error),
            None => Ok(response.result.unwrap_or(Value::Null)),
        };
        tx.send(outcome)
            .map_err(|_| AxiomError::not_found("hook request is no longer active"))
    }

    /// Atomically registers a host action: the host tool plus its approval metadata.
    pub fn register_action(&self, action: ActionConfig) -> Result<()> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        let name = action.tool.name.clone();
        if name.trim().is_empty() {
            return Err(AxiomError::invalid_argument(
                "action tool name must not be empty",
            ));
        }
        let title = action.display_title().to_owned();
        if title.len() > 1024 {
            return Err(AxiomError::invalid_argument(
                "action title exceeds maximum size",
            ));
        }
        let risk = action_risk(action.risk);
        self.register_host_tool(action.tool)?;
        let duplicate = {
            let mut actions = self
                .inner()
                .host_actions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if actions.contains_key(&name) {
                true
            } else {
                actions.insert(name.clone(), (title.clone(), risk));
                false
            }
        };
        if duplicate {
            let _ = self.unregister_tool(&name);
            return Err(AxiomError::invalid_argument(format!(
                "duplicate action {name:?}"
            )));
        }
        for hook in approval_hooks(self.inner()) {
            hook.register_action(&name, &title, risk)?;
        }
        Ok(())
    }

    /// Unregisters a host action and its host tool.
    pub fn unregister_action(&self, name: &str) -> Result<()> {
        if self.inner().is_shutdown() {
            return Err(AxiomError::invalid_state("runtime is shut down"));
        }
        if name.trim().is_empty() {
            return Err(AxiomError::invalid_argument(
                "action name must not be empty",
            ));
        }
        {
            let actions = self
                .inner()
                .host_actions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !actions.contains_key(name) {
                return Err(AxiomError::not_found(format!("action {name:?} not found")));
            }
        }
        match self.unregister_tool(name) {
            Ok(()) => {}
            Err(error) if error.code == ErrorCode::NotFound => {}
            Err(error) => return Err(error),
        }
        self.inner()
            .host_actions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(name);
        for hook in approval_hooks(self.inner()) {
            hook.unregister_action(name);
        }
        Ok(())
    }
}

/// Removes every pending hook request belonging to a turn (cancellation/failure/cleanup).
pub(crate) fn remove_turn_hook_requests(
    pending: &Mutex<HashMap<HookRequestId, PendingHookRequest>>,
    session_id: SessionId,
    turn_id: TurnId,
) {
    let mut guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    guard.retain(|_, entry| entry.session_id != session_id || entry.turn_id != turn_id);
}
