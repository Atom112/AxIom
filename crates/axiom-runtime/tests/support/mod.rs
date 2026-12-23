//! Shared test support: scripted providers, gates, tools, and event pumps.
#![allow(dead_code)]

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::{
    AgentProfile, AxiomError, ChatRequest, ChatRequest as Request, ChunkStream, Event, EventKind,
    Provider, ProviderError, Result, RuntimeConfig, SessionConfig, StreamChunk, Tool, ToolContext,
    ToolOutput, ToolSpec, TurnPolicy, Usage,
};
use axiom_runtime::{EventStream, Runtime};
use serde_json::{Value, json};
use tokio::sync::Notify;

/// Sticky one-shot gate that never blocks after release.
#[derive(Clone, Default)]
pub struct Gate {
    inner: Arc<GateInner>,
}

#[derive(Default)]
struct GateInner {
    released: AtomicBool,
    notify: Notify,
}

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn release(&self) {
        self.inner.released.store(true, Ordering::SeqCst);
        self.inner.notify.notify_waiters();
    }

    pub async fn wait(&self) {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.inner.released.load(Ordering::SeqCst) {
                return;
            }
            notified.await;
        }
    }
}

pub type Item = std::result::Result<StreamChunk, ProviderError>;

pub enum Script {
    Items(Vec<Item>),
    Gated { gate: Gate, items: Vec<Item> },
    Delayed { delay_ms: u64, items: Vec<Item> },
    Panic,
}

pub struct ScriptedProvider {
    id: String,
    scripts: Mutex<VecDeque<Script>>,
    pub requests: Mutex<Vec<ChatRequest>>,
}

impl ScriptedProvider {
    pub fn new(id: &str) -> Arc<Self> {
        Arc::new(Self {
            id: id.to_owned(),
            scripts: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
        })
    }

    pub fn push(&self, items: Vec<Item>) {
        self.scripts.lock().unwrap().push_back(Script::Items(items));
    }

    pub fn push_gated(&self, gate: Gate, items: Vec<Item>) {
        self.scripts
            .lock()
            .unwrap()
            .push_back(Script::Gated { gate, items });
    }

    pub fn push_delayed(&self, delay_ms: u64, items: Vec<Item>) {
        self.scripts
            .lock()
            .unwrap()
            .push_back(Script::Delayed { delay_ms, items });
    }

    pub fn push_panic(&self) {
        self.scripts.lock().unwrap().push_back(Script::Panic);
    }

    pub fn requests(&self) -> Vec<ChatRequest> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

pub fn stream_items(items: Vec<Item>, cancel: tokio_util::sync::CancellationToken) -> ChunkStream {
    let stream = async_stream::stream! {
        for item in items {
            if cancel.is_cancelled() {
                yield Err(ProviderError::new("cancelled"));
                return;
            }
            yield item;
        }
    };
    Box::pin(stream)
}

#[async_trait]
impl Provider for ScriptedProvider {
    fn id(&self) -> &str {
        &self.id
    }

    async fn stream_chat(
        &self,
        req: ChatRequest,
        cancel: tokio_util::sync::CancellationToken,
    ) -> std::result::Result<ChunkStream, ProviderError> {
        self.requests.lock().unwrap().push(req);
        let script = {
            let mut guard = self.scripts.lock().unwrap();
            guard.pop_front()
        };
        let script = script.unwrap_or(Script::Items(vec![
            Ok(StreamChunk::TextDelta {
                delta: "default".into(),
            }),
            Ok(StreamChunk::Usage {
                usage: Usage::default(),
            }),
            Ok(StreamChunk::Finish {
                reason: axiom_core::FinishReason::Stop,
            }),
        ]));
        match script {
            Script::Panic => panic!("scripted provider panic"),
            Script::Items(items) => Ok(stream_items(items, cancel)),
            Script::Delayed { delay_ms, items } => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ProviderError::new("cancelled")),
                    _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => Ok(stream_items(items, cancel)),
                }
            }
            Script::Gated { gate, items } => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(ProviderError::new("cancelled")),
                    _ = gate.wait() => Ok(stream_items(items, cancel)),
                }
            }
        }
    }
}

pub fn items_stream(items: Vec<Item>) -> ChunkStream {
    let cancel = tokio_util::sync::CancellationToken::new();
    stream_items(items, cancel)
}

pub fn text_items(text: &str, input: u64, output: u64) -> Vec<Item> {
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

pub fn tool_items(
    call_id: &str,
    tool_name: &str,
    args: &Value,
    input: u64,
    output: u64,
) -> Vec<Item> {
    let args = serde_json::to_string(args).unwrap();
    vec![
        Ok(StreamChunk::ToolCallDelta {
            index: 0,
            id: Some(call_id.to_owned()),
            name: Some(tool_name.to_owned()),
            arguments_delta: args,
        }),
        Ok(StreamChunk::Usage {
            usage: Usage {
                input_tokens: input,
                output_tokens: output,
            },
        }),
        Ok(StreamChunk::Finish {
            reason: axiom_core::FinishReason::ToolCalls,
        }),
    ]
}

pub fn error_items(error: ProviderError) -> Vec<Item> {
    vec![Err(error)]
}

pub fn echo_spec() -> ToolSpec {
    ToolSpec {
        name: "echo".into(),
        description: "Echo the provided text".into(),
        parameters: json!({
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
            "additionalProperties": false
        }),
    }
}

pub struct SimpleTool {
    pub spec: ToolSpec,
    pub output: ToolOutput,
    pub calls: Arc<Mutex<Vec<Value>>>,
}

impl SimpleTool {
    pub fn new(spec: ToolSpec, output: ToolOutput) -> Arc<Self> {
        Arc::new(Self {
            spec,
            output,
            calls: Arc::new(Mutex::new(Vec::new())),
        })
    }

    pub fn echo_success() -> Arc<Self> {
        Self::new(echo_spec(), ToolOutput::success("ok"))
    }
}

#[async_trait]
impl Tool for SimpleTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    async fn call(
        &self,
        args: Value,
        _ctx: ToolContext,
    ) -> std::result::Result<ToolOutput, AxiomError> {
        self.calls.lock().unwrap().push(args);
        Ok(self.output.clone())
    }
}

pub fn profile(provider_id: &str, model: &str) -> AgentProfile {
    AgentProfile::new(provider_id, model)
}

pub fn session_config(profile: AgentProfile) -> SessionConfig {
    SessionConfig {
        profile,
        initial_messages: Vec::new(),
    }
}

pub fn runtime_with(config: RuntimeConfig) -> Runtime {
    Runtime::new(config).expect("runtime")
}

pub fn zero_retry_config() -> RuntimeConfig {
    let mut cfg = RuntimeConfig::default();
    cfg.retry.max_retries = 0;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    cfg
}

/// Buffered event pump for interactive tests.
pub struct Pump {
    pub stream: EventStream,
    buf: VecDeque<Event>,
}

impl Pump {
    pub fn new(stream: EventStream) -> Self {
        Self {
            stream,
            buf: VecDeque::new(),
        }
    }

    pub async fn next(&mut self, timeout: Duration) -> Event {
        if let Some(event) = self.buf.pop_front() {
            return event;
        }
        let batch = tokio::time::timeout(timeout, self.stream.next_batch())
            .await
            .expect("timed out waiting for event")
            .expect("event stream error");
        self.buf = batch.into_iter().collect();
        self.buf.pop_front().expect("non-empty batch")
    }

    pub async fn next_where(
        &mut self,
        timeout: Duration,
        mut pred: impl FnMut(&Event) -> bool,
    ) -> (Vec<Event>, Event) {
        let deadline = tokio::time::Instant::now() + timeout;
        let mut seen = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            assert!(
                !remaining.is_zero(),
                "timeout while waiting for matching event; seen={seen:?}"
            );
            let event = self.next(remaining).await;
            let matched = pred(&event);
            let ty = event.kind.type_name().to_owned();
            seen.push(event.clone());
            if matched {
                return (seen, event);
            }
            let _ = ty;
        }
    }

    /// Non-blocking poll of buffered or bus events.
    pub fn poll_now(&mut self) -> Option<Event> {
        if let Some(event) = self.buf.pop_front() {
            return Some(event);
        }
        match self.stream.poll(Duration::ZERO) {
            Ok(Some(batch)) => {
                self.buf = batch.into_iter().collect();
                self.buf.pop_front()
            }
            Ok(None) => None,
            Err(_) => None,
        }
    }
}

pub fn turn_config() -> RuntimeConfig {
    zero_retry_config()
}

pub fn default_profile_with_text_tools(provider: &str) -> AgentProfile {
    let mut p = profile(provider, "fixture");
    p.tools = Some(vec!["echo".into()]);
    p
}

pub fn fifo_profile(provider: &str) -> AgentProfile {
    let mut p = profile(provider, "fixture");
    p.turn_policy = TurnPolicy::Fifo;
    p
}

pub fn event_kind_name(event: &Event) -> &'static str {
    event.kind.type_name()
}

pub fn is_terminal(event: &Event) -> bool {
    matches!(
        event.kind,
        EventKind::TurnCompleted(_) | EventKind::TurnFailed(_) | EventKind::TurnCancelled(_)
    )
}
