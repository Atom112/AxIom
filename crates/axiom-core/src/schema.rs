//! Deterministic JSON Schema 2020-12 generation for `schema/config.v2.json` and
//! `schema/events.v2.json`.

use schemars::SchemaGenerator;
use schemars::generate::SchemaSettings;
use serde_json::{Value, json};

use crate::config::{
    ActionConfig, ActionRiskConfig, AgentProfile, ApprovalPolicyConfig, BridgeConfig, HookConfig,
    HookKind, HookResponse, ProfileOverrides, ProviderConfig, ProviderKind, RetryConfig,
    RuntimeConfig, SessionConfig, SpawnArgs, TurnInput, TurnPolicy,
};
use crate::error::{AxiomError, ErrorCode, ProviderError};
use crate::event::{Event, EventBatch};
use crate::model::{
    ChatRequest, ContentPart, FinishReason, GenerationParams, Message, Role, StreamChunk, ToolCall,
    ToolOutput, ToolSpec, Usage,
};

fn generator() -> SchemaGenerator {
    SchemaSettings::draft2020_12().into_generator()
}

/// Generates the configuration schema with `RuntimeConfig` as root and all named inputs/backfills
/// in `$defs`.
pub fn config_schema() -> Value {
    let mut g = generator();
    // Register every named input/backfill type so `$defs` is complete and stable.
    let _ = g.subschema_for::<RetryConfig>();
    let _ = g.subschema_for::<ProviderConfig>();
    let _ = g.subschema_for::<ProviderKind>();
    let _ = g.subschema_for::<BridgeConfig>();
    let _ = g.subschema_for::<SessionConfig>();
    let _ = g.subschema_for::<AgentProfile>();
    let _ = g.subschema_for::<TurnPolicy>();
    let _ = g.subschema_for::<GenerationParams>();
    let _ = g.subschema_for::<TurnInput>();
    let _ = g.subschema_for::<SpawnArgs>();
    let _ = g.subschema_for::<ProfileOverrides>();
    let _ = g.subschema_for::<HookKind>();
    let _ = g.subschema_for::<ApprovalPolicyConfig>();
    let _ = g.subschema_for::<HookConfig>();
    let _ = g.subschema_for::<ActionRiskConfig>();
    let _ = g.subschema_for::<ActionConfig>();
    let _ = g.subschema_for::<HookResponse>();
    let _ = g.subschema_for::<Message>();
    let _ = g.subschema_for::<Role>();
    let _ = g.subschema_for::<ContentPart>();
    let _ = g.subschema_for::<crate::model::ImagePart>();
    let _ = g.subschema_for::<ToolCall>();
    let _ = g.subschema_for::<ToolSpec>();
    let _ = g.subschema_for::<ToolOutput>();
    let _ = g.subschema_for::<StreamChunk>();
    let _ = g.subschema_for::<Usage>();
    let _ = g.subschema_for::<FinishReason>();
    let _ = g.subschema_for::<ProviderError>();
    let _ = g.subschema_for::<AxiomError>();
    let _ = g.subschema_for::<ErrorCode>();
    let _ = g.subschema_for::<ChatRequest>();
    let root = g.root_schema_for::<RuntimeConfig>();
    let value = serde_json::to_value(&root).expect("schema serializes");
    normalize(value)
}

/// Generates the events schema: root accepts either a single `Event` or an `EventBatch`.
pub fn events_schema() -> Value {
    let mut g = generator();
    let _ = g.subschema_for::<Event>();
    let _ = g.subschema_for::<EventBatch>();
    let defs = g.definitions().clone();
    normalize(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "title": "AxIomEventsV1",
        "$defs": Value::Object(defs),
        "oneOf": [
            { "$ref": "#/$defs/Event" },
            { "$ref": "#/$defs/EventBatch" }
        ]
    }))
}

/// Returns a schema that validates a single event (same definitions as `events_schema`).
pub fn single_event_schema() -> Value {
    let full = events_schema();
    normalize(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": full.get("$defs").cloned().unwrap_or_else(|| json!({})),
        "$ref": "#/$defs/Event"
    }))
}

/// Returns a schema that validates an `EventBatch`.
pub fn event_batch_schema() -> Value {
    let full = events_schema();
    normalize(json!({
        "$schema": "https://json-schema.org/draft/2020-12/schema",
        "$defs": full.get("$defs").cloned().unwrap_or_else(|| json!({})),
        "$ref": "#/$defs/EventBatch"
    }))
}

/// Recursively sorts object keys by rebuilding ordered `serde_json::Map`s (already sorted by
/// default) and strips nothing, ensuring byte-stable output across runs.
fn normalize(value: Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            let mut keys: Vec<_> = map.keys().cloned().collect();
            keys.sort();
            for key in keys {
                if let Some(v) = map.get(&key) {
                    out.insert(key, normalize(v.clone()));
                }
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.into_iter().map(normalize).collect()),
        other => other,
    }
}
