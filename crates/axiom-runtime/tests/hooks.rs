//! Host hook bridge tests (phase 1): prompt sources, on_tool_call, approvals, cancellation,
//! validation, backpressure, queue-full, and lifecycle cleanup.

mod support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::config::{
    ActionConfig, ActionRiskConfig, ApprovalPolicyConfig, HookConfig, HookKind,
};
use axiom_core::event::{EventKind, HookRequestData, ToolInvocationRequestedData};
use axiom_core::{
    AxiomError, ChatRequest, ErrorCode, HookRequestId, IterationContext, Message, PromptSource,
    Result, ToolCall, ToolContext, ToolOutput, TurnContext, TurnHook, TurnInput,
};
use axiom_runtime::Runtime;
use serde_json::{Value, json};
use support::*;

fn prompt_hook() -> HookConfig {
    HookConfig {
        kind: HookKind::PromptSource,
        approval_policy: None,
    }
}

fn tool_hook() -> HookConfig {
    HookConfig {
        kind: HookKind::OnToolCall,
        approval_policy: None,
    }
}

fn approval_hook(policy: ApprovalPolicyConfig) -> HookConfig {
    HookConfig {
        kind: HookKind::OnToolCall,
        approval_policy: Some(policy),
    }
}

fn fragments_response(fragments: Value) -> axiom_core::HookResponse {
    axiom_core::HookResponse::from_result(json!({ "fragments": fragments }))
}

fn system_fragment(text: &str) -> Value {
    json!({
        "role": "system",
        "content": [{"type": "text", "text": text}],
        "tool_calls": [],
    })
}

/// Pumps events until a terminal event, calling `on_hook` for `hook.request` (responding when it
/// returns `Some`) and `on_tool` for `tool.invocation_requested`.
async fn drive(
    runtime: &Runtime,
    pump: &mut Pump,
    timeout: Duration,
    mut on_hook: impl FnMut(&HookRequestData) -> Option<axiom_core::HookResponse>,
    mut on_tool: impl FnMut(&ToolInvocationRequestedData),
) -> Vec<Arc<axiom_core::Event>> {
    let mut events = Vec::new();
    loop {
        let event = pump.next(timeout).await;
        let terminal = is_terminal(&event);
        match &event.kind {
            EventKind::HookRequest(data) => {
                if let Some(response) = on_hook(data) {
                    runtime
                        .hook_respond(data.request_id, response)
                        .expect("hook_respond");
                }
            }
            EventKind::ToolInvocationRequested(data) => on_tool(data),
            _ => {}
        }
        events.push(event);
        if terminal {
            return events;
        }
    }
}

fn event_seq(events: &[Arc<axiom_core::Event>], pred: impl Fn(&axiom_core::Event) -> bool) -> u64 {
    events
        .iter()
        .find(|e| pred(e))
        .unwrap_or_else(|| panic!("expected event not found"))
        .seq
}

fn normalize_without_hook_requests(events: &[Arc<axiom_core::Event>]) -> Vec<Value> {
    let mut out = Vec::new();
    let mut seq = 1u64;
    for event in events {
        if matches!(event.kind, EventKind::HookRequest(_)) {
            continue;
        }
        let mut value = serde_json::to_value(&**event).unwrap();
        value["seq"] = json!(seq);
        value["ts_ms"] = json!(0);
        out.push(value);
        seq += 1;
    }
    out
}

struct NativePrompt;

#[async_trait]
impl PromptSource for NativePrompt {
    async fn contribute(&self, _ctx: &TurnContext) -> Result<Vec<Message>> {
        Ok(vec![Message::system("HOST-SYS")])
    }
}

struct NativeRewrite;

#[async_trait]
impl TurnHook for NativeRewrite {
    async fn before_iteration(
        &self,
        _ctx: &IterationContext,
        _req: &mut ChatRequest,
    ) -> Result<()> {
        Ok(())
    }

    async fn on_tool_call(
        &self,
        _ctx: &ToolContext,
        call: &mut ToolCall,
    ) -> Result<Option<ToolOutput>> {
        call.arguments = json!({"text": "rewritten"});
        Ok(None)
    }

    async fn after_iteration(&self, _ctx: &IterationContext, _messages: &[Message]) -> Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_hooks_match_native_prompt_source_and_argument_rewrite() {
    // Host-hook run.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let prompt_id = runtime.register_host_hook(prompt_hook()).unwrap();
    let tool_id = runtime.register_host_hook(tool_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "orig"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();

    let mut hook_kinds = Vec::new();
    let mut invocation_args = Vec::new();
    let host_events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |data| {
            hook_kinds.push((data.kind, data.hook_id));
            match data.kind {
                HookKind::PromptSource => {
                    assert_eq!(data.hook_id, prompt_id);
                    assert_eq!(data.payload, json!({}));
                    Some(fragments_response(json!([system_fragment("HOST-SYS")])))
                }
                HookKind::OnToolCall => {
                    assert_eq!(data.hook_id, tool_id);
                    assert_eq!(data.payload["invocation_id"], 1);
                    assert_eq!(data.payload["tool_call_id"], "call_1");
                    assert_eq!(
                        data.payload["call"],
                        json!({"id": "call_1", "name": "echo", "arguments": {"text": "orig"}})
                    );
                    assert!(data.payload.get("approval").is_none());
                    Some(axiom_core::HookResponse::from_result(
                        json!({"arguments": {"text": "rewritten"}}),
                    ))
                }
                other => panic!("unexpected hook kind {other:?}"),
            }
        },
        |data| {
            invocation_args.push(data.arguments.clone());
            runtime
                .complete_tool(data.invocation_id, ToolOutput::success("ran"))
                .unwrap();
        },
    )
    .await;

    assert_eq!(
        hook_kinds,
        vec![
            (HookKind::PromptSource, prompt_id),
            (HookKind::OnToolCall, tool_id)
        ]
    );
    assert_eq!(invocation_args, vec![json!({"text": "rewritten"})]);

    let prompt_hook_seq = event_seq(
        &host_events,
        |e| matches!(&e.kind, EventKind::HookRequest(d) if d.kind == HookKind::PromptSource),
    );
    let tool_hook_seq = event_seq(
        &host_events,
        |e| matches!(&e.kind, EventKind::HookRequest(d) if d.kind == HookKind::OnToolCall),
    );
    let turn_started = event_seq(&host_events, |e| {
        matches!(e.kind, EventKind::TurnStarted(_))
    });
    let iteration_started = event_seq(&host_events, |e| {
        matches!(e.kind, EventKind::IterationStarted(_))
    });
    let message_completed = event_seq(&host_events, |e| {
        matches!(e.kind, EventKind::MessageCompleted(_))
    });
    let tool_requested = event_seq(&host_events, |e| {
        matches!(e.kind, EventKind::ToolInvocationRequested(_))
    });
    let tool_completed = event_seq(&host_events, |e| {
        matches!(e.kind, EventKind::ToolCompleted(_))
    });
    assert!(turn_started < prompt_hook_seq && prompt_hook_seq < iteration_started);
    assert!(message_completed < tool_hook_seq && tool_hook_seq < tool_requested);
    assert!(tool_requested < tool_completed);

    // The system fragment reaches the provider request but is not persisted.
    let first_request = provider.requests()[0].clone();
    assert!(
        first_request
            .messages
            .iter()
            .any(|m| m.role == axiom_core::Role::System && m.text() == "HOST-SYS")
    );
    let host_history = session.export_messages();
    assert_eq!(
        host_history.iter().map(|m| m.role).collect::<Vec<_>>(),
        vec![
            axiom_core::Role::User,
            axiom_core::Role::Assistant,
            axiom_core::Role::Tool,
            axiom_core::Role::Assistant,
        ]
    );
    assert!(
        !serde_json::to_string(&host_history)
            .unwrap()
            .contains("HOST-SYS")
    );

    // Native-hook run with the same script.
    let native_provider = ScriptedProvider::new("p");
    let native = runtime_with(turn_config());
    native.register_provider(native_provider.clone()).unwrap();
    native.register_host_tool(echo_spec()).unwrap();
    native
        .register_prompt_source(Arc::new(NativePrompt))
        .unwrap();
    native.register_turn_hook(Arc::new(NativeRewrite)).unwrap();
    let native_sid = native
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let native_session = native.session(native_sid).unwrap();
    let mut native_pump = Pump::new(native_session.subscribe(0).unwrap());
    native_provider.push(tool_items("call_1", "echo", &json!({"text": "orig"}), 1, 1));
    native_provider.push(text_items("done", 1, 1));
    native_session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let native_events = drive(
        &native,
        &mut native_pump,
        Duration::from_secs(3),
        |_| None,
        |data| {
            native
                .complete_tool(data.invocation_id, ToolOutput::success("ran"))
                .unwrap();
        },
    )
    .await;

    assert_eq!(
        normalize_without_hook_requests(&host_events),
        normalize_without_hook_requests(&native_events)
    );
    assert_eq!(
        serde_json::to_value(&host_history).unwrap(),
        serde_json::to_value(native_session.export_messages()).unwrap()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_tool_call_short_circuit_skips_later_hooks_and_host_execution() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let first = runtime.register_host_hook(tool_hook()).unwrap();
    let second = runtime.register_host_hook(tool_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();

    let mut requests = Vec::new();
    let mut tool_invocations = 0usize;
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |data| {
            requests.push(data.hook_id);
            assert_eq!(data.hook_id, first);
            Some(axiom_core::HookResponse::from_result(json!({
                "output": {"is_error": false, "result": "short"}
            })))
        },
        |_| {
            tool_invocations += 1;
        },
    )
    .await;

    assert_eq!(requests, vec![first]);
    assert_ne!(first, second);
    assert_eq!(tool_invocations, 0);
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    let completed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) => Some(d.output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 1);
    assert_eq!(completed[0], ToolOutput::success("short"));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    // An output that parses as JSON object but not as a valid ToolOutput fails the turn internal.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    runtime.register_host_hook(tool_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| {
            Some(axiom_core::HookResponse::from_result(json!({
                "output": {"is_error": false}
            })))
        },
        |_| panic!("tool must not execute"),
    )
    .await;
    let error = match &events.last().unwrap().kind {
        EventKind::TurnFailed(d) => d.error.clone(),
        other => panic!("expected turn.failed, got {other:?}"),
    };
    assert_eq!(error.code, ErrorCode::Internal);
    assert!(session.export_messages().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_policy_allows_and_executes_host_tool() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_action(ActionConfig {
            tool: echo_spec(),
            title: "Echo tool".into(),
            risk: ActionRiskConfig::Write,
        })
        .unwrap();
    runtime
        .register_host_hook(approval_hook(ApprovalPolicyConfig::default()))
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();

    let mut approvals = Vec::new();
    let mut executed = 0usize;
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |data| {
            approvals.push(data.payload.clone());
            Some(axiom_core::HookResponse::from_result(json!({})))
        },
        |data| {
            executed += 1;
            runtime
                .complete_tool(data.invocation_id, ToolOutput::success("ran"))
                .unwrap();
        },
    )
    .await;

    assert_eq!(approvals.len(), 1);
    let payload = &approvals[0];
    assert_eq!(payload["tool_call_id"], "call_1");
    assert_eq!(
        payload["call"],
        json!({"id": "call_1", "name": "echo", "arguments": {"text": "x"}})
    );
    assert_eq!(
        payload["approval"],
        json!({"title": "Echo tool", "risk": "write"})
    );
    assert_eq!(executed, 1);
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCompleted(d) if !d.output.is_error
    )));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_deny_writes_permission_denied_to_history() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_action(ActionConfig {
            tool: echo_spec(),
            title: "Echo tool".into(),
            risk: ActionRiskConfig::Write,
        })
        .unwrap();
    runtime
        .register_host_hook(approval_hook(ApprovalPolicyConfig::default()))
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("recovered", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();

    let mut executed = 0usize;
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| {
            Some(axiom_core::HookResponse::from_result(json!({
                "output": {
                    "is_error": true,
                    "error": {"code": "permission_denied", "message": "denied by user"}
                }
            })))
        },
        |_| executed += 1,
    )
    .await;

    assert_eq!(executed, 0);
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    let outputs: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) => Some(d.output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(outputs.len(), 1);
    assert!(outputs[0].is_error);
    let error = outputs[0].error.clone().unwrap();
    assert_eq!(error.code, ErrorCode::PermissionDenied);
    assert_eq!(error.message, "denied by user");

    // The denial is paired into the next provider request and persisted in history.
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let tool_message = requests[1]
        .messages
        .iter()
        .find(|m| m.role == axiom_core::Role::Tool)
        .expect("tool message in second request");
    assert!(tool_message.text().contains("permission_denied"));
    let history = serde_json::to_string(&session.export_messages()).unwrap();
    assert!(history.contains("denied by user"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_auto_allows_read_and_passes_through_unregistered_tools() {
    // Read action is auto-allowed without a hook request.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_action(ActionConfig {
            tool: echo_spec(),
            title: "Echo tool".into(),
            risk: ActionRiskConfig::Read,
        })
        .unwrap();
    runtime
        .register_host_hook(approval_hook(ApprovalPolicyConfig::default()))
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut hook_requests = 0usize;
    let mut executed = 0usize;
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| {
            hook_requests += 1;
            panic!("read actions must not emit hook.request")
        },
        |data| {
            executed += 1;
            runtime
                .complete_tool(data.invocation_id, ToolOutput::success("ok"))
                .unwrap();
        },
    )
    .await;
    assert_eq!(hook_requests, 0);
    assert_eq!(executed, 1);
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    // A plain host tool not registered as an action passes through with no hook request.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_host_hook(approval_hook(ApprovalPolicyConfig::default()))
        .unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut requests = 0usize;
    let mut executed = 0usize;
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| {
            requests += 1;
            panic!("unregistered tools must not emit hook.request")
        },
        |data| {
            executed += 1;
            runtime
                .complete_tool(data.invocation_id, ToolOutput::success("ok"))
                .unwrap();
        },
    )
    .await;
    assert_eq!(requests, 0);
    assert_eq!(executed, 1);
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    // An action registered after the approval hook is also visible to it.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_host_hook(approval_hook(ApprovalPolicyConfig::default()))
        .unwrap();
    runtime
        .register_action(ActionConfig {
            tool: echo_spec(),
            title: "Echo tool".into(),
            risk: ActionRiskConfig::Write,
        })
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut requests = 0usize;
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| {
            requests += 1;
            Some(axiom_core::HookResponse::from_result(json!({})))
        },
        |data| {
            runtime
                .complete_tool(data.invocation_id, ToolOutput::success("ok"))
                .unwrap();
        },
    )
    .await;
    assert_eq!(requests, 1);
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

fn tool_profile(provider: &str, tool: &str) -> axiom_core::AgentProfile {
    let mut prof = profile(provider, "m");
    prof.tools = Some(vec![tool.into()]);
    prof
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unanswered_prompt_source_is_cancelled_and_late_response_is_not_found() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_hook(prompt_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("must-not-run", 1, 1));
    let turn_id = session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();

    let mut events = Vec::new();
    let pending = loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let data = match &event.kind {
            EventKind::HookRequest(data) => Some(data.clone()),
            _ => None,
        };
        events.push(event);
        if let Some(data) = data {
            break data;
        }
    };
    assert_eq!(pending.kind, HookKind::PromptSource);
    session.cancel(turn_id).unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let terminal = is_terminal(&event);
        events.push(event);
        if terminal {
            break;
        }
    }
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    assert_eq!(events.iter().filter(|e| is_terminal(e)).count(), 1);
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.kind, EventKind::ProviderRequest(_)))
    );
    assert_eq!(provider.request_count(), 0);
    let err = runtime
        .hook_respond(
            pending.request_id,
            fragments_response(json!([system_fragment("late")])),
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_respond_validates_before_consuming_and_reports_errors() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_hook(prompt_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();

    let mut events = Vec::new();
    let pending = loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let data = match &event.kind {
            EventKind::HookRequest(data) => Some(data.clone()),
            _ => None,
        };
        events.push(event);
        if let Some(data) = data {
            break data;
        }
    };

    // Wrong payload for the kind, both/neither result and error are invalid and stay pending.
    let wrong = runtime
        .hook_respond(
            pending.request_id,
            axiom_core::HookResponse::from_result(json!({"arguments": {}})),
        )
        .unwrap_err();
    assert_eq!(wrong.code, ErrorCode::InvalidArgument);
    let neither = runtime
        .hook_respond(
            pending.request_id,
            axiom_core::HookResponse {
                result: None,
                error: None,
            },
        )
        .unwrap_err();
    assert_eq!(neither.code, ErrorCode::InvalidArgument);
    let both = runtime
        .hook_respond(
            pending.request_id,
            axiom_core::HookResponse {
                result: Some(json!({"fragments": []})),
                error: Some(AxiomError::internal("both")),
            },
        )
        .unwrap_err();
    assert_eq!(both.code, ErrorCode::InvalidArgument);

    // Unknown id.
    let unknown = runtime
        .hook_respond(
            HookRequestId::new(999).unwrap(),
            fragments_response(json!([])),
        )
        .unwrap_err();
    assert_eq!(unknown.code, ErrorCode::NotFound);

    // Corrected response succeeds; duplicate reply is not_found.
    runtime
        .hook_respond(
            pending.request_id,
            fragments_response(json!([system_fragment("S")])),
        )
        .unwrap();
    let duplicate = runtime
        .hook_respond(pending.request_id, fragments_response(json!([])))
        .unwrap_err();
    assert_eq!(duplicate.code, ErrorCode::NotFound);
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let terminal = is_terminal(&event);
        events.push(event);
        if terminal {
            break;
        }
    }
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    // Error response terminates the turn with that error and no staged history.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    runtime.register_host_hook(tool_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| {
            Some(axiom_core::HookResponse::from_error(
                AxiomError::invalid_argument("blocked"),
            ))
        },
        |_| panic!("tool must not execute"),
    )
    .await;
    let error = match &events.last().unwrap().kind {
        EventKind::TurnFailed(d) => d.error.clone(),
        other => panic!("expected turn.failed, got {other:?}"),
    };
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    assert_eq!(error.message, "blocked");
    assert!(session.export_messages().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backpressure_pauses_before_hook_request_and_drains_in_order() {
    let mut config = zero_retry_config();
    config.event_capacity = 2;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(config);
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_hook(prompt_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut stream = session.subscribe(0).unwrap();
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();

    // No consumer advance yet: the bus holds session.created + turn.started and the turn pauses
    // before hook.request can be enqueued.
    tokio::time::sleep(Duration::from_millis(150)).await;
    let first = stream.poll(Duration::ZERO).unwrap().expect("queued events");
    let first_types: Vec<_> = first.iter().map(|e| e.kind.type_name()).collect();
    assert_eq!(first_types, vec!["session.created", "turn.started"]);

    let mut pump = Pump::new(stream);
    let hook_event = pump.next(Duration::from_secs(3)).await;
    let hook_data = match &hook_event.kind {
        EventKind::HookRequest(data) => data.clone(),
        other => panic!("expected hook.request, got {other:?}"),
    };
    assert_eq!(hook_data.kind, HookKind::PromptSource);
    assert_eq!(hook_event.seq, 3);
    runtime
        .hook_respond(
            hook_data.request_id,
            fragments_response(json!([system_fragment("S")])),
        )
        .unwrap();
    let rest = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| None,
        |_| {},
    )
    .await;
    assert!(matches!(
        rest.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    let iteration = rest
        .iter()
        .find(|e| matches!(e.kind, EventKind::IterationStarted(_)))
        .unwrap();
    assert!(hook_event.seq < iteration.seq);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pending_hook_table_full_fails_turn_with_hook_queue_full() {
    let mut config = zero_retry_config();
    config.event_capacity = 1;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(config);
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_hook(prompt_hook()).unwrap();

    // Session A: leave its prompt_source request unanswered.
    let sid_a = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session_a = runtime.session(sid_a).unwrap();
    let mut pump_a = Pump::new(session_a.subscribe(0).unwrap());
    provider.push(text_items("done-a", 1, 1));
    session_a
        .submit(TurnInput {
            text: "a".into(),
            images: Vec::new(),
        })
        .unwrap();
    let pending = loop {
        let event = pump_a.next(Duration::from_secs(3)).await;
        if let EventKind::HookRequest(data) = &event.kind {
            break data.clone();
        }
    };

    // Session B reaches a hook while the runtime-global pending table is full.
    let sid_b = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session_b = runtime.session(sid_b).unwrap();
    let mut pump_b = Pump::new(session_b.subscribe(0).unwrap());
    session_b
        .submit(TurnInput {
            text: "b".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events_b = drive(
        &runtime,
        &mut pump_b,
        Duration::from_secs(3),
        |_| panic!("session B must not emit hook.request"),
        |_| {},
    )
    .await;
    let error = match &events_b.last().unwrap().kind {
        EventKind::TurnFailed(d) => d.error.clone(),
        other => panic!("expected turn.failed, got {other:?}"),
    };
    assert_eq!(error.code, ErrorCode::InvalidState);
    assert_eq!(error.message, "hook_queue_full");

    // A's request stays answerable and its turn completes.
    runtime
        .hook_respond(
            pending.request_id,
            fragments_response(json!([system_fragment("A")])),
        )
        .unwrap();
    loop {
        let event = pump_a.next(Duration::from_secs(3)).await;
        let terminal = is_terminal(&event);
        if terminal {
            assert!(matches!(event.kind, EventKind::TurnCompleted(_)));
            break;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unregister_affects_only_future_turns_and_shutdown_clears_requests() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let hook_id = runtime.register_host_hook(prompt_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("one", 1, 1));
    provider.push(text_items("two", 1, 1));
    session
        .submit(TurnInput {
            text: "first".into(),
            images: Vec::new(),
        })
        .unwrap();

    let mut events = Vec::new();
    let pending = loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let data = match &event.kind {
            EventKind::HookRequest(data) => Some(data.clone()),
            _ => None,
        };
        events.push(event);
        if let Some(data) = data {
            break data;
        }
    };
    // Unregister while the request is pending: the request survives and remains answerable.
    runtime.unregister_host_hook(hook_id).unwrap();
    assert_eq!(
        runtime.unregister_host_hook(hook_id).unwrap_err().code,
        ErrorCode::NotFound
    );
    runtime
        .hook_respond(
            pending.request_id,
            fragments_response(json!([system_fragment("FIRST")])),
        )
        .unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let terminal = is_terminal(&event);
        events.push(event);
        if terminal {
            break;
        }
    }
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    // Second turn: the unregistered hook is not snapshotted (no hook.request).
    session
        .submit(TurnInput {
            text: "second".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = drive(
        &runtime,
        &mut pump,
        Duration::from_secs(3),
        |_| panic!("unregistered hook must not run"),
        |_| {},
    )
    .await;
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.kind, EventKind::HookRequest(_)))
    );
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(
        requests[0]
            .messages
            .iter()
            .any(|m| m.role == axiom_core::Role::System && m.text() == "FIRST")
    );
    assert!(
        requests[1]
            .messages
            .iter()
            .all(|m| !(m.role == axiom_core::Role::System && m.text() == "FIRST"))
    );

    // Shutdown cancels the turn and removes pending hook entries.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_hook(prompt_hook()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("late", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let pending = loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::HookRequest(data) = &event.kind {
            break data.clone();
        }
    };
    runtime.shutdown().unwrap();
    let err = runtime
        .hook_respond(pending.request_id, fragments_response(json!([])))
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidState);
}
