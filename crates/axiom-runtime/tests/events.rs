mod support;

use std::time::Duration;

use axiom_core::FinishReason;
use axiom_core::{BridgeConfig, ErrorCode, RequestId, StreamChunk, TurnId, TurnInput, Usage};
use axiom_runtime::Runtime;
use support::*;

async fn collect_terminal(pump: &mut Pump, timeout: Duration) -> Vec<axiom_core::Event> {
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
async fn backpressure_pauses_producer_at_capacity_and_preserves_sequence() {
    let mut cfg = turn_config();
    cfg.event_capacity = 2;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    provider.push(text_items("hi", 1, 1));
    session
        .submit(TurnInput {
            text: "hello".into(),
        })
        .unwrap();
    // session.created (1) and turn.started (2) fill capacity 2; iteration.started blocks.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        provider.request_count(),
        0,
        "producer must pause when queue is full"
    );

    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let mut events = Vec::new();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    let expected: Vec<u64> = (1..=seqs.len() as u64).collect();
    assert_eq!(seqs, expected, "sequence numbers must be contiguous");
    assert_eq!(provider.request_count(), 1);
    let terminal_count = events.iter().filter(|e| is_terminal(e)).count();
    assert_eq!(terminal_count, 1);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, axiom_core::EventKind::TurnCompleted(_)))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_reaches_blocked_turn_and_delivers_single_cancelled_terminal() {
    let mut cfg = turn_config();
    cfg.event_capacity = 2;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    provider.push(text_items("x", 1, 1));
    let turn = session
        .submit(TurnInput {
            text: "blocked".into(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(provider.request_count(), 0);
    session.cancel(turn).unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(
        provider.request_count(),
        0,
        "cancelled before provider request"
    );
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, vec![1, 2, 3]);
    assert!(matches!(
        events[2].kind,
        axiom_core::EventKind::TurnCancelled(_)
    ));
    assert!(session.export_messages().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_split_65_events_into_64_plus_1_and_poll_zero_times_out() {
    let runtime = runtime_with(turn_config());
    runtime
        .register_provider_bridge(BridgeConfig {
            id: "script".into(),
        })
        .unwrap();
    let mut prof = profile("script", "fixture");
    prof.tools = Some(Vec::new());
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let turn = session.submit(TurnInput { text: "hi".into() }).unwrap();
    // Wait until the bridge request is registered, then emit 59 text chunks, finish, complete.
    let request_id = RequestId::new(1).unwrap();
    let first_chunk = StreamChunk::TextDelta { delta: "c0".into() };
    loop {
        match runtime.provider_emit(request_id, first_chunk.clone()) {
            Ok(()) => break,
            Err(e) if e.code == ErrorCode::NotFound => {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Err(e) => panic!("emit failed: {e}"),
        }
    }
    for i in 1..59 {
        runtime
            .provider_emit(
                request_id,
                StreamChunk::TextDelta {
                    delta: format!("c{i}"),
                },
            )
            .unwrap();
    }
    runtime
        .provider_emit(
            request_id,
            StreamChunk::Usage {
                usage: Usage {
                    input_tokens: 1,
                    output_tokens: 1,
                },
            },
        )
        .unwrap();
    runtime
        .provider_emit(
            request_id,
            StreamChunk::Finish {
                reason: FinishReason::Stop,
            },
        )
        .unwrap();
    runtime.provider_complete(request_id, None).unwrap();
    // Wait until the turn finished committing and released its active slot.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while session.export_messages().is_empty() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "turn did not finish"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    loop {
        match session.cancel(turn) {
            Err(e) if e.code == ErrorCode::NotFound => break,
            Err(e) if e.code == ErrorCode::InvalidState => {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Ok(()) => panic!("turn should have passed Running phase"),
            Err(e) => panic!("unexpected cancel error: {e}"),
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "active slot not released"
        );
    }
    // No consumer was attached, so exactly 65 events are retained.
    let mut stream = session.subscribe(0).unwrap();
    let first = stream.next_batch().await.unwrap();
    assert_eq!(first.len(), 64);
    assert_eq!(first[0].seq, 1);
    assert_eq!(first[63].seq, 64);
    let second = stream.next_batch().await.unwrap();
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].seq, 65);
    assert!(matches!(
        second[0].kind,
        axiom_core::EventKind::TurnCompleted(_)
    ));
    assert!(stream.poll(Duration::ZERO).unwrap().is_none());
    assert_eq!(stream.poll(Duration::from_millis(10)).unwrap(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscribe_validation_resubscribe_and_eviction() {
    let mut cfg = turn_config();
    cfg.event_capacity = 2;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    // Skip-unread cursor rejected before any delivery.
    assert_eq!(
        session.subscribe(5).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let mut stream = session.subscribe(0).unwrap();
    // Second consumer rejected while first is active.
    assert_eq!(
        session.subscribe(0).unwrap_err().code,
        ErrorCode::InvalidState
    );
    let first = stream.next_batch().await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].seq, 1);
    assert!(stream.poll(Duration::ZERO).unwrap().is_none());

    provider.push(text_items("one", 1, 1));
    session.submit(TurnInput { text: "one".into() }).unwrap();
    let mut last_seq = 0u64;
    let mut events = Vec::new();
    loop {
        let batch = tokio::time::timeout(Duration::from_secs(3), stream.next_batch())
            .await
            .unwrap()
            .unwrap();
        for event in batch {
            last_seq = event.seq;
            let done = is_terminal(&event);
            events.push(event);
            if done {
                break;
            }
        }
        if events.iter().any(is_terminal) {
            break;
        }
    }
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert_eq!(seqs, (2..=last_seq).collect::<Vec<_>>());
    drop(stream);
    // Seq 1.. were evicted because capacity is 2; after_seq=0 is now too old.
    assert_eq!(
        session.subscribe(0).unwrap_err().code,
        ErrorCode::InvalidState
    );
    // Resubscribing at the delivered high-water mark is allowed.
    let mut replay = session.subscribe(last_seq).unwrap();
    assert!(replay.poll(Duration::ZERO).unwrap().is_none());
    drop(replay);
    // Resubscribe slightly behind the high-water mark replays delivered events.
    let mut replay = session.subscribe(last_seq - 1).unwrap();
    let batch = replay.next_batch().await.unwrap();
    assert_eq!(batch[0].seq, last_seq);
    drop(replay);
    // Continue after resubscribe and verify sequence continuity.
    provider.push(text_items("two", 1, 1));
    session.submit(TurnInput { text: "two".into() }).unwrap();
    let mut stream2 = session.subscribe(last_seq).unwrap();
    let batch = tokio::time::timeout(Duration::from_secs(3), stream2.next_batch())
        .await
        .unwrap()
        .unwrap();
    assert!(batch.iter().all(|e| e.seq > last_seq));
    assert_eq!(batch[0].seq, last_seq + 1);
    let last_seq2 = batch.last().unwrap().seq;
    let terminal_seen = batch.iter().any(is_terminal);
    // Drop of consumer keeps unread events; resubscribe at the new high-water mark resumes.
    drop(stream2);
    if !terminal_seen {
        let mut pump = Pump::new(session.subscribe(last_seq2).unwrap());
        loop {
            let event = pump.next(Duration::from_secs(3)).await;
            if is_terminal(&event) {
                break;
            }
        }
    }
    runtime.delete_session(sid).unwrap();
    assert!(runtime.list_sessions().is_empty());
    let _ = TurnId::new(1).unwrap();
}
