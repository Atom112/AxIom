//! Runtime log sink and span helpers. Only allow-listed metadata is ever recorded.

use std::panic::AssertUnwindSafe;
use std::sync::{Arc, RwLock};

use axiom_core::event::DiagnosticLevel;
use axiom_core::telemetry::{
    ALLOWED_FIELDS, SPAN_ITERATION, SPAN_PROVIDER, SPAN_SESSION, SPAN_TOOL, SPAN_TURN, TARGET,
    is_allowed_field,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tracing::Span;

/// Structured lifecycle record delivered to tracing and the optional host sink.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LogRecord {
    pub level: DiagnosticLevel,
    pub target: String,
    pub message: String,
    pub fields: Map<String, Value>,
}

impl LogRecord {
    pub fn new(
        level: DiagnosticLevel,
        target: impl Into<String>,
        message: impl Into<String>,
        fields: Map<String, Value>,
    ) -> Self {
        Self {
            level,
            target: target.into(),
            message: message.into(),
            fields,
        }
    }
}

pub(crate) type LogSink = Arc<dyn Fn(&LogRecord) + Send + Sync>;

#[derive(Default)]
pub(crate) struct Telemetry {
    sink: RwLock<Option<LogSink>>,
}

impl Telemetry {
    pub fn set_sink(&self, sink: Option<LogSink>) {
        *self.sink.write().unwrap_or_else(|e| e.into_inner()) = sink;
    }

    pub fn emit(
        &self,
        level: DiagnosticLevel,
        target: &str,
        message: &str,
        fields: impl IntoIterator<Item = (&'static str, Value)>,
    ) {
        let sink = self.sink.read().unwrap_or_else(|e| e.into_inner()).clone();
        let level_enabled = match level {
            DiagnosticLevel::Trace => tracing::enabled!(target: TARGET, tracing::Level::TRACE),
            DiagnosticLevel::Debug => tracing::enabled!(target: TARGET, tracing::Level::DEBUG),
            DiagnosticLevel::Info => tracing::enabled!(target: TARGET, tracing::Level::INFO),
            DiagnosticLevel::Warn => tracing::enabled!(target: TARGET, tracing::Level::WARN),
            DiagnosticLevel::Error => tracing::enabled!(target: TARGET, tracing::Level::ERROR),
        };
        if sink.is_none() && !level_enabled {
            return;
        }
        let mut map = Map::new();
        for (key, value) in fields {
            if is_allowed_field(key) && ALLOWED_FIELDS.contains(&key) {
                map.insert(key.to_owned(), value);
            }
        }
        let record = LogRecord::new(level, target, message, map);
        if level_enabled {
            let fields_json = serde_json::to_string(&record.fields).unwrap_or_else(|_| "{}".into());
            match level {
                DiagnosticLevel::Trace => {
                    tracing::trace!(target: TARGET, target_name = target, message, fields = %fields_json, "axiom");
                }
                DiagnosticLevel::Debug => {
                    tracing::debug!(target: TARGET, target_name = target, message, fields = %fields_json, "axiom");
                }
                DiagnosticLevel::Info => {
                    tracing::info!(target: TARGET, target_name = target, message, fields = %fields_json, "axiom");
                }
                DiagnosticLevel::Warn => {
                    tracing::warn!(target: TARGET, target_name = target, message, fields = %fields_json, "axiom");
                }
                DiagnosticLevel::Error => {
                    tracing::error!(target: TARGET, target_name = target, message, fields = %fields_json, "axiom");
                }
            }
        }
        if let Some(sink) = sink {
            // Never hold internal locks while invoking host code; isolate host panics.
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| sink(&record)));
        }
    }
}

/// Builds the `axiom.session` span for a session/turn.
pub(crate) fn session_span(
    session_id: u64,
    parent_session_id: Option<u64>,
    parent_invocation_id: Option<u64>,
    provider_id: &str,
    model: &str,
) -> Span {
    tracing::info_span!(
        target: TARGET,
        SPAN_SESSION,
        session_id = session_id,
        parent_session_id = parent_session_id,
        parent_invocation_id = parent_invocation_id,
        provider_id = provider_id,
        model = model,
    )
}

pub(crate) fn turn_span(parent: &Span, session_id: u64, turn_id: u64) -> Span {
    tracing::info_span!(
        target: TARGET,
        parent: parent,
        SPAN_TURN,
        session_id = session_id,
        turn_id = turn_id,
    )
}

pub(crate) fn iteration_span(parent: &Span, session_id: u64, turn_id: u64, iteration: u32) -> Span {
    tracing::info_span!(
        target: TARGET,
        parent: parent,
        SPAN_ITERATION,
        session_id = session_id,
        turn_id = turn_id,
        iteration = iteration,
    )
}

pub(crate) fn provider_span(
    parent: &Span,
    session_id: u64,
    turn_id: u64,
    iteration: u32,
    provider_id: &str,
    model: &str,
    attempt: u32,
) -> Span {
    tracing::info_span!(
        target: TARGET,
        parent: parent,
        SPAN_PROVIDER,
        session_id = session_id,
        turn_id = turn_id,
        iteration = iteration,
        provider_id = provider_id,
        model = model,
        attempt = attempt,
    )
}

pub(crate) fn tool_span(
    parent: &Span,
    session_id: u64,
    turn_id: u64,
    iteration: u32,
    invocation_id: u64,
    tool_name: &str,
) -> Span {
    tracing::info_span!(
        target: TARGET,
        parent: parent,
        SPAN_TOOL,
        session_id = session_id,
        turn_id = turn_id,
        iteration = iteration,
        invocation_id = invocation_id,
        tool_name = tool_name,
    )
}
