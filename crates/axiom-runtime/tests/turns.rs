mod support;

use std::sync::Arc;
use std::time::Duration;

use axiom_core::event::{EventKind, TurnCompletedReason};
use axiom_core::{
    ContentPart, ErrorCode, ImageDetail, ImagePart, ImageSource, ProviderError, Role, TurnInput,
};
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

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pure_text_reasoning_not_in_history_and_usage() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(vec![
        Ok(axiom_core::StreamChunk::ReasoningDelta {
            delta: "private-thought".into(),
        }),
        Ok(axiom_core::StreamChunk::TextDelta {
            delta: "answer".into(),
        }),
        Ok(axiom_core::StreamChunk::Usage {
            usage: axiom_core::Usage {
                input_tokens: 2,
                output_tokens: 3,
            },
        }),
        Ok(axiom_core::StreamChunk::Finish {
            reason: axiom_core::FinishReason::Stop,
        }),
    ]);
    session
        .submit(TurnInput {
            text: "hello".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let types: Vec<&str> = events.iter().map(|e| e.kind.type_name()).collect();
    assert_eq!(
        types,
        vec![
            "session.created",
            "turn.started",
            "iteration.started",
            "reasoning.delta",
            "text.delta",
            "message.completed",
            "turn.completed"
        ]
    );
    let terminal = events.last().unwrap();
    match &terminal.kind {
        EventKind::TurnCompleted(data) => {
            assert_eq!(data.reason, TurnCompletedReason::Complete);
            assert_eq!(data.usage.input_tokens, 2);
            assert_eq!(data.usage.output_tokens, 3);
            assert_eq!(data.final_message.text(), "answer");
        }
        other => panic!("unexpected terminal {other:?}"),
    }
    let messages = session.export_messages();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, axiom_core::Role::User);
    assert_eq!(messages[1].text(), "answer");
    let serialized = serde_json::to_string(&messages).unwrap();
    assert!(!serialized.contains("private-thought"));
    assert!(
        events
            .iter()
            .any(|e| e.kind.type_name() == "reasoning.delta")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_iterations_aggregate_usage_and_max_iterations_stops() {
    // Two iterations with a host tool.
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
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items(
        "call_1",
        "echo",
        &serde_json::json!({"text":"A"}),
        3,
        2,
    ));
    provider.push(text_items("done", 5, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut events = Vec::new();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(data) = &event.kind {
            runtime
                .complete_tool(data.invocation_id, axiom_core::ToolOutput::success("R"))
                .unwrap();
        }
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    match &events.last().unwrap().kind {
        EventKind::TurnCompleted(data) => {
            assert_eq!(data.usage.input_tokens, 8);
            assert_eq!(data.usage.output_tokens, 3);
            assert_eq!(data.final_message.text(), "done");
        }
        other => panic!("unexpected terminal {other:?}"),
    }
    let messages = session.export_messages();
    let roles: Vec<_> = messages.iter().map(|m| m.role.as_str()).collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    let tool_out: axiom_core::ToolOutput = serde_json::from_str(&messages[2].text()).unwrap();
    assert_eq!(tool_out, axiom_core::ToolOutput::success("R"));
    // Second provider request included the paired tool result.
    let req2 = provider.requests()[1].clone();
    assert_eq!(req2.messages.len(), 3);
    assert_eq!(req2.messages[2].role, axiom_core::Role::Tool);
    assert_eq!(req2.messages[2].tool_call_id.as_deref(), Some("call_1"));

    // max_iterations = 1 stops after executing tools.
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2.clone()).unwrap();
    runtime2.register_host_tool(echo_spec()).unwrap();
    let mut prof2 = profile("p2", "m");
    prof2.tools = Some(vec!["echo".into()]);
    prof2.max_iterations = 1;
    let sid2 = runtime2.create_session(session_config(prof2)).unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(tool_items(
        "call_1",
        "echo",
        &serde_json::json!({"text":"A"}),
        1,
        1,
    ));
    session2
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut events2 = Vec::new();
    loop {
        let event = pump2.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(data) = &event.kind {
            runtime2
                .complete_tool(data.invocation_id, axiom_core::ToolOutput::success("ok"))
                .unwrap();
        }
        let done = is_terminal(&event);
        events2.push(event);
        if done {
            break;
        }
    }
    match &events2.last().unwrap().kind {
        EventKind::TurnCompleted(data) => {
            assert_eq!(data.reason, TurnCompletedReason::MaxIterations);
            assert_eq!(data.final_message.tool_calls.len(), 1);
        }
        other => panic!("unexpected terminal {other:?}"),
    }
    assert_eq!(provider2.request_count(), 1);
    let roles2: Vec<_> = session2
        .export_messages()
        .iter()
        .map(|m| m.role.as_str())
        .collect();
    assert_eq!(roles2, vec!["user", "assistant", "tool"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retries_before_first_chunk_and_exhaustion() {
    let mut cfg = turn_config();
    cfg.retry.max_retries = 3;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(error_items(ProviderError::http(429, "slow")));
    provider.push(error_items(ProviderError::http(503, "busy")));
    provider.push(error_items(ProviderError::network("offline")));
    provider.push(text_items("ok", 4, 1));
    session
        .submit(TurnInput {
            text: "retry".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(provider.request_count(), 4);
    let retries: Vec<(u32, u64)> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ProviderRetry(d) => Some((d.attempt, d.delay_ms)),
            _ => None,
        })
        .collect();
    assert_eq!(retries.len(), 3);
    assert_eq!(
        retries.iter().map(|(a, _)| *a).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    match &events.last().unwrap().kind {
        EventKind::TurnCompleted(d) => {
            assert_eq!(d.final_message.text(), "ok");
            assert_eq!(d.usage.input_tokens, 4);
            assert_eq!(d.usage.output_tokens, 1);
        }
        other => panic!("unexpected terminal {other:?}"),
    }

    // Persistent failures: 1 initial + 3 retries = 4 attempts, then turn.failed.
    let provider2 = ScriptedProvider::new("p");
    let mut cfg2 = turn_config();
    cfg2.retry.max_retries = 3;
    cfg2.retry.base_delay_ms = 0;
    cfg2.retry.max_delay_ms = 0;
    let runtime2 = runtime_with(cfg2);
    runtime2.register_provider(provider2.clone()).unwrap();
    let sid2 = runtime2
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    for _ in 0..4 {
        provider2.push(error_items(ProviderError::http(500, "boom")));
    }
    session2
        .submit(TurnInput {
            text: "fail".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert_eq!(provider2.request_count(), 4);
    assert_eq!(
        events2
            .iter()
            .filter(|e| matches!(e.kind, EventKind::ProviderRetry(_)))
            .count(),
        3
    );
    match &events2.last().unwrap().kind {
        EventKind::TurnFailed(d) => assert_eq!(d.error.code, ErrorCode::ProviderError),
        other => panic!("unexpected terminal {other:?}"),
    }
    assert!(session2.export_messages().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn usage_then_network_error_retries() {
    let mut cfg = turn_config();
    cfg.retry.max_retries = 3;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    // Attempt 1: Usage chunk (no host-visible event) then a retryable error.
    provider.push(vec![
        Ok(axiom_core::StreamChunk::Usage {
            usage: axiom_core::Usage {
                input_tokens: 100,
                output_tokens: 50,
            },
        }),
        Err(ProviderError::network("dropped")),
    ]);
    // Attempt 2: completes with distinct usage.
    provider.push(text_items("ok", 4, 1));
    session
        .submit(TurnInput {
            text: "retry".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(provider.request_count(), 2);
    let retries: Vec<&EventKind> = events
        .iter()
        .map(|e| &e.kind)
        .filter(|k| matches!(k, EventKind::ProviderRetry(_)))
        .collect();
    assert_eq!(retries.len(), 1);
    match &events.last().unwrap().kind {
        EventKind::TurnCompleted(d) => {
            assert_eq!(d.final_message.text(), "ok");
            // Failed attempt's usage (100/50) was discarded with its assembler.
            assert_eq!(d.usage.input_tokens, 4);
            assert_eq!(d.usage.output_tokens, 1);
        }
        other => panic!("unexpected terminal {other:?}"),
    }
    // No host-visible text leaked from the failed attempt: every text
    // delta belongs to the successful second attempt.
    for e in &events {
        if let EventKind::TextDelta(d) = &e.kind {
            assert_eq!(d.delta, "ok");
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_call_delta_then_error_retries() {
    let mut cfg = turn_config();
    cfg.retry.max_retries = 3;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    // Attempt 1: buffered tool-call deltas (no host-visible event) then a
    // retryable error.
    provider.push(vec![
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("call_1".into()),
            name: Some("echo".into()),
            arguments_delta: "{\"text\":\"A\"}".into(),
        }),
        Ok(axiom_core::StreamChunk::Usage {
            usage: axiom_core::Usage {
                input_tokens: 100,
                output_tokens: 50,
            },
        }),
        Err(ProviderError::network("dropped")),
    ]);
    // Attempt 2: completes with plain text.
    provider.push(text_items("ok", 4, 1));
    session
        .submit(TurnInput {
            text: "retry".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(provider.request_count(), 2);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::ProviderRetry(_)))
            .count(),
        1
    );
    match &events.last().unwrap().kind {
        EventKind::TurnCompleted(d) => {
            assert_eq!(d.final_message.text(), "ok");
            assert!(d.final_message.tool_calls.is_empty());
            assert_eq!(d.usage.input_tokens, 4);
            assert_eq!(d.usage.output_tokens, 1);
        }
        other => panic!("unexpected terminal {other:?}"),
    }
    // The buffered (never emitted) tool call from attempt 1 left no trace.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    let messages = session.export_messages();
    let texts: Vec<_> = messages.iter().map(|m| m.text().to_owned()).collect();
    assert_eq!(texts, vec!["retry", "ok"]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_retry_after_first_chunk_and_bad_protocol_fails() {
    let mut cfg = turn_config();
    cfg.retry.max_retries = 3;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg.clone());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(vec![
        Ok(axiom_core::StreamChunk::TextDelta {
            delta: "partial".into(),
        }),
        Err(ProviderError::network("dropped")),
    ]);
    // A second scripted response is queued: if the runtime wrongly retried
    // after the emitted text delta, it would be consumed and request_count
    // would grow past 1.
    provider.push(text_items("should-not-run", 9, 9));
    session
        .submit(TurnInput {
            text: "x".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(provider.request_count(), 1);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ProviderRetry(_)))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TextDelta(d) if d.delta == "partial"))
    );
    match &events.last().unwrap().kind {
        EventKind::TurnFailed(d) => assert_eq!(d.error.code, ErrorCode::ProviderError),
        other => panic!("unexpected terminal {other:?}"),
    }
    assert!(session.export_messages().is_empty());

    // Stream ends without Finish.
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(cfg.clone());
    runtime2.register_provider(provider2.clone()).unwrap();
    let sid2 = runtime2
        .create_session(session_config(profile("p2", "m")))
        .unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(vec![Ok(axiom_core::StreamChunk::TextDelta {
        delta: "cut".into(),
    })]);
    session2
        .submit(TurnInput {
            text: "x".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert_eq!(provider2.request_count(), 1);
    assert!(
        !events2
            .iter()
            .any(|e| matches!(e.kind, EventKind::MessageCompleted(_)))
    );
    assert!(
        matches!(&events2.last().unwrap().kind, EventKind::TurnFailed(d) if d.error.code == ErrorCode::ProviderError)
    );

    // Invalid tool call JSON and duplicate call IDs fail without executing anything.
    runtime2.register_host_tool(echo_spec()).unwrap();
    let sid3 = runtime2
        .create_session(session_config(profile("p2", "m")))
        .unwrap();
    let session3 = runtime2.session(sid3).unwrap();
    let mut pump3 = Pump::new(session3.subscribe(0).unwrap());
    provider2.push(vec![
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("call_1".into()),
            name: Some("echo".into()),
            arguments_delta: "not-json".into(),
        }),
        Ok(axiom_core::StreamChunk::Usage {
            usage: axiom_core::Usage::default(),
        }),
        Ok(axiom_core::StreamChunk::Finish {
            reason: axiom_core::FinishReason::ToolCalls,
        }),
    ]);
    session3
        .submit(TurnInput {
            text: "bad".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events3 = collect_terminal(&mut pump3, Duration::from_secs(3)).await;
    assert!(
        matches!(&events3.last().unwrap().kind, EventKind::TurnFailed(d) if d.error.code == ErrorCode::ProviderError)
    );
    assert!(
        !events3
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    assert!(
        !events3
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolCompleted(_)))
    );
    assert!(session3.export_messages().is_empty());

    let sid4 = runtime2
        .create_session(session_config(profile("p2", "m")))
        .unwrap();
    let session4 = runtime2.session(sid4).unwrap();
    let mut pump4 = Pump::new(session4.subscribe(0).unwrap());
    provider2.push(vec![
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 0,
            id: Some("dup".into()),
            name: Some("echo".into()),
            arguments_delta: "{\"text\":\"a\"}".into(),
        }),
        Ok(axiom_core::StreamChunk::ToolCallDelta {
            index: 1,
            id: Some("dup".into()),
            name: Some("echo".into()),
            arguments_delta: "{\"text\":\"b\"}".into(),
        }),
        Ok(axiom_core::StreamChunk::Finish {
            reason: axiom_core::FinishReason::ToolCalls,
        }),
    ]);
    session4
        .submit(TurnInput {
            text: "dup".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events4 = collect_terminal(&mut pump4, Duration::from_secs(3)).await;
    assert!(
        matches!(&events4.last().unwrap().kind, EventKind::TurnFailed(d) if d.error.code == ErrorCode::ProviderError)
    );
    assert!(
        !events4
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolCompleted(_)))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_during_backoff_and_panic_recovery() {
    let mut cfg = turn_config();
    cfg.retry.max_retries = 3;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let mut err = ProviderError::http(429, "slow down");
    err.retry_after_ms = Some(10_000);
    provider.push(error_items(err));
    let turn = session
        .submit(TurnInput {
            text: "backoff".into(),
            images: Vec::new(),
        })
        .unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if matches!(event.kind, EventKind::ProviderRetry(_)) {
            break;
        }
    }
    let started = std::time::Instant::now();
    session.cancel(turn).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(2)).await;
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    assert_eq!(provider.request_count(), 1);

    // Panic in the provider task is turned into turn.failed/internal and does not leave busy.
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2.clone()).unwrap();
    let sid2 = runtime2
        .create_session(session_config(profile("p2", "m")))
        .unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push_panic();
    session2
        .submit(TurnInput {
            text: "panic".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    match &events2.last().unwrap().kind {
        EventKind::TurnFailed(d) => assert_eq!(d.error.code, ErrorCode::Internal),
        other => panic!("unexpected terminal {other:?}"),
    }
    assert!(session2.export_messages().is_empty());
    provider2.push(text_items("recovered", 1, 1));
    session2
        .submit(TurnInput {
            text: "again".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events3 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert!(matches!(
        events3.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(
        session2.export_messages().last().unwrap().text(),
        "recovered"
    );
}

const IMAGE_SENTINEL_B64: &str = "U0VOVElORUxfWFla";

fn sentinel_image(detail: Option<ImageDetail>) -> ImagePart {
    ImagePart::new(
        ImageSource::Base64 {
            media_type: "image/png".into(),
            data: IMAGE_SENTINEL_B64.into(),
        },
        detail,
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_turn_stages_exports_replays_and_redacts() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let image = ContentPart::from(sentinel_image(Some(ImageDetail::Auto)));
    provider.push(text_items("seen", 1, 1));
    session
        .submit(TurnInput {
            text: "look".into(),
            images: vec![sentinel_image(Some(ImageDetail::Auto))],
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;

    // Provider request carries text followed by the image part in order.
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages[0].role, Role::User);
    assert_eq!(
        requests[0].messages[0].content,
        vec![ContentPart::text("look"), image.clone()]
    );

    // Exported history is verbatim, including inline base64 and detail.
    let exported = session.export_messages();
    assert_eq!(exported.len(), 2);
    assert_eq!(
        exported[0].content,
        vec![ContentPart::text("look"), image.clone()]
    );
    assert_eq!(exported[1].text(), "seen");
    let encoded = serde_json::to_string(&exported[0]).unwrap();
    assert!(encoded.contains(IMAGE_SENTINEL_B64));
    assert!(encoded.contains("\"detail\":\"auto\""));

    // Built-in providers emit no event carrying image bytes; assistant message events
    // stay text-only.
    for event in &events {
        let value = serde_json::to_value(&**event).unwrap();
        assert_eq!(value["schema_version"], 2);
        assert!(
            !value.to_string().contains(IMAGE_SENTINEL_B64),
            "image bytes leaked into event {}",
            event.kind.type_name()
        );
        assert!(!value.to_string().contains("\"type\":\"image\""));
        match &event.kind {
            EventKind::MessageCompleted(d) => assert!(!d.message.has_image()),
            EventKind::TurnCompleted(d) => assert!(!d.final_message.has_image()),
            _ => {}
        }
    }

    // Debug formatting redacts the base64 payload.
    let debug = format!("{:?}", exported[0]);
    assert!(!debug.contains(IMAGE_SENTINEL_B64), "Debug leaked: {debug}");
    assert!(debug.contains("<base64"), "Debug must redact: {debug}");

    // Later request replays the committed image verbatim.
    provider.push(text_items("again", 1, 1));
    session
        .submit(TurnInput {
            text: "next".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[1].messages[0].content,
        vec![ContentPart::text("look"), image]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_only_turn_stages_no_empty_text_part_and_blank_input_rejected() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());

    // Blank text with no images is rejected before any task starts.
    let err = session
        .submit(TurnInput {
            text: "   ".into(),
            images: Vec::new(),
        })
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert_eq!(provider.request_count(), 0);

    let image = ContentPart::from(sentinel_image(None));
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: String::new(),
            images: vec![sentinel_image(None)],
        })
        .unwrap();
    let _ = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].messages[0].content, vec![image.clone()]);
    assert_eq!(session.export_messages()[0].content, vec![image]);
}
