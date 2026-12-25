//! OpenAI Chat Completions streaming provider.

use std::collections::BTreeMap;
use std::time::Duration;

use async_stream::try_stream;
use async_trait::async_trait;
use axiom_core::config::{ProviderConfig, validate_provider_config};
use axiom_core::{
    AxiomError, ChatRequest, ChunkStream, ContentPart, FinishReason, ImageSource, Message,
    Provider, ProviderError, Role, StreamChunk, Usage,
};
use futures::StreamExt;
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::http;
use crate::sse::{SseDecoder, SseEvent};

const RESERVED_EXTRA: &[&str] = &[
    "model",
    "messages",
    "tools",
    "stream",
    "stream_options",
    "temperature",
    "max_tokens",
];

/// OpenAI-compatible (Chat Completions) streaming client.
pub struct OpenAiCompatible {
    id: String,
    api_key: String,
    base_url: String,
    headers: BTreeMap<String, String>,
    client: reqwest::Client,
    idle_timeout: Duration,
}

impl OpenAiCompatible {
    pub fn new(config: ProviderConfig) -> Result<Self, AxiomError> {
        Self::with_idle_timeout(config, http::STREAM_IDLE_TIMEOUT)
    }

    /// Like [`OpenAiCompatible::new`] with an explicit inter-chunk idle timeout (tests).
    pub fn with_idle_timeout(
        config: ProviderConfig,
        idle_timeout: Duration,
    ) -> Result<Self, AxiomError> {
        validate_provider_config(&config)?;
        let base_url =
            http::resolve_base_url(config.base_url.as_deref(), http::OPENAI_DEFAULT_BASE);
        let client = http::build_client()?;
        Ok(Self {
            id: config.id,
            api_key: config.api_key,
            base_url,
            headers: config.headers,
            client,
            idle_timeout,
        })
    }

    fn build_body(req: &ChatRequest) -> Result<Value, ProviderError> {
        http::reject_reserved_extra(&req.params.extra, RESERVED_EXTRA)?;
        let messages: Vec<Value> = req.messages.iter().map(openai_message).collect();
        let mut body = Map::new();
        body.insert("model".into(), Value::String(req.model.clone()));
        body.insert("messages".into(), Value::Array(messages));
        if !req.tools.is_empty() {
            let tools: Vec<Value> = req
                .tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "function": {
                            "name": t.name,
                            "description": t.description,
                            "parameters": t.parameters,
                        }
                    })
                })
                .collect();
            body.insert("tools".into(), Value::Array(tools));
        }
        body.insert("stream".into(), Value::Bool(true));
        body.insert("stream_options".into(), json!({ "include_usage": true }));
        if let Some(temperature) = req.params.temperature {
            body.insert("temperature".into(), json!(temperature));
        }
        if let Some(max_tokens) = req.params.max_tokens {
            body.insert("max_tokens".into(), json!(max_tokens));
        }
        for (k, v) in &req.params.extra {
            body.insert(k.clone(), v.clone());
        }
        Ok(Value::Object(body))
    }
}

fn openai_message(msg: &Message) -> Value {
    match msg.role {
        Role::System => json!({ "role": "system", "content": msg.text() }),
        Role::User if msg.has_image() => {
            let content: Vec<Value> = msg
                .content
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => json!({ "type": "text", "text": text }),
                    ContentPart::Image { source, detail } => {
                        let ImageSource::Base64 { media_type, data } = source;
                        let mut image_url = Map::new();
                        image_url.insert(
                            "url".into(),
                            Value::String(format!("data:{media_type};base64,{data}")),
                        );
                        if let Some(detail) = detail {
                            image_url
                                .insert("detail".into(), Value::String(detail.as_str().into()));
                        }
                        json!({ "type": "image_url", "image_url": Value::Object(image_url) })
                    }
                })
                .collect();
            json!({ "role": "user", "content": content })
        }
        Role::User => json!({ "role": "user", "content": msg.text() }),
        Role::Assistant => {
            let mut out = Map::new();
            out.insert("role".into(), Value::String("assistant".into()));
            let text = msg.text();
            if !text.is_empty() || msg.tool_calls.is_empty() {
                out.insert("content".into(), Value::String(text));
            }
            if !msg.tool_calls.is_empty() {
                let calls: Vec<Value> = msg
                    .tool_calls
                    .iter()
                    .map(|c| {
                        let arguments = serde_json::to_string(&c.arguments)
                            .unwrap_or_else(|_| "{}".to_string());
                        json!({
                            "id": c.id,
                            "type": "function",
                            "function": { "name": c.name, "arguments": arguments }
                        })
                    })
                    .collect();
                out.insert("tool_calls".into(), Value::Array(calls));
            }
            Value::Object(out)
        }
        Role::Tool => json!({
            "role": "tool",
            "tool_call_id": msg.tool_call_id.clone().unwrap_or_default(),
            "content": msg.text(),
        }),
    }
}

fn map_finish_reason(reason: &str) -> FinishReason {
    match reason {
        "stop" => FinishReason::Stop,
        "tool_calls" => FinishReason::ToolCalls,
        "length" => FinishReason::Length,
        _ => FinishReason::Other,
    }
}

#[derive(Default)]
struct OpenAiState {
    finish_reason: Option<FinishReason>,
    usage: Option<Usage>,
}

impl OpenAiState {
    fn on_event(
        &mut self,
        event: &SseEvent,
        out: &mut Vec<StreamChunk>,
    ) -> Result<bool, ProviderError> {
        if event.event.as_deref() == Some("error") {
            return Err(ProviderError::new("provider stream error"));
        }
        let data = event.data.trim();
        if data == "[DONE]" {
            let reason = self
                .finish_reason
                .take()
                .ok_or_else(|| ProviderError::new("provider stream missing finish_reason"))?;
            out.push(StreamChunk::Usage {
                usage: self.usage.unwrap_or_default(),
            });
            out.push(StreamChunk::Finish { reason });
            return Ok(true);
        }
        let value: Value = serde_json::from_str(data)
            .map_err(|_| ProviderError::new("malformed JSON in provider event"))?;
        if let Some(err) = value.get("error")
            && !err.is_null()
        {
            return Err(ProviderError::new("provider reported an error"));
        }
        let choices = value
            .get("choices")
            .and_then(Value::as_array)
            .ok_or_else(|| ProviderError::new("provider event missing choices array"))?;
        if let Some(choice) = choices.first() {
            if let Some(delta) = choice.get("delta") {
                let delta = delta
                    .as_object()
                    .ok_or_else(|| ProviderError::new("provider delta must be an object"))?;
                if let Some(content) = delta.get("content") {
                    match content {
                        Value::Null => {}
                        Value::String(s) => {
                            if !s.is_empty() {
                                out.push(StreamChunk::TextDelta { delta: s.clone() });
                            }
                        }
                        _ => {
                            return Err(ProviderError::new(
                                "provider delta content must be a string",
                            ));
                        }
                    }
                }
                if let Some(reasoning) = delta.get("reasoning_content") {
                    match reasoning {
                        Value::Null => {}
                        Value::String(s) => {
                            if !s.is_empty() {
                                out.push(StreamChunk::ReasoningDelta { delta: s.clone() });
                            }
                        }
                        _ => {
                            return Err(ProviderError::new(
                                "provider delta reasoning_content must be a string",
                            ));
                        }
                    }
                }
                if let Some(calls) = delta.get("tool_calls") {
                    let calls = calls.as_array().ok_or_else(|| {
                        ProviderError::new("provider delta tool_calls must be an array")
                    })?;
                    for call in calls {
                        let call = call.as_object().ok_or_else(|| {
                            ProviderError::new("provider tool_call delta must be an object")
                        })?;
                        let index = call
                            .get("index")
                            .and_then(Value::as_u64)
                            .and_then(|n| u32::try_from(n).ok())
                            .ok_or_else(|| {
                                ProviderError::new("provider tool_call index missing")
                            })?;
                        let id = match call.get("id") {
                            None | Some(Value::Null) => None,
                            Some(Value::String(s)) => Some(s.clone()),
                            Some(_) => {
                                return Err(ProviderError::new(
                                    "provider tool_call id must be a string",
                                ));
                            }
                        };
                        let (name, arguments_delta) = match call.get("function") {
                            None | Some(Value::Null) => (None, String::new()),
                            Some(func) => {
                                let func = func.as_object().ok_or_else(|| {
                                    ProviderError::new(
                                        "provider tool_call function must be an object",
                                    )
                                })?;
                                let name = match func.get("name") {
                                    None | Some(Value::Null) => None,
                                    Some(Value::String(s)) => Some(s.clone()),
                                    Some(_) => {
                                        return Err(ProviderError::new(
                                            "provider tool_call name must be a string",
                                        ));
                                    }
                                };
                                let args = match func.get("arguments") {
                                    None | Some(Value::Null) => String::new(),
                                    Some(Value::String(s)) => s.clone(),
                                    Some(_) => {
                                        return Err(ProviderError::new(
                                            "provider tool_call arguments must be a string",
                                        ));
                                    }
                                };
                                (name, args)
                            }
                        };
                        out.push(StreamChunk::ToolCallDelta {
                            index,
                            id,
                            name,
                            arguments_delta,
                        });
                    }
                }
            }
            if let Some(reason) = choice.get("finish_reason") {
                match reason {
                    Value::Null => {}
                    Value::String(s) => self.finish_reason = Some(map_finish_reason(s)),
                    _ => {
                        return Err(ProviderError::new(
                            "provider finish_reason must be a string",
                        ));
                    }
                }
            }
        }
        if let Some(usage) = value.get("usage")
            && !usage.is_null()
        {
            let usage = usage
                .as_object()
                .ok_or_else(|| ProviderError::new("provider usage must be an object"))?;
            let input = usage
                .get("prompt_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = usage
                .get("completion_tokens")
                .and_then(Value::as_u64)
                .unwrap_or(0);
            self.usage = Some(Usage {
                input_tokens: input,
                output_tokens: output,
            });
        }
        Ok(false)
    }
}

#[async_trait]
impl Provider for OpenAiCompatible {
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
        let body = Self::build_body(&req)?;
        let url = http::join_url(&self.base_url, "chat/completions");
        let builder = self.client.post(url).bearer_auth(&self.api_key).json(&body);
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
        let idle_timeout = self.idle_timeout;
        let stream = try_stream! {
            let mut bytes_stream = response.bytes_stream();
            let mut decoder = SseDecoder::new();
            let mut state = OpenAiState::default();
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
                Err(ProviderError::new("stream ended before provider end marker"))?;
            }
        };
        Ok(Box::pin(stream))
    }
}
