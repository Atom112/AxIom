mod support;

use std::time::Duration;

use axiom_core::{
    ErrorCode, MAX_HISTORY_BYTES, MAX_SESSION_CONTEXT_BYTES, Message, ProviderError, TurnId,
    TurnInput,
};
use axiom_runtime::MemorySessionStore;
use serde_json::json;
use std::sync::Arc;
use support::*;

async fn collect_terminal(pump: &mut Pump, timeout: Duration) -> Vec<Arc<axiom_core::Event>> {
    let mut out = Vec::new();
    loop {
        let event = tokio::time::timeout(timeout, pump.next(timeout))
            .await
            .expect("collect timeout");
        let done = is_terminal(&event);
        out.push(event);
        if done {
            return out;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reject_policy_returns_session_busy_without_events() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push_delayed(150, text_items("first", 1, 1));
    let _turn = session
        .submit(TurnInput {
            text: "a".into(),
            images: Vec::new(),
        })
        .unwrap();
    let err = session
        .submit(TurnInput {
            text: "b".into(),
            images: Vec::new(),
        })
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::SessionBusy);
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(provider.request_count(), 1);
    let terminals = events.iter().filter(|e| is_terminal(e)).count();
    assert_eq!(terminals, 1);
    // Session is reusable immediately after its terminal event.
    provider.push(text_items("second", 1, 1));
    session
        .submit(TurnInput {
            text: "c".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(events2.iter().any(|e| is_terminal(e)));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fifo_runs_in_order_and_skips_cancelled_queued_turn() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(fifo_profile("p")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push_delayed(250, text_items("A", 1, 1));
    provider.push(text_items("C", 1, 1));
    let t_a = session
        .submit(TurnInput {
            text: "A".into(),
            images: Vec::new(),
        })
        .unwrap();
    let t_b = session
        .submit(TurnInput {
            text: "B".into(),
            images: Vec::new(),
        })
        .unwrap();
    let t_c = session
        .submit(TurnInput {
            text: "C".into(),
            images: Vec::new(),
        })
        .unwrap();
    assert_eq!(t_a.get(), 1);
    assert_eq!(t_b.get(), 2);
    assert_eq!(t_c.get(), 3);
    session.cancel(t_b).unwrap();
    session.cancel(t_b).unwrap(); // idempotent while still queued
    assert_eq!(
        session.cancel(TurnId::new(999).unwrap()).unwrap_err().code,
        ErrorCode::NotFound
    );

    let mut events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, axiom_core::EventKind::TurnCompleted(_)))
    );
    // Next batch begins with B's single cancellation terminal, then C starts.
    let mut saw_b_cancel = false;
    let mut started_c = false;
    // Assigned exactly once at C's terminal break below.
    let c_terminal;
    let mut order = Vec::new();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        order.push(event.clone());
        match &event.kind {
            axiom_core::EventKind::TurnCancelled(data) if data.turn_id == t_b => {
                assert!(!saw_b_cancel);
                saw_b_cancel = true;
                assert_eq!(event.turn_id, Some(t_b));
            }
            axiom_core::EventKind::TurnStarted(data) if data.turn_id == t_c => {
                assert!(
                    saw_b_cancel,
                    "C must not start before B's cancelled terminal"
                );
                started_c = true;
            }
            _ if is_terminal(&event) && started_c => {
                c_terminal = true;
                events.push(event);
                break;
            }
            _ => {}
        }
        events.push(event);
    }
    assert!(saw_b_cancel && started_c && c_terminal);
    // B never reached the provider.
    assert_eq!(provider.request_count(), 1 + 1);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let text_of = |req: &axiom_core::ChatRequest| req.messages.last().unwrap().text();
    assert_eq!(text_of(&requests[0]), "A");
    assert_eq!(text_of(&requests[1]), "C");
    // No turn.started event exists for B.
    let b_started = events
        .iter()
        .any(|e| matches!(&e.kind, axiom_core::EventKind::TurnStarted(d) if d.turn_id == t_b));
    assert!(!b_started);
    let cancelled_b = events
        .iter()
        .filter(|e| matches!(&e.kind, axiom_core::EventKind::TurnCancelled(d) if d.turn_id == t_b))
        .count();
    assert_eq!(cancelled_b, 1);
    assert_eq!(session.export_messages().last().unwrap().text(), "C");
    let _ = t_a;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sessions_are_independent_and_delete_rules_hold() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let s1 = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let s2 = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let h1 = runtime.session(s1).unwrap();
    let h2 = runtime.session(s2).unwrap();
    let mut p1 = Pump::new(h1.subscribe(0).unwrap());
    let mut p2 = Pump::new(h2.subscribe(0).unwrap());
    provider.push_delayed(200, text_items("s1", 1, 1));
    provider.push(text_items("s2", 1, 1));
    let t1 = h1
        .submit(TurnInput {
            text: "one".into(),
            images: Vec::new(),
        })
        .unwrap();
    // Ensure s1 has claimed its scripted response before submitting the second session.
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while provider.request_count() < 1 && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(provider.request_count(), 1);
    // Different session runs while s1 is busy.
    h2.submit(TurnInput {
        text: "two".into(),
        images: Vec::new(),
    })
    .unwrap();
    let e2 = collect_terminal(&mut p2, Duration::from_secs(3)).await;
    assert!(
        e2.iter()
            .any(|e| matches!(e.kind, axiom_core::EventKind::TurnCompleted(_)))
    );
    assert_eq!(h2.export_messages().last().unwrap().text(), "s2");
    // Deleting the active session is rejected.
    assert_eq!(
        runtime.delete_session(s1).unwrap_err().code,
        ErrorCode::SessionBusy
    );
    let _ = collect_terminal(&mut p1, Duration::from_secs(3)).await;
    // Idle deletion succeeds and closes the stream; old handles reject submit.
    let mut old_stream_events = 0;
    let stream = h2.subscribe(0).unwrap_err();
    assert_eq!(stream.code, ErrorCode::InvalidState); // p2 still owns consumer
    drop(p2);
    runtime.delete_session(s2).unwrap();
    assert_eq!(runtime.session(s2).unwrap_err().code, ErrorCode::NotFound);
    assert_eq!(
        h2.submit(TurnInput {
            text: "x".into(),
            images: Vec::new()
        })
        .unwrap_err()
        .code,
        ErrorCode::InvalidState
    );
    assert_eq!(h2.subscribe(0).unwrap_err().code, ErrorCode::InvalidState);
    assert!(runtime.list_sessions() == vec![s1]);
    drop(p1);
    runtime.delete_session(s1).unwrap();
    assert!(runtime.list_sessions().is_empty());
    let _ = (
        t1,
        &mut old_stream_events,
        Arc::new(MemorySessionStore::new()),
    );
    // Busy delete must not remove the session.
    let s3 = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let h3 = runtime.session(s3).unwrap();
    let mut p3 = Pump::new(h3.subscribe(0).unwrap());
    provider.push_delayed(100, text_items("s3", 1, 1));
    let t3 = h3
        .submit(TurnInput {
            text: "three".into(),
            images: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        runtime.delete_session(s3).unwrap_err().code,
        ErrorCode::SessionBusy
    );
    h3.cancel(t3).unwrap();
    collect_terminal(&mut p3, Duration::from_secs(3)).await;
    runtime.delete_session(s3).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn list_session_infos_is_sorted_and_skips_deleted() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    assert!(runtime.list_session_infos().is_empty());

    let first = runtime
        .create_session(session_config(profile("p", "m1")))
        .unwrap();
    let second = runtime
        .create_session(session_config(profile("p", "m2")))
        .unwrap();
    let third = runtime
        .create_session(session_config(profile("p", "m3")))
        .unwrap();

    let infos = runtime.list_session_infos();
    assert_eq!(
        infos.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        vec![first, second, third]
    );
    assert_eq!(infos[0].1, profile("p", "m1"));
    assert_eq!(infos[1].1, profile("p", "m2"));
    assert_eq!(infos[2].1, profile("p", "m3"));

    runtime.delete_session(second).unwrap();
    let infos = runtime.list_session_infos();
    assert_eq!(infos.len(), 2);
    assert_eq!(infos[0].0, first);
    assert_eq!(infos[0].1.model, "m1");
    assert_eq!(infos[1].0, third);
    assert_eq!(infos[1].1.model, "m3");

    runtime.delete_session(first).unwrap();
    runtime.delete_session(third).unwrap();
    assert!(runtime.list_session_infos().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_submits_admit_exactly_one_turn() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push_delayed(250, text_items("winner", 1, 1));

    let barrier = Arc::new(std::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for i in 0..4 {
        let session = session.clone();
        let barrier = barrier.clone();
        handles.push(std::thread::spawn(move || {
            barrier.wait();
            (
                i,
                session.submit(TurnInput {
                    text: format!("t{i}"),
                    images: Vec::new(),
                }),
            )
        }));
    }
    let results: Vec<(usize, axiom_core::Result<TurnId>)> =
        handles.into_iter().map(|h| h.join().unwrap()).collect();
    let winners: Vec<_> = results.iter().filter(|(_, r)| r.is_ok()).collect();
    assert_eq!(winners.len(), 1, "exactly one concurrent submit should win");
    for (_, result) in &results {
        if let Err(err) = result {
            assert_eq!(err.code, ErrorCode::SessionBusy);
        }
    }
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(events.iter().filter(|e| is_terminal(e)).count(), 1);
    assert_eq!(provider.request_count(), 1);
    assert_eq!(session.export_messages().last().unwrap().text(), "winner");
    runtime.shutdown().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn runtime_lifecycle_inside_host_tokio_and_no_consumer_shutdown() {
    let mut cfg = turn_config();
    cfg.event_capacity = 2;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    provider.push(text_items("never-read", 1, 1));
    session
        .submit(TurnInput {
            text: "no consumer".into(),
            images: Vec::new(),
        })
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let start = std::time::Instant::now();
    runtime.shutdown().unwrap();
    runtime.shutdown().unwrap(); // idempotent
    assert!(start.elapsed() < Duration::from_secs(2));
    assert!(
        runtime
            .create_session(session_config(profile("p", "m")))
            .is_err()
    );
    assert_eq!(
        session
            .submit(TurnInput {
                text: "after".into(),
                images: Vec::new()
            })
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
    // Dropping a runtime from inside a host Tokio runtime must not panic.
    let rt2 = runtime_with(turn_config());
    drop(rt2);
    let _ = ProviderError::new("x");
    let _ = json!({});
}

struct PendingProvider {
    started: Arc<std::sync::atomic::AtomicBool>,
    dropped: Arc<std::sync::atomic::AtomicBool>,
}

#[async_trait::async_trait]
impl axiom_core::Provider for PendingProvider {
    fn id(&self) -> &str {
        "pending"
    }

    async fn stream_chat(
        &self,
        _req: axiom_core::ChatRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<axiom_core::ChunkStream, ProviderError> {
        self.started
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let dropped = self.dropped.clone();
        let stream = async_stream::stream! {
            struct DropFlag(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
            let _flag = DropFlag(dropped);
            std::future::pending::<()>().await;
            yield Ok(axiom_core::StreamChunk::TextDelta { delta: String::new() });
        };
        Ok(Box::pin(stream))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn set_context_rejects_oversized_context() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();

    let oversized = "x".repeat(MAX_SESSION_CONTEXT_BYTES + 1);
    assert_eq!(
        session.set_context(Some(oversized)).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    // Blank oversized text still clears without error (blank check short-circuits).
    let blank = " ".repeat(MAX_SESSION_CONTEXT_BYTES + 1);
    session.set_context(Some(blank)).unwrap();
    // A context exactly at the limit is accepted.
    let at_limit = "x".repeat(MAX_SESSION_CONTEXT_BYTES);
    session.set_context(Some(at_limit)).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn create_session_rejects_oversized_initial_messages() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();

    let mut oversized = session_config(profile("p", "m"));
    oversized.initial_messages = vec![
        Message::user("a".repeat(MAX_HISTORY_BYTES)),
        Message::assistant("ok"),
    ];
    let err = runtime.create_session(oversized).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"), "{err:?}");
    assert!(runtime.list_sessions().is_empty());

    // A small valid initial history is still accepted.
    let mut ok = session_config(profile("p", "m"));
    ok.initial_messages = vec![Message::user("hi"), Message::assistant("ok")];
    let sid = runtime.create_session(ok).unwrap();
    assert_eq!(runtime.session(sid).unwrap().export_messages().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_waits_for_active_runtime_work_to_drop() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let started = Arc::new(AtomicBool::new(false));
    let dropped = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(PendingProvider {
        started: started.clone(),
        dropped: dropped.clone(),
    });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    let sid = runtime
        .create_session(session_config(profile("pending", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    session
        .submit(TurnInput {
            text: "stay pending".into(),
            images: Vec::new(),
        })
        .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while !started.load(Ordering::SeqCst) && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert!(
        started.load(Ordering::SeqCst),
        "provider stream_chat must start"
    );
    assert!(
        !dropped.load(Ordering::SeqCst),
        "pending stream must be alive before shutdown"
    );

    runtime.shutdown().unwrap();
    assert!(
        dropped.load(Ordering::SeqCst),
        "runtime shutdown must reap active stream before returning"
    );
}
