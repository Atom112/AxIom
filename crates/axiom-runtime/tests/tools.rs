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
            images: Vec::new(),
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
            images: Vec::new(),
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
            images: Vec::new(),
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
            images: Vec::new(),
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
            images: Vec::new(),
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
            images: Vec::new(),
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

struct ProgressTool;

#[async_trait]
impl Tool for ProgressTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "progress".into(),
            description: "Emits two progress deltas".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn call(
        &self,
        _args: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, AxiomError> {
        ctx.progress.emit("a").unwrap();
        ctx.progress.emit("b").unwrap();
        Ok(ToolOutput::success("done"))
    }
}

struct PendingTool {
    started: Arc<tokio::sync::Notify>,
    invocation: Arc<std::sync::Mutex<Option<axiom_core::InvocationId>>>,
    delta: Option<&'static str>,
}

#[async_trait]
impl Tool for PendingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stuck".into(),
            description: "Never resolves on its own".into(),
            parameters: json!({"type": "object"}),
        }
    }

    async fn call(
        &self,
        _args: Value,
        ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, AxiomError> {
        *self.invocation.lock().unwrap() = Some(ctx.invocation_id);
        if let Some(delta) = self.delta {
            ctx.progress.emit(delta).unwrap();
        }
        self.started.notify_one();
        std::future::pending::<std::result::Result<ToolOutput, AxiomError>>().await
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rust_tool_progress_precedes_completed() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_tool(Arc::new(ProgressTool)).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["progress".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "progress", &json!({}), 1, 1));
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: "progress".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let progress: Vec<(String, String, u64)> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolProgress(d) => Some((d.tool_call_id.clone(), d.delta.clone(), e.seq)),
            _ => None,
        })
        .collect();
    assert_eq!(
        progress
            .iter()
            .map(|(id, delta, _)| (id.as_str(), delta.as_str()))
            .collect::<Vec<_>>(),
        vec![("call_1", "a"), ("call_1", "b")]
    );
    let completed_seq = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) if d.tool_call_id == "call_1" => Some(e.seq),
            _ => None,
        })
        .expect("tool.completed emitted");
    assert!(progress.iter().all(|(_, _, seq)| *seq < completed_seq));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_tool_progress_via_runtime() {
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
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "work".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut events = Vec::new();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(d) = &event.kind {
            runtime.tool_progress(d.invocation_id, "step 1").unwrap();
            runtime
                .complete_tool(d.invocation_id, ToolOutput::success("A"))
                .unwrap();
        }
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    let progress_seq = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolProgress(d) if d.delta == "step 1" => Some(e.seq),
            _ => None,
        })
        .expect("tool.progress emitted");
    let completed_seq = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCompleted(_) => Some(e.seq),
            _ => None,
        })
        .expect("tool.completed emitted");
    assert!(progress_seq < completed_seq);
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_invocation_host_tool_turn_continues() {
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
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "cancel me".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut events = Vec::new();
    let mut invocation_id = None;
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(d) = &event.kind {
            invocation_id = Some(d.invocation_id);
            session.cancel_invocation(d.invocation_id).unwrap();
        }
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    let inv = invocation_id.expect("invocation requested");
    let completed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) if d.invocation_id == inv => Some(d.output.clone()),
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
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(
        runtime
            .complete_tool(inv, ToolOutput::success("late"))
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(provider.request_count(), 2);
    let req2 = provider.requests()[1].clone();
    let tool_msg = req2
        .messages
        .iter()
        .find(|m| m.role == axiom_core::Role::Tool)
        .expect("tool message in second request");
    assert!(tool_msg.text().contains("cancelled"));
    assert_eq!(session.export_messages().last().unwrap().text(), "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_invocation_rust_tool() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let invocation = Arc::new(std::sync::Mutex::new(None));
    runtime
        .register_tool(Arc::new(PendingTool {
            started: started.clone(),
            invocation: invocation.clone(),
            delta: None,
        }))
        .unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["stuck".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "stuck", &json!({}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "run stuck".into(),
            images: Vec::new(),
        })
        .unwrap();
    started.notified().await;
    let inv = invocation.lock().unwrap().unwrap();
    session.cancel_invocation(inv).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let completed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) if d.invocation_id == inv => Some(d.output.clone()),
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
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(provider.request_count(), 2);
    assert_eq!(session.export_messages().last().unwrap().text(), "done");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_invocation_errors() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into()]);
    let sid = runtime
        .create_session(session_config(prof.clone()))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let other_sid = runtime.create_session(session_config(prof)).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text":"A"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "errors".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (_prefix, trigger) = pump
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::ToolInvocationRequested(_))
        })
        .await;
    let inv = match &trigger.kind {
        EventKind::ToolInvocationRequested(d) => d.invocation_id,
        _ => unreachable!(),
    };
    // Unknown invocation.
    assert_eq!(
        runtime
            .cancel_invocation(sid, axiom_core::InvocationId::new(9999).unwrap())
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        session
            .cancel_invocation(axiom_core::InvocationId::new(9999).unwrap())
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    // Invocation belonging to another session.
    assert_eq!(
        runtime.cancel_invocation(other_sid, inv).unwrap_err().code,
        ErrorCode::NotFound
    );
    // Result submitted but not yet processed: `complete_tool` removes the pending entry and
    // delivers the result; the driver may consume it and clear the active entry before the
    // cancel runs (then `not_found`), or the cancel fires the token first (then success and
    // the submitted result still wins). Both orderings end with exactly one non-error
    // `tool.completed`.
    runtime
        .complete_tool(inv, ToolOutput::success("A"))
        .unwrap();
    // Accept both legal orderings: the cancel fired the token first (Ok) or the driver
    // already consumed the submitted result and cleared the active entry (not_found).
    match runtime.cancel_invocation(sid, inv) {
        Ok(()) => {}
        Err(e) if e.code == ErrorCode::NotFound => {}
        Err(e) => panic!("unexpected cancel error: {e:?}"),
    }
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let completed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) if d.invocation_id == inv => Some(d.output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed.len(), 1);
    assert!(!completed[0].is_error, "first result must win the race");
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    // Completed invocation.
    assert_eq!(
        runtime.cancel_invocation(sid, inv).unwrap_err().code,
        ErrorCode::NotFound
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_queue_full_reported() {
    let mut cfg = turn_config();
    cfg.event_capacity = 2;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text":"A"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "full".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (_prefix, trigger) = pump
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::ToolInvocationRequested(_))
        })
        .await;
    let inv = match &trigger.kind {
        EventKind::ToolInvocationRequested(d) => d.invocation_id,
        _ => unreachable!(),
    };
    let mut full_error = None;
    for _ in 0..64 {
        match runtime.tool_progress(inv, "x") {
            Ok(()) => {}
            Err(e) => {
                full_error = Some(e);
                break;
            }
        }
    }
    let err = full_error.expect("progress queue should report full");
    assert_eq!(err.code, ErrorCode::InvalidState);
    assert_eq!(err.message, "tool_progress_queue_full");
    runtime
        .complete_tool(inv, ToolOutput::success("A"))
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolProgress(d) if d.delta == "x"
    )));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn progress_after_result_submission_is_rejected() {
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
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "submit".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut events = Vec::new();
    let mut invocation_id = None;
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(d) = &event.kind {
            invocation_id = Some(d.invocation_id);
            runtime
                .complete_tool(d.invocation_id, ToolOutput::success("A"))
                .unwrap();
            let late = runtime.tool_progress(d.invocation_id, "late").unwrap_err();
            assert_eq!(late.code, ErrorCode::NotFound);
        }
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    let inv = invocation_id.expect("invocation requested");
    let completed_seq = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) if d.invocation_id == inv => Some(e.seq),
            _ => None,
        })
        .expect("tool.completed emitted");
    for event in &events {
        if let EventKind::ToolProgress(d) = &event.kind {
            assert_eq!(d.invocation_id, inv);
            assert!(
                event.seq < completed_seq,
                "progress {} must precede tool.completed {completed_seq}",
                event.seq
            );
        }
    }
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_progress_precedes_turn_cancel_cleanup() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let invocation = Arc::new(std::sync::Mutex::new(None));
    runtime
        .register_tool(Arc::new(PendingTool {
            started: started.clone(),
            invocation: invocation.clone(),
            delta: Some("queued"),
        }))
        .unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["stuck".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "stuck", &json!({}), 1, 1));
    provider.push(text_items("never", 1, 1));
    let turn = session
        .submit(TurnInput {
            text: "cancel".into(),
            images: Vec::new(),
        })
        .unwrap();
    started.notified().await;
    let inv = invocation.lock().unwrap().unwrap();
    session.cancel(turn).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let mut progress_seqs = Vec::new();
    let mut completed_seq = None;
    for event in &events {
        match &event.kind {
            EventKind::ToolProgress(d) if d.invocation_id == inv => {
                assert_eq!(d.delta, "queued");
                progress_seqs.push(event.seq);
            }
            EventKind::ToolCompleted(d) if d.invocation_id == inv => {
                assert!(d.output.is_error);
                assert_eq!(d.output.error.as_ref().unwrap().code, ErrorCode::Cancelled);
                completed_seq = Some(event.seq);
            }
            _ => {}
        }
    }
    let terminal_seqs: Vec<u64> = events
        .iter()
        .filter(|e| is_terminal(e))
        .map(|e| e.seq)
        .collect();
    assert_eq!(terminal_seqs.len(), 1, "exactly one terminal event");
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    assert!(!events.iter().any(|e| matches!(
        e.kind,
        EventKind::TurnCompleted(_) | EventKind::TurnFailed(_)
    )));
    let completed_seq = completed_seq.expect("cancelled tool.completed emitted");
    assert!(!progress_seqs.is_empty(), "queued progress was published");
    for seq in &progress_seqs {
        assert!(
            *seq < completed_seq,
            "progress after cancelled tool.completed"
        );
        assert!(*seq < terminal_seqs[0], "progress after terminal event");
    }
}
