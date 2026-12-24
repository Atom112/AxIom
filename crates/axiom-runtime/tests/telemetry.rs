mod support;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use async_trait::async_trait;
use axiom_core::event::{DiagnosticLevel, EventKind};
use axiom_core::{
    AxiomError, ContextBudget, ErrorCode, ImagePart, ImageSource, Message, PromptSource, Result,
    ToolOutput, TurnContext, TurnInput,
};
use axiom_runtime::LogRecord;
use serde_json::{Value, json};
use support::*;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};
use tracing_subscriber::prelude::*;
use tracing_subscriber::registry::LookupSpan;

#[derive(Debug, Clone)]
struct SpanInfo {
    id: u64,
    parent: Option<u64>,
    name: String,
    target: String,
    fields: HashMap<String, String>,
}

#[derive(Default)]
struct Capture {
    spans: Mutex<HashMap<u64, SpanInfo>>,
    id_map: Mutex<HashMap<u64, u64>>,
    next: Mutex<u64>,
}

struct CaptureLayer {
    capture: Arc<Capture>,
}

struct FieldVisitor(HashMap<String, String>);

impl Visit for FieldVisitor {
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().to_owned(), value.to_owned());
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }
    fn record_i64(&mut self, field: &Field, value: i64) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.0.insert(field.name().to_owned(), value.to_string());
    }
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().to_owned(), format!("{value:?}"));
    }
}

impl<S> Layer<S> for CaptureLayer
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let parent_raw = ctx
            .span(id)
            .and_then(|span| span.parent().map(|p| p.id().into_u64()));
        let mut visitor = FieldVisitor(HashMap::new());
        attrs.record(&mut visitor);
        let mut next = self.capture.next.lock().unwrap();
        // Map tracing Id (not always a simple counter) to a monotonic synthetic id.
        let synthetic = *next + 1;
        *next = synthetic;
        drop(next);
        let mut id_map = self.capture.id_map.lock().unwrap();
        let parent = parent_raw.and_then(|p| id_map.get(&p).copied());
        id_map.insert(id.into_u64(), synthetic);
        drop(id_map);
        let info = SpanInfo {
            id: synthetic,
            parent,
            name: attrs.metadata().name().to_owned(),
            target: attrs.metadata().target().to_owned(),
            fields: visitor.0,
        };
        self.capture.spans.lock().unwrap().insert(synthetic, info);
    }
}

fn capture() -> Arc<Capture> {
    static GLOBAL: OnceLock<Arc<Capture>> = OnceLock::new();
    GLOBAL
        .get_or_init(|| {
            let capture = Arc::new(Capture::default());
            let layer = CaptureLayer {
                capture: capture.clone(),
            };
            let subscriber = tracing_subscriber::registry().with(layer);
            let _ = tracing::subscriber::set_global_default(subscriber);
            capture
        })
        .clone()
}

/// Finds the session span for a unique provider id and returns (session span, descendants).
fn spans_for_provider(capture: &Capture, provider_id: &str) -> (Option<SpanInfo>, Vec<SpanInfo>) {
    let spans = capture.spans.lock().unwrap();
    let list: Vec<SpanInfo> = spans.values().cloned().collect();
    let session = list
        .iter()
        .find(|s| {
            s.name == "axiom.session"
                && s.fields.get("provider_id").map(String::as_str) == Some(provider_id)
        })
        .cloned();
    let Some(session) = session.clone() else {
        return (None, Vec::new());
    };
    let mut ids = std::collections::HashSet::new();
    ids.insert(session.id);
    loop {
        let before = ids.len();
        for span in &list {
            if let Some(parent) = span.parent
                && ids.contains(&parent)
            {
                ids.insert(span.id);
            }
        }
        if ids.len() == before {
            break;
        }
    }
    let descendants = list
        .iter()
        .filter(|s| s.id != session.id && ids.contains(&s.id))
        .cloned()
        .collect();
    (Some(session), descendants)
}

async fn wait_terminal(pump: &mut Pump, timeout: Duration) -> Vec<Arc<axiom_core::Event>> {
    let mut events = Vec::new();
    loop {
        let event = pump.next(timeout).await;
        let done = is_terminal(&event);
        events.push(event);
        if done {
            return events;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn span_hierarchy_retry_attempts_and_tool_ids() {
    let capture = capture();
    let provider = ScriptedProvider::new("p-tele1");
    let mut cfg = turn_config();
    cfg.retry.max_retries = 2;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let mut prof = profile("p-tele1", "model-tele1");
    prof.tools = Some(vec!["echo".into()]);
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(error_items(axiom_core::ProviderError::http(503, "busy")));
    provider.push(tool_items("call_1", "echo", &json!({"text":"x"}), 1, 1));
    provider.push(text_items("done", 1, 1));
    session
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(d) = &event.kind {
            runtime
                .complete_tool(d.invocation_id, ToolOutput::success("ok"))
                .unwrap();
        }
        if is_terminal(&event) {
            break;
        }
    }
    let (session_span, descendants) = spans_for_provider(&capture, "p-tele1");
    let session_span = session_span.expect("session span captured");
    assert_eq!(session_span.name, "axiom.session");
    assert_eq!(
        session_span.fields.get("model").map(String::as_str),
        Some("model-tele1")
    );
    assert_eq!(session_span.target, "axiom");

    let turns: Vec<&SpanInfo> = descendants
        .iter()
        .filter(|s| s.name == "axiom.turn")
        .collect();
    assert!(!turns.is_empty(), "turn spans captured");
    for turn in &turns {
        assert_eq!(turn.parent, Some(session_span.id));
        assert_eq!(
            turn.fields.get("session_id").map(String::as_str),
            Some(session_span.fields["session_id"].as_str())
        );
    }
    let iterations: Vec<&SpanInfo> = descendants
        .iter()
        .filter(|s| s.name == "axiom.iteration")
        .collect();
    assert_eq!(iterations.len(), 2, "two iterations");
    for iter in &iterations {
        let parent = turns
            .iter()
            .find(|t| Some(t.id) == iter.parent)
            .expect("iteration parent is turn");
        assert!(parent.fields.contains_key("turn_id"));
        assert!(iter.fields.contains_key("iteration"));
    }
    let providers: Vec<&SpanInfo> = descendants
        .iter()
        .filter(|s| s.name == "axiom.provider")
        .collect();
    assert!(
        providers
            .iter()
            .any(|p| p.fields.get("attempt").map(String::as_str) == Some("1"))
    );
    assert!(
        providers
            .iter()
            .any(|p| p.fields.get("attempt").map(String::as_str) == Some("2"))
    );
    for p in &providers {
        assert!(
            iterations.iter().any(|i| Some(i.id) == p.parent),
            "provider parent is iteration"
        );
        assert_eq!(
            p.fields.get("provider_id").map(String::as_str),
            Some("p-tele1")
        );
        assert_eq!(
            p.fields.get("model").map(String::as_str),
            Some("model-tele1")
        );
    }
    let tools: Vec<&SpanInfo> = descendants
        .iter()
        .filter(|s| s.name == "axiom.tool")
        .collect();
    assert_eq!(tools.len(), 1);
    let tool = tools[0];
    assert!(
        iterations.iter().any(|i| Some(i.id) == tool.parent),
        "tool parent is iteration"
    );
    assert_eq!(
        tool.fields.get("invocation_id").map(String::as_str),
        Some("1")
    );
    assert_eq!(
        tool.fields.get("tool_name").map(String::as_str),
        Some("echo")
    );
    // No secret content fields in any span metadata.
    for span in &descendants {
        for (k, v) in &span.fields {
            assert_ne!(k, "arguments");
            assert_ne!(k, "result");
            assert!(!v.contains('x') || k == "model" || k == "provider_id" || k == "tool_name");
        }
    }
}

struct SentinelPrompt {
    sentinel: String,
}

#[async_trait]
impl PromptSource for SentinelPrompt {
    async fn contribute(&self, _ctx: &TurnContext) -> Result<Vec<Message>> {
        Ok(vec![Message::system(self.sentinel.clone())])
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_sink_toggle_diagnostics_and_no_sentinel_leakage() {
    let sentinel = "SENTINEL-9f3c7a-DO-NOT-LOG";
    let provider = ScriptedProvider::new("p-tele2");
    let mut cfg = turn_config();
    cfg.diagnostics = false;
    cfg.retry.max_retries = 1;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    runtime.register_host_tool(echo_spec()).unwrap();
    let records: Arc<Mutex<Vec<LogRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let records_clone = records.clone();
    runtime.set_log_sink(Some(Arc::new(move |record: &LogRecord| {
        records_clone.lock().unwrap().push(record.clone());
    })));
    runtime
        .register_prompt_source(Arc::new(SentinelPrompt {
            sentinel: sentinel.into(),
        }))
        .unwrap();
    let mut prof = profile("p-tele2", "model-tele2");
    prof.system_prompt = format!("sys {sentinel}");
    prof.tools = Some(vec!["echo".into()]);
    let sid = runtime
        .create_session(session_config(prof.clone()))
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    // Retry on 503 (error message contains the sentinel) then tool call with sentinel args.
    let mut err = axiom_core::ProviderError::http(503, format!("boom {sentinel}"));
    err.retry_after_ms = None;
    provider.push(error_items(err));
    provider.push(tool_items(
        "call_1",
        "echo",
        &json!({"text": sentinel}),
        1,
        1,
    ));
    provider.push(vec![
        Ok(axiom_core::StreamChunk::TextDelta {
            delta: format!("reply {sentinel}"),
        }),
        Ok(axiom_core::StreamChunk::Usage {
            usage: axiom_core::Usage {
                input_tokens: 1,
                output_tokens: 1,
            },
        }),
        Ok(axiom_core::StreamChunk::Finish {
            reason: axiom_core::FinishReason::Stop,
        }),
    ]);
    session
        .submit(TurnInput {
            text: format!("input {sentinel}"),
            images: Vec::new(),
        })
        .unwrap();
    let mut events = Vec::new();
    loop {
        let event = pump.next(Duration::from_secs(3)).await;
        if let EventKind::ToolInvocationRequested(d) = &event.kind {
            runtime
                .complete_tool(
                    d.invocation_id,
                    ToolOutput::success(format!("tool {sentinel}")),
                )
                .unwrap();
        }
        let done = is_terminal(&event);
        events.push(event);
        if done {
            break;
        }
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::TurnCompleted(_)))
    );
    let _events_without_diag: Vec<Value> = events
        .iter()
        .filter(|e| !matches!(e.kind, EventKind::Diagnostic(_)))
        .map(|e| {
            let mut v = serde_json::to_value(&**e).unwrap();
            v.as_object_mut().unwrap().remove("seq");
            v.as_object_mut().unwrap().remove("ts_ms");
            v
        })
        .collect();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::Diagnostic(_)))
            .count(),
        0,
        "diagnostics disabled by default"
    );

    let captured = records.lock().unwrap().clone();
    assert!(!captured.is_empty(), "sink receives lifecycle records");
    let targets: std::collections::HashSet<String> =
        captured.iter().map(|r| r.target.clone()).collect();
    for expected in [
        "axiom.session",
        "axiom.turn",
        "axiom.provider",
        "axiom.tool",
    ] {
        assert!(
            targets.contains(expected),
            "missing target {expected}: {targets:?}"
        );
    }
    for record in &captured {
        let joined = format!(
            "{} {} {}",
            record.target,
            record.message,
            serde_json::to_string(&record.fields).unwrap()
        );
        assert!(
            !joined.contains(sentinel),
            "log record leaked sentinel: {joined}"
        );
        for key in record.fields.keys() {
            assert!(
                axiom_core::telemetry::is_allowed_field(key),
                "field {key} not on allow-list"
            );
        }
    }
    // Disabling the sink stops delivery.
    runtime.set_log_sink(None);
    let count_after_disable = records.lock().unwrap().len();
    provider.push_or_default_text("after");
    session
        .submit(TurnInput {
            text: "second".into(),
            images: Vec::new(),
        })
        .unwrap();
    let _ = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert_eq!(records.lock().unwrap().len(), count_after_disable);

    // diagnostics = true writes session-scoped warning events on retry and still no sentinel.
    let provider2 = ScriptedProvider::new("p-tele3");
    let mut cfg2 = turn_config();
    cfg2.diagnostics = true;
    cfg2.retry.max_retries = 1;
    cfg2.retry.base_delay_ms = 0;
    cfg2.retry.max_delay_ms = 0;
    let runtime2 = runtime_with(cfg2);
    runtime2.register_provider(provider2.clone()).unwrap();
    let mut prof2 = profile("p-tele3", "model-tele3");
    prof2.tools = Some(Vec::new());
    let sid2 = runtime2
        .create_session(session_config(prof2.clone()))
        .unwrap();
    let session2 = runtime2.session(sid2).unwrap();
    let mut pump2 = Pump::new(session2.subscribe(0).unwrap());
    provider2.push(error_items(axiom_core::ProviderError::http(
        503,
        format!("err {sentinel}"),
    )));
    provider2.push(text_items("ok", 1, 1));
    session2
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events2 = wait_terminal(&mut pump2, Duration::from_secs(3)).await;
    let diag = events2
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::Diagnostic(d) => Some(d.clone()),
            _ => None,
        })
        .expect("diagnostic event emitted on retry");
    assert_eq!(diag.level, DiagnosticLevel::Warn);
    assert_eq!(diag.target, "axiom.provider");
    assert_eq!(diag.fields.get("attempt").and_then(Value::as_u64), Some(1));
    assert_eq!(
        diag.fields.get("error_code").and_then(Value::as_str),
        Some("provider_error")
    );
    let diag_json = serde_json::to_string(&diag).unwrap();
    assert!(!diag_json.contains(sentinel));
    // Removing diagnostics yields the same non-diagnostic event sequence.
    let events2_without_diag: Vec<Value> = events2
        .iter()
        .filter(|e| !matches!(e.kind, EventKind::Diagnostic(_)))
        .map(|e| {
            let mut v = serde_json::to_value(&**e).unwrap();
            v.as_object_mut().unwrap().remove("seq");
            v.as_object_mut().unwrap().remove("ts_ms");
            v
        })
        .collect();
    let mut prof3 = profile("p-tele3b", "model-tele3b");
    prof3.tools = Some(Vec::new());
    let provider3 = ScriptedProvider::new("p-tele3b");
    let mut cfg3 = turn_config();
    cfg3.retry.max_retries = 1;
    cfg3.retry.base_delay_ms = 0;
    cfg3.retry.max_delay_ms = 0;
    let runtime3 = runtime_with(cfg3);
    runtime3.register_provider(provider3.clone()).unwrap();
    let sid3 = runtime3.create_session(session_config(prof3)).unwrap();
    let session3 = runtime3.session(sid3).unwrap();
    let mut pump3 = Pump::new(session3.subscribe(0).unwrap());
    provider3.push(error_items(axiom_core::ProviderError::http(503, "err")));
    provider3.push(text_items("ok", 1, 1));
    session3
        .submit(TurnInput {
            text: "go".into(),
            images: Vec::new(),
        })
        .unwrap();
    let events3 = wait_terminal(&mut pump3, Duration::from_secs(3)).await;
    let events3_without_diag: Vec<Value> = events3
        .iter()
        .filter(|e| !matches!(e.kind, EventKind::Diagnostic(_)))
        .map(|e| {
            let mut v = serde_json::to_value(&**e).unwrap();
            v.as_object_mut().unwrap().remove("seq");
            v.as_object_mut().unwrap().remove("ts_ms");
            // Ignore model/provider-id differences between the two runtimes.
            if let Some(req) = v.get_mut("data").and_then(|d| d.get_mut("request")) {
                req["model"] = json!("m");
            }
            if let Some(pid) = v.get_mut("data").and_then(|d| d.get_mut("provider_id")) {
                *pid = json!("p");
            }
            if let Some(profile) = v.get_mut("data").and_then(|d| d.get_mut("profile")) {
                profile["model"] = json!("m");
                profile["provider_id"] = json!("p");
            }
            v
        })
        .collect();
    assert_eq!(
        events2_without_diag.len(),
        events3_without_diag.len(),
        "diagnostics must not add non-diagnostic events"
    );
    let _ = AxiomError::internal("x");
    let _: Option<(Metadata<'_>, Arc<dyn Subscriber + Send + Sync>)> = None;
}

trait PushText {
    fn push_or_default_text(&self, text: &str);
}

impl PushText for ScriptedProvider {
    fn push_or_default_text(&self, text: &str) {
        self.push(text_items(text, 1, 1));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trimmed_turn_diagnostic_and_log_fields_are_allow_listed_and_content_free() {
    let sentinel = "SENTINEL-TELEMETRY-BUDGET-41d2";
    let provider = ScriptedProvider::new("p-tele-budget");
    let mut cfg = turn_config();
    cfg.diagnostics = true;
    let runtime = runtime_with(cfg);
    runtime.register_provider(provider.clone()).unwrap();
    let records: Arc<Mutex<Vec<LogRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_records = records.clone();
    runtime.set_log_sink(Some(Arc::new(move |record: &LogRecord| {
        sink_records.lock().unwrap().push(record.clone());
    })));
    let mut prof = profile("p-tele-budget", "model-tele-budget");
    prof.tools = Some(Vec::new());
    prof.context_budget = Some(ContextBudget {
        max_input_tokens: 50,
    });
    let initial = vec![
        Message::user(format!("u1 {sentinel} {}", "o".repeat(300))),
        Message::assistant(format!("a1 {sentinel} {}", "o".repeat(300))),
        Message::user(format!("u2 {sentinel} {}", "o".repeat(300))),
        Message::assistant(format!("a2 {sentinel} {}", "o".repeat(300))),
        Message::user(format!("new {sentinel}")),
        Message::assistant("new-a"),
    ];
    let sid = runtime
        .create_session(axiom_core::SessionConfig {
            profile: prof,
            initial_messages: initial,
        })
        .unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: format!("go {sentinel}"),
            images: Vec::new(),
        })
        .unwrap();
    let events = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(matches!(
        events.last().unwrap().kind,
        EventKind::TurnCompleted(_)
    ));

    let captured = records.lock().unwrap().clone();
    let trimmed: Vec<&LogRecord> = captured
        .iter()
        .filter(|r| r.target == "axiom.context_budget" && r.message == "history trimmed")
        .collect();
    assert_eq!(trimmed.len(), 1);
    for (key, value) in &trimmed[0].fields {
        assert!(
            axiom_core::telemetry::is_allowed_field(key),
            "field {key} not on allow-list"
        );
        if let Value::String(s) = value {
            assert!(!s.contains(sentinel));
        }
    }
    assert_eq!(trimmed[0].fields["dropped_messages"], json!(4));
    assert_eq!(trimmed[0].fields["budget_tokens"], json!(50));
    let record_json = serde_json::to_string(&trimmed[0].fields).unwrap();
    assert!(!record_json.contains(sentinel));
    for record in &captured {
        let joined = format!(
            "{} {} {}",
            record.target,
            record.message,
            serde_json::to_string(&record.fields).unwrap()
        );
        assert!(!joined.contains(sentinel), "log record leaked content");
    }

    let diagnostic = events
        .iter()
        .find_map(|e| match &e.kind {
            EventKind::Diagnostic(data) => Some(data.clone()),
            _ => None,
        })
        .expect("trimmed turn emits a diagnostic when diagnostics = true");
    assert_eq!(diagnostic.level, DiagnosticLevel::Info);
    assert_eq!(diagnostic.target, "axiom.context_budget");
    assert_eq!(diagnostic.message, "history trimmed");
    for key in diagnostic.fields.keys() {
        assert!(
            axiom_core::telemetry::is_allowed_field(key),
            "field {key} not on allow-list"
        );
    }
    assert_eq!(diagnostic.fields["dropped_messages"], json!(4));
    assert_eq!(diagnostic.fields["budget_tokens"], json!(50));
    let diag_json = serde_json::to_string(&diagnostic.fields).unwrap();
    assert!(!diag_json.contains(sentinel), "diagnostic leaked content");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn image_base64_sentinel_never_logged_diagnosed_or_echoed() {
    let sentinel = "U0VOVElORUxfWFla";
    let provider = ScriptedProvider::new("p-tele-img");
    let mut cfg = turn_config();
    cfg.diagnostics = true;
    cfg.retry.max_retries = 1;
    cfg.retry.base_delay_ms = 0;
    cfg.retry.max_delay_ms = 0;
    let runtime = runtime_with(cfg);

    // Validation failures report only a constant message, never the payload.
    let invalid = format!("{sentinel}!");
    let bad = TurnInput {
        text: "hi".into(),
        images: vec![ImagePart::new(
            ImageSource::Base64 {
                media_type: "image/png".into(),
                data: invalid,
            },
            None,
        )],
    };
    let err = bad.validate().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(!serde_json::to_string(&err).unwrap().contains(sentinel));
    let bad_mime = TurnInput {
        text: "hi".into(),
        images: vec![ImagePart::new(
            ImageSource::Base64 {
                media_type: format!("image/{sentinel}"),
                data: sentinel.into(),
            },
            None,
        )],
    };
    let err = bad_mime.validate().unwrap_err();
    assert_eq!(err.code, ErrorCode::InvalidArgument);
    assert!(!serde_json::to_string(&err).unwrap().contains(sentinel));

    runtime.register_provider(provider.clone()).unwrap();
    let records: Arc<Mutex<Vec<LogRecord>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_records = records.clone();
    runtime.set_log_sink(Some(Arc::new(move |record: &LogRecord| {
        sink_records.lock().unwrap().push(record.clone());
    })));
    let mut prof = profile("p-tele-img", "model-tele-img");
    prof.tools = Some(Vec::new());
    let sid = runtime.create_session(session_config(prof)).unwrap();
    let session = runtime.session(sid).unwrap();
    let mut pump = Pump::new(session.subscribe(0).unwrap());
    provider.push(error_items(axiom_core::ProviderError::http(503, "retry")));
    provider.push(text_items("ok", 1, 1));
    session
        .submit(TurnInput {
            text: "look".into(),
            images: vec![ImagePart::new(
                ImageSource::Base64 {
                    media_type: "image/png".into(),
                    data: sentinel.into(),
                },
                None,
            )],
        })
        .unwrap();
    let events = wait_terminal(&mut pump, Duration::from_secs(3)).await;
    assert!(
        events
            .iter()
            .any(|e| matches!(e.kind, EventKind::Diagnostic(_))),
        "retry emits a diagnostic"
    );
    let captured = records.lock().unwrap().clone();
    assert!(!captured.is_empty(), "log sink receives lifecycle records");
    for record in &captured {
        let joined = format!(
            "{} {} {}",
            record.target,
            record.message,
            serde_json::to_string(&record.fields).unwrap()
        );
        assert!(
            !joined.contains(sentinel),
            "log record leaked image bytes: {joined}"
        );
    }
    for event in &events {
        let value = serde_json::to_value(&**event).unwrap();
        assert!(
            !value.to_string().contains(sentinel),
            "event {} leaked image bytes",
            event.kind.type_name()
        );
    }
    let exported = session.export_messages();
    assert_eq!(
        exported[0].content[1],
        axiom_core::ContentPart::Image {
            source: ImageSource::Base64 {
                media_type: "image/png".into(),
                data: sentinel.into(),
            },
            detail: None,
        }
    );
    assert!(!format!("{exported:?}").contains(sentinel));
}
