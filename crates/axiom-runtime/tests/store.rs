mod support;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::EventKind;
use axiom_core::{
    AxiomError, ErrorCode, Message, Result, SessionId, SessionStore, ToolOutput, TurnInput,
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
        self.data
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| AxiomError::not_found("missing session"))
    }

    async fn append(&self, id: SessionId, msgs: &[Message]) -> Result<()> {
        self.append_calls.fetch_add(1, Ordering::SeqCst);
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

async fn wait_terminal(pump: &mut Pump, timeout: Duration) -> axiom_core::Event {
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
) -> axiom_core::Event {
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
                text: "after".into()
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
