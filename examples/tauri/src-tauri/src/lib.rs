//! Tauri v2 example backend: Rust tool + frontend host tool + bridge script dispatch at forward time.
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::{Event, EventKind, ProviderRequestData};
use axiom_core::{
    AxiomError, ErrorCode, RequestId, Role, RuntimeConfig, StreamChunk, Tool, ToolContext,
    ToolOutput, ToolSpec, Usage,
};
use axiom_runtime::Runtime;
use axiom_tauri::AgentState;
use serde_json::{json, Value};
use tauri::Manager;

struct RustEchoTool;

#[async_trait]
impl Tool for RustEchoTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "rust_echo".into(),
            description: "Rust-side echo tool".into(),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
                "additionalProperties": false
            }),
        }
    }

    async fn call(&self, args: Value, _ctx: ToolContext) -> std::result::Result<ToolOutput, AxiomError> {
        let text = args
            .get("text")
            .and_then(Value::as_str)
            .ok_or_else(|| AxiomError::new(ErrorCode::InvalidArgument, "text must be a string"))?;
        Ok(ToolOutput::success(Value::String(format!("rust-{text}"))))
    }
}

async fn emit(rt: &Runtime, id: RequestId, chunk: StreamChunk) -> bool {
    for _ in 0..400 {
        match rt.provider_emit(id, chunk.clone()) {
            Ok(()) => return true,
            Err(e) if e.message == "provider_queue_full" => {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            Err(_) => return false,
        }
    }
    false
}

async fn drive_bridge(runtime: Runtime, data: ProviderRequestData) {
    let id = data.request_id;
    let request = data.request;
    let messages = &request.messages;
    let last_user = messages
        .iter()
        .rev()
        .find(|m| m.role == Role::User)
        .map(|m| m.text())
        .unwrap_or_default();
    let tool_results = messages.iter().filter(|m| m.role == Role::Tool).count();

    let mut finish = "stop";
    if last_user.contains("child task") {
        if tool_results == 0 {
            let args = json!({"text": "child"});
            let _ = emit(
                &runtime,
                id,
                StreamChunk::ToolCallDelta {
                    index: 0,
                    id: Some("call_child_echo".into()),
                    name: Some("echo".into()),
                    arguments_delta: args.to_string(),
                },
            )
            .await;
            finish = "tool_calls";
        } else {
            let _ = emit(&runtime, id, StreamChunk::TextDelta { delta: "child-ok".into() }).await;
        }
    } else {
        match tool_results {
            0 => {
                let _ = emit(
                    &runtime,
                    id,
                    StreamChunk::ToolCallDelta {
                        index: 0,
                        id: Some("call_front".into()),
                        name: Some("echo".into()),
                        arguments_delta: json!({"text":"hi"}).to_string(),
                    },
                )
                .await;
                finish = "tool_calls";
            }
            1 => {
                let _ = emit(
                    &runtime,
                    id,
                    StreamChunk::ToolCallDelta {
                        index: 0,
                        id: Some("call_rust".into()),
                        name: Some("rust_echo".into()),
                        arguments_delta: json!({"text":"hi"}).to_string(),
                    },
                )
                .await;
                finish = "tool_calls";
            }
            2 => {
                let _ = emit(
                    &runtime,
                    id,
                    StreamChunk::ToolCallDelta {
                        index: 0,
                        id: Some("call_slow".into()),
                        name: Some("slow".into()),
                        arguments_delta: json!({}).to_string(),
                    },
                )
                .await;
                finish = "tool_calls";
            }
            3 => {
                let _ = emit(
                    &runtime,
                    id,
                    StreamChunk::ToolCallDelta {
                        index: 0,
                        id: Some("call_write".into()),
                        name: Some("write_action".into()),
                        arguments_delta: json!({"text":"approval?"}).to_string(),
                    },
                )
                .await;
                finish = "tool_calls";
            }
            4 => {
                let _ = emit(
                    &runtime,
                    id,
                    StreamChunk::ToolCallDelta {
                        index: 0,
                        id: Some("call_spawn".into()),
                        name: Some("axiom_spawn_subagent".into()),
                        arguments_delta: json!({"task":"child task"}).to_string(),
                    },
                )
                .await;
                finish = "tool_calls";
            }
            _ => {
                let _ = emit(&runtime, id, StreamChunk::TextDelta { delta: "root-ok".into() }).await;
            }
        }
    }
    let _ = emit(
        &runtime,
        id,
        StreamChunk::Usage { usage: Usage { input_tokens: 2, output_tokens: 1 } },
    )
    .await;
    let reason = match finish {
        "tool_calls" => axiom_core::FinishReason::ToolCalls,
        _ => axiom_core::FinishReason::Stop,
    };
    let _ = emit(&runtime, id, StreamChunk::Finish { reason }).await;
    let _ = runtime.provider_complete(id, None);
}

fn spawn_bridge_dispatch(observer_rt: Runtime, batch: &[std::sync::Arc<Event>]) {
    for event in batch {
        if let EventKind::ProviderRequest(data) = &event.kind {
            let runtime = observer_rt.clone();
            let request = data.clone();
            tokio::spawn(async move {
                drive_bridge(runtime, request).await;
            });
        }
    }
}

/// Example-only smoke commands; they never enter the reusable `axiom-tauri` library.
#[tauri::command]
fn demo_is_smoke() -> bool {
    std::env::var("AXIOM_SMOKE").ok().as_deref() == Some("1")
}

/// Example-only: mirrors renderer log/error lines to stderr so smoke failures are visible.
#[tauri::command]
fn demo_log(level: String, message: String) {
    eprintln!("[smoke:{level}] {message}");
}

#[tauri::command]
fn demo_exit(app: tauri::AppHandle, code: i32) {
    app.exit(code);
}

/// Builds the example runtime, registers tools and bridge dispatch, and runs the Tauri app.
pub fn run() {
    let mut config = RuntimeConfig::default();
    config.retry.max_retries = 0;
    let runtime = Runtime::new(config).expect("create runtime");
    runtime
        .register_provider_bridge(axiom_core::BridgeConfig { id: "script".into() })
        .expect("bridge");
    runtime
        .register_host_tool(ToolSpec {
            name: "echo".into(),
            description: "Frontend-filled echo tool".into(),
            parameters: json!({
                "type": "object",
                "properties": { "text": { "type": "string" } },
                "required": ["text"],
                "additionalProperties": false
            }),
        })
        .expect("host tool");
    runtime
        .register_host_tool(ToolSpec {
            name: "slow".into(),
            description: "Frontend-controlled slow tool used to demo progress and cancellation".into(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        })
        .expect("slow host tool");
    runtime.register_tool(Arc::new(RustEchoTool)).expect("rust tool");

    let state = AgentState::new(runtime);
    let observer_rt = state.runtime().clone();
    state.set_event_observer(Some(Arc::new(move |batch: &[std::sync::Arc<Event>]| {
        spawn_bridge_dispatch(observer_rt.clone(), batch);
    })));

    tauri::Builder::default()
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            axiom_tauri::axiom_create,
            axiom_tauri::axiom_restore,
            axiom_tauri::axiom_list_sessions,
            axiom_tauri::axiom_submit,
            axiom_tauri::axiom_subscribe,
            axiom_tauri::axiom_unsubscribe,
            axiom_tauri::axiom_cancel,
            axiom_tauri::axiom_complete_tool,
            axiom_tauri::axiom_tool_progress,
            axiom_tauri::axiom_cancel_invocation,
            axiom_tauri::axiom_hook_register,
            axiom_tauri::axiom_hook_unregister,
            axiom_tauri::axiom_hook_respond,
            axiom_tauri::axiom_run,
            axiom_tauri::axiom_ensure_approval_hook,
            axiom_tauri::axiom_register_action,
            axiom_tauri::axiom_unregister_action,
            axiom_tauri::axiom_set_auto_allow,
            axiom_tauri::axiom_set_approval_channel,
            axiom_tauri::axiom_export_messages,
            axiom_tauri::axiom_delete,
            demo_is_smoke,
            demo_log,
            demo_exit
        ])
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::Destroyed = event {
                let state = window.state::<AgentState>().inner().clone();
                let label = window.label().to_owned();
                tauri::async_runtime::spawn(async move {
                    state.cleanup_window(&label).await;
                });
            }
        })
        .run(tauri::generate_context!())
        .expect("run Tauri application");
}
