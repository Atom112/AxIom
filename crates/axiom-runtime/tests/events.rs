mod support;

use std::sync::Arc;
use std::time::Duration;

use axiom_core::FinishReason;
use axiom_core::{BridgeConfig, ErrorCode, RequestId, StreamChunk, TurnId, TurnInput, Usage};
use axiom_runtime::Runtime;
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
            images: Vec::new(),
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
            images: Vec::new(),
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
    let turn = session
        .submit(TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        })
        .unwrap();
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
    session
        .submit(TurnInput {
            text: "one".into(),
            images: Vec::new(),
        })
        .unwrap();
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
        if events.iter().any(|e| is_terminal(e)) {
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
    session
        .submit(TurnInput {
            text: "two".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut stream2 = session.subscribe(last_seq).unwrap();
    let batch = tokio::time::timeout(Duration::from_secs(3), stream2.next_batch())
        .await
        .unwrap()
        .unwrap();
    assert!(batch.iter().all(|e| e.seq > last_seq));
    assert_eq!(batch[0].seq, last_seq + 1);
    let last_seq2 = batch.last().unwrap().seq;
    let terminal_seen = batch.iter().any(|e| is_terminal(e));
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

/// FIFO activation under backpressure: with `event_capacity = 4` and no consumer yet, the
/// first turn's production pauses when the queue fills; the queued second turn activates only
/// after the first turn's terminal event released the active slot, and the merged stream stays
/// contiguous.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifo_queue_activates_next_turn_only_after_terminal_and_keeps_seq_contiguous() {
    let mut cfg = turn_config();
    cfg.event_capacity = 4;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(fifo_profile("p")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    // One script per turn: the queue pops in FIFO activation order.
    provider.push(text_items("first reply", 1, 1));
    provider.push(text_items("second reply", 1, 1));
    let t1 = session
        .submit(TurnInput {
            text: "one".into(),
            images: Vec::new(),
        })
        .unwrap();
    let t2 = session
        .submit(TurnInput {
            text: "two".into(),
            images: Vec::new(),
        })
        .unwrap();
    assert_eq!(t1.get(), 1);
    assert_eq!(t2.get(), 2);

    // Subscribe only after both submissions; draining unblocks the paused producer.
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let mut events = Vec::new();
    let mut terminals = 0;
    while terminals < 2 {
        let event = pump.next(Duration::from_secs(3)).await;
        if is_terminal(&event) {
            terminals += 1;
        }
        events.push(event);
    }

    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    let expected: Vec<u64> = (1..=seqs.len() as u64).collect();
    assert_eq!(
        seqs, expected,
        "merged stream must be contiguous from seq 1"
    );
    assert_eq!(terminals, 2, "exactly two terminal events");
    let terminal_events: Vec<&axiom_core::Event> = events
        .iter()
        .filter(|e| is_terminal(e))
        .map(|e| &**e)
        .collect();
    for terminal in &terminal_events {
        assert!(matches!(
            terminal.kind,
            axiom_core::EventKind::TurnCompleted(_)
        ));
    }
    assert_eq!(
        terminal_events[0].turn_id,
        Some(t1),
        "turn 1 terminal comes first"
    );
    assert_eq!(
        terminal_events[1].turn_id,
        Some(t2),
        "turn 2 terminal comes second"
    );
    let t1_terminal_seq = terminal_events[0].seq;
    let t2_started_seq = events
        .iter()
        .find_map(|e| match &e.kind {
            axiom_core::EventKind::TurnStarted(d) if d.turn_id == t2 => Some(e.seq),
            _ => None,
        })
        .expect("turn 2 started");
    assert!(
        t2_started_seq > t1_terminal_seq,
        "turn 2 activates only after turn 1's terminal (got started={} terminal={})",
        t2_started_seq,
        t1_terminal_seq
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, axiom_core::EventKind::TurnStarted(_)))
            .count(),
        2
    );
    assert_eq!(provider.request_count(), 2, "both turns reach the provider");
    let texts: Vec<String> = provider
        .requests()
        .iter()
        .map(|r| r.messages.last().unwrap().text().to_owned())
        .collect();
    assert_eq!(
        texts,
        vec!["one".to_owned(), "two".to_owned()],
        "FIFO request order"
    );
    assert_eq!(session.export_messages().len(), 4);
    assert_eq!(session.export_messages()[3].text(), "second reply");
}

/// Eviction protection: a cursor parked on unread events pins them in the bounded queue; a
/// producer that needs a slot stalls (§2.1 pause) and may evict only events the cursor has
/// already consumed, so draining from the parked cursor never sees a seq gap.
///
/// Pinned from `event_bus.rs`: `evict` pops the front only while `front.seq < protect_seq`,
/// where `protect_seq` is the active cursor's `next_seq`. The bridge's mpsc channel has the
/// same capacity as the bus, so a full channel (rejected `provider_emit`) is the deterministic
/// signal that the turn task is parked inside an emit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn eviction_never_drops_events_an_unconsumed_cursor_still_needs() {
    let mut cfg = turn_config();
    cfg.event_capacity = 4;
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

    // Push a chunk, retrying until the request exists and the channel has room.
    async fn push_chunk(runtime: &Runtime, id: RequestId, chunk: StreamChunk) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            match runtime.provider_emit(id, chunk.clone()) {
                Ok(()) => return,
                Err(e) if e.code == ErrorCode::NotFound || e.code == ErrorCode::InvalidState => {
                    assert!(
                        tokio::time::Instant::now() < deadline,
                        "chunk push never accepted"
                    );
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
                Err(e) => panic!("emit failed: {e}"),
            }
        }
    }

    // Turn 1 with no consumer: the bus fills with session.created/turn.started/
    // iteration.started/provider.request (seqs 1..=4) and the producer parks on the seq-5
    // text delta emit; nothing is evictable (no consumer -> protect = high water + 1).
    let _turn1 = session
        .submit(TurnInput {
            text: "one".into(),
            images: Vec::new(),
        })
        .unwrap();
    let req1 = RequestId::new(1).unwrap();
    for i in 0..4 {
        push_chunk(
            &runtime,
            req1,
            StreamChunk::TextDelta {
                delta: format!("c{i}"),
            },
        )
        .await;
    }
    push_chunk(
        &runtime,
        req1,
        StreamChunk::Usage {
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        },
    )
    .await;
    // The turn task has consumed only the first chunk and is parked inside the seq-5 emit, so
    // the channel is full and the Finish chunk cannot be accepted yet.
    assert_eq!(
        runtime
            .provider_emit(
                req1,
                StreamChunk::Finish {
                    reason: FinishReason::Stop
                }
            )
            .unwrap_err()
            .code,
        ErrorCode::InvalidState,
        "producer must be parked: channel full while the bus holds only unread events"
    );

    // Subscribe at 0 and read exactly the first batch; the cursor now sits at seq 5 with the
    // queue fully drained of 1..=4.
    let mut stream = session.subscribe(0).unwrap();
    let first = stream.next_batch().await.unwrap();
    let seqs: Vec<u64> = first.iter().map(|e| e.seq).collect();
    assert_eq!(
        seqs,
        vec![1, 2, 3, 4],
        "first batch is exactly the capacity"
    );
    drop(first);

    // Advancing the cursor unblocks the producer: 1..=4 become evictable, the four deltas and
    // the usage chunk drain, and the finish chunk is finally accepted.
    push_chunk(
        &runtime,
        req1,
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    )
    .await;
    runtime.provider_complete(req1, None).unwrap();
    let mut last_seq = 4u64;
    let mut turn1_terminal = None;
    loop {
        let batch = stream.next_batch().await.unwrap();
        for event in batch {
            assert_eq!(
                event.seq,
                last_seq + 1,
                "event dropped that the cursor still needed"
            );
            last_seq = event.seq;
            if is_terminal(&event) {
                turn1_terminal = Some(event);
            }
        }
        if turn1_terminal.is_some() {
            break;
        }
    }
    assert!(matches!(
        turn1_terminal.unwrap().kind,
        axiom_core::EventKind::TurnCompleted(_)
    ));
    assert_eq!(
        session.export_messages()[1].text(),
        "c0c1c2c3",
        "all four deltas survived the park"
    );

    // Turn 2 with the cursor parked mid-stream: turn 2 fills the queue with its own first
    // four events (turn.started/iteration.started/provider.request/delta), then its next
    // emit stalls because every queued event is one the cursor still needs (seq >= 11).
    session
        .submit(TurnInput {
            text: "two".into(),
            images: Vec::new(),
        })
        .unwrap();
    let req2 = RequestId::new(2).unwrap();
    for i in 0..4 {
        push_chunk(
            &runtime,
            req2,
            StreamChunk::TextDelta {
                delta: format!("d{i}"),
            },
        )
        .await;
    }
    push_chunk(
        &runtime,
        req2,
        StreamChunk::Usage {
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        },
    )
    .await;
    push_chunk(
        &runtime,
        req2,
        StreamChunk::Finish {
            reason: FinishReason::Stop,
        },
    )
    .await;
    runtime.provider_complete(req2, None).unwrap();
    // The producer holds every chunk it needs, yet cannot commit while the cursor is parked:
    // the stall is the contract's pause, not a drop.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        session.export_messages().len(),
        2,
        "turn 2 must not commit while the cursor still needs queued events"
    );

    // Draining from the parked cursor delivers everything with no gaps: the producer resumes,
    // evicting only the prefix the cursor has consumed.
    let mut turn2_terminal = None;
    loop {
        let batch = stream.next_batch().await.unwrap();
        for event in batch {
            assert_eq!(
                event.seq,
                last_seq + 1,
                "event dropped that the cursor still needed"
            );
            last_seq = event.seq;
            if is_terminal(&event) {
                turn2_terminal = Some(event);
            }
        }
        if turn2_terminal.is_some() {
            break;
        }
    }
    assert!(matches!(
        turn2_terminal.unwrap().kind,
        axiom_core::EventKind::TurnCompleted(_)
    ));
    assert_eq!(
        session.export_messages()[3].text(),
        "d0d1d2d3",
        "all four deltas survived the eviction pressure"
    );
    let final_seq = last_seq;

    // The consumed prefix was evicted (cursor 0 is too old), but nothing the cursor needed:
    // resubscribing at the high-water mark works and finds nothing pending.
    drop(stream);
    assert_eq!(
        session.subscribe(0).unwrap_err().code,
        ErrorCode::InvalidState
    );
    let mut replay = session.subscribe(final_seq).unwrap();
    assert!(replay.poll(Duration::ZERO).unwrap().is_none());
}

#[test]
fn tool_progress_event_round_trips() {
    let sid = axiom_core::SessionId::new(1).unwrap();
    let tid = axiom_core::TurnId::new(2).unwrap();
    let iid = axiom_core::InvocationId::new(3).unwrap();
    let event = axiom_core::Event::new(
        4,
        sid,
        Some(tid),
        axiom_core::EventKind::ToolProgress(axiom_core::event::ToolProgressData {
            invocation_id: iid,
            tool_call_id: "call_1".into(),
            delta: "step".into(),
        }),
        1_700_000_000_000,
    );
    let value = serde_json::to_value(&event).unwrap();
    assert_eq!(value["type"], "tool.progress");
    assert_eq!(value["data"]["invocation_id"], 3);
    assert_eq!(value["data"]["tool_call_id"], "call_1");
    assert_eq!(value["data"]["delta"], "step");
    let round: axiom_core::Event = serde_json::from_value(value).unwrap();
    assert_eq!(round, event);
}
