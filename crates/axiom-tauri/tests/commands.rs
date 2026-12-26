use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::config::RuntimeConfig;
use axiom_core::event::{EventKind, SubagentFinishedStatus, TurnCompletedReason};
use axiom_core::{
    ActionConfig, ActionRiskConfig, AgentProfile, ApprovalPolicyConfig, ChatRequest, ChunkStream,
    ErrorCode, HookConfig, HookKind, HookResponse, Message, Provider, ProviderError,
    Result as CoreResult, Role, SessionConfig, SessionStore, StreamChunk, ToolOutput, ToolSpec,
    TurnInput, Usage,
};
use axiom_runtime::{EventStream, Runtime};
use axiom_tauri::AgentState;
use futures::StreamExt;

type Items = Vec<std::result::Result<StreamChunk, ProviderError>>;

fn text_items(text: &str, input: u64, output: u64) -> Items {
    vec![
        Ok(StreamChunk::TextDelta {
            delta: text.to_owned(),
        }),
        Ok(StreamChunk::Usage {
            usage: Usage {
                input_tokens: input,
                output_tokens: output,
            },
        }),
        Ok(StreamChunk::Finish {
            reason: axiom_core::FinishReason::Stop,
        }),
    ]
}

fn tool_items(call_name: &str, id: &str, args: serde_json::Value) -> Items {
    vec![
        Ok(StreamChunk::ToolCallDelta {
            index: 0,
            id: Some(id.to_owned()),
            name: Some(call_name.to_owned()),
            arguments_delta: serde_json::to_string(&args).unwrap(),
        }),
        Ok(StreamChunk::Usage {
            usage: Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        }),
        Ok(StreamChunk::Finish {
            reason: axiom_core::FinishReason::ToolCalls,
        }),
    ]
}

struct ScriptedProvider {
    id: String,
    scripts: Mutex<VecDeque<Items>>,
    calls: AtomicUsize,
    requests: Mutex<Vec<ChatRequest>>,
}

impl ScriptedProvider {
    fn new(id: &str) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_owned(),
            scripts: Mutex::new(VecDeque::new()),
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn push(&self, items: Items) {
        self.scripts.lock().unwrap().push_back(items);
    }

    // Retained pending the dead-code audit (plan 012); do not remove here.
    #[allow(dead_code)]
    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream_chat(
        &self,
        request: ChatRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> CoreResult<ChunkStream, ProviderError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().unwrap().push(request);
        let items = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| text_items("empty", 0, 0));
        Ok(futures::stream::iter(items).boxed())
    }
}

struct RuleProvider {
    id: String,
}

#[async_trait]
impl Provider for RuleProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream_chat(
        &self,
        request: ChatRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> CoreResult<ChunkStream, ProviderError> {
        let has_tool = request.messages.iter().any(|m| m.role == Role::Tool);
        let items = if request.model == "parent" {
            if has_tool {
                text_items("root-done", 1, 1)
            } else {
                tool_items(
                    "axiom_spawn_subagent",
                    "call_spawn",
                    serde_json::json!({"task":"child job","profile_overrides":{"model":"child"}}),
                )
            }
        } else {
            text_items("child-done", 1, 1)
        };
        Ok(futures::stream::iter(items).boxed())
    }
}

fn config(provider: &str, model: &str, tools: Option<Vec<&str>>) -> SessionConfig {
    let mut profile = AgentProfile::new(provider, model);
    profile.tools = tools.map(|v| v.into_iter().map(str::to_owned).collect());
    SessionConfig {
        profile,
        initial_messages: vec![],
    }
}

fn zero_retry() -> RuntimeConfig {
    let mut cfg = RuntimeConfig::default();
    cfg.retry.max_retries = 0;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    cfg
}

async fn wait_for<F>(timeout: Duration, mut check: F) -> bool
where
    F: FnMut() -> bool,
{
    let start = std::time::Instant::now();
    while start.elapsed() < timeout {
        if check() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    check()
}

// Test-only sink closure; a type alias would not clarify anything here.
#[allow(clippy::type_complexity)]
fn collect_sink() -> (
    Arc<Mutex<Vec<Arc<axiom_core::Event>>>>,
    Arc<dyn Fn(Vec<Arc<axiom_core::Event>>) -> std::result::Result<(), ()> + Send + Sync>,
) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let target = seen.clone();
    let sink = Arc::new(move |batch: Vec<Arc<axiom_core::Event>>| {
        target.lock().unwrap().extend(batch);
        Ok(())
    });
    (seen, sink)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_ownership_and_lifecycle() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("p", "m", Some(vec![])))
        .unwrap();
    assert_eq!(
        state
            .submit_for(
                "win-b",
                sid,
                TurnInput {
                    text: "x".into(),
                    images: Vec::new()
                }
            )
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        state.export_for("win-b", sid).err().unwrap().code,
        ErrorCode::NotFound
    );
    let (seen, sink) = collect_sink();
    assert_eq!(
        state
            .subscribe_with_sink("win-b", sid, 0, sink.clone())
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    provider.push(text_items("hello", 1, 2));
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "hi".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    {
        let events = seen.lock().unwrap();
        for (i, ev) in events.iter().enumerate() {
            assert_eq!(ev.seq, i as u64 + 1);
        }
        let terminals = events
            .iter()
            .filter(|e| {
                matches!(
                    e.kind,
                    EventKind::TurnCompleted(_)
                        | EventKind::TurnFailed(_)
                        | EventKind::TurnCancelled(_)
                )
            })
            .count();
        assert_eq!(terminals, 1);
    }
    let messages = state.export_for("win-a", sid).unwrap();
    assert_eq!(messages.last().unwrap().text(), "hello");
    state.delete_for("win-a", sid).await.unwrap();
    assert_eq!(
        state
            .submit_for(
                "win-a",
                sid,
                TurnInput {
                    text: "x".into(),
                    images: Vec::new()
                }
            )
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn session_context_is_window_owned_and_injected() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("p", "m", Some(vec![])))
        .unwrap();
    state
        .set_context_for("win-a", sid, Some("APP-STATE".into()))
        .unwrap();
    assert_eq!(
        state
            .set_context_for("win-b", sid, Some("X".into()))
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    provider.push(text_items("one", 1, 1));
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
                .count()
                == 1
        })
        .await
    );
    {
        let requests = provider.requests();
        let system: Vec<String> = requests[0]
            .messages
            .iter()
            .filter(|m| m.role == Role::System)
            .map(|m| m.text())
            .collect();
        assert_eq!(system, vec!["APP-STATE".to_owned()]);
    }
    state.set_context_for("win-a", sid, None).unwrap();
    provider.push(text_items("two", 1, 1));
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "again".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
                .count()
                == 2
        })
        .await
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert!(requests[1].messages.iter().all(|m| m.role != Role::System));
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subscription_replacement_tool_ownership_and_window_cleanup() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(ToolSpec {
        name: "echo".into(),
        description: "Echo".into(),
        parameters: serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}),
    }).unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("p", "m", Some(vec!["echo"])))
        .unwrap();
    let (seen1, sink1) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink1)
        .await
        .unwrap();
    let (seen2, sink2) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink2)
        .await
        .unwrap();
    let count1 = seen1.lock().unwrap().len();
    provider.push(tool_items(
        "echo",
        "call_1",
        serde_json::json!({"text":"x"}),
    ));
    provider.push(text_items("done", 1, 1));
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen2
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
        })
        .await
    );
    assert_eq!(
        seen1.lock().unwrap().len(),
        count1,
        "replaced subscription must stop receiving"
    );
    let invocation = seen2
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolInvocationRequested(d) => Some(d.invocation_id),
            _ => None,
        })
        .unwrap();
    let output = ToolOutput::success(serde_json::json!("ok"));
    assert_eq!(
        state
            .complete_tool_for("win-b", invocation, output.clone())
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    state
        .complete_tool_for("win-a", invocation, output.clone())
        .unwrap();
    assert_eq!(
        state
            .complete_tool_for("win-a", invocation, output)
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    assert!(wait_for(Duration::from_secs(3), || {
        seen2.lock().unwrap().iter().any(|e| matches!(&e.kind, EventKind::TurnCompleted(d) if d.reason == TurnCompletedReason::Complete))
    }).await);

    // Window cleanup revokes pending calls and cancels active turns.
    provider.push(tool_items(
        "echo",
        "call_2",
        serde_json::json!({"text":"wait"}),
    ));
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "wait".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(wait_for(Duration::from_secs(3), || {
        seen2.lock().unwrap().iter().any(|e| matches!(&e.kind, EventKind::ToolInvocationRequested(d) if d.tool_call_id == "call_2"))
    }).await);
    let pending_inv = seen2
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolInvocationRequested(d) if d.tool_call_id == "call_2" => {
                Some(d.invocation_id)
            }
            _ => None,
        })
        .unwrap();
    state.cleanup_window("win-a").await;
    assert_eq!(
        state
            .complete_tool_for(
                "win-a",
                pending_inv,
                ToolOutput::success(serde_json::json!("late"))
            )
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_sessions_bind_to_parent_window_and_parent_stream_is_isolated() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    runtime
        .register_provider(Arc::new(RuleProvider { id: "p".into() }))
        .unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for(
            "win-a",
            config("p", "parent", Some(vec!["axiom_spawn_subagent"])),
        )
        .unwrap();
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "spawn".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(wait_for(Duration::from_secs(5), || {
        seen.lock().unwrap().iter().any(|e| matches!(&e.kind, EventKind::TurnCompleted(d) if d.reason == TurnCompletedReason::Complete))
    }).await);
    let (child_id, parent_events) = {
        let events = seen.lock().unwrap();
        let child = events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::SubagentStarted(d) => Some(d.child_session_id),
                _ => None,
            })
            .unwrap();
        assert!(events.iter().any(|e| matches!(&e.kind, EventKind::SubagentFinished(d) if d.status == SubagentFinishedStatus::Completed)));
        assert!(events.iter().all(|e| e.session_id != child));
        assert!(
            events
                .iter()
                .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if !d.output.is_error))
        );
        (child, events.clone())
    };
    let _ = parent_events;
    assert_eq!(
        state
            .export_for("win-a", sid)
            .unwrap()
            .last()
            .unwrap()
            .text(),
        "root-done"
    );
    assert_eq!(
        state
            .export_for("win-a", child_id)
            .unwrap()
            .last()
            .unwrap()
            .text(),
        "child-done"
    );
    let (_unused, sink) = collect_sink();
    assert_eq!(
        state
            .subscribe_with_sink("win-b", child_id, 0, sink.clone())
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    let (child_seen, child_sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", child_id, 0, child_sink)
        .await
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            child_seen
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    assert!(
        child_seen
            .lock()
            .unwrap()
            .iter()
            .all(|e| e.session_id == child_id)
    );
    state.shutdown().await.unwrap();
}

struct HangingProvider {
    id: String,
    started: Arc<AtomicUsize>,
}

#[async_trait]
impl Provider for HangingProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream_chat(
        &self,
        _request: ChatRequest,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> CoreResult<ChunkStream, ProviderError> {
        self.started.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(60)).await;
        Err(ProviderError::new("hanging provider was not cancelled"))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn busy_delete_keeps_subscription_alive() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    runtime
        .register_provider_bridge(axiom_core::BridgeConfig {
            id: "script".into(),
        })
        .unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("script", "fixture", Some(vec![])))
        .unwrap();
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::ProviderRequest(_)))
        })
        .await
    );
    let request_id = seen
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ProviderRequest(d) => Some(d.request_id),
            _ => None,
        })
        .unwrap();
    let err = state.delete_for("win-a", sid).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::SessionBusy);

    let runtime = state.runtime();
    runtime
        .provider_emit(request_id, StreamChunk::TextDelta { delta: "hi".into() })
        .unwrap();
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
                reason: axiom_core::FinishReason::Stop,
            },
        )
        .unwrap();
    runtime.provider_complete(request_id, None).unwrap();

    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    state.delete_for("win-a", sid).await.unwrap();
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cleanup_window_cancels_submitted_turn_without_subscription() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let started = Arc::new(AtomicUsize::new(0));
    runtime
        .register_provider(Arc::new(HangingProvider {
            id: "hang".into(),
            started: started.clone(),
        }))
        .unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("hang", "m", Some(vec![])))
        .unwrap();
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            started.load(Ordering::SeqCst) == 1
        })
        .await
    );

    state.cleanup_window("win-a").await;

    let mut stream = state.runtime().session(sid).unwrap().subscribe(0).unwrap();
    let cancelled = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            match stream.next_batch().await {
                Ok(batch) => {
                    if batch
                        .iter()
                        .any(|e| matches!(e.kind, EventKind::TurnCancelled(_)))
                    {
                        break true;
                    }
                }
                Err(_) => break false,
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(cancelled);
    assert_eq!(
        state
            .submit_for(
                "win-a",
                sid,
                TurnInput {
                    text: "x".into(),
                    images: Vec::new()
                }
            )
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn restore_and_window_scoped_list() {
    // First state: run one turn and export the committed history.
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    let state = AgentState::new(runtime);
    let restore_config = config("p", "m", Some(vec![]));
    let profile = restore_config.profile.clone();
    let sid = state.create_for("win-a", restore_config).unwrap();
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    provider.push(text_items("persisted", 1, 1));
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "hi".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    let messages = state.export_for("win-a", sid).unwrap();
    assert_eq!(messages.len(), 2);
    state.shutdown().await.unwrap();

    // Second state: restore the session owned by a different window.
    let runtime2 = Runtime::new(zero_retry()).unwrap();
    let provider2 = ScriptedProvider::new("p");
    runtime2.register_provider(provider2).unwrap();
    let state2 = AgentState::new(runtime2);
    assert_eq!(
        state2
            .restore_for("win-b", sid, profile.clone(), messages.clone())
            .unwrap(),
        sid
    );
    // Restored session is owned by the restoring window.
    assert_eq!(state2.export_for("win-b", sid).unwrap(), messages);
    assert_eq!(
        state2.export_for("win-a", sid).err().unwrap().code,
        ErrorCode::NotFound
    );
    // Duplicate restore is rejected.
    assert_eq!(
        state2
            .restore_for("win-b", sid, profile.clone(), messages)
            .err()
            .unwrap()
            .code,
        ErrorCode::InvalidState
    );
    // Another window's session is not listed for win-b.
    let other = state2
        .create_for("win-a", config("p", "m", Some(vec![])))
        .unwrap();
    let listed_b = state2.list_for("win-b");
    assert_eq!(listed_b.len(), 1);
    assert_eq!(listed_b[0]["session_id"], serde_json::json!(sid));
    assert_eq!(listed_b[0]["profile"]["provider_id"], "p");
    assert_eq!(listed_b[0]["profile"]["model"], "m");
    let listed_a = state2.list_for("win-a");
    assert_eq!(listed_a.len(), 1, "win-a sees only its own session");
    assert_eq!(listed_a[0]["session_id"], serde_json::json!(other));
    state2.shutdown().await.unwrap();
}

#[allow(dead_code)]
fn _keep_imports(_: &dyn SessionStore, _: &dyn std::fmt::Debug, _: &dyn Fn(EventStream, Message)) {}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tool_progress_and_cancel_invocation_are_window_owned() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_host_tool(ToolSpec {
            name: "echo".into(),
            description: "Echo".into(),
            parameters: serde_json::json!({"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}),
        })
        .unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("p", "m", Some(vec!["echo"])))
        .unwrap();
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    provider.push(tool_items(
        "echo",
        "call_1",
        serde_json::json!({"text":"A"}),
    ));
    provider.push(text_items("done", 1, 1));
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::ToolInvocationRequested(_)))
        })
        .await
    );
    let invocation = seen
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolInvocationRequested(d) => Some(d.invocation_id),
            _ => None,
        })
        .unwrap();
    // Wrong window cannot report progress or cancel the invocation.
    assert_eq!(
        state
            .tool_progress_for("win-b", invocation, "step 1")
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    assert_eq!(
        state
            .cancel_invocation_for("win-b", sid, invocation)
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    state
        .tool_progress_for("win-a", invocation, "step 1")
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(&e.kind, EventKind::ToolProgress(d) if d.delta == "step 1"))
        })
        .await
    );
    state
        .cancel_invocation_for("win-a", sid, invocation)
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    let events = seen.lock().unwrap().clone();
    let progress_seq = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolProgress(d) if d.delta == "step 1" => Some(e.seq),
            _ => None,
        })
        .expect("tool.progress emitted");
    let completed = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) if d.invocation_id == invocation => {
                Some((e.seq, d.output.clone()))
            }
            _ => None,
        })
        .expect("tool.completed emitted");
    assert!(progress_seq < completed.0);
    assert!(completed.1.is_error);
    assert_eq!(
        completed.1.error.as_ref().unwrap().code,
        ErrorCode::Cancelled
    );
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));
    // Late completion after cancellation is rejected.
    assert_eq!(
        state
            .complete_tool_for("win-a", invocation, ToolOutput::success("late"))
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hook_commands_are_window_owned_and_gate_approvals() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    runtime
        .register_action(ActionConfig {
            tool: ToolSpec {
                name: "echo".into(),
                description: "Echo".into(),
                parameters: serde_json::json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                    "additionalProperties": false
                }),
            },
            title: "Echo tool".into(),
            risk: ActionRiskConfig::Write,
        })
        .unwrap();
    let state = AgentState::new(runtime);
    let hook = state
        .hook_register_for(
            "win-a",
            HookConfig {
                kind: HookKind::OnToolCall,
                approval_policy: Some(ApprovalPolicyConfig::default()),
            },
        )
        .unwrap();
    let sid = state
        .create_for("win-a", config("p", "m", Some(vec!["echo"])))
        .unwrap();
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();

    let hook_request_for = |turn: axiom_core::TurnId| -> Option<axiom_core::HookRequestId> {
        seen.lock().unwrap().iter().find_map(|e| match &e.kind {
            EventKind::HookRequest(d) if e.turn_id == Some(turn) => Some(d.request_id),
            _ => None,
        })
    };

    // Turn 1: wrong window and invalid shape are rejected; allow executes the host tool.
    provider.push(tool_items(
        "echo",
        "call_1",
        serde_json::json!({"text": "x"}),
    ));
    provider.push(text_items("done-1", 1, 1));
    let turn1 = state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(wait_for(Duration::from_secs(3), || hook_request_for(turn1).is_some()).await);
    let req1 = hook_request_for(turn1).unwrap();
    assert_eq!(
        state
            .hook_respond_for(
                "win-b",
                req1,
                HookResponse::from_result(serde_json::json!({}))
            )
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    // Wrong shape stays pending and can be retried.
    assert_eq!(
        state
            .hook_respond_for(
                "win-a",
                req1,
                HookResponse::from_result(serde_json::json!({"fragments": []})),
            )
            .err()
            .unwrap()
            .code,
        ErrorCode::InvalidArgument
    );
    state
        .hook_respond_for(
            "win-a",
            req1,
            HookResponse::from_result(serde_json::json!({})),
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock().unwrap().iter().any(|e| {
                e.turn_id == Some(turn1) && matches!(e.kind, EventKind::ToolInvocationRequested(_))
            })
        })
        .await
    );
    let invocation = seen
        .lock()
        .unwrap()
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolInvocationRequested(d) if e.turn_id == Some(turn1) => {
                Some(d.invocation_id)
            }
            _ => None,
        })
        .unwrap();
    assert_eq!(
        state
            .complete_tool_for("win-b", invocation, ToolOutput::success("ok"))
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );
    state
        .complete_tool_for("win-a", invocation, ToolOutput::success("ok"))
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| e.turn_id == Some(turn1) && matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );

    // Turn 2: deny yields permission_denied without a host invocation.
    provider.push(tool_items(
        "echo",
        "call_2",
        serde_json::json!({"text": "y"}),
    ));
    provider.push(text_items("done-2", 1, 1));
    let turn2 = state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "again".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    assert!(wait_for(Duration::from_secs(3), || hook_request_for(turn2).is_some()).await);
    let req2 = hook_request_for(turn2).unwrap();
    state
        .hook_respond_for(
            "win-a",
            req2,
            HookResponse::from_result(serde_json::json!({
                "output": {
                    "is_error": true,
                    "error": {"code": "permission_denied", "message": "denied by user"}
                }
            })),
        )
        .unwrap();
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| e.turn_id == Some(turn2) && matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    let events = seen.lock().unwrap().clone();
    assert!(events.iter().all(|e| {
        !(e.turn_id == Some(turn2) && matches!(e.kind, EventKind::ToolInvocationRequested(_)))
    }));
    let denied = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::ToolCompleted(d) if e.turn_id == Some(turn2) => Some(d.output.clone()),
            _ => None,
        })
        .unwrap();
    assert!(denied.is_error);
    let error = denied.error.unwrap();
    assert_eq!(error.code, ErrorCode::PermissionDenied);
    assert_eq!(error.message, "denied by user");
    // The denial is paired into the next provider request.
    let requests = provider.requests();
    assert_eq!(requests.len(), 4);
    assert!(
        requests[3]
            .messages
            .iter()
            .any(|m| m.role == Role::Tool && m.text().contains("permission_denied"))
    );

    // Hook ownership: another window cannot unregister; the owner can.
    assert_eq!(
        state.hook_unregister_for("win-b", hook).err().unwrap().code,
        ErrorCode::NotFound
    );
    state.hook_unregister_for("win-a", hook).unwrap();
    assert_eq!(
        state.hook_unregister_for("win-a", hook).err().unwrap().code,
        ErrorCode::NotFound
    );
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_for_returns_outcome_and_rejects_foreign_window() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("p", "m", Some(vec![])))
        .unwrap();
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    provider.push(text_items("hello", 3, 2));

    // A foreign window cannot run turns on this session.
    assert_eq!(
        state
            .run_for(
                "win-b",
                sid,
                TurnInput {
                    text: "x".into(),
                    images: Vec::new()
                }
            )
            .await
            .err()
            .unwrap()
            .code,
        ErrorCode::NotFound
    );

    let outcome = state
        .run_for(
            "win-a",
            sid,
            TurnInput {
                text: "hi".into(),
                images: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome["status"], serde_json::json!("completed"));
    assert_eq!(outcome["reason"], serde_json::json!("complete"));
    assert_eq!(
        outcome["usage"],
        serde_json::json!({"input_tokens": 3, "output_tokens": 2})
    );
    assert_eq!(
        outcome["final_message"]["content"][0]["text"],
        serde_json::json!("hello")
    );
    // The pump still delivered the events to the sink.
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shared_approval_hook_auto_allows_and_denies_by_policy() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = ScriptedProvider::new("p");
    runtime.register_provider(provider.clone()).unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for(
            "win-a",
            config("p", "m", Some(vec!["read_tool", "write_tool"])),
        )
        .unwrap();
    state.ensure_approval_hook("win-a").unwrap();
    state
        .register_action_for(
            "win-a",
            ActionConfig {
                tool: ToolSpec {
                    name: "read_tool".into(),
                    description: "Read".into(),
                    parameters: serde_json::json!({"type":"object","properties":{}}),
                },
                title: "Read".into(),
                risk: ActionRiskConfig::Read,
            },
        )
        .unwrap();
    state
        .register_action_for(
            "win-a",
            ActionConfig {
                tool: ToolSpec {
                    name: "write_tool".into(),
                    description: "Write".into(),
                    parameters: serde_json::json!({"type":"object","properties":{}}),
                },
                title: "Write".into(),
                risk: ActionRiskConfig::Write,
            },
        )
        .unwrap();
    let (seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();

    // read is auto-allowed (default policy) and executes without any hook.request;
    // it is a host tool, so the test completes it like a real frontend would.
    provider.push(tool_items("read_tool", "call_r", serde_json::json!({})));
    provider.push(text_items("after-read", 1, 1));
    let outcome_state = state.clone();
    let seen_for_backfill = seen.clone();
    let backfill = tokio::spawn(async move {
        loop {
            let invocation = {
                let events = seen_for_backfill.lock().unwrap();
                events.iter().find_map(|e| match &e.kind {
                    EventKind::ToolInvocationRequested(d) if d.tool_name == "read_tool" => {
                        Some(d.invocation_id)
                    }
                    _ => None,
                })
            };
            if let Some(invocation) = invocation {
                outcome_state
                    .complete_tool_for("win-a", invocation, ToolOutput::success("read-ok"))
                    .unwrap();
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    });
    let outcome = state
        .run_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .await
        .unwrap();
    backfill.await.unwrap();
    assert_eq!(outcome["status"], serde_json::json!("completed"));
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if !d.output.is_error))
        })
        .await
    );
    // The runtime hook always emits an approval hook.request (its policy is empty);
    // auto-allowed risks are answered by the pump itself, so the read tool ran
    // without the host ever seeing an approval prompt it must answer.
    assert!(seen.lock().unwrap().iter().any(
        |e| matches!(&e.kind, EventKind::HookRequest(d) if d.payload.get("approval")
                .and_then(|a| a.get("risk"))
                .and_then(serde_json::Value::as_str) == Some("read"))
    ));

    // write is not auto-allowed and there is no approval sink: denied permission_denied
    // without executing the host tool; the turn still completes.
    provider.push(tool_items("write_tool", "call_w", serde_json::json!({})));
    provider.push(text_items("after-write", 1, 1));
    let outcome = state
        .run_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome["status"], serde_json::json!("completed"));
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .any(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error))
        })
        .await
    );
    let denied = {
        let events = seen.lock().unwrap();
        events
            .iter()
            .find_map(|e| match &e.kind {
                EventKind::ToolCompleted(d) if e.turn_id.is_some() && d.output.is_error => {
                    Some(d.output.clone())
                }
                _ => None,
            })
            .unwrap()
    };
    assert_eq!(denied.error.unwrap().code, ErrorCode::PermissionDenied);
    // The write tool was never handed to the host for execution.
    let write_requested = seen.lock().unwrap().iter().any(
        |e| matches!(&e.kind, EventKind::ToolInvocationRequested(d) if d.tool_name == "write_tool"),
    );
    assert!(!write_requested);
    // Narrowing auto_allow to nothing also denies read actions.
    state.set_auto_allow_for("win-a", vec![]).unwrap();
    provider.push(tool_items("read_tool", "call_r2", serde_json::json!({})));
    provider.push(text_items("after-deny", 1, 1));
    let outcome = state
        .run_for(
            "win-a",
            sid,
            TurnInput {
                text: "go".into(),
                images: Vec::new(),
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome["status"], serde_json::json!("completed"));
    assert!(
        wait_for(Duration::from_secs(3), || {
            seen.lock()
                .unwrap()
                .iter()
                .filter(|e| matches!(&e.kind, EventKind::ToolCompleted(d) if d.output.is_error))
                .count()
                >= 2
        })
        .await
    );
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn child_streams_auto_subscribe_via_factory_without_parent_mirroring() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    runtime
        .register_provider(Arc::new(RuleProvider { id: "p".into() }))
        .unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for(
            "win-a",
            config("p", "parent", Some(vec!["axiom_spawn_subagent"])),
        )
        .unwrap();
    let (parent_seen, parent_sink) = collect_sink();
    let (child_seen, child_sink) = collect_sink();
    let child_sink_for_factory = child_sink.clone();
    state.set_child_sink_factory(Some(Arc::new(move |_window, _parent, _child| {
        Some(child_sink_for_factory.clone())
    })));
    state
        .subscribe_with_sink("win-a", sid, 0, parent_sink)
        .await
        .unwrap();
    state
        .submit_for(
            "win-a",
            sid,
            TurnInput {
                text: "spawn".into(),
                images: Vec::new(),
            },
        )
        .unwrap();
    // Child stream is auto-pumped to the factory sink.
    assert!(
        wait_for(Duration::from_secs(5), || {
            child_seen
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
        })
        .await
    );
    assert!(
        child_seen
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(&e.kind, EventKind::TextDelta(d) if d.delta == "child-done"))
    );
    assert!(
        wait_for(Duration::from_secs(5), || {
            parent_seen
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(&e.kind, EventKind::TurnCompleted(d) if d.reason == TurnCompletedReason::Complete))
        })
        .await
    );
    // Frozen decision #11: the parent stream never mirrors child events.
    let child_id = child_seen.lock().unwrap().first().unwrap().session_id;
    assert!(
        parent_seen
            .lock()
            .unwrap()
            .iter()
            .all(|e| e.session_id != child_id)
    );
    state.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_waiters_settle_cancelled_when_session_deleted() {
    let runtime = Runtime::new(zero_retry()).unwrap();
    let provider = Arc::new(HangingProvider {
        id: "p".into(),
        started: Arc::new(AtomicUsize::new(0)),
    });
    runtime.register_provider(provider).unwrap();
    let state = AgentState::new(runtime);
    let sid = state
        .create_for("win-a", config("p", "m", Some(vec![])))
        .unwrap();
    let (_seen, sink) = collect_sink();
    state
        .subscribe_with_sink("win-a", sid, 0, sink)
        .await
        .unwrap();
    // No provider script: the turn stays in flight while we delete the session.
    let run_state = state.clone();
    let run_handle = tokio::spawn(async move {
        run_state
            .run_for(
                "win-a",
                sid,
                TurnInput {
                    text: "go".into(),
                    images: Vec::new(),
                },
            )
            .await
    });
    // Give the turn a moment to start, then clean up the window; the in-flight run
    // must settle with `cancelled` (turn cancelled by cleanup, no terminal event wait).
    tokio::time::sleep(Duration::from_millis(100)).await;
    state.cleanup_window("win-a").await;
    let outcome = run_handle.await.unwrap().unwrap();
    assert_eq!(outcome["status"], serde_json::json!("cancelled"));
    state.shutdown().await.unwrap();
}
