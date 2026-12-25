mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::EventKind;
use axiom_core::{
    AxiomError, ContentPart, ContextBudget, ErrorCode, ImageDetail, ImagePart, ImageSource,
    MAX_HISTORY_BYTES, MAX_HISTORY_IMAGE_BYTES, MAX_IMAGE_BYTES, MAX_MESSAGE_IMAGE_BYTES, Message,
    Result, Role, SessionConfig, SessionId, SessionStore, ToolOutput, TurnInput,
};
use axiom_runtime::Runtime;
use support::*;

#[derive(Default)]
struct TestStore {
    data: Mutex<HashMap<SessionId, Vec<Message>>>,
    load_calls: AtomicUsize,
    append_calls: AtomicUsize,
    appended: Mutex<Vec<(SessionId, Vec<Message>)>>,
    fail_append: AtomicBool,
    fail_delete: AtomicBool,
    load_gate: Option<Gate>,
    append_gate: Option<Gate>,
}

impl TestStore {
    fn put(&self, id: SessionId, messages: Vec<Message>) {
        self.data.lock().unwrap().insert(id, messages);
    }
}

#[async_trait]
impl SessionStore for TestStore {
    async fn load(&self, id: SessionId) -> Result<Vec<Message>> {
        self.load_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.load_gate {
            gate.wait().await;
        }
        self.data
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| AxiomError::not_found("missing session"))
    }

    async fn append(&self, id: SessionId, msgs: &[Message]) -> Result<()> {
        self.append_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(gate) = &self.append_gate {
            gate.wait().await;
        }
        if self.fail_append.load(Ordering::SeqCst) {
            return Err(AxiomError::internal("disk full"));
        }
        self.data
            .lock()
            .unwrap()
            .entry(id)
            .or_default()
            .extend_from_slice(msgs);
        self.appended.lock().unwrap().push((id, msgs.to_vec()));
        Ok(())
    }

    async fn delete(&self, id: SessionId) -> Result<()> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(AxiomError::internal("delete failed"));
        }
        self.data.lock().unwrap().remove(&id);
        Ok(())
    }
}

async fn wait_terminal(pump: &mut Pump, timeout: Duration) -> Arc<axiom_core::Event> {
    loop {
        let event = pump.next(timeout).await;
        if is_terminal(&event) {
            return event;
        }
    }
}

async fn wait_terminal_for(
    pump: &mut Pump,
    turn_id: axiom_core::TurnId,
    timeout: Duration,
) -> Arc<axiom_core::Event> {
    loop {
        let event = pump.next(timeout).await;
        if is_terminal(&event) && event.turn_id == Some(turn_id) {
            return event;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initial_messages_written_once_and_restored_session_continues() {
    let store = Arc::new(TestStore::default());
    let provider = ScriptedProvider::new("p");
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime.register_provider(provider.clone()).unwrap();
    let mut profile_p = profile("p", "m");
    profile_p.tools = Some(Vec::new());
    let initial = vec![Message::user("old"), Message::assistant("old reply")];
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: profile_p.clone(),
            initial_messages: initial.clone(),
        })
        .unwrap();
    assert_eq!(store.load_calls.load(Ordering::SeqCst), 0);
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 0);
    let session = runtime.session(sid).unwrap();
    assert_eq!(session.export_messages(), initial);
    assert_eq!(
        runtime.delete_session(sid).unwrap_err().code,
        ErrorCode::InvalidState,
        "custom store requires async delete"
    );

    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("new", 2, 3));
    session
        .submit(TurnInput {
            text: "hello".into(),
            images: Vec::new(),
        })
        .unwrap();
    let terminal = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(terminal.kind, EventKind::TurnCompleted(_)));
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 1);
    let first_append = store.appended.lock().unwrap()[0].1.clone();
    assert_eq!(
        first_append.len(),
        4,
        "initial messages + turn appended once"
    );
    assert_eq!(first_append[0], initial[0]);
    assert_eq!(first_append[3].text(), "new");
    assert_eq!(session.export_messages().len(), 4);

    provider.push(text_items("again", 1, 1));
    session
        .submit(TurnInput {
            text: "second".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 2);
    assert_eq!(store.appended.lock().unwrap()[1].1.len(), 2);
    assert_eq!(session.export_messages().len(), 6);
    drop(pump);

    // New runtime restores the session with the preserved ID and continues.
    let provider2 = ScriptedProvider::new("p");
    let runtime2 = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime2.register_provider(provider2.clone()).unwrap();
    let restored = runtime2.restore_session(sid, profile_p.clone()).unwrap();
    assert_eq!(restored, sid);
    assert_eq!(store.load_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime2
            .restore_session(sid, profile_p.clone())
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );
    let session2 = runtime2.session(sid).unwrap();
    assert_eq!(session2.export_messages().len(), 6);
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    let first = pump2.next(Duration::from_secs(3)).await;
    assert!(matches!(first.kind, EventKind::SessionCreated(_)));
    assert_eq!(first.seq, 1);
    provider2.push(text_items("more", 1, 1));
    session2
        .submit(TurnInput {
            text: "third".into(),
            images: Vec::new(),
        })
        .unwrap();
    let terminal2 = wait_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert!(matches!(terminal2.kind, EventKind::TurnCompleted(_)));
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        store.appended.lock().unwrap()[2].1.len(),
        2,
        "restored session does not rewrite initial"
    );
    assert_eq!(session2.export_messages().len(), 8);
    // Session ID high-water mark advanced past the restored ID.
    let new_sid = runtime2
        .create_session(axiom_core::SessionConfig {
            profile: profile_p.clone(),
            initial_messages: Vec::new(),
        })
        .unwrap();
    assert!(new_sid.get() > sid.get());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_failures_release_reservation_and_validate_history() {
    let store = Arc::new(TestStore::default());
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let prof = profile("p", "m");
    let missing_id = SessionId::new(99).unwrap();
    assert_eq!(
        runtime
            .restore_session(missing_id, prof.clone())
            .unwrap_err()
            .code,
        ErrorCode::NotFound
    );
    // Reservation was released: after store data appears, restore succeeds.
    let history = vec![Message::user("u"), Message::assistant("a")];
    store.put(missing_id, history.clone());
    assert_eq!(
        runtime.restore_session(missing_id, prof.clone()).unwrap(),
        missing_id
    );
    assert_eq!(
        runtime.session(missing_id).unwrap().export_messages(),
        history
    );

    // Invalid stored history is rejected and not visible.
    let bad_id = SessionId::new(50).unwrap();
    store.put(bad_id, vec![Message::assistant("orphan")]);
    assert_eq!(
        runtime
            .restore_session(bad_id, prof.clone())
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        runtime.session(bad_id).unwrap_err().code,
        ErrorCode::NotFound
    );
    // Reservation released: retry reports invalid history again, not "already being restored".
    assert_eq!(
        runtime
            .restore_session(bad_id, prof.clone())
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    // Restoring an already registered ID rejects.
    assert_eq!(
        runtime.restore_session(missing_id, prof).unwrap_err().code,
        ErrorCode::InvalidState
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn store_append_failure_discards_turn_and_async_delete_recovers() {
    let store = Arc::new(TestStore::default());
    let provider = ScriptedProvider::new("p");
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(Vec::new());
    let sid = runtime
        .create_session(session_config(prof.clone()))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    store.fail_append.store(true, Ordering::SeqCst);
    provider.push(text_items("lost", 1, 1));
    session
        .submit(TurnInput {
            text: "fail".into(),
            images: Vec::new(),
        })
        .unwrap();
    let terminal = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    match &terminal.kind {
        EventKind::TurnFailed(d) => assert_eq!(d.error.code, ErrorCode::Internal),
        other => panic!("unexpected {other:?}"),
    }
    assert!(session.export_messages().is_empty());
    store.fail_append.store(false, Ordering::SeqCst);
    provider.push(text_items("saved", 1, 1));
    session
        .submit(TurnInput {
            text: "retry".into(),
            images: Vec::new(),
        })
        .unwrap();
    let terminal = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(terminal.kind, EventKind::TurnCompleted(_)));
    assert_eq!(session.export_messages().len(), 2);
    drop(pump);

    // Async delete: busy check, store failure keeps session usable, success removes it.
    provider.push_delayed(150, text_items("busy", 1, 1));
    let busy_turn = session
        .submit(TurnInput {
            text: "active".into(),
            images: Vec::new(),
        })
        .unwrap();
    assert_eq!(
        runtime.delete_session_async(sid).unwrap_err().code,
        ErrorCode::SessionBusy
    );
    let mut pump2 = Pump::new(session.subscribe(0).unwrap());
    let _ = wait_terminal_for(&mut pump2, busy_turn, Duration::from_secs(3)).await;
    drop(pump2);
    store.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(
        runtime.delete_session_async(sid).unwrap_err().code,
        ErrorCode::Internal
    );
    assert!(runtime.session(sid).is_ok());
    // Still usable after failed deletion.
    provider.push(text_items("still", 1, 1));
    let alive_turn = session
        .submit(TurnInput {
            text: "alive".into(),
            images: Vec::new(),
        })
        .unwrap();
    let mut pump3 = Pump::new(session.subscribe(0).unwrap());
    let _ = wait_terminal_for(&mut pump3, alive_turn, Duration::from_secs(3)).await;
    drop(pump3);
    store.fail_delete.store(false, Ordering::SeqCst);
    runtime.delete_session_async(sid).unwrap();
    assert_eq!(runtime.session(sid).unwrap_err().code, ErrorCode::NotFound);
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
    assert!(runtime.list_sessions().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_initial_messages_rejected_at_creation() {
    let runtime = Runtime::new(turn_config()).unwrap();
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let bad = axiom_core::SessionConfig {
        profile: profile("p", "m"),
        initial_messages: vec![Message::assistant("orphan")],
    };
    assert_eq!(
        runtime.create_session(bad).unwrap_err().code,
        ErrorCode::InvalidArgument
    );
    let missing_provider = axiom_core::SessionConfig {
        profile: profile("nope", "m"),
        initial_messages: Vec::new(),
    };
    assert_eq!(
        runtime.create_session(missing_provider).unwrap_err().code,
        ErrorCode::NotFound
    );
    let _ = ToolOutput::success(1);
}

/// §2.4 cancel-vs-commit arbitration: `cancel` must reject with `invalid_state` once the turn
/// has entered the Committing phase, and the turn must still complete exactly once.
///
/// `finish_commit` sets `phase = Committing` under the session lock *before* awaiting
/// `store.append`, so parking inside `append` pins the phase at Committing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn commit_phase_cancel_returns_invalid_state_and_completes_exactly_once() {
    let gate = Gate::new();
    let store = Arc::new(TestStore {
        append_gate: Some(gate.clone()),
        ..TestStore::default()
    });
    let provider = ScriptedProvider::new("p");
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(Vec::new());
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();

    provider.push(text_items("payload", 2, 3));
    let turn = session
        .submit(TurnInput {
            text: "commit".into(),
            images: Vec::new(),
        })
        .unwrap();

    // Wait until the turn has reached the store append (phase is already Committing).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while store.append_calls.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "store.append was never called"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    // The turn is inside `store.append` with phase == Committing: cancel must be rejected.
    assert_eq!(
        session.cancel(turn).unwrap_err().code,
        ErrorCode::InvalidState,
        "cancel must be rejected during the Committing phase"
    );

    // Release the append and verify the turn completes exactly once.
    gate.release();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let mut terminals = 0;
    let mut last_seq = 0u64;
    let completed;
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        assert_eq!(event.seq, last_seq + 1, "sequence must stay contiguous");
        last_seq = event.seq;
        if is_terminal(&event) {
            terminals += 1;
            completed = matches!(event.kind, EventKind::TurnCompleted(_));
            break;
        }
    }
    assert_eq!(terminals, 1, "exactly one terminal event");
    assert!(completed, "terminal must be turn.completed");
    assert_eq!(
        store.append_calls.load(Ordering::SeqCst),
        1,
        "exactly one append"
    );
    assert_eq!(
        session.export_messages().len(),
        2,
        "history grew by the turn"
    );
    assert_eq!(session.export_messages()[1].text(), "payload");

    // A second cancel of the finished turn no longer reports the commit-phase rejection.
    assert_eq!(session.cancel(turn).unwrap_err().code, ErrorCode::NotFound);
}

/// Two concurrent restores of the same session ID: exactly one wins; the loser gets
/// `invalid_state` ("already being restored" or "already exists" — both acceptable).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_duplicate_restore_yields_single_session() {
    let gate = Gate::new();
    let store = Arc::new(TestStore {
        load_gate: Some(gate.clone()),
        ..TestStore::default()
    });
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let prof = profile("p", "m");
    let sid = SessionId::new(77).unwrap();
    let history = vec![Message::user("old"), Message::assistant("old reply")];
    store.put(sid, history.clone());

    let (tx1, rx1) = std::sync::mpsc::channel::<axiom_core::Result<SessionId>>();
    let (tx2, rx2) = std::sync::mpsc::channel::<axiom_core::Result<SessionId>>();
    let rt1 = runtime.clone();
    let prof1 = prof.clone();
    let t1 = std::thread::spawn(move || {
        let _ = tx1.send(rt1.restore_session(sid, prof1));
    });
    // Hold the first restore inside its gated store load; the restoring reservation is held.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while store.load_calls.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "first restore never reached the store load"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let rt2 = runtime.clone();
    let prof2 = prof.clone();
    let t2 = std::thread::spawn(move || {
        let _ = tx2.send(rt2.restore_session(sid, prof2));
    });

    gate.release();
    let r1 = rx1
        .recv_timeout(Duration::from_secs(5))
        .expect("first restore thread hung");
    let r2 = rx2
        .recv_timeout(Duration::from_secs(5))
        .expect("second restore thread hung");
    t1.join().unwrap();
    t2.join().unwrap();

    let ok_count = [&r1, &r2].iter().filter(|r| r.is_ok()).count();
    assert_eq!(
        ok_count, 1,
        "exactly one restore wins; got {r1:?} and {r2:?}"
    );
    for r in [&r1, &r2] {
        if let Err(e) = r {
            assert_eq!(e.code, ErrorCode::InvalidState, "loser gets invalid_state");
        }
    }
    assert_eq!(
        runtime.session(sid).unwrap().export_messages(),
        history,
        "winner registered the restored session"
    );
    assert!(runtime.list_sessions().contains(&sid));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_session_round_trip_and_failures() {
    // 1. Create a session on the default store and run one turn to completion.
    let provider = ScriptedProvider::new("p");
    let runtime = Runtime::new(turn_config()).unwrap();
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(Vec::new());
    let sid = runtime
        .create_session(session_config(prof.clone()))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("first reply", 2, 3));
    session
        .submit(TurnInput {
            text: "first input".into(),
            images: Vec::new(),
        })
        .unwrap();
    let terminal = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(terminal.kind, EventKind::TurnCompleted(_)));
    let exported = session.export_messages();
    assert_eq!(exported.len(), 2);
    drop(pump);
    runtime.shutdown().unwrap();

    // 2. Fresh runtime with the same provider id imports the session with its preserved ID.
    let provider2 = ScriptedProvider::new("p");
    let runtime2 = Runtime::new(turn_config()).unwrap();
    runtime2.register_provider(provider2.clone()).unwrap();
    let imported = runtime2
        .import_session(sid, prof.clone(), exported.clone())
        .unwrap();
    assert_eq!(imported, sid);

    // 3. The imported session exposes the exported history and profile.
    let session2 = runtime2.session(sid).unwrap();
    assert_eq!(session2.export_messages(), exported);
    assert_eq!(session2.profile(), prof);

    // 4. `session.created` is the first event on the restored stream, with the imported profile.
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    let first = pump2.next(Duration::from_secs(3)).await;
    assert_eq!(first.seq, 1);
    match &first.kind {
        EventKind::SessionCreated(d) => {
            assert_eq!(d.session_id, sid);
            assert_eq!(d.profile, prof);
        }
        other => panic!("expected session.created, got {other:?}"),
    }

    // 5. A new turn's provider request carries the imported history then the new user input.
    provider2.push(text_items("second reply", 1, 1));
    session2
        .submit(TurnInput {
            text: "second input".into(),
            images: Vec::new(),
        })
        .unwrap();
    let terminal2 = wait_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert!(matches!(terminal2.kind, EventKind::TurnCompleted(_)));
    let requests = provider2.requests();
    assert_eq!(requests.len(), 1);
    let req_msgs = &requests[0].messages;
    assert_eq!(req_msgs.len(), exported.len() + 1);
    assert_eq!(&req_msgs[..exported.len()], exported.as_slice());
    assert_eq!(req_msgs.last().unwrap().text(), "second input");
    assert_eq!(session2.export_messages().len(), 4);

    // 6. Duplicate import of the same ID is rejected with invalid_state.
    assert_eq!(
        runtime2
            .import_session(sid, prof.clone(), exported.clone())
            .unwrap_err()
            .code,
        ErrorCode::InvalidState
    );

    // 7. Invalid history is rejected with invalid_argument and releases the reservation.
    let bad_id = SessionId::new(900).unwrap();
    let bad_history = vec![Message::assistant("orphan")];
    assert_eq!(
        runtime2
            .import_session(bad_id, prof.clone(), bad_history.clone())
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert_eq!(
        runtime2.session(bad_id).unwrap_err().code,
        ErrorCode::NotFound
    );
    // Reservation released: retry reports invalid history again, not "already being restored".
    assert_eq!(
        runtime2
            .import_session(bad_id, prof.clone(), bad_history)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );

    // High-water mark: creating a new session after importing ID N yields an ID > N.
    let new_sid = runtime2
        .create_session(session_config(prof.clone()))
        .unwrap();
    assert!(new_sid.get() > sid.get());
    drop(pump2);

    // 8. A custom-store runtime rejects import_session and points to restore_session.
    let custom = Runtime::with_store(turn_config(), Arc::new(TestStore::default())).unwrap();
    custom
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let err = custom
        .import_session(sid, prof, exported)
        .expect_err("custom store must reject import_session");
    assert_eq!(err.code, ErrorCode::InvalidState);
    assert!(
        err.message.contains("restore_session"),
        "message should point to restore_session, got {:?}",
        err.message
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_session_validates_context_budget() {
    let store = Arc::new(TestStore::default());
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let mut zero = profile("p", "m");
    zero.context_budget = Some(ContextBudget {
        max_input_tokens: 0,
    });
    let sid = SessionId::new(7).unwrap();
    store.put(sid, vec![Message::user("u"), Message::assistant("a")]);
    let err = runtime.restore_session(sid, zero.clone()).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert_eq!(
        err.message,
        "profile.context_budget.max_input_tokens must be a positive integer"
    );
    assert_eq!(store.load_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        runtime.session(sid).unwrap_err().code,
        ErrorCode::NotFound,
        "no partial session registered"
    );
    // The same validation rejects session creation before any task starts.
    let err = runtime
        .create_session(axiom_core::SessionConfig {
            profile: zero,
            initial_messages: Vec::new(),
        })
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(runtime.list_sessions().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restored_session_trims_without_rewriting_store() {
    let store = Arc::new(TestStore::default());
    let provider = ScriptedProvider::new("p");
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime.register_provider(provider.clone()).unwrap();
    let sid = SessionId::new(9).unwrap();
    let initial = vec![
        Message::user("u".repeat(1500)),
        Message::assistant("a".repeat(1500)),
        Message::user("v".repeat(1500)),
        Message::assistant("b".repeat(1500)),
        Message::user("new"),
        Message::assistant("new-a"),
    ];
    store.put(sid, initial.clone());
    let mut prof = profile("p", "m");
    prof.tools = Some(Vec::new());
    prof.context_budget = Some(ContextBudget {
        max_input_tokens: 50,
    });
    assert_eq!(runtime.restore_session(sid, prof).unwrap(), sid);
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: "now".into(),
            images: Vec::new(),
        })
        .unwrap();
    let terminal = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(terminal.kind, EventKind::TurnCompleted(_)));

    assert_eq!(
        provider.requests()[0].messages,
        vec![
            Message::user("new"),
            Message::assistant("new-a"),
            Message::user("now"),
        ]
    );
    let mut expected = initial;
    expected.push(Message::user("now"));
    expected.push(Message::assistant("ok"));
    assert_eq!(session.export_messages(), expected);
    {
        let appended = store.appended.lock().unwrap();
        assert_eq!(appended.len(), 1);
        assert_eq!(
            appended[0].1,
            vec![Message::user("now"), Message::assistant("ok")],
            "only the new staged turn is appended"
        );
    }
    assert_eq!(store.load(sid).await.unwrap(), expected);
    assert_eq!(store.append_calls.load(Ordering::SeqCst), 1);
}

fn b64_for(decoded_len: usize) -> String {
    let full = decoded_len / 3;
    let rem = decoded_len % 3;
    let mut out = String::with_capacity(full * 4 + if rem == 0 { 0 } else { 4 });
    for _ in 0..full {
        out.push_str("AAAA");
    }
    match rem {
        0 => {}
        1 => out.push_str("AA=="),
        _ => out.push_str("AAA="),
    }
    out
}

fn image_content(media_type: &str, decoded_len: usize, detail: Option<ImageDetail>) -> ContentPart {
    ContentPart::Image {
        source: ImageSource::Base64 {
            media_type: media_type.into(),
            data: b64_for(decoded_len),
        },
        detail,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_history_import_restore_and_invalid_image_rejected() {
    let provider = ScriptedProvider::new("p");
    let runtime = Runtime::new(turn_config()).unwrap();
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(Vec::new());
    let initial_image = ContentPart::Image {
        source: ImageSource::Base64 {
            media_type: "image/png".into(),
            data: "U0VOVElORUxfWFla".into(),
        },
        detail: Some(ImageDetail::Low),
    };
    let initial = vec![
        Message {
            role: Role::User,
            content: vec![ContentPart::text("hi"), initial_image.clone()],
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            anthropic_blocks: None,
        },
        Message::assistant("ok"),
    ];
    let sid = runtime
        .create_session(SessionConfig {
            profile: prof.clone(),
            initial_messages: initial.clone(),
        })
        .unwrap();
    let session = runtime.session(sid).unwrap();
    assert_eq!(session.export_messages(), initial);

    // Next turn replays the imported image history and stages a new image.
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("reply", 1, 1));
    let new_image = ImagePart::new(
        ImageSource::Base64 {
            media_type: "image/webp".into(),
            data: "AAAA".into(),
        },
        Some(ImageDetail::High),
    );
    session
        .submit(TurnInput {
            text: "more".into(),
            images: vec![new_image.clone()],
        })
        .unwrap();
    let terminal = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(terminal.kind, EventKind::TurnCompleted(_)));
    let requests = provider.requests();
    assert_eq!(requests[0].messages[0].content, initial[0].content);
    assert_eq!(
        requests[0].messages.last().unwrap().content,
        vec![
            ContentPart::text("more"),
            ContentPart::from(new_image.clone())
        ]
    );
    let exported = session.export_messages();
    assert_eq!(exported.len(), 4);
    assert_eq!(
        exported[2].content,
        vec![
            ContentPart::text("more"),
            ContentPart::from(new_image.clone())
        ]
    );
    drop(pump);
    runtime.shutdown().unwrap();

    // Fresh runtime imports the image-bearing history verbatim.
    let provider2 = ScriptedProvider::new("p");
    let runtime2 = Runtime::new(turn_config()).unwrap();
    runtime2.register_provider(provider2.clone()).unwrap();
    runtime2
        .import_session(sid, prof.clone(), exported.clone())
        .unwrap();
    let session2 = runtime2.session(sid).unwrap();
    assert_eq!(session2.export_messages(), exported);

    // Import rejects an image part in a disallowed role before exposing the session.
    let bad_id = SessionId::new(99).unwrap();
    let bad = vec![
        Message::user("hi"),
        Message {
            role: Role::Assistant,
            content: vec![initial_image],
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            anthropic_blocks: None,
        },
    ];
    assert_eq!(
        runtime2
            .import_session(bad_id, prof.clone(), bad)
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
    assert!(runtime2.session(bad_id).is_err());

    // Custom store restore validates image history identically: malformed base64 is rejected
    // with a constant error that does not echo the payload.
    let store = Arc::new(TestStore::default());
    let restore_id = SessionId::new(5).unwrap();
    let sentinel = "SENTINEL_NOT_BASE64!";
    store.put(
        restore_id,
        vec![
            Message {
                role: Role::User,
                content: vec![ContentPart::Image {
                    source: ImageSource::Base64 {
                        media_type: "image/png".into(),
                        data: sentinel.into(),
                    },
                    detail: None,
                }],
                tool_calls: Vec::new(),
                tool_call_id: None,
                name: None,
                anthropic_blocks: None,
            },
            Message::assistant("ok"),
        ],
    );
    let runtime3 = Runtime::with_store(turn_config(), store).unwrap();
    runtime3
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let err = runtime3.restore_session(restore_id, prof).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(!err.message.contains(sentinel));
    assert!(runtime3.session(restore_id).is_err());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_image_history_rejected_before_session_exposure() {
    let store = Arc::new(TestStore::default());
    let id = SessionId::new(7).unwrap();
    let five_mib = b64_for(MAX_IMAGE_BYTES);
    let mut history = Vec::new();
    for _ in 0..3 {
        history.push(Message {
            role: Role::User,
            content: (0..4)
                .map(|_| ContentPart::Image {
                    source: ImageSource::Base64 {
                        media_type: "image/png".into(),
                        data: five_mib.clone(),
                    },
                    detail: None,
                })
                .collect(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            name: None,
            anthropic_blocks: None,
        });
        history.push(Message::assistant("ok"));
    }
    let remainder = MAX_HISTORY_IMAGE_BYTES - 3 * MAX_MESSAGE_IMAGE_BYTES;
    history.push(Message {
        role: Role::User,
        content: vec![image_content("image/png", remainder + 1, None)],
        tool_calls: Vec::new(),
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    });
    history.push(Message::assistant("ok"));
    store.put(id, history);
    let runtime = Runtime::with_store(turn_config(), store).unwrap();
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let err = runtime.restore_session(id, profile("p", "m")).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_IMAGE_BYTES"));
    assert!(runtime.session(id).is_err(), "session must not be exposed");
}

fn oversized_history() -> Vec<Message> {
    vec![
        Message::user("a".repeat(MAX_HISTORY_BYTES)),
        Message::assistant("ok"),
    ]
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_session_rejects_oversized_stored_history() {
    let store = Arc::new(TestStore::default());
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let prof = profile("p", "m");
    let id = SessionId::new(61).unwrap();
    store.put(id, oversized_history());
    let err = runtime.restore_session(id, prof.clone()).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"), "{err:?}");
    assert_eq!(
        runtime.session(id).unwrap_err().code,
        ErrorCode::NotFound,
        "oversized session must not be exposed"
    );
    // Reservation released: retry reports the size error again, not "already being restored".
    let err = runtime.restore_session(id, prof.clone()).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"), "{err:?}");

    // A small valid stored history still restores.
    let ok_id = SessionId::new(62).unwrap();
    store.put(ok_id, vec![Message::user("hi"), Message::assistant("ok")]);
    assert_eq!(runtime.restore_session(ok_id, prof).unwrap(), ok_id);
    assert_eq!(runtime.session(ok_id).unwrap().export_messages().len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn import_session_rejects_oversized_history() {
    let runtime = Runtime::new(turn_config()).unwrap();
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let prof = profile("p", "m");
    let id = SessionId::new(901).unwrap();
    let err = runtime
        .import_session(id, prof.clone(), oversized_history())
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"), "{err:?}");
    assert_eq!(runtime.session(id).unwrap_err().code, ErrorCode::NotFound);
    // Reservation released: retry reports the size error again, not "already being restored".
    let err = runtime
        .import_session(id, prof.clone(), oversized_history())
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(err.message.contains("MAX_HISTORY_BYTES"), "{err:?}");
    // No store entry was written: restoring the same ID finds nothing in the memory store.
    assert_eq!(
        runtime.restore_session(id, prof.clone()).unwrap_err().code,
        ErrorCode::NotFound,
        "oversized import must not write the store"
    );

    // A small valid history still imports.
    let ok_id = SessionId::new(902).unwrap();
    assert_eq!(
        runtime
            .import_session(
                ok_id,
                prof,
                vec![Message::user("hi"), Message::assistant("ok")]
            )
            .unwrap(),
        ok_id
    );
    assert_eq!(runtime.session(ok_id).unwrap().export_messages().len(), 2);
}
