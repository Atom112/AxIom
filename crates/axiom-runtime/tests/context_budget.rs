mod support;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::{DiagnosticData, DiagnosticLevel, EventKind};
use axiom_core::model::validate_history;
use axiom_core::{
    AgentProfile, AxiomError, ChatRequest, ContentPart, ContextBudget, ErrorCode, Event,
    IterationContext, Message, PromptSource, Result, Role, SessionId, SessionStore, ToolCall,
    ToolContext, ToolOutput, TurnContext, TurnHook, TurnInput,
};
use axiom_runtime::{LogRecord, Runtime};
use serde_json::{Value, json};
use support::*;

fn tokens(text: &str) -> u64 {
    (text.len() as u64).div_ceil(3)
}

fn tokens_json<T: serde::Serialize>(value: &T) -> u64 {
    tokens(&serde_json::to_string(value).unwrap())
}

fn estimate_message(message: &Message) -> u64 {
    let mut total = 4u64;
    for part in &message.content {
        match part {
            ContentPart::Text { text } => total += tokens(text),
            ContentPart::Image { source, .. } => {
                total += tokens(source.media_type()) + tokens(source.data()) + 8;
            }
        }
    }
    for call in &message.tool_calls {
        total += tokens(&call.id) + tokens(&call.name) + tokens_json(&call.arguments) + 8;
    }
    if let Some(id) = &message.tool_call_id {
        total += tokens(id);
    }
    if let Some(blocks) = &message.anthropic_blocks {
        total += tokens_json(blocks);
    }
    total
}

fn estimate_messages(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_message).sum()
}

fn tool_call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments: args,
    }
}

fn assistant_tool_calls(calls: Vec<ToolCall>) -> Message {
    Message {
        role: Role::Assistant,
        content: Vec::new(),
        tool_calls: calls,
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    }
}

fn tool_result(call_id: &str, output: &ToolOutput) -> Message {
    Message {
        role: Role::Tool,
        content: vec![ContentPart::text(serde_json::to_string(output).unwrap())],
        tool_calls: Vec::new(),
        tool_call_id: Some(call_id.into()),
        name: None,
        anthropic_blocks: None,
    }
}

fn big_turns() -> Vec<Message> {
    vec![
        Message::user("u".repeat(300)),
        Message::assistant("a".repeat(300)),
        Message::user("v".repeat(300)),
        Message::assistant("b".repeat(300)),
        Message::user("newest-user"),
        Message::assistant("newest-assistant"),
    ]
}

async fn collect_terminal(pump: &mut Pump, timeout: Duration) -> Vec<Arc<Event>> {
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

fn texts(messages: &[Message]) -> Vec<(Role, String)> {
    messages
        .iter()
        .map(|message| (message.role, message.text()))
        .collect()
}

fn budgeted_profile(provider: &str, budget: u32) -> AgentProfile {
    let mut prof = profile(provider, "fixture");
    prof.tools = Some(Vec::new());
    prof.context_budget = Some(ContextBudget {
        max_input_tokens: budget,
    });
    prof
}

fn budget_for_newest_turn() -> u32 {
    // Protected staged input only (no system prompt, fragments, or tools).
    let fixed = estimate_messages(&[Message::user("now")]);
    let newest = estimate_messages(&[
        Message::user("newest-user"),
        Message::assistant("newest-assistant"),
    ]);
    (fixed + newest) as u32
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trims_oldest_complete_turns_deterministically() {
    async fn run() -> Value {
        let provider = ScriptedProvider::new("p");
        let runtime = runtime_with(turn_config());
        runtime.register_provider(provider.clone()).unwrap();
        let prof = budgeted_profile("p", budget_for_newest_turn());
        let sid = runtime
            .create_session(axiom_core::SessionConfig {
                profile: prof,
                initial_messages: big_turns(),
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
        assert!(
            matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
            "terminal: {:?}",
            events.last().unwrap().kind
        );
        let requests = provider.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(
            texts(&requests[0].messages),
            vec![
                (Role::User, "newest-user".to_string()),
                (Role::Assistant, "newest-assistant".to_string()),
                (Role::User, "now".to_string()),
            ]
        );
        serde_json::to_value(&requests[0]).unwrap()
    }
    let first = run().await;
    let second = run().await;
    assert_eq!(first, second, "trimmed requests are byte-identical");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn never_splits_tool_call_from_result() {
    let initial = vec![
        Message::user("old user"),
        assistant_tool_calls(vec![
            tool_call("call_1", "echo", json!({"text": "one"})),
            tool_call("call_2", "echo", json!({"text": "two"})),
        ]),
        tool_result("call_1", &ToolOutput::success("r1")),
        tool_result("call_2", &ToolOutput::success("r2")),
        Message::assistant("old done"),
        Message::user("recent"),
        Message::assistant("recent done"),
    ];
    let fixed = estimate_messages(&[Message::user("now")]);
    let recent = estimate_messages(&initial[5..]);
    let tool_turn = estimate_messages(&initial[..5]);

    // Budget that drops the tool turn whole.
    {
        let provider = ScriptedProvider::new("p-drop");
        let runtime = runtime_with(turn_config());
        runtime.register_provider(provider.clone()).unwrap();
        let sid = runtime
            .create_session(axiom_core::SessionConfig {
                profile: budgeted_profile("p-drop", (fixed + recent) as u32),
                initial_messages: initial.clone(),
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
        assert!(
            matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
            "terminal: {:?}",
            events.last().unwrap().kind
        );
        let req = &provider.requests()[0];
        assert_eq!(
            texts(&req.messages),
            vec![
                (Role::User, "recent".to_string()),
                (Role::Assistant, "recent done".to_string()),
                (Role::User, "now".to_string()),
            ]
        );
        assert!(!req.messages.iter().any(|m| {
            matches!(m.tool_call_id.as_deref(), Some("call_1" | "call_2"))
                || m.tool_calls
                    .iter()
                    .any(|c| c.id == "call_1" || c.id == "call_2")
        }));
    }

    // Budget that keeps the whole tool turn.
    {
        let provider = ScriptedProvider::new("p-keep");
        let runtime = runtime_with(turn_config());
        runtime.register_provider(provider.clone()).unwrap();
        let sid = runtime
            .create_session(axiom_core::SessionConfig {
                profile: budgeted_profile("p-keep", (fixed + recent + tool_turn) as u32),
                initial_messages: initial.clone(),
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
        assert!(
            matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
            "terminal: {:?}",
            events.last().unwrap().kind
        );
        let req = &provider.requests()[0];
        assert_eq!(
            texts(&req.messages),
            vec![
                (Role::User, "old user".to_string()),
                (Role::Assistant, String::new()),
                (
                    Role::Tool,
                    serde_json::to_string(&ToolOutput::success("r1")).unwrap()
                ),
                (
                    Role::Tool,
                    serde_json::to_string(&ToolOutput::success("r2")).unwrap()
                ),
                (Role::Assistant, "old done".to_string()),
                (Role::User, "recent".to_string()),
                (Role::Assistant, "recent done".to_string()),
                (Role::User, "now".to_string()),
            ]
        );
        assert_eq!(req.messages[2].tool_call_id.as_deref(), Some("call_1"));
        assert_eq!(req.messages[3].tool_call_id.as_deref(), Some("call_2"));
        assert_eq!(req.messages[1].tool_calls.len(), 2);
    }
}

struct StaticPromptSource(Vec<Message>);

#[async_trait]
impl PromptSource for StaticPromptSource {
    async fn contribute(&self, _ctx: &TurnContext) -> Result<Vec<Message>> {
        Ok(self.0.clone())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_system_context_and_prompt_fragments() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_prompt_source(Arc::new(StaticPromptSource(vec![
            Message::system("SYS-FRAG"),
            Message::user("USER-FRAG"),
        ])))
        .unwrap();
    let mut prof = profile("p", "fixture");
    prof.system_prompt = "PROFILE-SYS".into();
    prof.tools = Some(Vec::new());
    let protected = vec![
        Message::system("PROFILE-SYS"),
        Message::system("SESSION-CTX"),
        Message::system("SYS-FRAG"),
        Message::user("USER-FRAG"),
        Message::user("go"),
    ];
    let fixed = estimate_messages(&protected);
    prof.context_budget = Some(ContextBudget {
        max_input_tokens: fixed as u32,
    });
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: prof,
            initial_messages: vec![
                Message::user("old1".repeat(100)),
                Message::assistant("old-a1".repeat(100)),
                Message::user("old2".repeat(100)),
                Message::assistant("old-a2".repeat(100)),
            ],
        })
        .unwrap();
    let session = runtime.session(sid).unwrap();
    session.set_context(Some("SESSION-CTX".into())).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "terminal: {:?}",
        events.last().unwrap().kind
    );
    let req = &provider.requests()[0];
    assert_eq!(
        texts(&req.messages),
        vec![
            (Role::System, "PROFILE-SYS".to_string()),
            (Role::System, "SESSION-CTX".to_string()),
            (Role::System, "SYS-FRAG".to_string()),
            (Role::User, "USER-FRAG".to_string()),
            (Role::User, "go".to_string()),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keeps_current_turn_staged_messages_across_iterations() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_tool(SimpleTool::echo_success()).unwrap();
    let mut prof = budgeted_profile("p", 200);
    prof.tools = Some(vec!["echo".into()]);
    let initial = vec![
        Message::user("x".repeat(1500)),
        Message::assistant("y".repeat(1500)),
        Message::user("z".repeat(1500)),
        Message::assistant("w".repeat(1500)),
    ];
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: prof,
            initial_messages: initial,
        })
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items("call_1", "echo", &json!({"text": "hi"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "terminal: {:?}",
        events.last().unwrap().kind
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(
        texts(&requests[0].messages),
        vec![(Role::User, "go".to_string())]
    );
    let second = &requests[1].messages;
    assert_eq!(second.len(), 3);
    assert_eq!(second[0].role, Role::User);
    assert_eq!(second[0].text(), "go");
    assert_eq!(second[1].role, Role::Assistant);
    assert_eq!(second[1].tool_calls.len(), 1);
    assert_eq!(second[1].tool_calls[0].id, "call_1");
    assert_eq!(second[2].role, Role::Tool);
    assert_eq!(second[2].tool_call_id.as_deref(), Some("call_1"));
    assert!(
        !second.iter().any(|m| m.text().len() > 100),
        "committed history dropped while staged messages stay"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn leading_system_messages_are_preserved() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let fixed = estimate_messages(&[Message::system("LEAD-SYS"), Message::user("now")]);
    let recent = estimate_messages(&[Message::user("recent"), Message::assistant("recent-a")]);
    let initial = vec![
        Message::system("LEAD-SYS"),
        Message::user("o".repeat(300)),
        Message::assistant("p".repeat(300)),
        Message::user("recent"),
        Message::assistant("recent-a"),
    ];
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: budgeted_profile("p", (fixed + recent) as u32),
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
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "terminal: {:?}",
        events.last().unwrap().kind
    );
    let req = &provider.requests()[0];
    assert_eq!(
        texts(&req.messages),
        vec![
            (Role::System, "LEAD-SYS".to_string()),
            (Role::User, "recent".to_string()),
            (Role::Assistant, "recent-a".to_string()),
            (Role::User, "now".to_string()),
        ]
    );
    let kept_committed = &req.messages[..req.messages.len() - 1];
    validate_history(kept_committed).expect("kept committed portion stays valid");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn protected_content_over_budget_fails_without_request() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let sid = runtime
        .create_session(session_config(budgeted_profile("p", 50)))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    session
        .submit(TurnInput {
            text: "x".repeat(300),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    match &events.last().unwrap().kind {
        EventKind::TurnFailed(data) => {
            assert_eq!(data.error.code, ErrorCode::InvalidArgument);
            assert_eq!(data.error.message, "context_budget_exceeded");
        }
        other => panic!("unexpected terminal: {other:?}"),
    }
    assert_eq!(provider.request_count(), 0);
    assert!(session.export_messages().is_empty());

    // The same session still accepts a subsequent turn that fits the budget.
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "hi".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events2.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    assert_eq!(provider.request_count(), 1);
    assert_eq!(
        texts(&provider.requests()[0].messages),
        vec![(Role::User, "hi".to_string())]
    );
    assert_eq!(
        texts(&session.export_messages()),
        vec![
            (Role::User, "hi".to_string()),
            (Role::Assistant, "done".to_string())
        ]
    );
}

#[derive(Default)]
struct RecordingStore {
    data: Mutex<HashMap<SessionId, Vec<Message>>>,
    appended: Mutex<Vec<(SessionId, Vec<Message>)>>,
}

#[async_trait]
impl SessionStore for RecordingStore {
    async fn load(&self, id: SessionId) -> std::result::Result<Vec<Message>, AxiomError> {
        self.data
            .lock()
            .unwrap()
            .get(&id)
            .cloned()
            .ok_or_else(|| AxiomError::not_found("missing session"))
    }

    async fn append(&self, id: SessionId, msgs: &[Message]) -> std::result::Result<(), AxiomError> {
        self.data
            .lock()
            .unwrap()
            .entry(id)
            .or_default()
            .extend_from_slice(msgs);
        self.appended.lock().unwrap().push((id, msgs.to_vec()));
        Ok(())
    }

    async fn delete(&self, id: SessionId) -> std::result::Result<(), AxiomError> {
        self.data.lock().unwrap().remove(&id);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trimming_does_not_mutate_history() {
    let store = Arc::new(RecordingStore::default());
    let provider = ScriptedProvider::new("p");
    let runtime = Runtime::with_store(turn_config(), store.clone()).unwrap();
    runtime.register_provider(provider.clone()).unwrap();
    let initial = big_turns();
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: budgeted_profile("p", budget_for_newest_turn()),
            initial_messages: initial.clone(),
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
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "terminal: {:?}",
        events.last().unwrap().kind
    );

    let mut expected = initial;
    expected.push(Message::user("now"));
    expected.push(Message::assistant("ok"));
    assert_eq!(session.export_messages(), expected);
    {
        let appended = store.appended.lock().unwrap();
        assert_eq!(appended.len(), 1);
        assert_eq!(
            appended[0].1, expected,
            "store received the complete history"
        );
    }
    assert_eq!(store.load(sid).await.unwrap(), expected);
}

struct CountingHook {
    count: Arc<AtomicUsize>,
}

#[async_trait]
impl TurnHook for CountingHook {
    async fn before_iteration(
        &self,
        _ctx: &IterationContext,
        _req: &mut ChatRequest,
    ) -> Result<()> {
        self.count.fetch_add(1, Ordering::SeqCst);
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
async fn retries_reuse_the_trimmed_request() {
    let provider = ScriptedProvider::new("p");
    let mut cfg = turn_config();
    cfg.retry.max_retries = 2;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    runtime
        .register_turn_hook(Arc::new(CountingHook {
            count: count.clone(),
        }))
        .unwrap();
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: budgeted_profile("p", budget_for_newest_turn()),
            initial_messages: big_turns(),
        })
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(error_items(axiom_core::ProviderError::http(503, "busy")));
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: "now".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "terminal: {:?}",
        events.last().unwrap().kind
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2, "one retry attempt");
    assert_eq!(requests[0].messages, requests[1].messages);
    assert_eq!(
        count.load(Ordering::SeqCst),
        1,
        "hook runs once per iteration"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trimming_is_absent_without_budget() {
    let provider = ScriptedProvider::new("p");
    let mut cfg = turn_config();
    cfg.diagnostics = true;
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let initial = big_turns();
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: profile("p", "fixture"),
            initial_messages: initial.clone(),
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
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "terminal: {:?}",
        events.last().unwrap().kind
    );
    let mut expected = initial;
    expected.push(Message::user("now"));
    assert_eq!(provider.requests()[0].messages, expected);
    assert!(
        events
            .iter()
            .all(|e| !matches!(e.kind, EventKind::Diagnostic(_))),
        "no budget diagnostic when context_budget is omitted"
    );
}

async fn run_trimmed_with_diagnostics(
    diagnostics: bool,
    sentinel: &str,
) -> (Vec<Arc<Event>>, Vec<ChatRequest>, Vec<LogRecord>, u32) {
    let provider = ScriptedProvider::new("p");
    let mut cfg = turn_config();
    cfg.diagnostics = diagnostics;
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let records = Arc::new(Mutex::new(Vec::new()));
    let sink_records = records.clone();
    runtime.set_log_sink(Some(Arc::new(move |record: &LogRecord| {
        sink_records.lock().unwrap().push(record.clone());
    })));
    let initial = vec![
        Message::user(format!("u1 {sentinel} {}", "o".repeat(300))),
        Message::assistant(format!("a1 {sentinel} {}", "o".repeat(300))),
        Message::user(format!("u2 {sentinel} {}", "o".repeat(300))),
        Message::assistant(format!("a2 {sentinel} {}", "o".repeat(300))),
        Message::user(format!("newest {sentinel}")),
        Message::assistant(format!("newest reply {sentinel}")),
    ];
    let input = format!("go {sentinel}");
    let fixed = estimate_messages(&[Message::user(input.clone())]);
    let newest = estimate_messages(&initial[4..]);
    let budget = (fixed + newest) as u32;
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: budgeted_profile("p", budget),
            initial_messages: initial,
        })
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: input,
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(3)).await;
    let captured = records.lock().unwrap().clone();
    (events, provider.requests(), captured, budget)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn diagnostic_event_only_when_diagnostics_enabled() {
    let sentinel = "SENTINEL-BUDGET-CONTENT-77c1";
    let expected: HashSet<String> = [
        "session_id",
        "turn_id",
        "iteration",
        "input_tokens",
        "dropped_messages",
        "budget_tokens",
    ]
    .into_iter()
    .map(String::from)
    .collect();

    for diagnostics in [false, true] {
        let (events, requests, records, budget) =
            run_trimmed_with_diagnostics(diagnostics, sentinel).await;
        assert!(
            matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
            "terminal: {:?}",
            events.last().unwrap().kind
        );
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].messages.len(), 3, "two old turns dropped");

        // Structured log record is always emitted, metadata only.
        let trimmed_logs: Vec<&LogRecord> = records
            .iter()
            .filter(|r| r.target == "axiom.context_budget" && r.message == "history trimmed")
            .collect();
        assert_eq!(trimmed_logs.len(), 1);
        let log = trimmed_logs[0];
        let log_keys: HashSet<String> = log.fields.keys().cloned().collect();
        assert_eq!(log_keys, expected);
        for key in &log_keys {
            assert!(axiom_core::telemetry::is_allowed_field(key), "{key}");
        }
        let serialized = serde_json::to_string(&log.fields).unwrap();
        assert!(!serialized.contains(sentinel), "log fields leaked content");
        assert_eq!(log.fields["dropped_messages"], json!(4));
        assert_eq!(log.fields["budget_tokens"], json!(budget));

        let diagnostics_events: Vec<Arc<Event>> = events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::Diagnostic(_)))
            .cloned()
            .collect();
        if diagnostics {
            assert_eq!(diagnostics_events.len(), 1);
            let EventKind::Diagnostic(DiagnosticData {
                level,
                target,
                message,
                fields,
            }) = &diagnostics_events[0].kind
            else {
                unreachable!()
            };
            assert_eq!(*level, DiagnosticLevel::Info);
            assert_eq!(target, "axiom.context_budget");
            assert_eq!(message, "history trimmed");
            let keys: HashSet<String> = fields.keys().cloned().collect();
            assert_eq!(keys, expected);
            for key in &keys {
                assert!(axiom_core::telemetry::is_allowed_field(key), "{key}");
            }
            let serialized = serde_json::to_string(fields).unwrap();
            assert!(
                !serialized.contains(sentinel),
                "diagnostic fields leaked content"
            );
            assert_eq!(fields["dropped_messages"], json!(4));
            assert_eq!(fields["budget_tokens"], json!(budget));
            assert_eq!(fields["input_tokens"], json!(budget));
        } else {
            assert!(diagnostics_events.is_empty());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn budget_is_inherited_and_not_overridable_by_subagents() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "parent");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    prof.context_budget = Some(ContextBudget {
        max_input_tokens: 100_000,
    });
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"work"}),
        1,
        1,
    ));
    provider.push(text_items("leaf", 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "spawn".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events = collect_terminal(&mut pump, Duration::from_secs(5)).await;
    assert!(
        matches!(events.last().unwrap().kind, EventKind::TurnCompleted(_)),
        "terminal: {:?}",
        events.last().unwrap().kind
    );
    let ids = runtime.list_sessions();
    assert_eq!(ids.len(), 2);
    let child_id = ids.into_iter().find(|id| *id != sid).unwrap();
    let child = runtime.session(child_id).unwrap();
    assert_eq!(
        child.profile().context_budget,
        Some(ContextBudget {
            max_input_tokens: 100_000
        }),
        "child inherits the parent's context budget"
    );

    // A subagent override cannot change or widen the budget.
    let provider2 = ScriptedProvider::new("p2");
    let runtime2 = runtime_with(turn_config());
    runtime2.register_provider(provider2.clone()).unwrap();
    let mut prof2 = profile("p2", "parent");
    prof2.tools = Some(vec!["axiom_spawn_subagent".into()]);
    prof2.context_budget = Some(ContextBudget {
        max_input_tokens: 100_000,
    });
    let sid2 = runtime2.create_session(session_config(prof2)).unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(tool_items(
        "call_1",
        "axiom_spawn_subagent",
        &json!({"task":"x","profile_overrides":{"context_budget":{"max_input_tokens":5}}}),
        1,
        1,
    ));
    provider2.push(text_items("done", 1, 1));
    session2
        .submit(TurnInput {
            text: "spawn".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = collect_terminal(&mut pump2, Duration::from_secs(5)).await;
    assert!(
        events2
            .iter()
            .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d)
            if d.output.is_error
                && d.output.error.as_ref().unwrap().code == ErrorCode::InvalidArgument))
    );
    assert_eq!(
        runtime2.list_sessions().len(),
        1,
        "no child session created"
    );
}
