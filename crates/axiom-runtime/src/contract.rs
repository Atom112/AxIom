//! Scripted contract scenario runner used by the Rust contract test and parity example.
//!
//! This module drives only public runtime APIs (bridge providers, host tools, sessions,
//! subscriptions, cancellation, and completions) from a JSON scenario vector.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use axiom_core::{
    ActionConfig, BridgeConfig, Event, HookConfig, HookRequestId, HookResponse, InvocationId,
    ProviderError, RequestId, RuntimeConfig, SessionConfig, SessionId, StreamChunk, ToolOutput,
    ToolSpec, TurnId, TurnInput,
};
use serde_json::{Map, Value, json};

use crate::{EventStream, Runtime};

/// Runs one contract scenario and returns normalized `{events, messages}` JSON.
pub fn run_scenario(scenario: &Value) -> Result<Value, String> {
    let raw = run_scenario_raw_parts(scenario)?;
    let events_map = normalize_events(&raw.events, &raw.alias_order);
    let mut out_events = Map::new();
    for alias in &raw.alias_order {
        out_events.insert(
            alias.clone(),
            events_map.get(alias).cloned().unwrap_or_else(|| json!([])),
        );
    }
    Ok(json!({
        "events": Value::Object(out_events),
        "messages": Value::Object(raw.messages.into_iter().collect()),
    }))
}

/// Runs one contract scenario and returns raw `{events, messages}` JSON (real IDs and timestamps),
/// for the parity script to schema-validate and normalize.
pub fn run_scenario_raw(scenario: &Value) -> Result<Value, String> {
    let raw = run_scenario_raw_parts(scenario)?;
    let mut out_events = Map::new();
    for alias in &raw.alias_order {
        out_events.insert(
            alias.clone(),
            Value::Array(raw.events.get(alias).cloned().unwrap_or_default()),
        );
    }
    Ok(json!({
        "events": Value::Object(out_events),
        "messages": Value::Object(raw.messages.into_iter().collect()),
    }))
}

struct RawScenario {
    alias_order: Vec<String>,
    events: HashMap<String, Vec<Value>>,
    messages: BTreeMap<String, Value>,
}

fn run_scenario_raw_parts(scenario: &Value) -> Result<RawScenario, String> {
    let runtime_config: RuntimeConfig = if let Some(cfg) = scenario.get("runtime") {
        serde_json::from_value(cfg.clone())
            .map_err(|e| format!("invalid scenario runtime config: {e}"))?
    } else {
        RuntimeConfig::default()
    };
    let runtime = Runtime::new(runtime_config).map_err(|e| format!("runtime create: {e}"))?;
    runtime
        .register_provider_bridge(BridgeConfig {
            id: "script".to_owned(),
        })
        .map_err(|e| format!("register bridge: {e}"))?;
    if let Some(hooks) = scenario.get("hooks").and_then(Value::as_array) {
        for hook in hooks {
            let config: HookConfig = serde_json::from_value(hook.clone())
                .map_err(|e| format!("invalid hook config: {e}"))?;
            runtime
                .register_host_hook(config)
                .map_err(|e| format!("register host hook: {e}"))?;
        }
    }
    if let Some(actions) = scenario.get("actions").and_then(Value::as_array) {
        for action in actions {
            let config: ActionConfig = serde_json::from_value(action.clone())
                .map_err(|e| format!("invalid action config: {e}"))?;
            runtime
                .register_action(config)
                .map_err(|e| format!("register action: {e}"))?;
        }
    }
    if let Some(tools) = scenario.get("tools").and_then(Value::as_array) {
        for tool in tools {
            let spec: ToolSpec = serde_json::from_value(tool.clone())
                .map_err(|e| format!("invalid tool spec: {e}"))?;
            runtime
                .register_host_tool(spec)
                .map_err(|e| format!("register host tool: {e}"))?;
        }
    }
    let session_config: SessionConfig = serde_json::from_value(
        scenario
            .get("session")
            .cloned()
            .ok_or_else(|| "scenario missing session".to_owned())?,
    )
    .map_err(|e| format!("invalid session config: {e}"))?;
    let root_id = runtime
        .create_session(session_config)
        .map_err(|e| format!("create session: {e}"))?;
    let root_stream = runtime
        .session(root_id)
        .and_then(|s| s.subscribe(0))
        .map_err(|e| format!("subscribe root: {e}"))?;
    let input: TurnInput = serde_json::from_value(
        scenario
            .get("input")
            .cloned()
            .ok_or_else(|| "scenario missing input".to_owned())?,
    )
    .map_err(|e| format!("invalid input: {e}"))?;
    {
        let session = runtime.session(root_id).map_err(|e| format!("{e}"))?;
        session.submit(input).map_err(|e| format!("submit: {e}"))?;
    }

    let steps = scenario
        .get("steps")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut runner = Runner {
        runtime,
        streams: HashMap::new(),
        alias_sessions: HashMap::new(),
        alias_order: vec!["root".to_owned()],
        events: HashMap::new(),
        occurrences: HashMap::new(),
        terminal_seen: HashSet::new(),
        steps,
    };
    runner.streams.insert("root".to_owned(), root_stream);
    runner.alias_sessions.insert("root".to_owned(), root_id);
    runner.events.insert("root".to_owned(), Vec::new());

    runner.run(Duration::from_secs(20)).map_err(|e| e.clone())?;

    // Export committed histories; raw IDs/timestamps are preserved for parity processing.
    let mut messages_by_alias: BTreeMap<String, Value> = BTreeMap::new();
    for alias in &runner.alias_order {
        let sid = runner.alias_sessions[alias];
        let session = runner
            .runtime
            .session(sid)
            .map_err(|e| format!("session {alias} missing: {e}"))?;
        let messages = session.export_messages();
        messages_by_alias.insert(
            alias.clone(),
            serde_json::to_value(messages).map_err(|e| e.to_string())?,
        );
    }
    let alias_order = runner.alias_order.clone();
    let events = runner.events.clone();
    runner
        .runtime
        .shutdown()
        .map_err(|e| format!("shutdown: {e}"))?;
    Ok(RawScenario {
        alias_order,
        events,
        messages: messages_by_alias,
    })
}

struct Runner {
    runtime: Runtime,
    streams: HashMap<String, EventStream>,
    alias_sessions: HashMap<String, SessionId>,
    alias_order: Vec<String>,
    events: HashMap<String, Vec<Value>>,
    occurrences: HashMap<(String, String), u32>,
    terminal_seen: HashSet<String>,
    steps: Vec<Value>,
}

impl Runner {
    fn run(&mut self, timeout: Duration) -> Result<(), String> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.done() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(format!(
                    "scenario timed out after {}s; terminal_seen={:?}",
                    timeout.as_secs(),
                    self.terminal_seen
                ));
            }
            let mut pending: Vec<(String, Arc<Event>)> = Vec::new();
            let aliases: Vec<String> = self.alias_order.clone();
            for alias in &aliases {
                if let Some(stream) = self.streams.get_mut(alias) {
                    match stream.poll(Duration::ZERO) {
                        Ok(Some(batch)) => {
                            for event in batch {
                                pending.push((alias.clone(), event));
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if !self.terminal_seen.contains(alias) {
                                return Err(format!("stream {alias} error: {e}"));
                            }
                        }
                    }
                }
            }
            if pending.is_empty() {
                // Block briefly on a stream that has not yet reached a terminal event.
                let waiting_alias = self
                    .alias_order
                    .iter()
                    .find(|a| !self.terminal_seen.contains(*a))
                    .cloned();
                if let Some(alias) = waiting_alias
                    && let Some(stream) = self.streams.get_mut(&alias)
                {
                    match stream.poll(Duration::from_millis(20)) {
                        Ok(Some(batch)) => {
                            for event in batch {
                                pending.push((alias.clone(), event));
                            }
                        }
                        Ok(None) => {}
                        Err(e) => {
                            if !self.terminal_seen.contains(&alias) {
                                return Err(format!("stream {alias} error: {e}"));
                            }
                        }
                    }
                }
            }
            for (alias, event) in pending {
                self.handle_event(&alias, event)?;
            }
        }
    }

    fn done(&self) -> bool {
        self.alias_order
            .iter()
            .all(|alias| self.terminal_seen.contains(alias))
    }

    fn handle_event(&mut self, alias: &str, event: Arc<Event>) -> Result<(), String> {
        let value = serde_json::to_value(&*event).map_err(|e| e.to_string())?;
        let event_type = value
            .get("type")
            .and_then(Value::as_str)
            .ok_or_else(|| "event missing type".to_owned())?
            .to_owned();
        self.events
            .entry(alias.to_owned())
            .or_default()
            .push(value.clone());
        let count = self
            .occurrences
            .entry((alias.to_owned(), event_type.clone()))
            .or_insert(0);
        *count += 1;
        let occurrence = *count;

        let matching: Vec<Value> = self
            .steps
            .iter()
            .filter(|step| {
                let on = step.get("on");
                on.and_then(|o| o.get("session")).and_then(Value::as_str) == Some(alias)
                    && on.and_then(|o| o.get("type")).and_then(Value::as_str)
                        == Some(event_type.as_str())
                    && on.and_then(|o| o.get("occurrence")).and_then(Value::as_u64)
                        == Some(u64::from(occurrence))
            })
            .cloned()
            .collect();
        for step in matching {
            if let Some(actions) = step.get("actions").and_then(Value::as_array) {
                for action in actions {
                    self.execute_action(alias, &event_type, &value, action)?;
                }
            }
        }

        if matches!(
            event_type.as_str(),
            "turn.completed" | "turn.failed" | "turn.cancelled"
        ) {
            self.terminal_seen.insert(alias.to_owned());
        }
        Ok(())
    }

    fn execute_action(
        &mut self,
        _alias: &str,
        _event_type: &str,
        event: &Value,
        action: &Value,
    ) -> Result<(), String> {
        let op = action
            .get("op")
            .and_then(Value::as_str)
            .ok_or_else(|| "action missing op".to_owned())?;
        let value = action.get("value").cloned().unwrap_or(Value::Null);
        let envelope_session = event.get("session_id").and_then(Value::as_u64);
        let data = event.get("data").cloned().unwrap_or(Value::Null);
        match op {
            "emit" => {
                let request_id = data
                    .get("request_id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| "emit action requires provider.request trigger".to_owned())?;
                let request_id =
                    RequestId::new(request_id).map_err(|e| format!("invalid request id: {e}"))?;
                let chunk: StreamChunk = serde_json::from_value(value)
                    .map_err(|e| format!("invalid chunk value: {e}"))?;
                loop {
                    match self.runtime.provider_emit(request_id, chunk.clone()) {
                        Ok(()) => break,
                        Err(e) if e.message == "provider_queue_full" => {
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        Err(e) => return Err(format!("provider_emit failed: {e}")),
                    }
                }
            }
            "complete" => {
                let request_id =
                    data.get("request_id")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| {
                            "complete action requires provider.request trigger".to_owned()
                        })?;
                let request_id =
                    RequestId::new(request_id).map_err(|e| format!("invalid request id: {e}"))?;
                let error: Option<ProviderError> = if value.is_null() {
                    None
                } else {
                    Some(
                        serde_json::from_value(value)
                            .map_err(|e| format!("invalid provider error value: {e}"))?,
                    )
                };
                self.runtime
                    .provider_complete(request_id, error)
                    .map_err(|e| format!("provider_complete failed: {e}"))?;
            }
            "resolve" => {
                let invocation_id = data
                    .get("invocation_id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| {
                        "resolve action requires tool.invocation_requested trigger".to_owned()
                    })?;
                let invocation_id = InvocationId::new(invocation_id)
                    .map_err(|e| format!("invalid invocation id: {e}"))?;
                let output: ToolOutput = serde_json::from_value(value)
                    .map_err(|e| format!("invalid ToolOutput value: {e}"))?;
                self.runtime
                    .complete_tool(invocation_id, output)
                    .map_err(|e| format!("complete_tool failed: {e}"))?;
            }
            "hook_respond" => {
                let request_id =
                    data.get("request_id")
                        .and_then(Value::as_u64)
                        .ok_or_else(|| {
                            "hook_respond action requires hook.request trigger".to_owned()
                        })?;
                let request_id = HookRequestId::new(request_id)
                    .map_err(|e| format!("invalid hook request id: {e}"))?;
                let response: HookResponse = serde_json::from_value(value)
                    .map_err(|e| format!("invalid HookResponse value: {e}"))?;
                self.runtime
                    .hook_respond(request_id, response)
                    .map_err(|e| format!("hook_respond failed: {e}"))?;
            }
            "cancel" => {
                let session_id = envelope_session.ok_or_else(|| {
                    "cancel action requires session_id in trigger event".to_owned()
                })?;
                let session_id =
                    SessionId::new(session_id).map_err(|e| format!("invalid session id: {e}"))?;
                let turn_raw = event
                    .get("turn_id")
                    .and_then(Value::as_u64)
                    .or_else(|| data.get("turn_id").and_then(Value::as_u64))
                    .ok_or_else(|| "cancel action requires turn_id".to_owned())?;
                let turn_id = TurnId::new(turn_raw).map_err(|e| format!("invalid turn id: {e}"))?;
                self.runtime
                    .session(session_id)
                    .map_err(|e| format!("cancel session lookup: {e}"))?
                    .cancel(turn_id)
                    .map_err(|e| format!("cancel failed: {e}"))?;
            }
            "subscribe" => {
                let child_alias = value
                    .as_str()
                    .ok_or_else(|| "subscribe action value must be an alias string".to_owned())?
                    .to_owned();
                let child_id = data
                    .get("child_session_id")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| {
                        "subscribe action requires child_session_id in trigger event".to_owned()
                    })?;
                let child_id = SessionId::new(child_id)
                    .map_err(|e| format!("invalid child session id: {e}"))?;
                let session = self
                    .runtime
                    .session(child_id)
                    .map_err(|e| format!("subscribe child lookup: {e}"))?;
                let stream = session
                    .subscribe(0)
                    .map_err(|e| format!("subscribe child failed: {e}"))?;
                self.alias_sessions.insert(child_alias.clone(), child_id);
                self.events.entry(child_alias.clone()).or_default();
                if !self.alias_order.contains(&child_alias) {
                    self.alias_order.push(child_alias.clone());
                }
                self.streams.insert(child_alias, stream);
            }
            other => return Err(format!("unknown action op {other:?}")),
        }
        Ok(())
    }
}

/// Normalizes timestamps to 0 and dynamic IDs to sequential aliases starting at 1.
pub fn normalize_events(
    raw: &HashMap<String, Vec<Value>>,
    alias_order: &[String],
) -> BTreeMap<String, Value> {
    let mut session_ids = BTreeSet::new();
    let mut turn_ids = BTreeSet::new();
    let mut invocation_ids = BTreeSet::new();
    let mut request_ids = BTreeSet::new();
    let mut hook_ids = BTreeSet::new();
    for alias in alias_order {
        if let Some(events) = raw.get(alias) {
            for event in events {
                collect_ids(
                    event,
                    &mut session_ids,
                    &mut turn_ids,
                    &mut invocation_ids,
                    &mut request_ids,
                    &mut hook_ids,
                );
            }
        }
    }
    let session_map: HashMap<u64, u64> = session_ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i as u64 + 1))
        .collect();
    let turn_map: HashMap<u64, u64> = turn_ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i as u64 + 1))
        .collect();
    let invocation_map: HashMap<u64, u64> = invocation_ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i as u64 + 1))
        .collect();
    let request_map: HashMap<u64, u64> = request_ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i as u64 + 1))
        .collect();
    let hook_map: HashMap<u64, u64> = hook_ids
        .into_iter()
        .enumerate()
        .map(|(i, id)| (id, i as u64 + 1))
        .collect();
    let ctx = NormalizeCtx {
        session_map,
        turn_map,
        invocation_map,
        request_map,
        hook_map,
    };
    let mut out = BTreeMap::new();
    for alias in alias_order {
        let events = raw.get(alias).cloned().unwrap_or_default();
        let normalized: Vec<Value> = events.iter().map(|e| normalize_value(e, &ctx)).collect();
        out.insert(alias.clone(), Value::Array(normalized));
    }
    out
}

struct NormalizeCtx {
    session_map: HashMap<u64, u64>,
    turn_map: HashMap<u64, u64>,
    invocation_map: HashMap<u64, u64>,
    request_map: HashMap<u64, u64>,
    hook_map: HashMap<u64, u64>,
}

fn collect_ids(
    value: &Value,
    session_ids: &mut BTreeSet<u64>,
    turn_ids: &mut BTreeSet<u64>,
    invocation_ids: &mut BTreeSet<u64>,
    request_ids: &mut BTreeSet<u64>,
    hook_ids: &mut BTreeSet<u64>,
) {
    match value {
        Value::Object(map) => {
            for (key, v) in map {
                if let Some(n) = v.as_u64() {
                    match key.as_str() {
                        "session_id" | "parent_session_id" | "child_session_id" => {
                            session_ids.insert(n);
                        }
                        "turn_id" => {
                            turn_ids.insert(n);
                        }
                        "invocation_id" => {
                            invocation_ids.insert(n);
                        }
                        "request_id" => {
                            request_ids.insert(n);
                        }
                        "hook_id" => {
                            hook_ids.insert(n);
                        }
                        _ => {}
                    }
                }
                collect_ids(
                    v,
                    session_ids,
                    turn_ids,
                    invocation_ids,
                    request_ids,
                    hook_ids,
                );
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_ids(
                    item,
                    session_ids,
                    turn_ids,
                    invocation_ids,
                    request_ids,
                    hook_ids,
                );
            }
        }
        _ => {}
    }
}

fn normalize_value(value: &Value, ctx: &NormalizeCtx) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (key, v) in map {
                let mapped = match (key.as_str(), v) {
                    ("ts_ms", _) => Value::from(0),
                    ("session_id" | "parent_session_id" | "child_session_id", Value::Number(n)) => {
                        n.as_u64()
                            .and_then(|id| ctx.session_map.get(&id).copied())
                            .map(Value::from)
                            .unwrap_or_else(|| v.clone())
                    }
                    ("turn_id", Value::Number(n)) => n
                        .as_u64()
                        .and_then(|id| ctx.turn_map.get(&id).copied())
                        .map(Value::from)
                        .unwrap_or_else(|| v.clone()),
                    ("invocation_id", Value::Number(n)) => n
                        .as_u64()
                        .and_then(|id| ctx.invocation_map.get(&id).copied())
                        .map(Value::from)
                        .unwrap_or_else(|| v.clone()),
                    ("request_id", Value::Number(n)) => n
                        .as_u64()
                        .and_then(|id| ctx.request_map.get(&id).copied())
                        .map(Value::from)
                        .unwrap_or_else(|| v.clone()),
                    ("hook_id", Value::Number(n)) => n
                        .as_u64()
                        .and_then(|id| ctx.hook_map.get(&id).copied())
                        .map(Value::from)
                        .unwrap_or_else(|| v.clone()),
                    _ => normalize_value(v, ctx),
                };
                out.insert(key.clone(), mapped);
            }
            Value::Object(out)
        }
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| normalize_value(v, ctx)).collect())
        }
        other => other.clone(),
    }
}

/// Runs all scenario JSON files in `dir` and writes raw results to `out_dir`.
pub fn run_directory(
    contracts_dir: &std::path::Path,
    out_dir: &std::path::Path,
) -> Result<Vec<(String, bool)>, String> {
    std::fs::create_dir_all(out_dir).map_err(|e| format!("create output dir: {e}"))?;
    let mut files: Vec<_> = std::fs::read_dir(contracts_dir)
        .map_err(|e| format!("read contracts dir: {e}"))?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("json"))
        .collect();
    files.sort();
    let mut results = Vec::new();
    for path in files {
        let name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown")
            .to_owned();
        let scenario: Value = serde_json::from_str(
            &std::fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?,
        )
        .map_err(|e| format!("parse {}: {e}", path.display()))?;
        let ok = match run_scenario_raw(&scenario) {
            Ok(actual) => {
                let out_path = out_dir.join(format!("{name}.json"));
                std::fs::write(
                    &out_path,
                    serde_json::to_string_pretty(&actual).map_err(|e| e.to_string())? + "\n",
                )
                .map_err(|e| format!("write {}: {e}", out_path.display()))?;
                true
            }
            Err(e) => {
                eprintln!("scenario {name} failed: {e}");
                false
            }
        };
        results.push((name, ok));
    }
    Ok(results)
}
