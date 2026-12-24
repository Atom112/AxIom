//! Host-facing control tests: session context, action approvals, and app context sources.

mod support;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::EventKind;
use axiom_core::{ErrorCode, Result, Role, ToolOutput, TurnContext, TurnInput};
use axiom_runtime::host::{
    ActionRisk, AppContext, ApprovalDecision, ApprovalHandler, ApprovalPolicy, ApprovalRequest,
    ContextSource,
};
use serde_json::json;
use support::*;
use tokio::sync::Notify;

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
async fn session_context_is_injected_and_not_persisted() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "m");
    prof.system_prompt = "PROFILE-SYS".into();
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());

    session.set_context(Some("APP-STATE".into())).unwrap();
    provider.push(text_items("one", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = collect_terminal(&mut pump, Duration::from_secs(3)).await;

    let requests = provider.requests();
    let first: Vec<(Role, String)> = requests[0]
        .messages
        .iter()
        .map(|m| (m.role, m.text()))
        .collect();
    assert_eq!(
        first,
        vec![
            (Role::System, "PROFILE-SYS".into()),
            (Role::System, "APP-STATE".into()),
            (Role::User, "go".into()),
        ]
    );
    let exported = serde_json::to_string(&session.export_messages()).unwrap();
    assert!(
        !exported.contains("APP-STATE"),
        "context must not enter history"
    );

    session.set_context(None).unwrap();
    provider.push(text_items("two", 1, 1));
    session
        .submit(TurnInput {
            text: "again".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let second: Vec<(Role, String)> = requests[1]
        .messages
        .iter()
        .map(|m| (m.role, m.text()))
        .collect();
    assert_eq!(second[0], (Role::System, "PROFILE-SYS".into()));
    assert!(second.iter().all(|(_, text)| text != "APP-STATE"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_context_rejects_deleted_session() {
    let runtime = runtime_with(turn_config());
    runtime
        .register_provider(ScriptedProvider::new("p"))
        .unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    runtime.delete_session(sid).unwrap();
    let err = session.set_context(Some("APP-STATE".into())).unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidState);
}

struct RecordingHandler {
    decision: ApprovalDecision,
    requests: Arc<Mutex<Vec<ApprovalRequest>>>,
}

#[async_trait]
impl ApprovalHandler for RecordingHandler {
    async fn approve(&self, request: ApprovalRequest) -> Result<ApprovalDecision> {
        self.requests.lock().unwrap().push(request);
        Ok(self.decision.clone())
    }
}

fn tool_profile(provider: &str, tool: &str) -> axiom_core::AgentProfile {
    let mut prof = profile(provider, "m");
    prof.tools = Some(vec![tool.into()]);
    prof
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_denies_host_tool_and_reports_permission_denied() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let hook = runtime
        .register_approval_hook(
            Arc::new(RecordingHandler {
                decision: ApprovalDecision::Deny,
                requests: requests.clone(),
            }),
            ApprovalPolicy::default(),
        )
        .unwrap();
    runtime
        .register_host_action(&hook, echo_spec(), "Echo tool", ActionRisk::Write)
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("recovered", 1, 1));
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
    assert_eq!(completed.len(), 1);
    let output = &completed[0];
    assert!(output.is_error);
    assert_eq!(
        output.error.as_ref().unwrap().code,
        ErrorCode::PermissionDenied
    );
    assert!(
        serde_json::to_string(output)
            .unwrap()
            .contains("\"permission_denied\"")
    );
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    let requests = requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(request.session_id, sid);
    assert_eq!(request.tool_call_id, "call_1");
    assert_eq!(request.tool_name, "echo");
    assert_eq!(request.title, "Echo tool");
    assert_eq!(request.risk, ActionRisk::Write);
    assert_eq!(request.arguments, json!({"text": "x"}));
    assert!(request.turn_id.get() > 0);
    assert!(request.invocation_id.get() > 0);
}

async fn run_host_tool_turn(
    runtime: &axiom_runtime::Runtime,
    session: &axiom_runtime::Session,
    pump: &mut Pump,
    provider: &ScriptedProvider,
) -> Vec<Arc<axiom_core::Event>> {
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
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
                .complete_tool(data.invocation_id, ToolOutput::success("ok"))
                .unwrap();
        }
        let terminal = is_terminal(&event);
        events.push(event);
        if terminal {
            return events;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_auto_allows_read() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let hook = runtime
        .register_approval_hook(
            Arc::new(RecordingHandler {
                decision: ApprovalDecision::Allow,
                requests: requests.clone(),
            }),
            ApprovalPolicy::default(),
        )
        .unwrap();
    runtime
        .register_host_action(&hook, echo_spec(), "Echo tool", ActionRisk::Read)
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let events = run_host_tool_turn(&runtime, &session, &mut pump, &provider).await;
    assert!(requests.lock().unwrap().is_empty());
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if !d.output.is_error))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_allows_write_when_handler_allows() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let hook = runtime
        .register_approval_hook(
            Arc::new(RecordingHandler {
                decision: ApprovalDecision::Allow,
                requests: requests.clone(),
            }),
            ApprovalPolicy::default(),
        )
        .unwrap();
    runtime
        .register_host_action(&hook, echo_spec(), "Echo tool", ActionRisk::Write)
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let events = run_host_tool_turn(&runtime, &session, &mut pump, &provider).await;
    assert_eq!(requests.lock().unwrap().len(), 1);
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if !d.output.is_error))
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unregistered_tool_bypasses_approval_hook() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let requests = Arc::new(Mutex::new(Vec::new()));
    runtime
        .register_approval_hook(
            Arc::new(RecordingHandler {
                decision: ApprovalDecision::Deny,
                requests: requests.clone(),
            }),
            ApprovalPolicy::default(),
        )
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    let events = run_host_tool_turn(&runtime, &session, &mut pump, &provider).await;
    assert!(requests.lock().unwrap().is_empty());
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if !d.output.is_error))
    );
}

struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

struct GatedHandler {
    gate: Gate,
    entered: Arc<Notify>,
    dropped: Arc<AtomicBool>,
}

#[async_trait]
impl ApprovalHandler for GatedHandler {
    async fn approve(&self, _request: ApprovalRequest) -> Result<ApprovalDecision> {
        let _guard = DropFlag(self.dropped.clone());
        self.entered.notify_one();
        self.gate.wait().await;
        Ok(ApprovalDecision::Deny)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn approval_wait_is_cancelled() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let gate = Gate::new();
    let entered = Arc::new(Notify::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let hook = runtime
        .register_approval_hook(
            Arc::new(GatedHandler {
                gate: gate.clone(),
                entered: entered.clone(),
                dropped: dropped.clone(),
            }),
            ApprovalPolicy::default(),
        )
        .unwrap();
    runtime
        .register_host_action(&hook, echo_spec(), "Echo tool", ActionRisk::Write)
        .unwrap();
    let sid = runtime
        .create_session(session_config(tool_profile("p", "echo")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "x"}), 1, 1));
    let turn_id = session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    tokio::time::timeout(Duration::from_secs(3), entered.notified())
        .await
        .expect("approval handler should start");
    session.cancel(turn_id).unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCancelled(_)
    ));
    assert!(
        dropped.load(Ordering::SeqCst),
        "approval wait future must be dropped"
    );
}

struct SharedContext {
    text: Mutex<String>,
}

#[async_trait]
impl AppContext for SharedContext {
    async fn snapshot(&self, _ctx: &TurnContext) -> Result<String> {
        Ok(self.text.lock().unwrap().clone())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn context_source_truncates_and_skips_empty() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let context = Arc::new(SharedContext {
        text: Mutex::new("x".repeat(300)),
    });
    match ContextSource::new(context.clone(), "APP", 0) {
        Err(e) => assert_eq!(e.code, ErrorCode::InvalidArgument),
        Ok(_) => panic!("max_chars == 0 must be rejected"),
    }
    let source = ContextSource::new(context.clone(), "APP", 100).unwrap();
    runtime.register_prompt_source(Arc::new(source)).unwrap();
    let sid = runtime
        .create_session(session_config(profile("p", "m")))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());

    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let requests = provider.requests();
    let expected = format!("APP\n{}\n[context truncated]", "x".repeat(100));
    let system = requests[0]
        .messages
        .iter()
        .find(|m| m.role == Role::System)
        .expect("context system message");
    assert_eq!(system.text(), expected);
    let exported = serde_json::to_string(&session.export_messages()).unwrap();
    assert!(!exported.contains("[context truncated]"));

    *context.text.lock().unwrap() = "   \n  ".into();
    provider.push(text_items("ok2", 1, 1));
    session
        .submit(TurnInput {
            text: "again".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages.iter().all(|m| m.role != Role::System));
}
