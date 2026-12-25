//! Single-session serial turn driver: provider streaming, retries, tools, hooks, commit.

//! Single-session serial turn driver: provider streaming, retries, tools, hooks, commit.

use std::collections::{HashMap, HashSet};
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axiom_core::event::{
    DiagnosticData, DiagnosticLevel, EventKind, MessageCompletedData, ProviderRequestData,
    ProviderRetryData, ToolCompletedData, ToolInvocationRequestedData, TurnCompletedReason,
};
use axiom_core::{
    AgentProfile, AxiomError, ChatRequest, ChunkStream, ContentPart, ErrorCode, InvocationId,
    IterationContext as CoreIterationContext, Message, PromptSource, ProviderError, RequestId,
    Role, StreamChunk, ToolCall, ToolContext, ToolOutput, ToolProvider, ToolSpec, TurnContext,
    TurnHook, TurnId, Usage,
};
use futures::FutureExt;
use futures::stream::{self, StreamExt};
use serde_json::{Map, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::bridge;
use crate::invocation::{cancel_turn_cleanup, complete_active, register_active};
use crate::iteration::Assembler;
use crate::runtime::{
    PendingInvocation, ProviderEntry, RuntimeInner, allocate_invocation_id, allocate_request_id,
};
use crate::session::{
    SessionState, TurnOutcome, TurnPhase, TurnRequest, emit_terminal_event, emit_turn_event,
    make_reasoning_delta, make_text_delta, make_turn_cancelled, make_turn_completed,
    make_turn_failed, make_turn_started, send_outcome,
};
use crate::tool::{RegisteredTool, ToolKind};
use crate::util::jitter_unit;

#[derive(Debug)]
enum TurnEnd {
    Completed {
        reason: TurnCompletedReason,
        final_message: Message,
        usage: Usage,
    },
    Failed(AxiomError),
    Cancelled,
}

pub(crate) fn spawn_turn(inner: Arc<RuntimeInner>, session: Arc<SessionState>, req: TurnRequest) {
    let turn_id = req.turn_id;
    if inner.is_shutdown() {
        send_outcome(&session, turn_id, TurnOutcome::Cancelled);
        crate::session::finish_active(&inner, &session, turn_id);
        return;
    }
    let runtime = inner.clone();
    let session_for_task = session.clone();
    inner.handle.spawn(async move {
        let fut = run_turn(runtime.clone(), session_for_task.clone(), req);
        let panicked = AssertUnwindSafe(fut).catch_unwind().await.is_err();
        if panicked {
            handle_panic(&runtime, &session_for_task, turn_id).await;
        }
        crate::session::finish_active(&runtime, &session_for_task, turn_id);
    });
}

async fn run_turn(inner: Arc<RuntimeInner>, session: Arc<SessionState>, req: TurnRequest) {
    let turn_id = req.turn_id;
    let session_span = crate::telemetry::session_span(
        session.id.get(),
        session.parent_session_id.map(|s| s.get()),
        session.parent_invocation_id.map(|i| i.get()),
        &session.profile.provider_id,
        &session.profile.model,
    );
    let turn_span = crate::telemetry::turn_span(&session_span, session.id.get(), turn_id.get());
    let end = run_turn_inner(&inner, &session, req, &turn_span)
        .instrument(turn_span.clone())
        .await;
    match end {
        TurnEnd::Completed {
            reason,
            final_message,
            usage,
        } => {
            let kind = make_turn_completed(reason, final_message.clone(), usage);
            let _ = crate::session::emit_turn_terminal(&inner, &session, turn_id, kind).await;
            inner.log(
                DiagnosticLevel::Info,
                "axiom.turn",
                "turn completed",
                [
                    ("session_id", Value::from(session.id.get())),
                    ("turn_id", Value::from(turn_id.get())),
                    ("status", Value::from("completed")),
                    ("input_tokens", Value::from(usage.input_tokens)),
                    ("output_tokens", Value::from(usage.output_tokens)),
                ],
            );
            send_outcome(
                &session,
                turn_id,
                TurnOutcome::Completed {
                    reason,
                    final_message,
                    usage,
                },
            );
        }
        TurnEnd::Failed(error) => {
            crate::invocation::fail_turn_cleanup(&inner, &session, turn_id).await;
            let _ = crate::session::emit_turn_terminal(
                &inner,
                &session,
                turn_id,
                make_turn_failed(error.clone()),
            )
            .await;
            inner.log(
                DiagnosticLevel::Warn,
                "axiom.turn",
                "turn failed",
                [
                    ("session_id", Value::from(session.id.get())),
                    ("turn_id", Value::from(turn_id.get())),
                    ("status", Value::from("failed")),
                    ("error_code", Value::from(ProviderError::CODE)),
                ],
            );
            send_outcome(&session, turn_id, TurnOutcome::Failed { error });
        }
        TurnEnd::Cancelled => {
            cancel_turn_cleanup(&inner, &session, turn_id).await;
            let _ = crate::session::emit_turn_terminal(
                &inner,
                &session,
                turn_id,
                make_turn_cancelled(turn_id),
            )
            .await;
            inner.log(
                DiagnosticLevel::Info,
                "axiom.turn",
                "turn cancelled",
                [
                    ("session_id", Value::from(session.id.get())),
                    ("turn_id", Value::from(turn_id.get())),
                    ("status", Value::from("cancelled")),
                ],
            );
            send_outcome(&session, turn_id, TurnOutcome::Cancelled);
        }
    }
}

async fn handle_panic(inner: &Arc<RuntimeInner>, session: &Arc<SessionState>, turn_id: TurnId) {
    crate::invocation::fail_turn_cleanup(inner, session, turn_id).await;
    let error = AxiomError::internal("turn task panicked");
    let _ = crate::session::emit_turn_terminal(
        inner,
        session,
        turn_id,
        make_turn_failed(error.clone()),
    )
    .await;
    inner.log(
        DiagnosticLevel::Error,
        "axiom.turn",
        "turn panicked",
        [
            ("session_id", Value::from(session.id.get())),
            ("turn_id", Value::from(turn_id.get())),
            ("status", Value::from("failed")),
            ("error_code", Value::from("internal")),
        ],
    );
    send_outcome(session, turn_id, TurnOutcome::Failed { error });
}

struct TurnState<'a> {
    inner: &'a Arc<RuntimeInner>,
    session: &'a Arc<SessionState>,
    turn_id: TurnId,
    cancel: &'a CancellationToken,
    turn_ctx: TurnContext,
    profile: AgentProfile,
    committed: Vec<Message>,
    system_msgs: Vec<Message>,
    user_frags: Vec<Message>,
    allowed_map: HashMap<String, Arc<RegisteredTool>>,
    tool_specs: Vec<ToolSpec>,
    hooks: Vec<Arc<dyn TurnHook>>,
    staged: Vec<Message>,
    total_usage: Usage,
}

fn map_emit_err(cancel: &CancellationToken, error: AxiomError) -> TurnEnd {
    if error.code == ErrorCode::Cancelled || cancel.is_cancelled() {
        TurnEnd::Cancelled
    } else {
        TurnEnd::Failed(error)
    }
}

// Same rationale as `emit_checked`: `TurnEnd` is the module's terminal carrier.
#[allow(clippy::result_large_err)]
async fn emit_checked(state: &TurnState<'_>, kind: EventKind) -> Result<(), TurnEnd> {
    match emit_turn_event(state.session, state.turn_id, kind, Some(state.cancel)).await {
        Ok(_) => Ok(()),
        Err(e) => Err(map_emit_err(state.cancel, e)),
    }
}

// Same rationale as `emit_checked`: `TurnEnd` is the module's terminal carrier.
#[allow(clippy::result_large_err)]
async fn emit_terminal_checked(state: &TurnState<'_>, kind: EventKind) -> Result<(), TurnEnd> {
    match emit_terminal_event(state.session, state.turn_id, kind).await {
        Ok(()) => Ok(()),
        Err(e) => Err(map_emit_err(state.cancel, e)),
    }
}

// Same rationale as `emit_checked`: `TurnEnd` is the module's terminal carrier.
#[allow(clippy::result_large_err)]
async fn with_cancel<F, T>(cancel: &CancellationToken, future: F) -> Result<T, TurnEnd>
where
    F: std::future::Future<Output = axiom_core::Result<T>>,
{
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(TurnEnd::Cancelled),
        result = future => match result {
            Ok(value) => Ok(value),
            Err(e) if e.code == ErrorCode::Cancelled => Err(TurnEnd::Cancelled),
            Err(e) => Err(TurnEnd::Failed(e)),
        },
    }
}

async fn run_turn_inner(
    inner: &Arc<RuntimeInner>,
    session: &Arc<SessionState>,
    req: TurnRequest,
    turn_span: &tracing::Span,
) -> TurnEnd {
    let turn_id = req.turn_id;
    let cancel = &req.cancel;
    if req.cancelled_before_start || cancel.is_cancelled() {
        return TurnEnd::Cancelled;
    }
    if let Err(e) =
        emit_turn_event(session, turn_id, make_turn_started(turn_id), Some(cancel)).await
    {
        return map_emit_err(cancel, e);
    }
    inner.log(
        DiagnosticLevel::Info,
        "axiom.turn",
        "turn started",
        [
            ("session_id", Value::from(session.id.get())),
            ("turn_id", Value::from(turn_id.get())),
            (
                "provider_id",
                Value::from(session.profile.provider_id.clone()),
            ),
            ("model", Value::from(session.profile.model.clone())),
        ],
    );

    // Snapshot extensions and tools at turn start.
    let prompt_sources: Vec<Arc<dyn PromptSource>> = inner
        .prompt_sources
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let tool_providers: Vec<Arc<dyn ToolProvider>> = inner
        .tool_providers
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let hooks: Vec<Arc<dyn TurnHook>> = inner
        .turn_hooks
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    let static_tools = inner.tools_snapshot();
    let (committed, session_context) = {
        let st = session.inner.lock().unwrap_or_else(|e| e.into_inner());
        (st.history.clone(), st.context.clone())
    };

    let turn_ctx = TurnContext {
        session_id: session.id,
        turn_id,
        cancel: cancel.clone(),
    };

    // Contribute temporary prompt fragments once per turn.
    let mut system_frags: Vec<Message> = Vec::new();
    let mut user_frags: Vec<Message> = Vec::new();
    for source in &prompt_sources {
        let fragments = match with_cancel(cancel, source.contribute(&turn_ctx)).await {
            Ok(f) => f,
            Err(end) => return end,
        };
        for msg in fragments {
            if !matches!(msg.role, Role::System | Role::User)
                || !msg.tool_calls.is_empty()
                || msg.tool_call_id.is_some()
                || msg.anthropic_blocks.is_some()
                || msg.has_image()
            {
                return TurnEnd::Failed(AxiomError::invalid_argument(
                    "prompt source must contribute system or user text fragments",
                ));
            }
            if let Err(e) = msg.validate_shape() {
                return TurnEnd::Failed(e);
            }
            if msg.role == Role::System {
                system_frags.push(msg);
            } else {
                user_frags.push(msg);
            }
        }
    }
    let mut system_msgs: Vec<Message> = Vec::new();
    if !session.profile.system_prompt.is_empty() {
        system_msgs.push(Message::system(session.profile.system_prompt.clone()));
    }
    if let Some(context) = session_context {
        system_msgs.push(Message::system(context));
    }
    system_msgs.extend(system_frags);

    // Merge static and dynamic tools, reject duplicates, then apply the profile filter.
    let mut merged: Vec<Arc<RegisteredTool>> = static_tools;
    let mut seen: HashSet<String> = merged.iter().map(|t| t.spec.name.clone()).collect();
    for provider in &tool_providers {
        let dynamic = match with_cancel(cancel, provider.tools(&turn_ctx)).await {
            Ok(t) => t,
            Err(end) => return end,
        };
        for tool in dynamic {
            let spec = tool.spec();
            let name = spec.name.clone();
            if seen.contains(&name) {
                return TurnEnd::Failed(AxiomError::invalid_argument(format!(
                    "duplicate tool name {name:?}"
                )));
            }
            let compiled = match RegisteredTool::compile(spec, ToolKind::Rust(tool)) {
                Ok(c) => c,
                Err(e) => return TurnEnd::Failed(e),
            };
            seen.insert(name);
            merged.push(compiled);
        }
    }
    let allowed: Vec<Arc<RegisteredTool>> = match &session.profile.tools {
        None => merged,
        Some(names) => {
            let set: HashSet<&str> = names.iter().map(String::as_str).collect();
            merged
                .into_iter()
                .filter(|t| set.contains(t.spec.name.as_str()))
                .collect()
        }
    };
    let allowed_map: HashMap<String, Arc<RegisteredTool>> = allowed
        .iter()
        .map(|t| (t.spec.name.clone(), t.clone()))
        .collect();
    let tool_specs: Vec<ToolSpec> = allowed.iter().map(|t| t.spec.clone()).collect();

    if inner.provider_entry(&session.profile.provider_id).is_none() {
        return TurnEnd::Failed(AxiomError::not_found("provider not found"));
    }

    let mut staged_parts: Vec<ContentPart> = Vec::new();
    if !req.input.text.is_empty() {
        staged_parts.push(ContentPart::text(req.input.text.clone()));
    }
    staged_parts.extend(req.input.images.iter().cloned().map(ContentPart::from));
    let staged_user = Message {
        role: Role::User,
        content: staged_parts,
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };

    let mut state = TurnState {
        inner,
        session,
        turn_id,
        cancel,
        turn_ctx,
        profile: session.profile.clone(),
        committed,
        system_msgs,
        user_frags,
        allowed_map,
        tool_specs,
        hooks,
        staged: vec![staged_user],
        total_usage: Usage::default(),
    };

    let max_iterations = state.profile.max_iterations;
    let mut iteration: u32 = 1;
    loop {
        let iter_span =
            crate::telemetry::iteration_span(turn_span, session.id.get(), turn_id.get(), iteration);
        let outcome = match run_iteration(&mut state, iteration, &iter_span)
            .instrument(iter_span.clone())
            .await
        {
            Ok(outcome) => outcome,
            Err(TurnEnd::Cancelled) => return TurnEnd::Cancelled,
            Err(TurnEnd::Failed(e)) => return TurnEnd::Failed(e),
            Err(completed @ TurnEnd::Completed { .. }) => return completed,
        };
        if outcome.tool_calls.is_empty() {
            let final_message = outcome.assistant;
            return finish_commit(
                &state,
                TurnCompletedReason::Complete,
                final_message,
                state.total_usage,
            )
            .await;
        }
        if iteration >= max_iterations {
            let final_message = outcome.assistant;
            return finish_commit(
                &state,
                TurnCompletedReason::MaxIterations,
                final_message,
                state.total_usage,
            )
            .await;
        }
        iteration += 1;
    }
}

struct IterationOutcome {
    assistant: Message,
    tool_calls: Vec<ToolCall>,
}

// Same rationale as `emit_checked`: `TurnEnd` is the module's terminal carrier.
#[allow(clippy::result_large_err)]
async fn run_iteration(
    state: &mut TurnState<'_>,
    iteration: u32,
    iter_span: &tracing::Span,
) -> Result<IterationOutcome, TurnEnd> {
    if state.cancel.is_cancelled() {
        return Err(TurnEnd::Cancelled);
    }
    emit_checked(
        state,
        EventKind::IterationStarted(axiom_core::event::IterationStartedData {
            turn_id: state.turn_id,
            iteration,
        }),
    )
    .await?;

    let budget_tokens = state
        .profile
        .context_budget
        .as_ref()
        .map(|budget| u64::from(budget.max_input_tokens));
    let messages = match budget_tokens {
        Some(max_input_tokens) => {
            let Some(trimmed) = crate::budget::build_trimmed_request(
                &state.system_msgs,
                &state.committed,
                &state.user_frags,
                &state.staged,
                &state.tool_specs,
                max_input_tokens,
            ) else {
                return Err(TurnEnd::Failed(AxiomError::invalid_argument(
                    "context_budget_exceeded",
                )));
            };
            if trimmed.dropped_messages > 0 {
                let dropped_messages = trimmed.dropped_messages as u64;
                state.inner.log(
                    DiagnosticLevel::Info,
                    "axiom.context_budget",
                    "history trimmed",
                    [
                        ("session_id", Value::from(state.session.id.get())),
                        ("turn_id", Value::from(state.turn_id.get())),
                        ("iteration", Value::from(iteration)),
                        ("input_tokens", Value::from(trimmed.input_tokens)),
                        ("dropped_messages", Value::from(dropped_messages)),
                        ("budget_tokens", Value::from(max_input_tokens)),
                    ],
                );
                if state.inner.config.diagnostics {
                    let mut fields = Map::new();
                    fields.insert("session_id".into(), Value::from(state.session.id.get()));
                    fields.insert("turn_id".into(), Value::from(state.turn_id.get()));
                    fields.insert("iteration".into(), Value::from(iteration));
                    fields.insert("input_tokens".into(), Value::from(trimmed.input_tokens));
                    fields.insert("dropped_messages".into(), Value::from(dropped_messages));
                    fields.insert("budget_tokens".into(), Value::from(max_input_tokens));
                    emit_checked(
                        state,
                        EventKind::Diagnostic(DiagnosticData {
                            level: DiagnosticLevel::Info,
                            target: "axiom.context_budget".into(),
                            message: "history trimmed".into(),
                            fields,
                        }),
                    )
                    .await?;
                }
            }
            trimmed.messages
        }
        None => {
            let mut messages = Vec::new();
            messages.extend(state.system_msgs.iter().cloned());
            messages.extend(state.committed.iter().cloned());
            messages.extend(state.user_frags.iter().cloned());
            messages.extend(state.staged.iter().cloned());
            messages
        }
    };
    let mut request = ChatRequest {
        model: state.profile.model.clone(),
        messages,
        tools: state.tool_specs.clone(),
        params: state.profile.params.clone(),
    };

    let core_iter_ctx = CoreIterationContext {
        // Keep the explicit match: returning the hook's terminal unchanged reads clearer here.
        #[allow(clippy::question_mark)]
        turn: state.turn_ctx.clone(),
        iteration,
    };
    for hook in &state.hooks {
        // Keep the explicit match: returning the hook's terminal unchanged reads clearer here.
        #[allow(clippy::question_mark)]
        if let Err(end) = with_cancel(
            state.cancel,
            hook.before_iteration(&core_iter_ctx, &mut request),
        )
        .await
        {
            return Err(end);
        }
    }
    if let Err(e) = request.params.validate() {
        return Err(TurnEnd::Failed(e));
    }
    if request.model.trim().is_empty() {
        return Err(TurnEnd::Failed(AxiomError::invalid_argument(
            "model must not be empty",
        )));
    }
    for tool in &request.tools {
        if let Err(e) = tool.validate() {
            return Err(TurnEnd::Failed(e));
        }
        match state.allowed_map.get(&tool.name) {
            Some(allowed) => {
                if allowed.spec != *tool {
                    return Err(TurnEnd::Failed(AxiomError::invalid_argument(
                        "turn hook may only filter tools, not modify or add them",
                    )));
                }
            }
            None => {
                return Err(TurnEnd::Failed(AxiomError::invalid_argument(format!(
                    "tool {:?} is not allowed for this profile",
                    tool.name
                ))));
            }
        }
    }
    if let Some(max_input_tokens) = budget_tokens
        && crate::budget::estimate_request(&request.messages, &request.tools) > max_input_tokens
    {
        return Err(TurnEnd::Failed(AxiomError::invalid_argument(
            "context_budget_exceeded",
        )));
    }

    let provider_entry = state
        .inner
        .provider_entry(&state.profile.provider_id)
        .ok_or_else(|| TurnEnd::Failed(AxiomError::not_found("provider not found")))?;

    let max_retries = state.inner.config.retry.max_retries;
    let mut retries_done: u32 = 0;
    let (assembler, iteration_usage) = loop {
        if state.cancel.is_cancelled() {
            return Err(TurnEnd::Cancelled);
        }
        let attempt = retries_done + 1;
        let provider_span = crate::telemetry::provider_span(
            iter_span,
            state.session.id.get(),
            state.turn_id.get(),
            iteration,
            &state.profile.provider_id,
            &state.profile.model,
            attempt,
        );
        let attempt_result = run_provider_attempt(
            state,
            &request,
            &provider_entry,
            iteration,
            attempt,
            &provider_span,
        )
        .instrument(provider_span.clone())
        .await;
        match attempt_result {
            Ok(completed) => break completed,
            Err(AttemptFailure::Cancelled) => return Err(TurnEnd::Cancelled),
            Err(AttemptFailure::Failed(error)) => return Err(TurnEnd::Failed(error)),
            Err(AttemptFailure::Retry { error, emitted_any }) => {
                if !emitted_any {
                    let next_retry_no = retries_done + 1;
                    if let Some(delay) =
                        state
                            .inner
                            .retry
                            .delay(&error, next_retry_no, jitter_unit())
                    {
                        retries_done = next_retry_no;
                        let delay_ms = delay.as_millis().min(u64::MAX as u128) as u64;
                        let retry_kind = EventKind::ProviderRetry(ProviderRetryData {
                            attempt: retries_done,
                            delay_ms,
                            error: error.clone(),
                        });
                        emit_checked(state, retry_kind).await?;
                        if state.inner.config.diagnostics {
                            let mut fields = Map::new();
                            fields.insert("attempt".into(), Value::from(retries_done));
                            fields.insert("delay_ms".into(), Value::from(delay_ms));
                            fields.insert("error_code".into(), Value::from(ProviderError::CODE));
                            fields.insert(
                                "provider_id".into(),
                                Value::from(state.profile.provider_id.clone()),
                            );
                            let diag = EventKind::Diagnostic(DiagnosticData {
                                level: DiagnosticLevel::Warn,
                                target: "axiom.provider".into(),
                                message: "provider request retry".into(),
                                fields,
                            });
                            if let Err(e) = emit_turn_event(
                                state.session,
                                state.turn_id,
                                diag,
                                Some(state.cancel),
                            )
                            .await
                                && (e.code == ErrorCode::Cancelled || state.cancel.is_cancelled())
                            {
                                return Err(TurnEnd::Cancelled);
                            }
                        }
                        state.inner.log(
                            DiagnosticLevel::Warn,
                            "axiom.provider",
                            "provider retry",
                            [
                                ("session_id", Value::from(state.session.id.get())),
                                ("turn_id", Value::from(state.turn_id.get())),
                                ("iteration", Value::from(iteration)),
                                (
                                    "provider_id",
                                    Value::from(state.profile.provider_id.clone()),
                                ),
                                ("model", Value::from(state.profile.model.clone())),
                                ("attempt", Value::from(retries_done)),
                                ("delay_ms", Value::from(delay_ms)),
                                ("error_code", Value::from(ProviderError::CODE)),
                            ],
                        );
                        let slept = tokio::select! {
                            biased;
                            _ = state.cancel.cancelled() => Err(TurnEnd::Cancelled),
                            _ = tokio::time::sleep(delay) => Ok(()),
                        };
                        // Keep the explicit match on the select outcome for symmetry with the
                        // cancellation arm above.
                        #[allow(clippy::question_mark)]
                        if let Err(end) = slept {
                            return Err(end);
                        }
                        continue;
                    }
                }
                state.inner.log(
                    DiagnosticLevel::Warn,
                    "axiom.provider",
                    "provider request failed",
                    [
                        ("session_id", Value::from(state.session.id.get())),
                        ("turn_id", Value::from(state.turn_id.get())),
                        ("iteration", Value::from(iteration)),
                        (
                            "provider_id",
                            Value::from(state.profile.provider_id.clone()),
                        ),
                        ("model", Value::from(state.profile.model.clone())),
                        ("attempt", Value::from(attempt)),
                        ("error_code", Value::from(ProviderError::CODE)),
                    ],
                );
                let _ = max_retries;
                return Err(TurnEnd::Failed(AxiomError::from(error)));
            }
        }
    };

    state.total_usage.add(iteration_usage);
    let final_text = assembler.text.clone();
    let anthropic_blocks = assembler.anthropic_blocks.clone();
    let tool_calls = assembler.into_tool_calls().map_err(TurnEnd::Failed)?;
    let content = if final_text.is_empty() {
        Vec::new()
    } else {
        vec![ContentPart::text(final_text)]
    };
    let assistant = Message {
        role: Role::Assistant,
        content,
        tool_calls: tool_calls.clone(),
        tool_call_id: None,
        name: None,
        anthropic_blocks,
    };
    emit_checked(
        state,
        EventKind::MessageCompleted(MessageCompletedData {
            message: assistant.clone(),
        }),
    )
    .await?;
    state.staged.push(assistant.clone());

    if tool_calls.is_empty() {
        let after_messages = vec![assistant.clone()];
        run_after_hooks(state, &core_iter_ctx, &after_messages).await?;
        return Ok(IterationOutcome {
            assistant,
            tool_calls,
        });
    }

    let tool_messages =
        run_tool_phase(state, &assistant, &tool_calls, iteration, iter_span).await?;
    state.staged.extend(tool_messages.iter().cloned());
    let mut after_messages = Vec::with_capacity(1 + tool_messages.len());
    after_messages.push(assistant.clone());
    after_messages.extend(tool_messages);
    run_after_hooks(state, &core_iter_ctx, &after_messages).await?;
    Ok(IterationOutcome {
        assistant,
        tool_calls,
    })
}

// Same rationale as `emit_checked`: `TurnEnd` is the module's terminal carrier.
#[allow(clippy::result_large_err)]
async fn run_after_hooks(
    state: &TurnState<'_>,
    iter_ctx: &CoreIterationContext,
    messages: &[Message],
) -> Result<(), TurnEnd> {
    for hook in &state.hooks {
        // Keep the explicit match: returning the hook's terminal unchanged reads clearer here.
        #[allow(clippy::question_mark)]
        if let Err(end) = with_cancel(state.cancel, hook.after_iteration(iter_ctx, messages)).await
        {
            return Err(end);
        }
    }
    Ok(())
}

enum AttemptFailure {
    Retry {
        error: ProviderError,
        emitted_any: bool,
    },
    Failed(AxiomError),
    Cancelled,
}

/// Cleans up a failed provider attempt: drops its chunk stream (if one was started),
/// removes its bridge registration, then classifies the outcome. An `error` of `None`
/// means the attempt aborted without an error (cancellation) and always classifies as
/// [`AttemptFailure::Cancelled`].
fn fail_attempt(
    state: &TurnState<'_>,
    bridge_req_id: Option<RequestId>,
    chunk_stream: Option<ChunkStream>,
    error: Option<AxiomError>,
) -> AttemptFailure {
    drop(chunk_stream);
    if let Some(id) = bridge_req_id {
        bridge::remove_bridge_request(&state.inner.bridge, id);
    }
    match error {
        Some(e) if e.code == ErrorCode::Cancelled || state.cancel.is_cancelled() => {
            AttemptFailure::Cancelled
        }
        Some(e) => AttemptFailure::Failed(e),
        None => AttemptFailure::Cancelled,
    }
}

async fn run_provider_attempt(
    state: &TurnState<'_>,
    request: &ChatRequest,
    provider_entry: &ProviderEntry,
    iteration: u32,
    attempt: u32,
    _provider_span: &tracing::Span,
) -> Result<(Assembler, Usage), AttemptFailure> {
    state.inner.log(
        DiagnosticLevel::Debug,
        "axiom.provider",
        "provider request",
        [
            ("session_id", Value::from(state.session.id.get())),
            ("turn_id", Value::from(state.turn_id.get())),
            ("iteration", Value::from(iteration)),
            (
                "provider_id",
                Value::from(state.profile.provider_id.clone()),
            ),
            ("model", Value::from(state.profile.model.clone())),
            ("attempt", Value::from(attempt)),
        ],
    );

    let mut bridge_req_id: Option<RequestId> = None;
    let stream_result: Result<ChunkStream, ProviderError> = match provider_entry {
        ProviderEntry::Native { provider, .. } => {
            let provider = provider.clone();
            let req = request.clone();
            let token = state.cancel.clone();
            tokio::select! {
                biased;
                _ = state.cancel.cancelled() => return Err(AttemptFailure::Cancelled),
                result = provider.stream_chat(req, token) => result,
            }
        }
        ProviderEntry::Bridge { .. } => {
            let req_id = match allocate_request_id(state.inner) {
                Ok(id) => id,
                Err(e) => return Err(AttemptFailure::Failed(e)),
            };
            bridge_req_id = Some(req_id);
            let (data_rx, completion_rx) = match bridge::register_bridge_request(
                &state.inner.bridge,
                req_id,
                state.session.id,
                state.turn_id,
                state.inner.config.event_capacity,
            ) {
                Ok(pair) => pair,
                Err(e) => return Err(AttemptFailure::Failed(e)),
            };
            let event = EventKind::ProviderRequest(ProviderRequestData {
                request_id: req_id,
                provider_id: state.profile.provider_id.clone(),
                request: request.clone(),
            });
            if let Err(e) =
                emit_turn_event(state.session, state.turn_id, event, Some(state.cancel)).await
            {
                return Err(fail_attempt(state, bridge_req_id, None, Some(e)));
            }
            Ok(bridge::bridge_chunk_stream(
                data_rx,
                completion_rx,
                state.cancel.clone(),
            ))
        }
    };

    let mut assembler = Assembler::default();
    let mut emitted_any = false;
    let mut attempt_error: Option<ProviderError> = None;
    match stream_result {
        Err(error) => {
            attempt_error = Some(error);
        }
        Ok(mut chunk_stream) => loop {
            let next = tokio::select! {
                biased;
                _ = state.cancel.cancelled() => {
                    return Err(fail_attempt(state, bridge_req_id, Some(chunk_stream), None));
                }
                next = chunk_stream.next() => next,
            };
            match next {
                None => {
                    if assembler.finish_reason.is_none() {
                        attempt_error =
                            Some(ProviderError::new("provider stream ended without finish"));
                    }
                    break;
                }
                Some(Ok(chunk)) => match chunk {
                    StreamChunk::TextDelta { delta } => {
                        emitted_any = true;
                        assembler.text.push_str(&delta);
                        let kind = make_text_delta(delta);
                        match emit_turn_event(
                            state.session,
                            state.turn_id,
                            kind,
                            Some(state.cancel),
                        )
                        .await
                        {
                            Ok(_) => {}
                            Err(e) => {
                                return Err(fail_attempt(
                                    state,
                                    bridge_req_id,
                                    Some(chunk_stream),
                                    Some(e),
                                ));
                            }
                        }
                    }
                    StreamChunk::ReasoningDelta { delta } => {
                        emitted_any = true;
                        let kind = make_reasoning_delta(delta);
                        match emit_turn_event(
                            state.session,
                            state.turn_id,
                            kind,
                            Some(state.cancel),
                        )
                        .await
                        {
                            Ok(_) => {}
                            Err(e) => {
                                return Err(fail_attempt(
                                    state,
                                    bridge_req_id,
                                    Some(chunk_stream),
                                    Some(e),
                                ));
                            }
                        }
                    }
                    StreamChunk::ToolCallDelta {
                        index,
                        id,
                        name,
                        arguments_delta,
                    } => assembler.apply_tool_delta(index, id, name, arguments_delta),
                    StreamChunk::Usage { usage } => assembler.usage = Some(usage),
                    StreamChunk::Finish { reason } => {
                        assembler.finish_reason = Some(reason);
                        break;
                    }
                    StreamChunk::AnthropicBlocks(blocks) => {
                        assembler.anthropic_blocks = Some(blocks);
                    }
                },
                Some(Err(error)) => {
                    if state.cancel.is_cancelled() {
                        return Err(fail_attempt(state, bridge_req_id, Some(chunk_stream), None));
                    }
                    attempt_error = Some(error);
                    break;
                }
            }
        },
    }
    if let Some(id) = bridge_req_id {
        bridge::remove_bridge_request(&state.inner.bridge, id);
    }

    if let Some(error) = attempt_error {
        return Err(AttemptFailure::Retry { error, emitted_any });
    }
    let usage = assembler.usage.unwrap_or_default();
    Ok((assembler, usage))
}

struct PreparedCall {
    pos: usize,
    invocation_id: InvocationId,
    call: ToolCall,
    registered: Arc<RegisteredTool>,
    ctx: ToolContext,
}

pub(crate) struct ToolCompletion {
    pos: usize,
    invocation_id: InvocationId,
    tool_call_id: String,
    output: ToolOutput,
}

// Same rationale as `emit_checked`: `TurnEnd` is the module's terminal carrier.
#[allow(clippy::result_large_err)]
async fn run_tool_phase(
    state: &TurnState<'_>,
    assistant: &Message,
    tool_calls: &[ToolCall],
    iteration: u32,
    iter_span: &tracing::Span,
) -> Result<Vec<Message>, TurnEnd> {
    let n = tool_calls.len();
    let mut results: Vec<Option<ToolOutput>> = vec![None; n];
    let mut work: Vec<PreparedCall> = Vec::new();

    for (pos, call) in tool_calls.iter().enumerate() {
        if state.cancel.is_cancelled() {
            return Err(TurnEnd::Cancelled);
        }
        let invocation_id = allocate_invocation_id(state.inner).map_err(TurnEnd::Failed)?;
        // Child of the turn token: cancelling the turn still cancels the invocation, while
        // cancelling the invocation leaves the turn running.
        let invocation_cancel = state.cancel.child_token();
        let registered = state.allowed_map.get(&call.name);
        register_active(
            state.inner,
            invocation_id,
            state.session.id,
            state.turn_id,
            call.id.clone(),
            invocation_cancel.clone(),
            matches!(registered.map(|r| &r.kind), Some(ToolKind::Host)),
        );
        let tool_ctx = ToolContext {
            session_id: state.session.id,
            turn_id: state.turn_id,
            invocation_id,
            tool_call_id: call.id.clone(),
            cancel: invocation_cancel.clone(),
            progress: crate::progress::InvocationProgress::handle(
                state.inner.progress_tx.clone(),
                state.session.clone(),
                state.turn_id,
                invocation_id,
                call.id.clone(),
            ),
        };
        let mut call_mut = call.clone();
        let Some(registered) = registered else {
            complete_active(state.inner, invocation_id);
            let output = ToolOutput::failure(
                ErrorCode::InvalidArgument,
                format!("tool {:?} is not available", call.name),
            );
            results[pos] = Some(output.clone());
            emit_terminal_checked(
                state,
                EventKind::ToolCompleted(ToolCompletedData {
                    invocation_id,
                    tool_call_id: call.id.clone(),
                    output,
                }),
            )
            .await?;
            continue;
        };
        // Keep the explicit match: returning the hook's terminal unchanged reads clearer here.
        #[allow(clippy::question_mark)]
        let mut short_circuit: Option<ToolOutput> = None;
        for hook in &state.hooks {
            let hook_result =
                with_cancel(state.cancel, hook.on_tool_call(&tool_ctx, &mut call_mut)).await;
            let hook_result = match hook_result {
                Ok(r) => r,
                Err(end) => return Err(end),
            };
            if let Some(output) = hook_result {
                if let Err(_e) = output.validate() {
                    return Err(TurnEnd::Failed(AxiomError::internal(
                        "turn hook returned an invalid ToolOutput",
                    )));
                }
                short_circuit = Some(output);
                break;
            }
        }
        if call_mut.id != call.id || call_mut.name != call.name {
            return Err(TurnEnd::Failed(AxiomError::invalid_argument(
                "turn hook must not change tool call id or name",
            )));
        }
        if let Some(output) = short_circuit {
            complete_active(state.inner, invocation_id);
            results[pos] = Some(output.clone());
            emit_terminal_checked(
                state,
                EventKind::ToolCompleted(ToolCompletedData {
                    invocation_id,
                    tool_call_id: call.id.clone(),
                    output,
                }),
            )
            .await?;
            continue;
        }
        if let Err(output) = registered.validate_args(&call_mut.arguments) {
            complete_active(state.inner, invocation_id);
            results[pos] = Some(output.clone());
            emit_terminal_checked(
                state,
                EventKind::ToolCompleted(ToolCompletedData {
                    invocation_id,
                    tool_call_id: call.id.clone(),
                    output,
                }),
            )
            .await?;
            continue;
        }
        work.push(PreparedCall {
            pos,
            invocation_id,
            call: call_mut,
            registered: registered.clone(),
            ctx: tool_ctx,
        });
    }

    if !work.is_empty() {
        if state.cancel.is_cancelled() {
            return Err(TurnEnd::Cancelled);
        }
        let concurrency = state.profile.tool_concurrency.max(1) as usize;
        let iter_span = iter_span.clone();
        let futures = work.into_iter().map(move |prepared| {
            let iter_span = iter_span.clone();
            async move { execute_prepared(state, &iter_span, iteration, prepared).await }
        });
        let mut completions = stream::iter(futures).buffer_unordered(concurrency);
        loop {
            if state.cancel.is_cancelled() {
                drop(completions);
                return Err(TurnEnd::Cancelled);
            }
            let next = tokio::select! {
                biased;
                next = completions.next() => next,
                _ = state.cancel.cancelled() => {
                    drop(completions);
                    return Err(TurnEnd::Cancelled);
                }
            };
            let Some(result) = next else {
                break;
            };
            match result {
                Ok(completion) => {
                    // Remove the active entry before the flush barrier: a `tool_progress` holds
                    // the active lock across enqueueing, so once the entry is gone no `Emit` can
                    // be enqueued after the `Flush` command, and a call after this returns
                    // `not_found`. This runs in the driver (not `execute_prepared`) so a turn
                    // cancellation that aborts `execute_prepared` leaves the entry for
                    // `cancel_turn_cleanup`, which emits the cancellation-form `tool.completed`.
                    complete_active(state.inner, completion.invocation_id);
                    // Ordering barrier: every progress event queued for this invocation is
                    // published before its `tool.completed`.
                    crate::progress::flush(&state.inner.progress_tx).await;
                    results[completion.pos] = Some(completion.output.clone());
                    emit_terminal_checked(
                        state,
                        EventKind::ToolCompleted(ToolCompletedData {
                            invocation_id: completion.invocation_id,
                            tool_call_id: completion.tool_call_id,
                            output: completion.output,
                        }),
                    )
                    .await?;
                }
                Err(e) => {
                    if state.cancel.is_cancelled() || e.code == ErrorCode::Cancelled {
                        drop(completions);
                        return Err(TurnEnd::Cancelled);
                    }
                    drop(completions);
                    return Err(TurnEnd::Failed(e));
                }
            }
        }
    }

    let mut tool_messages = Vec::with_capacity(n);
    for (pos, call) in tool_calls.iter().enumerate() {
        let output = results[pos]
            .take()
            .ok_or_else(|| TurnEnd::Failed(AxiomError::internal("tool result was not produced")))?;
        let serialized = serde_json::to_string(&output)
            .map_err(|_| TurnEnd::Failed(AxiomError::internal("failed to serialize ToolOutput")))?;
        tool_messages.push(Message {
            role: Role::Tool,
            content: vec![ContentPart::text(serialized)],
            tool_calls: Vec::new(),
            tool_call_id: Some(call.id.clone()),
            name: None,
            anthropic_blocks: None,
        });
    }
    let _ = assistant;
    Ok(tool_messages)
}

async fn execute_prepared(
    state: &TurnState<'_>,
    iter_span: &tracing::Span,
    iteration: u32,
    prepared: PreparedCall,
) -> Result<ToolCompletion, AxiomError> {
    let tool_span = crate::telemetry::tool_span(
        iter_span,
        state.session.id.get(),
        state.turn_id.get(),
        iteration,
        prepared.invocation_id.get(),
        &prepared.call.name,
    );
    let invocation_id = prepared.invocation_id;
    let tool_call_id = prepared.call.id.clone();
    let pos = prepared.pos;
    async move {
        state.inner.log(
            DiagnosticLevel::Info,
            "axiom.tool",
            "tool invocation",
            [
                ("session_id", Value::from(state.session.id.get())),
                ("turn_id", Value::from(state.turn_id.get())),
                ("iteration", Value::from(iteration)),
                ("invocation_id", Value::from(invocation_id.get())),
                ("tool_name", Value::from(prepared.call.name.clone())),
            ],
        );
        let output = match &prepared.registered.kind {
            ToolKind::Rust(tool) => {
                let tool = tool.clone();
                let mut call =
                    Box::pin(tool.call(prepared.call.arguments.clone(), prepared.ctx.clone()));
                // Prefer a ready result over cancellation (same rule as commit vs cancel).
                tokio::select! {
                    biased;
                    result = &mut call => match result {
                        Ok(output) if output.validate().is_ok() => output,
                        Ok(_) => ToolOutput::failure(
                            ErrorCode::Internal,
                            "tool returned an invalid ToolOutput",
                        ),
                        Err(error) => ToolOutput::failure(error.code, error.message),
                    },
                    _ = prepared.ctx.cancel.cancelled() => {
                        ToolOutput::failure(ErrorCode::Cancelled, "cancelled")
                    }
                }
            }
            ToolKind::Host => {
                let (tx, mut rx) = oneshot::channel();
                {
                    let mut pending = state
                        .inner
                        .pending_invocations
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    // `cancel_invocation` may already have removed a stale entry (it removed
                    // nothing on its first lookup only if the active entry existed before this
                    // insert). Re-inserting after a cancel would resurrect the invocation and
                    // make a later `rx` Err surface as `not_found` instead of a cancelled
                    // `ToolOutput`. A fresh insert is always ours: the ID was just allocated,
                    // so an existing entry can only be the cancelled-removal marker case below.
                    pending.insert(
                        invocation_id,
                        PendingInvocation {
                            session_id: state.session.id,
                            turn_id: state.turn_id,
                            tool_call_id: tool_call_id.clone(),
                            tx,
                        },
                    );
                }
                // The per-invocation token may already be cancelled: `cancel_invocation`
                // cancels it after removing the pending entry, and this future may not have
                // been polled since. Short-circuit to the cancelled output so the invocation
                // still produces exactly one cancellation-form `tool.completed` instead of
                // failing the turn with `not_found`.
                if prepared.ctx.cancel.is_cancelled() {
                    state
                        .inner
                        .pending_invocations
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&invocation_id);
                    ToolOutput::failure(ErrorCode::Cancelled, "cancelled")
                } else {
                    let event = EventKind::ToolInvocationRequested(ToolInvocationRequestedData {
                        invocation_id,
                        tool_call_id: tool_call_id.clone(),
                        tool_name: prepared.call.name.clone(),
                        arguments: prepared.call.arguments.clone(),
                    });
                    if let Err(e) =
                        emit_turn_event(state.session, state.turn_id, event, Some(state.cancel))
                            .await
                    {
                        state
                            .inner
                            .pending_invocations
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&invocation_id);
                        return Err(
                            if e.code == ErrorCode::Cancelled || state.cancel.is_cancelled() {
                                AxiomError::cancelled("cancelled")
                            } else {
                                e
                            },
                        );
                    }
                    // Prefer an already-submitted result over cancellation.
                    tokio::select! {
                        biased;
                        res = &mut rx => match res {
                            Ok(output) => output,
                            Err(_) => {
                                // Removing the pending entry closes the sender: a per-invocation
                                // cancel drops it from `cancel_invocation`, while turn cleanup drops
                                // it only when the turn itself is being torn down.
                                if state.cancel.is_cancelled() {
                                    return Err(AxiomError::cancelled("cancelled"));
                                }
                                if prepared.ctx.cancel.is_cancelled() {
                                    ToolOutput::failure(ErrorCode::Cancelled, "cancelled")
                                } else {
                                    return Err(AxiomError::not_found(
                                        "tool invocation is no longer active",
                                    ));
                                }
                            }
                        },
                        _ = prepared.ctx.cancel.cancelled() => {
                            state
                                .inner
                                .pending_invocations
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&invocation_id);
                            ToolOutput::failure(ErrorCode::Cancelled, "cancelled")
                        }
                    }
                }
            }
        };
        state.inner.log(
            DiagnosticLevel::Info,
            "axiom.tool",
            "tool completed",
            [
                ("session_id", Value::from(state.session.id.get())),
                ("turn_id", Value::from(state.turn_id.get())),
                ("iteration", Value::from(iteration)),
                ("invocation_id", Value::from(invocation_id.get())),
                ("tool_name", Value::from(prepared.call.name.clone())),
                (
                    "status",
                    Value::from(if output.is_error { "error" } else { "success" }),
                ),
            ],
        );
        Ok(ToolCompletion {
            pos,
            invocation_id,
            tool_call_id,
            output,
        })
    }
    .instrument(tool_span)
    .await
}

async fn finish_commit(
    state: &TurnState<'_>,
    reason: TurnCompletedReason,
    final_message: Message,
    usage: Usage,
) -> TurnEnd {
    let staged = state.staged.clone();
    let append_msgs = {
        let mut st = state
            .session
            .inner
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if st.deleted {
            return TurnEnd::Failed(AxiomError::invalid_state("session was deleted"));
        }
        if state.cancel.is_cancelled() {
            return TurnEnd::Cancelled;
        }
        let mut phase_set = false;
        if let Some(active) = st.active.as_mut()
            && active.turn_id == state.turn_id
        {
            active.phase = TurnPhase::Committing;
            phase_set = true;
        }
        if !phase_set {
            return TurnEnd::Failed(AxiomError::invalid_state("turn is no longer active"));
        }
        if !st.initial_written && !st.initial_messages.is_empty() {
            let mut all = st.initial_messages.clone();
            all.extend(staged.iter().cloned());
            all
        } else {
            staged.clone()
        }
    };
    match state
        .inner
        .store
        .append(state.session.id, &append_msgs)
        .await
    {
        Ok(()) => {
            {
                let mut st = state
                    .session
                    .inner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.history.extend(staged);
                st.initial_written = true;
            }
            TurnEnd::Completed {
                reason,
                final_message,
                usage,
            }
        }
        Err(error) => {
            state.inner.log(
                DiagnosticLevel::Warn,
                "axiom.session",
                "session store append failed",
                [
                    ("session_id", Value::from(state.session.id.get())),
                    ("turn_id", Value::from(state.turn_id.get())),
                    ("error_code", Value::from(ProviderError::CODE)),
                ],
            );
            TurnEnd::Failed(error)
        }
    }
}
