//! Opt-in smoke tests against real provider endpoints. Skipped unless
//! AXIOM_SMOKE_OPENAI_KEY / AXIOM_SMOKE_ANTHROPIC_KEY are set. Never run in CI:
//! keys are read from the environment at runtime, never stored, and failures
//! print error codes only (the provider layer already omits bodies/headers).

use std::collections::BTreeMap;

use axiom_core::{
    ChatRequest, ContentPart, FinishReason, GenerationParams, Message, ProviderConfig,
    ProviderKind, Role, StreamChunk, ToolCall, ToolOutput, ToolSpec,
};
use axiom_providers::build_provider;
use futures::StreamExt;
use serde_json::json;
use tokio_util::sync::CancellationToken;

fn env_key(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn model_for(env_model: &str, fallback: &str) -> String {
    std::env::var(env_model)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

fn base_url(env_name: &str) -> Option<String> {
    std::env::var(env_name)
        .ok()
        .filter(|v| !v.trim().is_empty())
}

fn openai_config(key: String) -> ProviderConfig {
    ProviderConfig {
        id: "openai".into(),
        kind: ProviderKind::OpenAiCompatible,
        api_key: key,
        base_url: base_url("AXIOM_SMOKE_OPENAI_BASE_URL"),
        headers: BTreeMap::new(),
        preserve_thinking: None,
    }
}

fn anthropic_config(key: String) -> ProviderConfig {
    ProviderConfig {
        id: "anthropic".into(),
        kind: ProviderKind::Anthropic,
        api_key: key,
        base_url: base_url("AXIOM_SMOKE_ANTHROPIC_BASE_URL"),
        headers: BTreeMap::new(),
        preserve_thinking: None,
    }
}

fn smoke_request(model: &str, with_tools: bool) -> ChatRequest {
    ChatRequest {
        model: model.into(),
        messages: vec![
            Message::system("You are a smoke test. Follow instructions exactly."),
            Message::user("Reply with exactly the word: ok"),
        ],
        tools: if with_tools {
            vec![ToolSpec {
                name: "echo".into(),
                description: "Echo the provided text back.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"]
                }),
            }]
        } else {
            Vec::new()
        },
        params: GenerationParams {
            temperature: Some(0.0),
            max_tokens: Some(64),
            extra: Default::default(),
        },
    }
}

/// Collect a full chunk stream, asserting only protocol invariants:
/// exactly one Usage, exactly one Finish, Usage strictly before Finish,
/// and (for text turns) at least one TextDelta, or (for tool turns) at
/// least one ToolCallDelta.
async fn assert_stream_invariants(
    expect_text_delta: bool,
    provider: std::sync::Arc<dyn axiom_core::Provider>,
    req: ChatRequest,
) -> Result<Vec<StreamChunk>, axiom_core::ProviderError> {
    let mut stream = provider.stream_chat(req, CancellationToken::new()).await?;
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk?);
    }
    let text_deltas = chunks
        .iter()
        .filter(|c| matches!(c, StreamChunk::TextDelta { .. }))
        .count();
    let usage_idx: Vec<usize> = chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| matches!(c, StreamChunk::Usage { .. }))
        .map(|(i, _)| i)
        .collect();
    let finish_idx: Vec<usize> = chunks
        .iter()
        .enumerate()
        .filter(|(_, c)| matches!(c, StreamChunk::Finish { .. }))
        .map(|(i, _)| i)
        .collect();
    let tool_call_deltas = chunks
        .iter()
        .filter(|c| matches!(c, StreamChunk::ToolCallDelta { .. }))
        .count();
    if expect_text_delta {
        assert!(text_deltas >= 1, "expected at least one TextDelta");
    } else {
        // A tool-request turn legitimately emits tool_use blocks with no
        // text: the model answers via the tool call, not prose. DeepSeek's
        // Anthropic-compatible endpoint also emits a thinking block first.
        assert!(
            tool_call_deltas >= 1,
            "expected at least one ToolCallDelta on a tool turn"
        );
    }
    assert_eq!(usage_idx.len(), 1, "expected exactly one Usage chunk");
    assert_eq!(finish_idx.len(), 1, "expected exactly one Finish chunk");
    assert!(
        usage_idx[0] < finish_idx[0],
        "Usage must precede Finish (got usage at {usage_idx:?}, finish at {finish_idx:?})"
    );
    Ok(chunks)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_compatible_live_smoke() {
    let Some(key) = env_key("AXIOM_SMOKE_OPENAI_KEY") else {
        eprintln!("skipping: AXIOM_SMOKE_OPENAI_KEY not set");
        return;
    };
    let provider = build_provider(openai_config(key)).unwrap();
    let model = model_for("AXIOM_SMOKE_OPENAI_MODEL", "gpt-4o-mini");
    let chunks = assert_stream_invariants(true, provider, smoke_request(&model, false))
        .await
        .unwrap();
    let reason = chunks
        .iter()
        .find_map(|c| match c {
            StreamChunk::Finish { reason } => Some(*reason),
            _ => None,
        })
        .expect("finish chunk");
    assert_eq!(reason, FinishReason::Stop);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_live_smoke() {
    let Some(key) = env_key("AXIOM_SMOKE_ANTHROPIC_KEY") else {
        eprintln!("skipping: AXIOM_SMOKE_ANTHROPIC_KEY not set");
        return;
    };
    let provider = build_provider(anthropic_config(key)).unwrap();
    let model = model_for("AXIOM_SMOKE_ANTHROPIC_MODEL", "claude-3-5-haiku-latest");
    let chunks = assert_stream_invariants(true, provider, smoke_request(&model, false))
        .await
        .unwrap();
    let reason = chunks
        .iter()
        .find_map(|c| match c {
            StreamChunk::Finish { reason } => Some(*reason),
            _ => None,
        })
        .expect("finish chunk");
    assert_eq!(reason, FinishReason::Stop);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_live_smoke_tool_round_trip() {
    let Some(key) = env_key("AXIOM_SMOKE_ANTHROPIC_KEY") else {
        eprintln!("skipping: AXIOM_SMOKE_ANTHROPIC_KEY not set");
        return;
    };
    let provider = build_provider(anthropic_config(key)).unwrap();
    let model = model_for("AXIOM_SMOKE_ANTHROPIC_MODEL", "claude-3-5-haiku-latest");

    // Turn 1: ask the model to call the tool.
    let mut req = smoke_request(&model, true);
    req.messages[1] = Message::user("Call the echo tool with text \"smoke\".");
    let chunks = assert_stream_invariants(false, provider.clone(), req.clone())
        .await
        .unwrap();
    assert_eq!(
        chunks
            .iter()
            .find_map(|c| match c {
                StreamChunk::Finish { reason } => Some(*reason),
                _ => None,
            })
            .expect("finish chunk"),
        FinishReason::ToolCalls,
        "expected the model to request a tool call"
    );

    // Assemble the tool call from deltas.
    let mut call_id = String::new();
    let mut call_name = String::new();
    let mut call_args = String::new();
    for chunk in &chunks {
        if let StreamChunk::ToolCallDelta {
            id,
            name,
            arguments_delta,
            ..
        } = chunk
        {
            if let Some(id) = id {
                call_id.push_str(id);
            }
            if let Some(name) = name {
                call_name.push_str(name);
            }
            call_args.push_str(arguments_delta);
        }
    }
    assert!(!call_id.is_empty(), "tool call id missing");
    assert!(!call_name.is_empty(), "tool call name missing");
    let arguments = serde_json::from_str::<serde_json::Value>(&call_args)
        .expect("assembled tool arguments are valid JSON");
    assert!(
        arguments.is_object(),
        "tool arguments must be a JSON object"
    );
    assert_eq!(
        arguments.get("text").and_then(|v| v.as_str()),
        Some("smoke"),
        "tool arguments text mismatch"
    );

    // Turn 2: append the assistant tool-call message and the tool result.
    let assistant_tool_call = Message {
        role: Role::Assistant,
        content: Vec::new(),
        tool_calls: vec![ToolCall {
            id: call_id.clone(),
            name: call_name.clone(),
            arguments: arguments.clone(),
        }],
        tool_call_id: None,
        name: None,
        anthropic_blocks: None,
    };
    let tool_result = Message {
        role: Role::Tool,
        content: vec![ContentPart::text(
            serde_json::to_string(&ToolOutput::success("smoke")).unwrap(),
        )],
        tool_calls: Vec::new(),
        tool_call_id: Some(call_id),
        name: None,
        anthropic_blocks: None,
    };
    req.messages.push(assistant_tool_call);
    req.messages.push(tool_result);
    let chunks = assert_stream_invariants(true, provider, req).await.unwrap();
    assert_eq!(
        chunks
            .iter()
            .find_map(|c| match c {
                StreamChunk::Finish { reason } => Some(*reason),
                _ => None,
            })
            .expect("finish chunk"),
        FinishReason::Stop
    );
}
