mod support;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::EventKind;
use axiom_core::{AxiomError, ErrorCode, Tool, ToolContext, ToolOutput, ToolSpec, TurnInput};
use serde_json::{Value, json};
use support::*;

async fn collect_terminal(pump: &mut Pump, timeout: Duration) -> Vec<Arc<axiom_core::Event>> {
    let mut out = Vec::new();
    loop {
        let event = pump.next(timeout).await;
        let done = is_terminal(&event);
        out.push(event);
        if done {
            return out;
        }
    }
}

fn second_echo_spec() -> ToolSpec {
    ToolSpec {
        name: "echo2".into(),
        description: "Second echo".into(),
        parameters: json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
            "additionalProperties": false
        }),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interleaved_tool_fragments_reverse_completion_preserves_history_order() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    runtime.register_host_tool(second_echo_spec()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into(), "echo2".into()]);
    prof.tool_concurrency = 2;
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(vec![
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("call_a".into()),
            name: Some("echo".into()),
            arguments_delta: "{\"text\":".into(),
        }),
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 1,
            id: Some("call_b".into()),
            name: Some("echo2".into()),
            arguments_delta: "{\"text\":".into(),
        }),
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 0,
            id: None,
            name: None,
            arguments_delta: "\"A\"}".into(),
        }),
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 1,
            id: None,
            name: None,
            arguments_delta: "\"B\"}".into(),
        }),
        Ok(axiom_core::StreamChunk::Usage {
            usage: axiom_core::Usage {
                input_tokens: 2,
                output_tokens: 2,
            },
        }),
        Ok(axiom_core::StreamChunk::Finish {
            reason: axiom_core::FinishReason::ToolCalls,
        }),
    ]);
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "tools".into(),
        })
        .unwrap();

    let mut events = Vec::new();
    let mut requests_seen = Vec::new();
    let mut resolved: Vec<(String, axiom_core::InvocationId)> = Vec::new();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        match &event.kind {
            EventKind::ToolInvocationRequested(data) => {
                resolved.push((data.tool_name.clone(), data.invocation_id));
                if resolved.len() == 2 {
                    // Resolve the second tool first to force reverse completion order.
                    assert_eq!(resolved[0].0, "echo");
                    assert_eq!(resolved[1].0, "echo2");
                    assert!(resolved[0].1.get() < resolved[1].1.get());
                    runtime
                        .complete_tool(resolved[1].1, ToolOutput::success("B-result"))
                        .unwrap();
                    runtime
                        .complete_tool(resolved[0].1, ToolOutput::success("A-result"))
                        .unwrap();
                }
            }
            EventKind::MessageCompleted(data) => {
                requests_seen.push(
                    data.message
                        .tool_calls
                        .iter()
                        .map(|c| (c.id.clone(), c.arguments.clone()))
                        .collect::<Vec<_>>(),
                );
            }
            _ => {}
        }
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    assert_eq!(
        requests_seen[0],
        vec![
            ("call_a".to_string(), json!({"text":"A"})),
            ("call_b".to_string(), json!({"text":"B"}))
        ]
    );
    let completed: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) => Some(d.tool_call_id.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed, vec!["call_b".to_string(), "call_a".to_string()]);
    // Invocation IDs are allocated in call order even though completion is reversed.
    let inv_ids: Vec<u64> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) => Some(d.invocation_id.get()),
            _ => None,
        })
        .collect();
    assert_eq!(inv_ids, vec![resolved[1].1.get(), resolved[0].1.get()]);
    // History keeps original call order.
    let messages = session.export_messages();
    let roles: Vec<_> = messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(
        roles,
        vec!["user", "assistant", "tool", "tool", "assistant"]
    );
    assert_eq!(messages[2].tool_call_id.as_deref(), Some("call_a"));
    assert_eq!(messages[3].tool_call_id.as_deref(), Some("call_b"));
    // The second provider request sees paired tool results in call order.
    let req2 = provider.requests()[1].clone();
    let tool_msgs: Vec<_> = req2
        .messages
        .iter()
        .filter(|m| m.role == axiom_core::Role::Tool)
        .collect();
    assert_eq!(tool_msgs.len(), 2);
    assert_eq!(tool_msgs[0].tool_call_id.as_deref(), Some("call_a"));
    assert!(tool_msgs[0].text().contains("A-result"));
    assert_eq!(tool_msgs[1].tool_call_id.as_deref(), Some("call_b"));
    assert!(tool_msgs[1].text().contains("B-result"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_one_serializes_invocation_requests() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    runtime.register_host_tool(second_echo_spec()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into(), "echo2".into()]);
    prof.tool_concurrency = 1;
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(vec![
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("call_a".into()),
            name: Some("echo".into()),
            arguments_delta: "{\"text\":\"A\"}".into(),
        }),
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 1,
            id: Some("call_b".into()),
            name: Some("echo2".into()),
            arguments_delta: "{\"text\":\"B\"}".into(),
        }),
        Ok(axiom_core::StreamChunk::Finish {
            reason: axiom_core::FinishReason::ToolCalls,
        }),
    ]);
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "serial".into(),
        })
        .unwrap();
    let mut terminal = false;
    let mut invocation_requests = 0usize;
    while !terminal {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(data) = &event.kind {
            invocation_requests += 1;
            if invocation_requests == 1 {
                // With concurrency 1 no second invocation_requested may be emitted yet.
                let none =
                    tokio::time::timeout(Duration::from_millis(80), pump.stream.next_batch()).await;
                assert!(
                    none.is_err(),
                    "second invocation must wait for the first to complete"
                );
                runtime
                    .complete_tool(data.invocation_id, ToolOutput::success("A"))
                    .unwrap();
            } else {
                runtime
                    .complete_tool(data.invocation_id, ToolOutput::success("B"))
                    .unwrap();
            }
        }
        terminal = is_terminal(&event);
    }
    assert_eq!(invocation_requests, 2);
    assert!(session.export_messages().last().unwrap().text() == "done");
}

struct FailingTool;

#[async_trait]
impl Tool for FailingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "failing".into(),
            description: "Always fails".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn call(
        &self,
        _args: Value,
        _ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, AxiomError> {
        Err(AxiomError::new(ErrorCode::NotFound, "custom tool failure"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unknown_unauthorized_invalid_args_and_tool_errors_continue() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    runtime.register_host_tool(second_echo_spec()).unwrap();
    runtime.register_tool(Arc::new(FailingTool)).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into(), "failing".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let mut deltas = Vec::new();
    for (index, (id, name, args)) in [
        ("c0", "missing", json!({})),
        ("c1", "echo2", json!({"text":"x"})), // registered but not allowed by profile
        ("c2", "echo", json!({"text": 5})),   // schema violation
        ("c3", "failing", json!({})),
    ]
    .into_iter()
    .enumerate()
    {
        deltas.push(Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: index as u32,
            id: Some(id.into()),
            name: Some(name.into()),
            arguments_delta: serde_json::to_string(&args).unwrap(),
        }));
    }
    deltas.push(Ok(axiom_core::StreamChunk::Finish {
        reason: axiom_core::FinishReason::ToolCalls,
    }));
    provider.push(deltas);
    provider.push(text_items("corrected", 1, 1));
    session
        .submit(TurnInput {
            text: "bad tools".into(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    let completed: Vec<axiom_core::ToolOutput> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) => Some(d.output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 4);
    for output in &completed[..3] {
        assert!(output.is_error);
        assert_eq!(
            output.error.as_ref().unwrap().code,
            ErrorCode::InvalidArgument
        );
    }
    assert!(completed[3].is_error);
    assert_eq!(
        completed[3].error.as_ref().unwrap().code,
        ErrorCode::NotFound
    );
    assert_eq!(
        completed[3].error.as_ref().unwrap().message,
        "custom tool failure"
    );
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    let messages = session.export_messages();
    assert_eq!(messages.last().unwrap().text(), "corrected");
    let tool_msgs: Vec<_> = messages
        .iter()
        .filter(|m| m.role == axiom_core::Role::Tool)
        .collect();
    assert_eq!(tool_msgs.len(), 4);
    for msg in tool_msgs {
        let out: ToolOutput = serde_json::from_str(&msg.text()).unwrap();
        assert!(out.is_error);
    }
    // Second request carries the four failure ToolOutputs in call order.
    let req2 = provider.requests()[1].clone();
    let ids: Vec<Option<String>> = req2
        .messages
        .iter()
        .filter(|m| m.role == axiom_core::Role::Tool)
        .map(|m| m.tool_call_id.clone())
        .collect();
    assert_eq!(
        ids,
        vec![
            Some("c0".into()),
            Some("c1".into()),
            Some("c2".into()),
            Some("c3".into())
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_waiting_host_tool_and_late_completion_rejected() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text":"A"}), 1, 1));
    let turn = session
        .submit(TurnInput {
            text: "wait".into(),
        })
        .unwrap();
    let (mut events, trigger) = pump
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::ToolInvocationRequested(_))
        })
        .await;
    let invocation_id = match &trigger.kind {
        EventKind::ToolInvocationRequested(d) => d.invocation_id,
        _ => unreachable!(),
    };
    session.cancel(turn).unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    let completed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) => Some(d.output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 1);
    assert!(completed[0].is_error);
    assert_eq!(
        completed[0].error.as_ref().unwrap().code,
        ErrorCode::Cancelled
    );
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    let late = runtime
        .complete_tool(invocation_id, ToolOutput::success("late"))
        .unwrap_err();
    assert_eq!(late.code, ErrorCode::NotFound);
    assert!(session.export_messages().is_empty());
    assert_eq!(provider.request_count(), 1);
    // Session is immediately reusable after cancellation.
    provider.push(text_items("fresh", 1, 1));
    session
        .submit(TurnInput {
            text: "again".into(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events2.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_registration_validation_and_unregister() {
    let runtime = runtime_with(turn_config());
    runtime.register_host_tool(echo_spec()).unwrap();
    assert_eq!(
        runtime.register_host_tool(echo_spec()).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let bad_spec = ToolSpec {
        name: "bad".into(),
        description: "bad".into(),
        parameters: json!({"type": "object", "properties": {"x": {"type": "not-a-type"}}}),
    };
    assert_eq!(
        runtime.register_host_tool(bad_spec).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let not_object = ToolSpec {
        name: "bad2".into(),
        description: "bad".into(),
        parameters: json!({"type": "array"}),
    };
    assert_eq!(
        runtime.register_host_tool(not_object).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    runtime.unregister_tool("echo").unwrap();
    assert_eq!(
        runtime.unregister_tool("echo").unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(
        runtime.unregister_tool("  ").unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let empty_spec = ToolSpec {
        name: "".into(),
        description: "x".into(),
        parameters: json!({"type":"object"}),
    };
    assert_eq!(
        runtime.register_host_tool(empty_spec).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    // Unregistered tool calls become failure ToolOutputs.
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("c1", "echo", &json!({"text":"x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "call removed".into(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidArgument)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn remote_ref_schema_fails_registration() {
    // Remote $ref URLs are not fetched (jsonschema network features are disabled), so a schema
    // containing one must fail registration with invalid_argument.
    let runtime = runtime_with(turn_config());
    let remote_ref_spec = ToolSpec {
        name: "remote".into(),
        description: "remote ref".into(),
        parameters: json!({
            "type": "object",
            "properties": {"x": {"$ref": "https://example.com/schema.json"}}
        }),
    };
    assert_eq!(
        runtime
            .register_host_tool(remote_ref_spec)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
}
