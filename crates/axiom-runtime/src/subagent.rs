//! Built-in `axiom_spawn_subagent` tool: child session, depth/concurrency limits, cascading cancel.

use std::collections::HashSet;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use axiom_core::event::{
    SubagentFinishedData, SubagentFinishedStatus, SubagentRunningStatus, SubagentStartedData,
    TurnCompletedReason,
};
use axiom_core::{
    AxiomError, ErrorCode, EventKind, InvocationId, Result, SessionId, SpawnArgs, Tool,
    ToolContext, ToolOutput, ToolSpec, TurnId, TurnInput,
};
use serde_json::Value;

use crate::runtime::{RuntimeInner, SubagentLink, create_child_session, discard_child_session};
use crate::session::{Session, TurnOutcome, emit_terminal_event, emit_turn_event};

/// Wrapper the runtime uses to spawn child sessions.
pub(crate) struct SubagentTool {
    runtime: Weak<RuntimeInner>,
}

impl SubagentTool {
    pub fn new(runtime: Weak<RuntimeInner>) -> Self {
        Self { runtime }
    }

    fn spec_inner() -> ToolSpec {
        let parameters =
            serde_json::to_value(schemars::schema_for!(SpawnArgs)).unwrap_or_else(|_| {
                serde_json::json!({
                    "type": "object",
                    "properties": { "task": { "type": "string" } },
                    "required": ["task"]
                })
            });
        ToolSpec {
            name: "axiom_spawn_subagent".to_owned(),
            description: "Spawn a subagent that performs the given task in an isolated child session and returns its final answer."
                .to_owned(),
            parameters,
        }
    }
}

fn tool_failure(
    code: ErrorCode,
    message: impl Into<String>,
) -> std::result::Result<ToolOutput, AxiomError> {
    Ok(ToolOutput::failure(code, message))
}

impl std::fmt::Debug for SubagentTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubagentTool").finish_non_exhaustive()
    }
}

#[async_trait]
impl Tool for SubagentTool {
    fn spec(&self) -> ToolSpec {
        Self::spec_inner()
    }

    async fn call(
        &self,
        args: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, AxiomError> {
        let Some(inner) = self.runtime.upgrade() else {
            return tool_failure(ErrorCode::InvalidState, "runtime is no longer available");
        };
        if inner.is_shutdown() {
            return tool_failure(ErrorCode::InvalidState, "runtime is shut down");
        }
        let spawn: SpawnArgs = match serde_json::from_value(args) {
            Ok(spawn) => spawn,
            Err(_) => {
                return tool_failure(ErrorCode::InvalidArgument, "invalid subagent arguments");
            }
        };
        if let Err(e) = spawn.validate() {
            return Ok(ToolOutput::failure(e.code, e.message));
        }
        let parent = match inner.session_state(ctx.session_id) {
            Ok(parent) => parent,
            Err(_) => return tool_failure(ErrorCode::NotFound, "parent session not found"),
        };

        // Depth is checked before acquiring a concurrency permit.
        if parent.depth.saturating_add(1) > inner.config.max_subagent_depth {
            return tool_failure(ErrorCode::InvalidState, "subagent_depth_limit");
        }

        let permit = match inner.subagent_semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return tool_failure(ErrorCode::InvalidState, "subagent_concurrency_limit");
            }
        };
        if ctx.cancel.is_cancelled() {
            return Ok(ToolOutput::cancelled());
        }

        // Build the child profile from the parent's effective profile, applying allowed overrides.
        let mut child_profile = parent.profile.clone();
        if let Some(overrides) = &spawn.profile_overrides {
            if let Some(system_prompt) = &overrides.system_prompt {
                child_profile.system_prompt = system_prompt.clone();
            }
            if let Some(model) = &overrides.model {
                child_profile.model = model.clone();
            }
            if let Some(tools) = &overrides.tools {
                // A parent with no tool filter allows all tools, including dynamic
                // ToolProvider tools, so any validated override list is a narrowing.
                if let Some(parent_tools) = &parent.profile.tools {
                    let allowed: HashSet<String> = parent_tools.iter().cloned().collect();
                    for tool in tools {
                        if !allowed.contains(tool) {
                            return tool_failure(
                                ErrorCode::InvalidArgument,
                                "profile_overrides.tools may not expand the parent tool set",
                            );
                        }
                    }
                }
                child_profile.tools = Some(tools.clone());
            }
        }
        if let Err(e) = child_profile.validate() {
            return Ok(ToolOutput::failure(e.code, e.message));
        }

        let child = match create_child_session(&inner, &parent, child_profile, ctx.invocation_id) {
            Ok(child) => child,
            Err(e) => return Ok(ToolOutput::failure(e.code, e.message)),
        };

        // Parent `subagent.started` is enqueued before the child task is submitted.
        let started = EventKind::SubagentStarted(SubagentStartedData {
            parent_session_id: parent.id,
            child_session_id: child.id,
            invocation_id: ctx.invocation_id,
            status: SubagentRunningStatus::Running,
        });
        if let Err(e) = emit_turn_event(&parent, ctx.turn_id, started, Some(&ctx.cancel)).await {
            discard_child_session(&inner, &child);
            if e.code == ErrorCode::Cancelled {
                return Ok(ToolOutput::cancelled());
            }
            return Ok(ToolOutput::failure(e.code, e.message));
        }

        // Register the link before submitting so cancellations/panics can pair finished events.
        inner
            .subagent_links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                ctx.invocation_id,
                SubagentLink {
                    parent_session_id: parent.id,
                    child_session_id: child.id,
                    child_turn_id: None,
                },
            );

        let child_session = Session {
            state: child.clone(),
        };
        let (child_turn_id, outcome_rx) = match child_session.submit_with_outcome(TurnInput {
            text: spawn.task.clone(),
        }) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = emit_terminal_event(
                    &parent,
                    ctx.turn_id,
                    EventKind::SubagentFinished(SubagentFinishedData {
                        parent_session_id: parent.id,
                        child_session_id: child.id,
                        invocation_id: ctx.invocation_id,
                        status: SubagentFinishedStatus::Failed,
                    }),
                )
                .await;
                inner
                    .subagent_links
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&ctx.invocation_id);
                discard_child_session(&inner, &child);
                return Ok(ToolOutput::failure(e.code, e.message));
            }
        };
        {
            let mut links = inner
                .subagent_links
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(link) = links.get_mut(&ctx.invocation_id) {
                link.child_turn_id = Some(child_turn_id);
            }
        }

        // Wait for the child's internal outcome without touching the child's event cursor.
        // On parent cancellation the future is dropped by the driver and cleanup emits the
        // paired `subagent.finished`/`tool.completed` events and cancels the child turn.
        let outcome = tokio::select! {
            biased;
            _ = ctx.cancel.cancelled() => {
                // Claim the child link only after the finished event is enqueued so a dropped
                // future never leaves an unmatched started event; the driver's cleanup emits
                // the paired events if this future is cancelled mid-emit.
                let link = inner
                    .subagent_links
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .get(&ctx.invocation_id)
                    .map(|l| (l.parent_session_id, l.child_session_id, l.child_turn_id));
                if let Some((parent_session, child_session, child_turn)) = link {
                    if let Some(child_turn) = child_turn {
                        if let Ok(child) = inner.session_state(child_session) {
                            let _ = Session { state: child }.cancel(child_turn);
                        }
                    }
                    let _ = emit_terminal_event(
                        &parent,
                        ctx.turn_id,
                        EventKind::SubagentFinished(SubagentFinishedData {
                            parent_session_id: parent_session,
                            child_session_id: child_session,
                            invocation_id: ctx.invocation_id,
                            status: SubagentFinishedStatus::Cancelled,
                        }),
                    )
                    .await;
                    inner
                        .subagent_links
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&ctx.invocation_id);
                    return Ok(ToolOutput::cancelled());
                }
                return Ok(ToolOutput::cancelled());
            }
            outcome = outcome_rx => outcome,
        };

        let (status, output) = match outcome {
            Ok(TurnOutcome::Completed {
                reason,
                final_message,
                ..
            }) => {
                if reason == TurnCompletedReason::MaxIterations {
                    (
                        SubagentFinishedStatus::Failed,
                        ToolOutput::failure(ErrorCode::InvalidState, "subagent_max_iterations"),
                    )
                } else {
                    let text = final_message.text();
                    (
                        SubagentFinishedStatus::Completed,
                        ToolOutput::success(Value::String(text)),
                    )
                }
            }
            Ok(TurnOutcome::Failed { error }) => (
                SubagentFinishedStatus::Failed,
                ToolOutput::failure(error.code, error.message),
            ),
            Ok(TurnOutcome::Cancelled) => (
                SubagentFinishedStatus::Cancelled,
                ToolOutput::failure(ErrorCode::Cancelled, "cancelled"),
            ),
            Err(_) => (
                SubagentFinishedStatus::Failed,
                ToolOutput::failure(ErrorCode::Internal, "subagent outcome unavailable"),
            ),
        };

        let _ = emit_terminal_event(
            &parent,
            ctx.turn_id,
            EventKind::SubagentFinished(SubagentFinishedData {
                parent_session_id: parent.id,
                child_session_id: child.id,
                invocation_id: ctx.invocation_id,
                status,
            }),
        )
        .await;
        inner
            .subagent_links
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&ctx.invocation_id);
        drop(permit);
        Ok(output)
    }
}

#[allow(dead_code)]
pub(crate) fn child_outcome_reason(outcome: &TurnOutcome) -> Option<TurnCompletedReason> {
    match outcome {
        TurnOutcome::Completed { reason, .. } => Some(*reason),
        _ => None,
    }
}

#[allow(dead_code)]
pub(crate) fn subagent_ids(
    invocation: InvocationId,
    child: SessionId,
    turn: TurnId,
) -> (InvocationId, SessionId, TurnId) {
    (invocation, child, turn)
}
