mod support;

use std::sync::Arc;
use std::time::Duration;

use axiom_core::FinishReason;
use axiom_core::event::EventKind;
use axiom_core::{
    BridgeConfig, ContentPart, ErrorCode, ImageDetail, ImagePart, ImageSource, ProviderError,
    RequestId, StreamChunk, TurnInput,
};
use support::*;

async fn next_matching(
    pump: &mut Pump,
    timeout: Duration,
    pred: impl Fn(&axiom_core::Event) -> bool,
) -> (Vec<Arc<axiom_core::Event>>, Arc<axiom_core::Event>) {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut all = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timeout; seen={all:?}");
        let event = pump.next(remaining).await;
        let matched = pred(&event);
        all.push(event.clone());
        if matched {
            return (all, event);
        }
    }
}

async fn collect_terminal(
    pump: &mut Pump,
    timeout: Duration,
    mut seen: Vec<Arc<axiom_core::Event>>,
) -> Vec<Arc<axiom_core::Event>> {
    loop {
        let event = pump.next(timeout).await;
        let done = is_terminal(&event);
        seen.push(event);
        if done {
            return seen;
        }
    }
}

async fn emit_recover(
    runtime: &axiom_runtime::Runtime,
    pump: &mut Pump,
    events: &mut Vec<Arc<axiom_core::Event>>,
    req_id: RequestId,
    chunk: StreamChunk,
) -> bool {
    let mut saw_full = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        match runtime.provider_emit(req_id, chunk.clone()) {
            Ok(()) => return saw_full,
            Err(e) if e.message == "provider_queue_full" => {
                assert_eq!(e.code, ErrorCode::InvalidState);
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "queue never recovered"
                );
                saw_full = true;
                // Host yields and drains available events, then resends the same chunk.
                while let Some(event) = pump.poll_now() {
                    assert!(!is_terminal(&event));
                    events.push(event);
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(e) => panic!("emit failed: {e}"),
        }
    }
}

fn script_runtime(
    cfg: axiom_core::RuntimeConfig,
) -> (axiom_runtime::Runtime, axiom_runtime::Session) {
    let runtime = runtime_with(cfg);
    runtime
        .register_provider_bridge(BridgeConfig {
            id: "script".into(),
        })
        .unwrap();
    let mut prof = profile("script", "fixture");
    prof.tools = Some(Vec::new());
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    (runtime, session)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_queue_returns_provider_queue_full_and_recovers_in_order() {
    let mut cfg = turn_config();
    cfg.event_capacity = 1;
    let (runtime, session) = script_runtime(cfg);
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (mut events, req_event) = next_matching(&mut pump, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRequest(_))
    })
    .await;
    let req_id = match &req_event.kind {
        EventKind::ProviderRequest(d) => d.request_id,
        _ => unreachable!(),
    };
    let mut saw_full = false;
    for i in 0..4 {
        let chunk = StreamChunk::TextDelta {
            delta: format!("c{i}"),
        };
        saw_full |= emit_recover(&runtime, &mut pump, &mut events, req_id, chunk).await;
    }
    assert!(saw_full, "queue full condition must be observable");
    saw_full = emit_recover(
        &runtime,
        &mut pump,
        &mut events,
        req_id,
        StreamChunk::Usage {
            usage: axiom_core::Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        },
    )
    .await
        || saw_full;
    let _ = saw_full;
    emit_recover(
        &runtime,
        &mut pump,
        &mut events,
        req_id,
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    )
    .await;

    runtime.provider_complete(req_id, None).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3), events).await;
    let deltas: Vec<String> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::TextDelta(d) => Some(d.delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(deltas, vec!["c0", "c1", "c2", "c3"]);
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    // Duplicate completion is rejected; emits after completion are not found.
    assert_eq!(
        runtime.provider_complete(req_id, None).unwrap_err().code,
        ErrorCode::NotFound
    );
    assert_eq!(
        runtime
            .provider_emit(
                req_id,
                StreamChunk::TextDelta {
                    delta: "late".into()
                }
            )
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_finish_fails_and_completion_is_independent_of_data_capacity() {
    let mut cfg = turn_config();
    cfg.event_capacity = 1;
    let (runtime, session) = script_runtime(cfg);
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (events, req_event) = next_matching(&mut pump, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRequest(_))
    })
    .await;
    let req_id = match &req_event.kind {
        EventKind::ProviderRequest(d) => d.request_id,
        _ => unreachable!(),
    };
    // Emit one chunk (may fill the bounded data queue), then complete without a finish chunk.
    runtime
        .provider_emit(
            req_id,
            StreamChunk::TextDelta {
                delta: "partial".into(),
            },
        )
        .unwrap();
    runtime.provider_complete(req_id, None).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3), events).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TextDelta(d) if d.delta == "partial"))
    );
    match &events.last().unwrap().kind {
        EventKind::TurnFailed(d) => assert_eq!(d.error.code, ErrorCode::ProviderError),
        other => panic!("unexpected {other:?}"),
    }
    assert!(session.export_messages().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_on_429_uses_new_request_id_and_half_stream_failure_does_not_retry() {
    let mut cfg = turn_config();
    cfg.retry.max_retries = 2;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let (runtime, session) = script_runtime(cfg);
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (mut events, req1_event) = next_matching(&mut pump, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRequest(_))
    })
    .await;
    let req1 = match &req1_event.kind {
        EventKind::ProviderRequest(d) => d.request_id,
        _ => unreachable!(),
    };
    runtime
        .provider_complete(req1, Some(ProviderError::http(429, "slow")))
        .unwrap();
    let (more, retry_event) = next_matching(&mut pump, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRetry(_))
    })
    .await;
    events.extend(more);
    match &retry_event.kind {
        EventKind::ProviderRetry(d) => {
            assert_eq!(d.attempt, 1);
            assert_eq!(d.error.status, Some(429));
        }
        _ => unreachable!(),
    }
    let (more, req2_event) = next_matching(&mut pump, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRequest(_))
    })
    .await;
    events.extend(more);
    let req2 = match &req2_event.kind {
        EventKind::ProviderRequest(d) => d.request_id,
        _ => unreachable!(),
    };
    assert_ne!(req1, req2, "each retry attempt gets a new request id");
    assert_eq!(
        runtime
            .provider_emit(req1, StreamChunk::TextDelta { delta: "x".into() })
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    runtime
        .provider_emit(req2, StreamChunk::TextDelta { delta: "ok".into() })
        .unwrap();
    runtime
        .provider_emit(
            req2,
            StreamChunk::Finish {
                reason: FinishReason::Stop,
            },
        )
        .unwrap();
    runtime.provider_complete(req2, None).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3), events).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    // Half-stream failure: chunk emitted, then error completion -> no retry.
    let mut cfg2 = turn_config();
    cfg2.retry.max_retries = 2;
    cfg2.retry.base_delay_ms = 0;
    cfg2.retry.max_delay_ms = 0;
    let (runtime2, session2) = script_runtime(cfg2);
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    session2
        .submit(TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (events2, req_event2) = next_matching(&mut pump2, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRequest(_))
    })
    .await;
    let req_id = match &req_event2.kind {
        EventKind::ProviderRequest(d) => d.request_id,
        _ => unreachable!(),
    };
    runtime2
        .provider_emit(
            req_id,
            StreamChunk::TextDelta {
                delta: "partial".into(),
            },
        )
        .unwrap();
    runtime2
        .provider_complete(req_id, Some(ProviderError::network("dropped")))
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3), events2).await;
    assert!(
        !events2
            .iter()
            .any(|e| matches!(e.kind, EventKind::ProviderRetry(_)))
    );
    assert_eq!(
        events2
            .iter()
            .filter(|e| matches!(e.kind, EventKind::ProviderRequest(_)))
            .count(),
        1
    );
    assert!(
        events2
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TextDelta(d) if d.delta == "partial"))
    );
    match &events2.last().unwrap().kind {
        EventKind::TurnFailed(d) => assert_eq!(d.error.code, ErrorCode::ProviderError),
        other => panic!("unexpected {other:?}"),
    }
    assert!(session2.export_messages().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_revokes_bridge_ids_and_emit_finish_rejects_more_chunks() {
    let (runtime, session) = script_runtime(turn_config());
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let turn = session
        .submit(TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (events, req_event) = next_matching(&mut pump, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRequest(_))
    })
    .await;
    let req_id = match &req_event.kind {
        EventKind::ProviderRequest(d) => d.request_id,
        _ => unreachable!(),
    };
    runtime
        .provider_emit(
            req_id,
            StreamChunk::Finish {
                reason: FinishReason::Stop,
            },
        )
        .unwrap();
    assert_eq!(
        runtime
            .provider_emit(
                req_id,
                StreamChunk::TextDelta {
                    delta: "after-finish".into()
                }
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
    session.cancel(turn).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3), events).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    assert_eq!(
        runtime
            .provider_emit(req_id, StreamChunk::TextDelta { delta: "x".into() })
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        runtime.provider_complete(req_id, None).unwrap_err().code,
        ErrorCode::NotFound
    );
    assert!(session.export_messages().is_empty());
    let _ = RequestId::new(1).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_parts_pass_through_bridge_and_error_maps_to_provider_error() {
    let sentinel = "U0VOVElORUxfWFla";
    let (runtime, session) = script_runtime(turn_config());
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let image = ImagePart::new(
        ImageSource::Base64 {
            media_type: "image/png".into(),
            data: sentinel.into(),
        },
        Some(ImageDetail::High),
    );
    session
        .submit(TurnInput {
            text: "look".into(),
            images: vec![image.clone()],
        })
        .unwrap();
    let (events, req_event) = next_matching(&mut pump, Duration::from_secs(3), |e| {
        matches!(e.kind, EventKind::ProviderRequest(_))
    })
    .await;
    let (req_id, request) = match &req_event.kind {
        EventKind::ProviderRequest(d) => (d.request_id, d.request.clone()),
        _ => unreachable!(),
    };
    assert_eq!(
        request.messages[0].content,
        vec![ContentPart::text("look"), ContentPart::from(image)]
    );
    runtime
        .provider_complete(req_id, Some(ProviderError::new("images unsupported")))
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3), events).await;
    match &events.last().unwrap().kind {
        EventKind::TurnFailed(d) => {
            assert_eq!(d.error.code, ErrorCode::ProviderError);
            assert!(!serde_json::to_string(&d.error).unwrap().contains(sentinel));
        }
        other => panic!("unexpected {other:?}"),
    }
    for event in &events {
        if !matches!(event.kind, EventKind::ProviderRequest(_)) {
            assert!(
                !serde_json::to_value(&**event)
                    .unwrap()
                    .to_string()
                    .contains(sentinel),
                "image bytes leaked into event {}",
                event.kind.type_name()
            );
        }
    }
    assert!(session.export_messages().is_empty());
}
