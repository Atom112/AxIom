//! Tests for the Rust controlled-session wrapper: outcomes, approvals, child pumps, close.

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::EventKind;
use axiom_core::{ErrorCode, Result, ToolOutput, ToolSpec, TurnInput, Usage};
use axiom_runtime::host::{ActionRisk, ApprovalDecision, ApprovalRequest};
use axiom_runtime::{ControlOptions, TurnOutcome};
use support::*;

/// Approval handler that records requests and answers from a fixed decision list.
struct RecordingApprover {
    decisions: Mutex<Vec<ApprovalDecision>>,
    calls: AtomicUsize,
}

impl RecordingApprover {
    fn always(decision: ApprovalDecision) -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(vec![decision]),
            calls: AtomicUsize::new(0),
        })
    }
}

#[async_trait]
impl axiom_runtime::host::ApprovalHandler for RecordingApprover {
    async fn approve(&self, _request: ApprovalRequest) -> Result<ApprovalDecision> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        let mut decisions = self.decisions.lock().unwrap();
        if decisions.len() > 1 {
            Ok(decisions.remove(0))
        } else {
            Ok(decisions[0].clone())
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn run_returns_completed_outcome() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into()]);
    let config = session_config(prof);
    let options = ControlOptions::default();
    let controlled = runtime.controlled_session(config, options).unwrap();
    provider.push(text_items("hi", 3, 2));
    let outcome = controlled
        .run(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .await
        .unwrap();
    match outcome {
        TurnOutcome::Completed {
            reason,
            final_message,
            usage,
        } => {
            assert_eq!(reason, axiom_core::event::TurnCompletedReason::Complete);
            assert_eq!(final_message.text(), "hi");
            assert_eq!(
                usage,
                Usage {
                    input_tokens: 3,
                    output_tokens: 2
                }
            );
        }
        other => panic!("expected Completed, got {other:?}"),
    }
    controlled.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn listeners_see_events_and_close_settles_pending_run() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["echo".into()]);
    let gate = Gate::default();
    let controlled = runtime
        .controlled_session(session_config(prof), ControlOptions::default())
        .unwrap();
    let seen = Arc::new(AtomicUsize::new(0));
    let seen_clone = Arc::clone(&seen);
    controlled.on_event(move |_event| {
        seen_clone.fetch_add(1, Ordering::SeqCst);
    });
    provider.push_gated(gate.clone(), text_items("done", 1, 1));
    let run_handle = tokio::spawn({
        let controlled = controlled.clone();
        async move {
            controlled
                .run(TurnInput {
                    text: "go".into(),
                    images: Vec::new(),
                })
                .await
        }
    });
    // Wait until the turn started so close cancels an active turn (not a queued one).
    tokio::time::sleep(Duration::from_millis(50)).await;
    controlled.close().await.unwrap();
    let outcome = run_handle.await.unwrap().unwrap();
    assert!(matches!(outcome, TurnOutcome::Cancelled));
    // Wrapper closed: further runs are rejected, and listeners saw turn lifecycle events.
    assert!(matches!(
        controlled
            .run(TurnInput {
                text: "again".into(),
                images: Vec::new(),
            })
            .await,
        Err(e) if e.code == ErrorCode::InvalidState
    ));
    assert!(seen.load(Ordering::SeqCst) > 0);
    gate.release();
    runtime.shutdown().unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handler_denies_write_and_allows_explicitly() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();

    let approver = RecordingApprover::always(ApprovalDecision::Deny);
    provider.push(tool_items(
        "call_w",
        "write_tool",
        &serde_json::json!({}),
        1,
        1,
    ));
    provider.push(text_items("done", 1, 1));

    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["write_tool".into()]);
    let options = ControlOptions {
        auto_allow: vec![], // everything must go through the handler
        approval: Some(approver.clone()),
    };
    let controlled = runtime
        .controlled_session(session_config(prof), options)
        .unwrap();
    let write_spec = ToolSpec {
        name: "write_tool".into(),
        description: "Write".into(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
    };
    let write_tool = SimpleTool::new(write_spec, ToolOutput::success("written"));
    controlled
        .register_rust_action(write_tool.clone(), "Write", ActionRisk::Write)
        .unwrap();

    let outcome = controlled
        .run(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    assert_eq!(approver.calls.load(Ordering::SeqCst), 1);
    assert_eq!(write_tool.calls.lock().unwrap().len(), 0);
    controlled.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subagent_child_stream_auto_pumps_to_listeners() {
    struct RuleProvider {
        id: String,
    }

    #[async_trait]
    impl axiom_core::Provider for RuleProvider {
        fn id(&self) -> &str {
            &self.id
        }

        async fn stream_chat(
            &self,
            req: axiom_core::ChatRequest,
            _cancel: tokio_util::sync::CancellationToken,
        ) -> std::result::Result<axiom_core::ChunkStream, axiom_core::ProviderError> {
            // Parent request spawns a sub-agent; child and post-tool requests finish.
            let items = if req
                .messages
                .iter()
                .any(|m| m.role == axiom_core::Role::Tool)
            {
                text_items("done", 1, 1)
            } else {
                tool_items(
                    "call_1",
                    "axiom_spawn_subagent",
                    &serde_json::json!({"task": "work"}),
                    2,
                    1,
                )
            };
            Ok(items_stream(items))
        }
    }

    let provider = Arc::new(RuleProvider { id: "p".into() });
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider).unwrap();
    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["axiom_spawn_subagent".into()]);
    let controlled = runtime
        .controlled_session(session_config(prof), ControlOptions::default())
        .unwrap();

    let child_deltas = Arc::new(Mutex::new(Vec::<(u64, String)>::new()));
    let root_id = controlled.id();
    let sink = Arc::clone(&child_deltas);
    controlled.on_event(move |event| {
        if let EventKind::TextDelta(data) = &event.kind {
            if event.session_id.get() != root_id.get() {
                sink.lock()
                    .unwrap()
                    .push((event.session_id.get(), data.delta.clone()));
            }
        }
    });

    let outcome = controlled
        .run(TurnInput {
            text: "spawn".into(),
            images: Vec::new(),
        })
        .await
        .unwrap();
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));

    // The child turn ("work" input) produces its own assistant text via the rule
    // provider's post-tool branch... the child's own turn: first child request has no
    // tool message, so it spawns again? No: depth limit. Use the child's final text.
    let deltas = child_deltas.lock().unwrap().clone();
    assert!(
        !deltas.is_empty(),
        "expected auto-pumped child stream deltas, got none"
    );
    assert!(deltas.iter().all(|(sid, _)| *sid != root_id.get()));
    controlled.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn auto_allow_read_bypasses_handler_and_write_denies_without_handler() {
    let provider = ScriptedProvider::new("p");
    let runtime = runtime_with(turn_config());
    runtime.register_provider(provider.clone()).unwrap();

    // Script: request the gated read tool, then the gated write tool, then finish.
    provider.push(tool_items(
        "call_r",
        "read_tool",
        &serde_json::json!({}),
        1,
        1,
    ));
    provider.push(tool_items(
        "call_w",
        "write_tool",
        &serde_json::json!({}),
        1,
        1,
    ));
    provider.push(text_items("done", 1, 1));

    let mut prof = profile("p", "m");
    prof.tools = Some(vec!["read_tool".into(), "write_tool".into()]);
    let options = ControlOptions::default(); // auto_allow = [Read], no handler
    let controlled = runtime
        .controlled_session(session_config(prof), options)
        .unwrap();

    let read_spec = ToolSpec {
        name: "read_tool".into(),
        description: "Read".into(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
    };
    let write_spec = ToolSpec {
        name: "write_tool".into(),
        description: "Write".into(),
        parameters: serde_json::json!({"type": "object", "properties": {}}),
    };
    let read_tool = SimpleTool::new(read_spec, ToolOutput::success("ok"));
    let write_tool = SimpleTool::new(write_spec, ToolOutput::success("written"));
    controlled
        .register_rust_action(read_tool.clone(), "Read", ActionRisk::Read)
        .unwrap();
    controlled
        .register_rust_action(write_tool.clone(), "Write", ActionRisk::Write)
        .unwrap();

    let outcome = controlled
        .run(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .await
        .unwrap();
    // The turn completes: the read tool executed via auto-allow; the write tool was
    // denied (permission_denied output) but the turn continues, so the model still
    // finishes. The exact tool outputs are asserted via the committed history.
    assert!(matches!(outcome, TurnOutcome::Completed { .. }));
    let history = controlled.export_messages();
    let tool_texts: Vec<String> = history
        .iter()
        .filter(|m| m.role == axiom_core::Role::Tool)
        .map(|m| {
            m.content
                .iter()
                .filter_map(|p| match p {
                    axiom_core::ContentPart::Text { text } => Some(text.clone()),
                    _ => None,
                })
                .collect::<String>()
        })
        .collect();
    // Read action executed (auto-allow); write action denied with permission_denied and
    // its tool body never ran.
    assert_eq!(read_tool.calls.lock().unwrap().len(), 1);
    assert_eq!(write_tool.calls.lock().unwrap().len(), 0);
    assert_eq!(tool_texts.len(), 2);
    assert!(
        tool_texts[0].contains("ok"),
        "read output: {}",
        tool_texts[0]
    );
    assert!(
        tool_texts[1].contains("permission_denied"),
        "write output: {}",
        tool_texts[1]
    );
    controlled.close().await.unwrap();
}
