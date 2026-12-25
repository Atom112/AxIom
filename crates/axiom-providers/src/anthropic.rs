//! Anthropic Messages streaming provider.

use std::collections::BTreeMap;
use std::time::Duration;

use async_stream::try_stream;
use async_trait::async_trait;
use axiom_core::config::{ProviderConfig, validate_provider_config};
use axiom_core::{
    AxiomError, ChatRequest, ChunkStream, ContentPart, FinishReason, ImageSource, Message,
    Provider, ProviderError, Role, StreamChunk, ToolOutput, Usage,
};
use futures::StreamExt;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::http;
use crate::sse::{SseDecoder, SseEvent};

const RESERVED_EXTRA: &[&str] = &[
    "model",
    "messages",
    "system",
    "tools",
    "stream",
    "max_tokens",
    "temperature",
];

/// Anthropic Messages streaming client.
pub struct Anthropic {
    id: String,
    api_key: String,
    base_url: String,
    headers: BTreeMap<String, String>,
    preserve_thinking: bool,
    client: reqwest::Client,
    idle_timeout: Duration,
}

impl Anthropic {
    pub fn new(config: ProviderConfig) -> Result<Self, AxiomError> {
        Self::with_idle_timeout(config, http::STREAM_IDLE_TIMEOUT)
    }

    /// Like [`Anthropic::new`] with an explicit inter-chunk idle timeout (tests).
    pub fn with_idle_timeout(
        config: ProviderConfig,
        idle_timeout: Duration,
    ) -> Result<Self, AxiomError> {
        validate_provider_config(&config)?;
        let base_url =
            http::resolve_base_url(config.base_url.as_deref(), http::ANTHROPIC_DEFAULT_BASE);
        let client = http::build_client()?;
        Ok(Self {
            id: config.id,
            api_key: config.api_key,
            base_url,
            headers: config.headers,
            preserve_thinking: config.preserve_thinking.unwrap_or(false),
            client,
            idle_timeout,
        })
    }

    fn build_body(&self, req: &ChatRequest) -> Result<Value, ProviderError> {
        http::reject_reserved_extra(&req.params.extra, RESERVED_EXTRA)?;
        if req.params.extra.contains_key("thinking") && !self.preserve_thinking {
            return Err(ProviderError::new(
                "thinking requests require preserve_thinking=true",
            ));
        }
        let mut system_parts: Vec<String> = Vec::new();
        let mut messages: Vec<Value> = Vec::new();
        for msg in &req.messages {
            match msg.role {
                Role::System => {
                    let text = msg.text();
                    if !text.is_empty() {
                        system_parts.push(text);
                    }
                }
                Role::User => {
                    let blocks = if msg.has_image() {
                        msg.content
                            .iter()
                            .map(|part| match part {
                                ContentPart::Text { text } => {
                                    json!({ "type": "text", "text": text })
                                }
                                ContentPart::Image { source, .. } => {
                                    // `detail` is a rendering hint with no Anthropic equivalent.
                                    let ImageSource::Base64 { media_type, data } = source;
                                    json!({
                                        "type": "image",
                                        "source": {
                                            "type": "base64",
                                            "media_type": media_type,
                                            "data": data
                                        }
                                    })
                                }
                            })
                            .collect()
                    } else {
                        vec![json!({ "type": "text", "text": msg.text() })]
                    };
                    push_blocks(&mut messages, "user", blocks);
                }
                Role::Assistant => {
                    let blocks = if self.preserve_thinking {
                        match &msg.anthropic_blocks {
                            Some(existing) if !existing.is_empty() => existing.clone(),
                            _ => rebuild_assistant_blocks(msg),
                        }
                    } else {
                        rebuild_assistant_blocks(msg)
                    };
                    push_blocks(&mut messages, "assistant", blocks);
                }
                Role::Tool => {
                    let text = msg.text();
                    let is_error = serde_json::from_str::<ToolOutput>(&text)
                        .map(|o| o.is_error)
                        .unwrap_or(false);
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id.clone().unwrap_or_default(),
                        "content": text,
                        "is_error": is_error,
                    });
                    push_blocks(&mut messages, "user", vec![block]);
                }
            }
        }
        let mut body = Map::new();
        body.insert("model".into(), Value::String(req.model.clone()));
        body.insert(
            "max_tokens".into(),
            json!(req.params.max_tokens.unwrap_or(4096)),
        );
        if !system_parts.is_empty() {
            body.insert("system".into(), Value::String(system_parts.join("\n\n")));
        }
        body.insert("messages".into(), Value::Array(messages));
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "input_schema": t.parameters,
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }
        body.insert("stream".into(), Value::Bool(true));
        if let Some(temperature) = req.params.temperature {
            body.insert("temperature".into(), json!(temperature));
        }
        for (k, v) in &req.params.extra {
            body.insert(k.clone(), v.clone());
        }
        Ok(Value::Object(body))
    }
}

fn rebuild_assistant_blocks(msg: &Message) -> Vec<Value> {
    let mut blocks = Vec::new();
    let text = msg.text();
    if !text.is_empty() || msg.tool_calls.is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    for call in &msg.tool_calls {
        blocks.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": call.arguments,
        }));
    }
    blocks
}

fn push_blocks(messages: &mut Vec<Value>, role: &str, blocks: Vec<Value>) {
    if let Some(last) = messages.last_mut() {
        let same_role = last.get("role").and_then(Value::as_str) == Some(role);
        if same_role && let Some(content) = last.get_mut("content").and_then(Value::as_array_mut) {
            content.extend(blocks);
            return;
        }
    }
    messages.push(json!({ "role": role, "content": blocks }));
}

fn map_stop_reason(reason: &str) -> FinishReason {
    match reason {
        "end_turn" => FinishReason::Stop,
        "tool_use" => FinishReason::ToolCalls,
        "max_tokens" => FinishReason::Length,
        _ => FinishReason::Other,
    }
}

enum BlockState {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    ToolUse {
        id: String,
        name: String,
        partial_json: String,
    },
    Redacted {
        original: Value,
    },
    Other,
}

struct Block {
    state: BlockState,
    closed: bool,
}

#[derive(Default)]
struct AnthropicState {
    preserve_thinking: bool,
    input_tokens: u64,
    output_tokens: u64,
    stop_reason: Option<FinishReason>,
    blocks: BTreeMap<u32, Block>,
    seen_start: bool,
}

impl AnthropicState {
    fn new(preserve_thinking: bool) -> Self {
        Self {
            preserve_thinking,
            ..Self::default()
        }
    }

    fn on_event(
        &mut self,
        event: &SseEvent,
        out: &mut Vec<StreamChunk>,
    ) -> Result<bool, ProviderError> {
        if event.event.as_deref() == Some("error") {
            return Err(ProviderError::new("anthropic stream error"));
        }
        let value: Value = serde_json::from_str(event.data.trim())
            .map_err(|_| ProviderError::new("malformed JSON in provider event"))?;
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .or(event.event.as_deref())
            .ok_or_else(|| ProviderError::new("provider event missing type"))?
            .to_owned();
        match event_type.as_str() {
            "ping" => {}
            "error" => return Err(ProviderError::new("anthropic stream error")),
            "message_start" => {
                self.seen_start = true;
                if let Some(usage) = value
                    .get("message")
                    .and_then(|m| m.get("usage"))
                    .and_then(Value::as_object)
                {
                    if let Some(v) = usage.get("input_tokens").and_then(Value::as_u64) {
                        self.input_tokens = v;
                    }
                    if let Some(v) = usage.get("output_tokens").and_then(Value::as_u64) {
                        self.output_tokens = v;
                    }
                }
            }
            "content_block_start" => {
                let index = req_index(&value)?;
                let block = value
                    .get("content_block")
                    .and_then(Value::as_object)
                    .ok_or_else(|| {
                        ProviderError::new("content_block_start missing content_block")
                    })?;
                let kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProviderError::new("content_block_start missing block type"))?;
                if self.blocks.contains_key(&index) {
                    return Err(ProviderError::new("duplicate content block index"));
                }
                let state = match kind {
                    "text" => {
                        let text = block
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if !text.is_empty() {
                            out.push(StreamChunk::TextDelta {
                                delta: text.clone(),
                            });
                        }
                        BlockState::Text { text }
                    }
                    "thinking" => {
                        let thinking = block
                            .get("thinking")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_owned();
                        if !thinking.is_empty() {
                            out.push(StreamChunk::ReasoningDelta {
                                delta: thinking.clone(),
                            });
                        }
                        let signature = block
                            .get("signature")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        BlockState::Thinking {
                            thinking,
                            signature,
                        }
                    }
                    "redacted_thinking" => BlockState::Redacted {
                        original: Value::Object(block.clone()),
                    },
                    "tool_use" => {
                        let id = block
                            .get("id")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ProviderError::new("tool_use block missing id"))?
                            .to_owned();
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ProviderError::new("tool_use block missing name"))?
                            .to_owned();
                        out.push(StreamChunk::ToolCallDelta {
                            index,
                            id: Some(id.clone()),
                            name: Some(name.clone()),
                            arguments_delta: String::new(),
                        });
                        BlockState::ToolUse {
                            id,
                            name,
                            partial_json: String::new(),
                        }
                    }
                    _ => BlockState::Other,
                };
                self.blocks.insert(
                    index,
                    Block {
                        state,
                        closed: false,
                    },
                );
            }
            "content_block_delta" => {
                let index = req_index(&value)?;
                let delta = value
                    .get("delta")
                    .and_then(Value::as_object)
                    .ok_or_else(|| ProviderError::new("content_block_delta missing delta"))?;
                let delta_type = delta
                    .get("type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| ProviderError::new("content_block_delta missing delta type"))?;
                let block = self.blocks.get_mut(&index).ok_or_else(|| {
                    ProviderError::new("content_block_delta for unknown block index")
                })?;
                if block.closed {
                    return Err(ProviderError::new("content_block_delta after block stop"));
                }
                match (delta_type, &mut block.state) {
                    ("text_delta", BlockState::Text { text }) => {
                        let piece = delta
                            .get("text")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ProviderError::new("text_delta missing text"))?;
                        text.push_str(piece);
                        if !piece.is_empty() {
                            out.push(StreamChunk::TextDelta {
                                delta: piece.to_owned(),
                            });
                        }
                    }
                    ("thinking_delta", BlockState::Thinking { thinking, .. }) => {
                        let piece = delta
                            .get("thinking")
                            .and_then(Value::as_str)
                            .ok_or_else(|| ProviderError::new("thinking_delta missing thinking"))?;
                        thinking.push_str(piece);
                        if !piece.is_empty() {
                            out.push(StreamChunk::ReasoningDelta {
                                delta: piece.to_owned(),
                            });
                        }
                    }
                    ("signature_delta", BlockState::Thinking { signature, .. }) => {
                        let piece =
                            delta
                                .get("signature")
                                .and_then(Value::as_str)
                                .ok_or_else(|| {
                                    ProviderError::new("signature_delta missing signature")
                                })?;
                        signature.get_or_insert_with(String::new).push_str(piece);
                    }
                    ("input_json_delta", BlockState::ToolUse { partial_json, .. }) => {
                        let piece = delta
                            .get("partial_json")
                            .and_then(Value::as_str)
                            .ok_or_else(|| {
                                ProviderError::new("input_json_delta missing partial_json")
                            })?;
                        partial_json.push_str(piece);
                        if !piece.is_empty() {
                            out.push(StreamChunk::ToolCallDelta {
                                index,
                                id: None,
                                name: None,
                                arguments_delta: piece.to_owned(),
                            });
                        }
                    }
                    ("citations_delta", _) => {}
                    // Unknown delta types for a known block are ignored for forward compatibility.
                    _ => {}
                }
            }
            "content_block_stop" => {
                let index = req_index(&value)?;
                let block = self
                    .blocks
                    .get_mut(&index)
                    .ok_or_else(|| ProviderError::new("content_block_stop for unknown block"))?;
                if block.closed {
                    return Err(ProviderError::new("duplicate content_block_stop"));
                }
                block.closed = true;
            }
            "message_delta" => {
                if let Some(delta) = value.get("delta").and_then(Value::as_object)
                    && let Some(reason) = delta.get("stop_reason")
                    && !reason.is_null()
                {
                    let reason = reason
                        .as_str()
                        .ok_or_else(|| ProviderError::new("stop_reason must be a string"))?;
                    self.stop_reason = Some(map_stop_reason(reason));
                }
                if let Some(usage) = value.get("usage").and_then(Value::as_object) {
                    if let Some(v) = usage.get("input_tokens").and_then(Value::as_u64) {
                        self.input_tokens = v;
                    }
                    if let Some(v) = usage.get("output_tokens").and_then(Value::as_u64) {
                        self.output_tokens = v;
                    }
                }
            }
            "message_stop" => {
                if !self.seen_start {
                    return Err(ProviderError::new("message_stop without message_start"));
                }
                if self.blocks.values().any(|b| !b.closed) {
                    return Err(ProviderError::new(
                        "unclosed content block before message_stop",
                    ));
                }
                let reason = self
                    .stop_reason
                    .ok_or_else(|| ProviderError::new("message_stop without stop_reason"))?;
                if self.preserve_thinking && !self.blocks.is_empty() {
                    let mut native = Vec::new();
                    for block in self.blocks.values() {
                        match &block.state {
                            BlockState::Text { text } => {
                                native.push(json!({ "type": "text", "text": text }));
                            }
                            BlockState::Thinking {
                                thinking,
                                signature,
                            } => {
                                let mut obj = Map::new();
                                obj.insert("type".into(), Value::String("thinking".into()));
                                obj.insert("thinking".into(), Value::String(thinking.clone()));
                                if let Some(sig) = signature {
                                    obj.insert("signature".into(), Value::String(sig.clone()));
                                }
                                native.push(Value::Object(obj));
                            }
                            BlockState::ToolUse {
                                id,
                                name,
                                partial_json,
                            } => {
                                let input: Value = if partial_json.trim().is_empty() {
                                    json!({})
                                } else {
                                    serde_json::from_str(partial_json).map_err(|_| {
                                        ProviderError::new(
                                            "invalid JSON in tool_use input_json_delta",
                                        )
                                    })?
                                };
                                if !input.is_object() {
                                    return Err(ProviderError::new(
                                        "tool_use input must be a JSON object",
                                    ));
                                }
                                native.push(json!({
                                    "type": "tool_use",
                                    "id": id,
                                    "name": name,
                                    "input": input,
                                }));
                            }
                            BlockState::Redacted { original } => {
                                native.push(original.clone());
                            }
                            BlockState::Other => {}
                        }
                    }
                    if !native.is_empty() {
                        out.push(StreamChunk::AnthropicBlocks(native));
                    }
                }
                out.push(StreamChunk::Usage {
                    usage: Usage {
                        input_tokens: self.input_tokens,
                        output_tokens: self.output_tokens,
                    },
                });
                out.push(StreamChunk::Finish { reason });
                return Ok(true);
            }
            _ => {
                // Unknown non-error events are ignored.
            }
        }
        Ok(false)
    }
}

fn req_index(value: &Value) -> Result<u32, ProviderError> {
    value
        .get("index")
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| ProviderError::new("provider event missing content block index"))
}

#[async_trait]
impl Provider for Anthropic {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> Result<ChunkStream, ProviderError> {
        if cancel.is_cancelled() {
            return Err(http::cancelled_error());
        }
        let body = self.build_body(&req)?;
        let url = http::join_url(&self.base_url, "messages");
        let builder = self
            .client
            .post(url)
            .header("x-api-key", self.api_key.as_str())
            .header("anthropic-version", "2023-06-01")
            .json(&body);
        let builder = http::apply_custom_headers(builder, &self.headers);
        let send = builder.send();
        let response = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(http::cancelled_error()),
            result = send => result.map_err(|_| ProviderError::network("request failed"))?,
        };
        let status = response.status();
        if !status.is_success() {
            return Err(http::status_error(status, response.headers()));
        }
        let preserve_thinking = self.preserve_thinking;
        let idle_timeout = self.idle_timeout;
        let stream = try_stream! {
            let mut bytes_stream = response.bytes_stream();
            let mut decoder = SseDecoder::new();
            let mut state = AnthropicState::new(preserve_thinking);
            let mut finished = false;
            while !finished {
                let next = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Some(Err(http::cancelled_error())),
                    next = tokio::time::timeout(idle_timeout, bytes_stream.next()) => {
                        match next {
                            Err(_elapsed) => Some(Err(ProviderError::network("stream idle timeout"))),
                            Ok(item) => item.map(|i| {
                                i.map_err(|_| ProviderError::network("stream read failed"))
                            }),
                        }
                    }
                };
                match next {
                    None => {
                        decoder.finish()?;
                        break;
                    }
                    Some(Ok(bytes)) => {
                        for event in decoder.push(&bytes)? {
                            let mut out = Vec::new();
                            finished = state.on_event(&event, &mut out)?;
                            for chunk in out {
                                yield chunk;
                            }
                            if finished {
                                break;
                            }
                        }
                    }
                    Some(Err(error)) => {
                        Err(error)?;
                    }
                }
            }
            if !finished {
                Err(ProviderError::new("stream ended before message_stop"))?;
            }
        };
        Ok(Box::pin(stream))
    }
}
