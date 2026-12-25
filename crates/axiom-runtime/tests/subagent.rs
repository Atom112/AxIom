mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::{EventKind, SubagentFinishedStatus};
use axiom_core::{
    AxiomError, ChatRequest, ChunkStream, ErrorCode, Provider, ProviderError, Result, Role,
    StreamChunk, Tool, ToolContext, ToolOutput, ToolProvider, ToolSpec, TurnContext, TurnInput,
};
use serde_json::json;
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

fn has_tool_message(req: &ChatRequest) -> bool {
    req.messages.iter().any(|m| m.role == Role::Tool)
}

fn spawn_call(task: &str, overrides: Option<serde_json::Value>) -> Vec<Item> {
    let mut args = json!({ "task": task });
    if let Some(overrides) = overrides {
        args["profile_overrides"] = overrides;
    }
    tool_items("call_1", "axiom_spawn_subagent", &args, 2, 1)
}

struct RuleProvider {
    id: String,
    // Test-only scripting closure; a type alias would not clarify anything here.
    #[allow(clippy::type_complexity)]
    rules: Box<dyn Fn(&ChatRequest) -> Vec<Item> + Send + Sync>,
}

#[async_trait]
impl Provider for RuleProvider {
    fn id(&self) -> &str {
        &self.id
    }
    async fn stream_chat(
        &self,
        req: ChatRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<ChunkStream, ProviderError> {
        let items = (self.rules)(&req);
        Ok(items_stream(items))
    }
}

struct GateProvider {
    id: String,
    gate: Gate,
    child_started: Arc<AtomicUsize>,
}

#[async_trait]
impl Provider for GateProvider {
    fn id(&self) -> &str {
        &self.id
    }
    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<ChunkStream, ProviderError> {
        if req.model == "child" {
            self.child_started.fetch_add(1, Ordering::SeqCst);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(ProviderError::new("cancelled")),
                _ = self.gate.wait() => Ok(items_stream(text_items("child-ok", 4, 2))),
            }
        } else if has_tool_message(&req) {
            Ok(items_stream(text_items("done", 5, 1)))
        } else {
            Ok(items_stream(spawn_call(
                "work",
                Some(json!({ "model": "child" })),
            )))
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn depth_three_allowed_and_fourth_layer_fails_without_child_session() {
    let provider = Arc::new(RuleProvider {
        id: "p".into(),
        rules: Box::new(|req| {
            if has_tool_message(req) {
                text_items("leaf", 1, 1)
            } else {
                spawn_call("spawn", None)
            }
        }),
    });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "spawn".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(5)).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(session.export_messages().last().unwrap().text(), "leaf");
    // Root + 3 descendants; the depth-4 spawn must not create a session.
    drop(pump);
    let ids = runtime.list_sessions();
    assert_eq!(ids.len(), 4, "expected root plus depth 1..=3 sessions");

    // Exactly one session (at depth 3) sees the depth limit tool failure.
    let mut depth_limit_failures = 0usize;
    let mut subagent_events = 0usize;
    for id in &ids {
        let s = runtime.session(*id).unwrap();
        let mut stream = s.subscribe(0).unwrap();
        let mut local = Vec::new();
        loop {
            let batch = tokio::time::timeout(Duration::from_secs(3), stream.next_batch())
                .await
                .unwrap()
                .unwrap();
            let mut done = false;
            for event in batch {
                let terminal = is_terminal(&event);
                if matches!(
                    &event.kind,
                    EventKind::ToolCompleted(d)
                        if d.output.is_error
                            && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidState
                            && d.output.error.as_ref().unwrap().message == "subagent_depth_limit"
                ) {
                    depth_limit_failures += 1;
                }
                if matches!(
                    event.kind,
                    EventKind::SubagentStarted(_) | EventKind::SubagentFinished(_)
                ) {
                    subagent_events += 1;
                }
                local.push(event);
                if terminal {
                    done = true;
                    break;
                }
            }
            if done {
                break;
            }
        }
    }
    assert_eq!(depth_limit_failures, 1);
    // Each of the 3 parents pairs started/finished; the depth-3 session has no successful spawn.
    assert_eq!(subagent_events, 6);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrency_limit_rejects_fifth_active_subagent_and_recovers_after_release() {
    let gate = Gate::new();
    let child_started = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(GateProvider {
        id: "p".into(),
        gate: gate.clone(),
        child_started: child_started.clone(),
    });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let mut parents = Vec::new();
    for _ in 0..4 {
        let sid = runtime
            .create_session(session_config(prof.clone()))
            .unwrap();
        let session = runtime.session(sid).unwrap();
        let pump = Pump::new(session.subscribe(0).unwrap());
        session
            .submit(TurnInput {
                text: "go".into(),
                images: Vec::new(),
            })
            .unwrap();
        parents.push((sid, session, pump));
    }
    // Wait for 4 children to be running and holding the 4 permits.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while child_started.load(Ordering::SeqCst) < 4 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "children did not start"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Fifth parent is rejected without creating a child session.
    let sid5 = runtime
        .create_session(session_config(prof.clone()))
        .unwrap();
    let session5 = runtime.session(sid5).unwrap();
    let mut pump5 = Pump::new(session5.subscribe(0).unwrap());
    let before_fifth = runtime.list_sessions();
    session5
        .submit(TurnInput {
            text: "fifth".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events5 = collect_terminal(&mut pump5, Duration::from_secs(3)).await;
    assert!(events5.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCompleted(d) if d.output.is_error
            && d.output.error.as_ref().unwrap().message == "subagent_concurrency_limit"
    )));
    assert!(matches!(
        events5.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(
        runtime.list_sessions().len(),
        before_fifth.len(),
        "no pseudo child session"
    );
    assert!(
        !events5
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentStarted(_)))
    );

    // Release permits: the active four complete, then a sixth parent can spawn.
    gate.release();
    for (_sid, _session, mut pump) in parents {
        let events = collect_terminal(&mut pump, Duration::from_secs(5)).await;
        assert!(matches!(
            events.last().unwrap().kind,
            EventKind::TurnCompleted(_)
        ));
    }
    let sid6 = runtime.create_session(session_config(prof)).unwrap();
    let session6 = runtime.session(sid6).unwrap();
    let mut pump6 = Pump::new(session6.subscribe(0).unwrap());
    session6
        .submit(TurnInput {
            text: "sixth".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events6 = collect_terminal(&mut pump6, Duration::from_secs(3)).await;
    assert!(events6.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCompleted(d) if !d.output.is_error && d.output.result == Some(json!("child-ok"))
    )));
    assert!(matches!(
        events6.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replacement_disable_override_expansion_and_child_history_isolation() {
    // Replacement after unregistering the built-in tool.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let replacement_spec = ToolSpec {
        name: "axiom_spawn_subagent".into(),
        description: "replacement".into(),
        parameters: json!({"type":"object"}),
    };
    runtime.unregister_tool("axiom_spawn_subagent").unwrap();
    let replacement = SimpleTool::new(replacement_spec, ToolOutput::success("replaced"));
    runtime.register_tool(replacement).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"x"}),
        1,
        1,
    ));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if !d.output.is_error && d.output.result == Some(json!("replaced")))));
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.kind, EventKind::SubagentStarted(_)))
    );
    assert_eq!(runtime.list_sessions().len(), 1);

    // Disabled via profile.tools = [].
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2.clone()).unwrap();
    let mut prof2 = profile("p2", "m");
    prof2.tools = Some(Vec::new());
    let sid2 = runtime2.create_session(session_config(prof2)).unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"x"}),
        1,
        1,
    ));
    provider2.push(text_items("done", 1, 1));
    session2
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert!(events2.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidArgument)));
    assert_eq!(runtime2.list_sessions().len(), 1);

    // Override expansion and unknown override fields are rejected without creating a child.
    let mut expanding_prof = profile("p2", "m");
    expanding_prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let sid3 = runtime2
        .create_session(session_config(expanding_prof))
        .unwrap();
    let session3 = runtime2.session(sid3).unwrap();
    let mut pump3 = Pump::new(session3.subscribe(0).unwrap());
    provider2.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"x","profile_overrides":{"model":"m2","tools":["axiom_spawn_subagent","echo"]}}),
        1,
        1,
    ));
    provider2.push(text_items("done", 1, 1));
    session3
        .submit(TurnInput {
            text: "expand".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events3 = collect_terminal(&mut pump3, Duration::from_secs(3)).await;
    assert!(events3.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidArgument)));
    assert_eq!(runtime2.list_sessions().len(), 2);

    let sid4 = runtime2
        .create_session(session_config(profile("p2", "m")))
        .unwrap();
    let session4 = runtime2.session(sid4).unwrap();
    let mut pump4 = Pump::new(session4.subscribe(0).unwrap());
    provider2.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"x","profile_overrides":{"provider_id":"evil"}}),
        1,
        1,
    ));
    provider2.push(text_items("done", 1, 1));
    session4
        .submit(TurnInput {
            text: "evil".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events4 = collect_terminal(&mut pump4, Duration::from_secs(3)).await;
    assert!(events4.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidArgument)));
    assert_eq!(runtime2.list_sessions().len(), 3);

    // Child history isolation and parent stream not mirroring child deltas.
    let provider5 = ScriptedProvider::new("p5");
    let runtime5 = runtime_with(turn_config());
    runtime5.register_provider(provider5.clone()).unwrap();
    let mut prof5 = profile("p5", "parent");
    prof5.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let sid5 = runtime5.create_session(session_config(prof5)).unwrap();
    let session5 = runtime5.session(sid5).unwrap();
    let mut pump5 = Pump::new(session5.subscribe(0).unwrap());
    provider5.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"child task"}),
        1,
        1,
    ));
    provider5.push(text_items("child reply", 2, 2));
    provider5.push(text_items("parent done", 1, 1));
    session5
        .submit(TurnInput {
            text: "parent question".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events5 = collect_terminal(&mut pump5, Duration::from_secs(3)).await;
    let requests = provider5.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[1].messages.len(),
        1,
        "child does not copy parent history"
    );
    assert_eq!(requests[1].messages[0].text(), "child task");
    assert_eq!(requests[2].messages.last().unwrap().role, Role::Tool);
    assert!(
        requests[2]
            .messages
            .last()
            .unwrap()
            .text()
            .contains("child reply")
    );
    let parent_deltas: Vec<String> = events5
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::TextDelta(d) => Some(d.delta.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        parent_deltas,
        vec!["parent done"],
        "parent stream must not mirror child deltas"
    );
    assert_eq!(
        events5
            .iter()
            .filter(|e| matches!(e.kind, EventKind::SubagentStarted(_)))
            .count(),
        1
    );
    let finished = events5.iter().find_map(|e| match &e.kind {
        EventKind::SubagentFinished(d) => Some(d.status),
        _ => None,
    });
    assert_eq!(finished, Some(SubagentFinishedStatus::Completed));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_cancel_cascades_child_cancel_does_not_cancel_parent_failure_propagates() {
    // Parent cancellation cascades into the child.
    let gate = Gate::new();
    let child_started = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(GateProvider {
        id: "p".into(),
        gate: gate.clone(),
        child_started: child_started.clone(),
    });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let sid = runtime
        .create_session(session_config(prof.clone()))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let turn = session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (mut events, started) = pump
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::SubagentStarted(_))
        })
        .await;
    let child_sid = match &started.kind {
        EventKind::SubagentStarted(d) => d.child_session_id,
        _ => unreachable!(),
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while child_started.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    session.cancel(turn).unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Cancelled)));
    assert!(events.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error && d.output.error.as_ref().unwrap().code == ErrorCode::Cancelled)));
    assert!(session.export_messages().is_empty());
    // Child turn reaches turn.cancelled in its own stream.
    let child = runtime.session(child_sid).unwrap();
    let mut child_stream = child.subscribe(0).unwrap();
    let mut child_terminal = None;
    loop {
        let batch = tokio::time::timeout(Duration::from_secs(3), child_stream.next_batch())
            .await
            .unwrap()
            .unwrap();
        let mut done = false;
        for event in batch {
            if is_terminal(&event) {
                child_terminal = Some(event);
                done = true;
                break;
            }
        }
        if done {
            break;
        }
    }
    assert!(matches!(
        child_terminal.unwrap().kind,
        EventKind::TurnCancelled(_)
    ));

    // Child cancellation does not cancel the parent.
    let gate2 = Gate::new();
    let child_started2 = Arc::new(AtomicUsize::new(0));
    let provider2 = Arc::new(GateProvider {
        id: "p".into(),
        gate: gate2.clone(),
        child_started: child_started2.clone(),
    });
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2).unwrap();
    let sid2 = runtime2
        .create_session(session_config(prof.clone()))
        .unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    session2
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (_prefix, started2) = pump2
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::SubagentStarted(_))
        })
        .await;
    let child_sid2 = match &started2.kind {
        EventKind::SubagentStarted(d) => d.child_session_id,
        _ => unreachable!(),
    };
    let child_session2 = runtime2.session(child_sid2).unwrap();
    let mut child_pump2 = Pump::new(child_session2.subscribe(0).unwrap());
    let child_turn = loop {
        let event = child_pump2.next(Duration::from_secs(3)).await;
        if let EventKind::TurnStarted(d) = &event.kind {
            break d.turn_id;
        }
    };
    child_session2.cancel(child_turn).unwrap();
    // Drain child to terminal.
    loop {
        let event = child_pump2.next(Duration::from_secs(3)).await;
        if is_terminal(&event) {
            break;
        }
    }
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert!(matches!(
        events2.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert!(events2.iter().any(|e| matches!(&e.kind, EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Cancelled)));
    assert!(events2.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error && d.output.error.as_ref().unwrap().code == ErrorCode::Cancelled)));
    assert_eq!(session2.export_messages().last().unwrap().text(), "done");

    // Child provider failure propagates as a failed subagent tool and parent continues.
    let provider3 = Arc::new(RuleProvider {
        id: "p".into(),
        rules: Box::new(|req| {
            if req.model == "child" {
                error_items(ProviderError::http(500, "child boom"))
            } else if has_tool_message(req) {
                text_items("parent handled", 1, 1)
            } else {
                spawn_call("work", Some(json!({"model":"child"})))
            }
        }),
    });
    let runtime3 = runtime_with(turn_config());
    runtime3.register_provider(provider3).unwrap();
    let sid3 = runtime3
        .create_session(session_config(profile("p", "parent")))
        .unwrap();
    let session3 = runtime3.session(sid3).unwrap();
    let mut pump3 = Pump::new(session3.subscribe(0).unwrap());
    session3
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events3 = collect_terminal(&mut pump3, Duration::from_secs(3)).await;
    assert!(events3.iter().any(|e| matches!(&e.kind, EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Failed)));
    assert!(events3.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error && d.output.error.as_ref().unwrap().code == ErrorCode::ProviderError)));
    assert!(matches!(
        events3.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(
        session3.export_messages().last().unwrap().text(),
        "parent handled"
    );
    let _ = AxiomError::internal("x");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_stream_backpressure_resumes_after_subscription() {
    let mut cfg = turn_config();
    cfg.event_capacity = 2;
    let child_calls = Arc::new(AtomicUsize::new(0));
    let calls = child_calls.clone();
    let provider = Arc::new(RuleProvider {
        id: "p".into(),
        rules: Box::new(move |req| {
            if req.model == "child" {
                calls.fetch_add(1, Ordering::SeqCst);
                text_items("child done", 1, 1)
            } else if has_tool_message(req) {
                text_items("parent done", 1, 1)
            } else {
                spawn_call("work", Some(json!({"model":"child"})))
            }
        }),
    });
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider).unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut parent_pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (_prefix, started) = parent_pump
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::SubagentStarted(_))
        })
        .await;
    let child_sid = match &started.kind {
        EventKind::SubagentStarted(d) => d.child_session_id,
        _ => unreachable!(),
    };
    // Child bus capacity 2 fills with session.created + turn.started, pausing before its provider call.
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(
        child_calls.load(Ordering::SeqCst),
        0,
        "unsubscribed child must pause"
    );
    let child = runtime.session(child_sid).unwrap();
    let mut child_pump = Pump::new(child.subscribe(0).unwrap());
    loop {
        let event = child_pump.next(Duration::from_secs(3)).await;
        if is_terminal(&event) {
            break;
        }
    }
    assert_eq!(child_calls.load(Ordering::SeqCst), 1);
    let events = collect_terminal(&mut parent_pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(
        session.export_messages().last().unwrap().text(),
        "parent done"
    );
}

struct OneDynamicToolProvider {
    tool: Arc<dyn Tool>,
}

#[async_trait]
impl ToolProvider for OneDynamicToolProvider {
    async fn tools(&self, _ctx: &TurnContext) -> Result<Vec<Arc<dyn Tool>>> {
        Ok(vec![self.tool.clone()])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn override_can_name_dynamic_tool_when_parent_tools_none() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let dyn_spec = ToolSpec {
        name: "dyn_tool".into(),
        description: "dynamic".into(),
        parameters: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
    };
    runtime
        .register_tool_provider(Arc::new(OneDynamicToolProvider {
            tool: SimpleTool::new(dyn_spec, ToolOutput::success("dynamic-result")),
        }))
        .unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "parent")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"x","profile_overrides":{"tools":["dyn_tool"]}}),
        1,
        1,
    ));
    provider.push(text_items("child done", 2, 2));
    provider.push(text_items("parent done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert!(events.iter().any(
        |e| matches!(&e.kind, EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Completed)
    ));
    assert!(
        !events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d)
            if d.output.is_error
                && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidArgument))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn failed_started_emission_discards_child_session() {
    let mut cfg = turn_config();
    cfg.event_capacity = 4;
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    provider.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"x"}),
        1,
        1,
    ));
    let turn = session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    // The parent's 4-slot bus fills with session.created/turn.started/iteration.started/
    // message.completed, so subagent.started is pending when cancelled.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while runtime.list_sessions().len() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "child session was not created"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    session.cancel(turn).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    let sessions = runtime.list_sessions();
    assert_eq!(sessions.len(), 1, "failed-start child must be discarded");
    assert!(sessions.contains(&sid));
}

struct GatePanicTool {
    spec: ToolSpec,
    gate: Gate,
}

#[async_trait]
impl Tool for GatePanicTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn call(
        &self,
        _args: serde_json::Value,
        _ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, AxiomError> {
        self.gate.wait().await;
        panic!("panic tool triggered");
    }
}

struct PanicParentProvider {
    id: String,
    child_gate: Gate,
    child_started: Arc<AtomicUsize>,
}

#[async_trait]
impl Provider for PanicParentProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<ChunkStream, ProviderError> {
        if req.model == "child" {
            self.child_started.fetch_add(1, Ordering::SeqCst);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(ProviderError::new("cancelled")),
                _ = self.child_gate.wait() => Ok(items_stream(text_items("child-ok", 4, 2))),
            }
        } else if has_tool_message(&req) {
            Ok(items_stream(text_items("done", 5, 1)))
        } else {
            let spawn_args = serde_json::to_string(
                &json!({"task":"work","profile_overrides":{"model":"child"}}),
            )
            .unwrap();
            let panic_args = serde_json::to_string(&json!({})).unwrap();
            Ok(items_stream(vec![
                Ok(StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("call_1".into()),
                    name: Some("axiom_spawn_subagent".into()),
                    arguments_delta: spawn_args,
                }),
                Ok(StreamChunk::ToolCallDelta {
                    index: 1,
                    id: Some("call_2".into()),
                    name: Some("panic_tool".into()),
                    arguments_delta: panic_args,
                }),
                Ok(StreamChunk::Usage {
                    usage: axiom_core::Usage::default(),
                }),
                Ok(StreamChunk::Finish {
                    reason: axiom_core::FinishReason::ToolCalls,
                }),
            ]))
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parent_panic_emits_subagent_finished_before_turn_failed() {
    let panic_gate = Gate::new();
    let child_gate = Gate::new();
    let child_started = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(PanicParentProvider {
        id: "p".into(),
        child_gate: child_gate.clone(),
        child_started: child_started.clone(),
    });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    runtime
        .register_tool(Arc::new(GatePanicTool {
            spec: ToolSpec {
                name: "panic_tool".into(),
                description: "panics".into(),
                parameters: json!({"type":"object"}),
            },
            gate: panic_gate.clone(),
        }))
        .unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into(), "panic_tool".into()]);
    prof.tool_concurrency = 2;
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (mut events, _started) = pump
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::SubagentStarted(_))
        })
        .await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while child_started.load(Ordering::SeqCst) < 1 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "child provider never started"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic_gate.release();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let done = matches!(event.kind, EventKind::TurnFailed(_));
        events.push(event);
        if done {
            break;
        }
    }
    let finished_idx = events
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Failed
            )
        })
        .expect("subagent.finished(Failed) before turn.failed");
    let failed_idx = events
        .iter()
        .position(|e| matches!(e.kind, EventKind::TurnFailed(_)))
        .unwrap();
    assert!(finished_idx < failed_idx);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::SubagentStarted(_)))
            .count(),
        1
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(
                &e.kind,
                EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Failed
            ))
            .count(),
        1
    );
}

/// A child that keeps requesting tool calls past its iteration cap finishes with
/// `MaxIterations`, which the parent observes as `subagent.finished(status=failed)` plus a
/// `tool.completed` failure carrying `invalid_state` / `subagent_max_iterations`.
///
/// Profile sharing constraint: the child inherits the parent's `max_iterations` and overrides
/// cannot change it, so the cap must be high enough for the parent to finish its own post-tool
/// iteration. With `max_iterations = 2` the parent completes via "handled" on iteration 2,
/// while the child — whose every provider round returns tool calls — hits the cap at the end
/// of iteration 2 (2 >= 2) and never gets a third request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_max_iterations_fails_with_subagent_max_iterations() {
    let child_requests = Arc::new(AtomicUsize::new(0));
    let counter = child_requests.clone();
    let provider = Arc::new(RuleProvider {
        id: "p".into(),
        rules: Box::new(move |req| {
            if req.model == "child" {
                counter.fetch_add(1, Ordering::SeqCst);
                // The child always wants another tool round; it can never finish.
                tool_items("call_1", "echo", &json!({ "text": "again" }), 1, 1)
            } else if has_tool_message(req) {
                // Parent after the subagent tool result: reply with plain text and complete.
                text_items("handled", 1, 1)
            } else {
                // Parent's first request: spawn the child.
                spawn_call("endless", Some(json!({ "model": "child" })))
            }
        }),
    });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    // "echo" must exist so the child's tool phase can execute its requested call.
    runtime.register_tool(SimpleTool::echo_success()).unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into(), "echo".into()]);
    prof.max_iterations = 2;
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "delegate".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(5)).await;

    let finished_index = events
        .iter()
        .position(|e| matches!(&e.kind, EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Failed))
        .expect("subagent.finished(failed) on the parent stream");
    let tool_error_index = events
        .iter()
        .position(|e| {
            matches!(
                &e.kind,
                EventKind::ToolCompleted(d)
                    if d.output.is_error
                        && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidState
                        && d.output.error.as_ref().unwrap().message == "subagent_max_iterations"
            )
        })
        .expect("tool.completed with subagent_max_iterations failure");
    assert!(
        finished_index < tool_error_index,
        "subagent.finished(failed) precedes its tool.completed failure"
    );
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "parent turn still completes"
    );
    assert_eq!(
        session.export_messages().last().unwrap().text(),
        "handled",
        "parent history ends with its own final reply"
    );

    // The child consumed exactly its two inherited iterations: both returned tool calls, and
    // the cap check (2 >= 2) ended the turn without granting a third provider request.
    assert_eq!(
        child_requests.load(Ordering::SeqCst),
        2,
        "child stops at its inherited iteration cap"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancel_subagent_invocation_cancels_child_only() {
    let gate = Gate::new();
    let child_started = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(GateProvider {
        id: "p".into(),
        gate: gate.clone(),
        child_started: child_started.clone(),
    });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let (mut events, started) = pump
        .next_where(Duration::from_secs(3), |e| {
            matches!(e.kind, EventKind::SubagentStarted(_))
        })
        .await;
    let (invocation_id, child_sid) = match &started.kind {
        EventKind::SubagentStarted(d) => (d.invocation_id, d.child_session_id),
        _ => unreachable!(),
    };
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while child_started.load(Ordering::SeqCst) < 1 {
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    session.cancel_invocation(invocation_id).unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::SubagentFinished(d)
            if d.invocation_id == invocation_id && d.status == SubagentFinishedStatus::Cancelled
    )));
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCompleted(d)
            if d.invocation_id == invocation_id
                && d.output.is_error
                && d.output.error.as_ref().unwrap().code == ErrorCode::Cancelled
    )));
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "parent turn continues and completes"
    );
    assert_eq!(session.export_messages().last().unwrap().text(), "done");
    let child = runtime.session(child_sid).unwrap();
    let mut child_stream = child.subscribe(0).unwrap();
    let mut child_terminal = None;
    loop {
        let batch = tokio::time::timeout(Duration::from_secs(3), child_stream.next_batch())
            .await
            .unwrap()
            .unwrap();
        let mut done = false;
        for event in batch {
            if is_terminal(&event) {
                child_terminal = Some(event);
                done = true;
                break;
            }
        }
        if done {
            break;
        }
    }
    assert!(matches!(
        child_terminal.unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
}
