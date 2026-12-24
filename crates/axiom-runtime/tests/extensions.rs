mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::EventKind;
use axiom_core::{
    AxiomError, ChatRequest, ErrorCode, IterationContext, Message, PromptSource, Result, Tool,
    ToolCall, ToolContext, ToolOutput, ToolProvider, ToolSpec, TurnContext, TurnHook, TurnInput,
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

struct TestPromptSource {
    contributions: Arc<AtomicUsize>,
    messages: Vec<Message>,
}

#[async_trait]
impl PromptSource for TestPromptSource {
    async fn contribute(&self, _ctx: &TurnContext) -> Result<Vec<Message>> {
        self.contributions.fetch_add(1, Ordering::SeqCst);
        Ok(self.messages.clone())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn prompt_fragments_once_per_turn_not_persisted() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let contributions = Arc::new(AtomicUsize::new(0));
    runtime
        .register_prompt_source(Arc::new(TestPromptSource {
            contributions: contributions.clone(),
            messages: vec![Message::system("SYS-FRAG"), Message::user("USER-FRAG")],
        }))
        .unwrap();
    let mut prof = profile("p", "m");
    prof.system_prompt = "PROFILE-SYS".into();
    prof.tools = Some(vec!["echo".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text":"x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(data) = &event.kind {
            runtime
                .complete_tool(data.invocation_id, ToolOutput::success("ok"))
                .unwrap();
        }
        if is_terminal(&event) {
            break;
        }
    }
    assert_eq!(
        contributions.load(Ordering::SeqCst),
        1,
        "contribute once per turn"
    );
    assert_eq!(provider.request_count(), 2);
    let req1 = &provider.requests()[0];
    let texts = |req: &ChatRequest| -> Vec<(axiom_core::Role, String)> {
        req.messages.iter().map(|m| (m.role, m.text())).collect()
    };
    assert_eq!(
        texts(req1),
        vec![
            (axiom_core::Role::System, "PROFILE-SYS".into()),
            (axiom_core::Role::System, "SYS-FRAG".into()),
            (axiom_core::Role::User, "USER-FRAG".into()),
            (axiom_core::Role::User, "go".into()),
        ]
    );
    let req2 = &provider.requests()[1];
    let t2 = texts(req2);
    // Temporary fragments appear again on iteration 2 before staged messages.
    assert_eq!(t2[0], (axiom_core::Role::System, "PROFILE-SYS".into()));
    assert_eq!(t2[1], (axiom_core::Role::System, "SYS-FRAG".into()));
    assert_eq!(t2[2], (axiom_core::Role::User, "USER-FRAG".into()));
    // Export keeps only committed turn messages (no profile system prompt or temp fragments).
    let exported = session.export_messages();
    let exported_text = serde_json::to_string(&exported).unwrap();
    assert!(!exported_text.contains("SYS-FRAG"));
    assert!(!exported_text.contains("USER-FRAG"));
    assert!(!exported_text.contains("PROFILE-SYS"));
    assert_eq!(exported[0].text(), "go");
    assert_eq!(exported.last().unwrap().text(), "done");
}

fn turn_hook(
    log: Arc<Mutex<Vec<String>>>,
    name: &'static str,
    on_tool: impl Fn(&mut ToolCall) -> Option<ToolOutput> + Send + Sync + 'static,
) -> Arc<dyn TurnHook> {
    struct Hook {
        log: Arc<Mutex<Vec<String>>>,
        name: &'static str,
        // Test-only hook closure; a type alias would not clarify anything here.
        #[allow(clippy::type_complexity)]
        on_tool: Box<dyn Fn(&mut ToolCall) -> Option<ToolOutput> + Send + Sync>,
    }
    #[async_trait]
    impl TurnHook for Hook {
        async fn before_iteration(
            &self,
            _ctx: &IterationContext,
            req: &mut ChatRequest,
        ) -> Result<()> {
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:before", self.name));
            if self.name == "h1" {
                req.params.temperature = Some(0.25);
            }
            Ok(())
        }
        async fn on_tool_call(
            &self,
            _ctx: &ToolContext,
            call: &mut ToolCall,
        ) -> Result<Option<ToolOutput>> {
            self.log.lock().unwrap().push(format!("{}:tool", self.name));
            Ok((self.on_tool)(call))
        }
        async fn after_iteration(
            &self,
            _ctx: &IterationContext,
            messages: &[Message],
        ) -> Result<()> {
            self.log
                .lock()
                .unwrap()
                .push(format!("{}:after:{}", self.name, messages.len()));
            Ok(())
        }
    }
    Arc::new(Hook {
        log,
        name,
        on_tool: Box::new(on_tool),
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_order_argument_edit_short_circuit_and_errors() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let echo = SimpleTool::echo_success();
    runtime.register_tool(echo.clone()).unwrap();
    let log = Arc::new(Mutex::new(Vec::new()));
    runtime
        .register_turn_hook(turn_hook(log.clone(), "h1", |call| {
            call.arguments = json!({"text": "MODIFIED"});
            None
        }))
        .unwrap();
    runtime
        .register_turn_hook(turn_hook(log.clone(), "h2", |_call| {
            Some(ToolOutput::success("short-circuit"))
        }))
        .unwrap();
    runtime
        .register_turn_hook(turn_hook(log.clone(), "h3", |_call| {
            panic!("h3 must not be called after short-circuit");
        }))
        .unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text":"orig"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    let completed: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) => Some(d.output.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(completed, vec![ToolOutput::success("short-circuit")]);
    assert!(
        echo.calls.lock().unwrap().is_empty(),
        "host tool must not be invoked"
    );
    assert_eq!(provider.requests()[0].params.temperature, Some(0.25));
    let entries = log.lock().unwrap().clone();
    // before hooks: h1,h2,h3 in order for two iterations; on_tool stops after h2; after hooks all.
    assert_eq!(entries[0..3], ["h1:before", "h2:before", "h3:before"]);
    let tool_pos = entries.iter().position(|e| e == "h1:tool").unwrap();
    assert_eq!(
        &entries[tool_pos..tool_pos + 3],
        ["h1:tool", "h2:tool", "h1:after:2"]
    );
    assert!(!entries.iter().any(|e| e == "h3:tool"));
    assert!(
        entries
            .iter()
            .filter(|e| e.starts_with("h3:after:"))
            .count()
            == 2
    );

    // Argument modification without short-circuit reaches the tool.
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2.clone()).unwrap();
    let echo2 = SimpleTool::echo_success();
    runtime2.register_tool(echo2.clone()).unwrap();
    let log2 = Arc::new(Mutex::new(Vec::new()));
    runtime2
        .register_turn_hook(turn_hook(log2, "m1", |call| {
            call.arguments = json!({"text": "CHANGED"});
            None
        }))
        .unwrap();
    let mut prof2 = profile("p2", "m");
    prof2.tools = Some(vec!["echo".into()]);
    let sid2 = runtime2
        .create_session(session_config(prof2.clone()))
        .unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(tool_items("call_1", "echo", &json!({"text":"orig"}), 1, 1));
    provider2.push(text_items("done", 1, 1));
    session2
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert_eq!(
        *echo2.calls.lock().unwrap(),
        vec![json!({"text":"CHANGED"})]
    );
    let tool_msg = session2
        .export_messages()
        .into_iter()
        .find(|m| m.role == axiom_core::Role::Tool)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<ToolOutput>(&tool_msg.text()).unwrap(),
        ToolOutput::success("ok")
    );

    // Invalid modification becomes a failure ToolOutput and the host tool is not invoked.
    let provider3 = ScriptedProvider::new("p3");
    let runtime3 = runtime_with(turn_config());
    runtime3.register_provider(provider3.clone()).unwrap();
    let echo3 = SimpleTool::echo_success();
    runtime3.register_tool(echo3.clone()).unwrap();
    runtime3
        .register_turn_hook(turn_hook(Arc::new(Mutex::new(Vec::new())), "x1", |call| {
            call.arguments = json!({"text": 5});
            None
        }))
        .unwrap();
    let mut prof3 = profile("p3", "m");
    prof3.tools = Some(vec!["echo".into()]);
    let sid3 = runtime3
        .create_session(session_config(prof3.clone()))
        .unwrap();
    let session3 = runtime3.session(sid3).unwrap();
    let mut pump3 = Pump::new(session3.subscribe(0).unwrap());
    provider3.push(tool_items("call_1", "echo", &json!({"text":"orig"}), 1, 1));
    provider3.push(text_items("done", 1, 1));
    session3
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events3 = collect_terminal(&mut pump3, Duration::from_secs(3)).await;
    assert!(echo3.calls.lock().unwrap().is_empty());
    assert!(events3.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.error.as_ref().unwrap().code == ErrorCode::InvalidArgument)));

    // Hook returning an error terminates the turn and discards staged history.
    struct ErrHook;
    #[async_trait]
    impl TurnHook for ErrHook {
        async fn before_iteration(
            &self,
            _ctx: &IterationContext,
            _req: &mut ChatRequest,
        ) -> Result<()> {
            Err(AxiomError::invalid_state("hook rejected"))
        }
        async fn on_tool_call(
            &self,
            _ctx: &ToolContext,
            _call: &mut ToolCall,
        ) -> Result<Option<ToolOutput>> {
            Ok(None)
        }
        async fn after_iteration(
            &self,
            _ctx: &IterationContext,
            _messages: &[Message],
        ) -> Result<()> {
            Ok(())
        }
    }
    let provider4 = ScriptedProvider::new("p4");
    let runtime4 = runtime_with(turn_config());
    runtime4.register_provider(provider4.clone()).unwrap();
    runtime4.register_turn_hook(Arc::new(ErrHook)).unwrap();
    let sid4 = runtime4
        .create_session(session_config(profile("p4", "m")))
        .unwrap();
    let session4 = runtime4.session(sid4).unwrap();
    let mut pump4 = Pump::new(session4.subscribe(0).unwrap());
    session4
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events4 = collect_terminal(&mut pump4, Duration::from_secs(3)).await;
    match &events4.last().unwrap().kind {
        EventKind::TurnFailed(d) => {
            assert_eq!(d.error.code, ErrorCode::InvalidState);
            assert_eq!(d.error.message, "hook rejected");
        }
        other => panic!("unexpected {other:?}"),
    }
    assert!(session4.export_messages().is_empty());
    assert_eq!(provider4.request_count(), 0);
}

struct DynProvider {
    tools: Mutex<Vec<Arc<dyn Tool>>>,
    fail: bool,
}

#[async_trait]
impl ToolProvider for DynProvider {
    async fn tools(&self, _ctx: &TurnContext) -> Result<Vec<Arc<dyn Tool>>> {
        if self.fail {
            return Err(AxiomError::invalid_state("provider unavailable"));
        }
        Ok(self.tools.lock().unwrap().clone())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dynamic_tools_conflicts_execution_and_invalid_prompt_fragments() {
    // Conflict with static tool name fails the turn.
    let runtime = runtime_with(turn_config());
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    runtime
        .register_tool_provider(Arc::new(DynProvider {
            tools: Mutex::new(vec![SimpleTool::new(
                echo_spec(),
                ToolOutput::success("dyn"),
            )]),
            fail: false,
        }))
        .unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    match &events.last().unwrap().kind {
        EventKind::TurnFailed(d) => assert_eq!(d.error.code, ErrorCode::InvalidArgument),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(provider.request_count(), 0);

    // Dynamic tool executes when unique.
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2.clone()).unwrap();
    let dyn_spec = ToolSpec {
        name: "dyn_tool".into(),
        description: "dynamic".into(),
        parameters: json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}),
    };
    runtime2
        .register_tool_provider(Arc::new(DynProvider {
            tools: Mutex::new(vec![SimpleTool::new(
                dyn_spec,
                ToolOutput::success("dynamic-result"),
            )]),
            fail: false,
        }))
        .unwrap();
    let mut prof = profile("p2", "m");
    prof.tools = Some(vec!["dyn_tool".into()]);
    let sid2 = runtime2.create_session(session_config(prof)).unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(tool_items("call_1", "dyn_tool", &json!({"text":"x"}), 1, 1));
    provider2.push(text_items("done", 1, 1));
    session2
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert!(events2.iter().any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if !d.output.is_error && d.output.result == Some(json!("dynamic-result")))));
    assert_eq!(session2.export_messages().last().unwrap().text(), "done");

    // ToolProvider error terminates the turn.
    let provider3 = ScriptedProvider::new("p3");
    let runtime3 = runtime_with(turn_config());
    runtime3.register_provider(provider3.clone()).unwrap();
    runtime3
        .register_tool_provider(Arc::new(DynProvider {
            tools: Mutex::new(Vec::new()),
            fail: true,
        }))
        .unwrap();
    let sid3 = runtime3
        .create_session(session_config(profile("p3", "m")))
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
    assert!(
        matches!(&events3.last().unwrap().kind, EventKind::TurnFailed(d) if d.error.message == "provider unavailable")
    );

    // Invalid prompt fragment role fails the turn before any provider call.
    struct BadPrompt;
    #[async_trait]
    impl PromptSource for BadPrompt {
        async fn contribute(&self, _ctx: &TurnContext) -> Result<Vec<Message>> {
            Ok(vec![Message::assistant("not allowed")])
        }
    }
    let provider4 = ScriptedProvider::new("p4");
    let runtime4 = runtime_with(turn_config());
    runtime4.register_provider(provider4.clone()).unwrap();
    runtime4
        .register_prompt_source(Arc::new(BadPrompt))
        .unwrap();
    let sid4 = runtime4
        .create_session(session_config(profile("p4", "m")))
        .unwrap();
    let session4 = runtime4.session(sid4).unwrap();
    let mut pump4 = Pump::new(session4.subscribe(0).unwrap());
    session4
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events4 = collect_terminal(&mut pump4, Duration::from_secs(3)).await;
    assert!(
        matches!(&events4.last().unwrap().kind, EventKind::TurnFailed(d) if d.error.code == ErrorCode::InvalidArgument)
    );
    assert_eq!(provider4.request_count(), 0);

    // before_iteration may filter tools but may not add unauthorized tools.
    struct AddToolHook;
    #[async_trait]
    impl TurnHook for AddToolHook {
        async fn before_iteration(
            &self,
            _ctx: &IterationContext,
            req: &mut ChatRequest,
        ) -> Result<()> {
            req.tools.push(echo_spec());
            Ok(())
        }
        async fn on_tool_call(
            &self,
            _ctx: &ToolContext,
            _call: &mut ToolCall,
        ) -> Result<Option<ToolOutput>> {
            Ok(None)
        }
        async fn after_iteration(
            &self,
            _ctx: &IterationContext,
            _messages: &[Message],
        ) -> Result<()> {
            Ok(())
        }
    }
    let provider5 = ScriptedProvider::new("p5");
    let runtime5 = runtime_with(turn_config());
    runtime5.register_provider(provider5.clone()).unwrap();
    runtime5.register_turn_hook(Arc::new(AddToolHook)).unwrap();
    let mut prof5 = profile("p5", "m");
    prof5.tools = Some(Vec::new());
    let sid5 = runtime5.create_session(session_config(prof5)).unwrap();
    let session5 = runtime5.session(sid5).unwrap();
    let mut pump5 = Pump::new(session5.subscribe(0).unwrap());
    session5
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events5 = collect_terminal(&mut pump5, Duration::from_secs(3)).await;
    assert!(
        matches!(&events5.last().unwrap().kind, EventKind::TurnFailed(d) if d.error.code == ErrorCode::InvalidArgument)
    );
    assert_eq!(provider5.request_count(), 0);
    let _ = json!({});
}

struct GrowRequestHook;

#[async_trait]
impl TurnHook for GrowRequestHook {
    async fn before_iteration(&self, _ctx: &IterationContext, req: &mut ChatRequest) -> Result<()> {
        req.messages.push(Message::user("x".repeat(2000)));
        Ok(())
    }

    async fn on_tool_call(
        &self,
        _ctx: &ToolContext,
        _call: &mut ToolCall,
    ) -> Result<Option<ToolOutput>> {
        Ok(None)
    }

    async fn after_iteration(&self, _ctx: &IterationContext, _messages: &[Message]) -> Result<()> {
        Ok(())
    }
}

struct ClearToolsHook;

#[async_trait]
impl TurnHook for ClearToolsHook {
    async fn before_iteration(&self, _ctx: &IterationContext, req: &mut ChatRequest) -> Result<()> {
        req.tools.clear();
        Ok(())
    }

    async fn on_tool_call(
        &self,
        _ctx: &ToolContext,
        _call: &mut ToolCall,
    ) -> Result<Option<ToolOutput>> {
        Ok(None)
    }

    async fn after_iteration(&self, _ctx: &IterationContext, _messages: &[Message]) -> Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_cannot_exceed_context_budget() {
    // A hook that grows the request over budget fails the turn before any provider request.
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_turn_hook(Arc::new(GrowRequestHook))
        .unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(Vec::new());
    prof.context_budget = Some(axiom_core::ContextBudget {
        max_input_tokens: 100,
    });
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    match &events.last().unwrap().kind {
        EventKind::TurnFailed(d) => {
            assert_eq!(d.error.code, ErrorCode::InvalidArgument);
            assert_eq!(d.error.message, "context_budget_exceeded");
        }
        other => panic!("unexpected terminal: {other:?}"),
    }
    assert_eq!(provider.request_count(), 0);
    assert!(session.export_messages().is_empty());

    // A hook that only filters tools keeps the request valid and within budget.
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2.clone()).unwrap();
    runtime2.register_host_tool(echo_spec()).unwrap();
    runtime2
        .register_turn_hook(Arc::new(ClearToolsHook))
        .unwrap();
    let mut prof2 = profile("p2", "m");
    prof2.tools = Some(vec!["echo".into()]);
    prof2.context_budget = Some(axiom_core::ContextBudget {
        max_input_tokens: 1000,
    });
    let sid2 = runtime2.create_session(session_config(prof2)).unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(text_items("done", 1, 1));
    session2
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(3)).await;
    assert!(matches!(
        events2.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    let req = &provider2.requests()[0];
    assert!(req.tools.is_empty());
    assert_eq!(
        req.messages
            .iter()
            .map(|m| (m.role, m.text()))
            .collect::<Vec<_>>(),
        vec![(axiom_core::Role::User, "go".to_string())]
    );
}

struct RecordingMessagesHook {
    seen: Arc<Mutex<Vec<Vec<Message>>>>,
}

#[async_trait]
impl TurnHook for RecordingMessagesHook {
    async fn before_iteration(&self, _ctx: &IterationContext, req: &mut ChatRequest) -> Result<()> {
        self.seen.lock().unwrap().push(req.messages.clone());
        Ok(())
    }

    async fn on_tool_call(
        &self,
        _ctx: &ToolContext,
        _call: &mut ToolCall,
    ) -> Result<Option<ToolOutput>> {
        Ok(None)
    }

    async fn after_iteration(&self, _ctx: &IterationContext, _messages: &[Message]) -> Result<()> {
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_receives_already_trimmed_request() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    runtime
        .register_turn_hook(Arc::new(RecordingMessagesHook { seen: seen.clone() }))
        .unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(Vec::new());
    prof.context_budget = Some(axiom_core::ContextBudget {
        max_input_tokens: 16,
    });
    let initial = vec![
        Message::user("u".repeat(300)),
        Message::assistant("a".repeat(300)),
        Message::user("x".repeat(300)),
        Message::assistant("b".repeat(300)),
        Message::user("new"),
        Message::assistant("new-a"),
    ];
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: prof,
            initial_messages: initial,
        })
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: "now".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    let expected = vec![
        Message::user("new"),
        Message::assistant("new-a"),
        Message::user("now"),
    ];
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0], expected);
    assert_eq!(provider.requests()[0].messages, expected);
}
