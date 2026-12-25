//! C ABI contract tests: TLS errors, null/UTF-8/JSON validation, full bridge/tool flow,
//! cancellation, logging callback, poll timeout, and shutdown wakeups.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axiom::{
    axiom_abi_version, axiom_action_register, axiom_action_unregister, axiom_events_free,
    axiom_hook_register, axiom_hook_respond, axiom_hook_unregister, axiom_last_error,
    axiom_log_callback_t, axiom_provider_complete, axiom_provider_emit,
    axiom_provider_register_bridge, axiom_runtime_create, axiom_runtime_free,
    axiom_runtime_shutdown, axiom_runtime_t, axiom_session_cancel, axiom_session_cancel_invocation,
    axiom_session_create, axiom_session_delete, axiom_session_export_messages, axiom_session_list,
    axiom_session_list_info, axiom_session_restore, axiom_session_set_context,
    axiom_session_submit, axiom_session_subscribe, axiom_set_log_callback, axiom_stream_close,
    axiom_stream_poll, axiom_stream_t, axiom_string_free, axiom_tool_complete, axiom_tool_progress,
    axiom_tool_register, axiom_tool_unregister, axiom_version,
};
use serde_json::{Value, json};

fn cs(text: &str) -> CString {
    CString::new(text).unwrap()
}

fn last_error_text() -> Value {
    let ptr = axiom_last_error(ptr::null());
    assert!(!ptr.is_null());
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .unwrap()
        .to_owned()
        .parse()
        .unwrap_or_else(|_| json!({}))
}

fn last_error_code() -> String {
    last_error_text()
        .get("code")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned()
}

unsafe fn text_of(ptr: *mut c_char) -> String {
    unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned()
}

struct Polled {
    code: i32,
    events: Vec<Value>,
}

fn poll(stream: *mut axiom_stream_t, timeout_ms: u32) -> Polled {
    let mut out: *mut c_char = ptr::null_mut();
    let code = axiom_stream_poll(stream, timeout_ms, &mut out);
    if code == 0 {
        assert!(!out.is_null());
        let text = unsafe { text_of(out) };
        axiom_events_free(out);
        let events: Vec<Value> = serde_json::from_str(&text).expect("poll JSON array");
        Polled { code, events }
    } else {
        assert!(out.is_null(), "out must stay NULL on non-zero poll result");
        Polled {
            code,
            events: Vec::new(),
        }
    }
}

thread_local! {
    static EVENT_BACKLOG: RefCell<HashMap<usize, VecDeque<Value>>> = RefCell::new(HashMap::new());
}

fn poll_event(stream: *mut axiom_stream_t, timeout_ms: u32) -> Value {
    if let Some(event) = EVENT_BACKLOG.with(|b| {
        b.borrow_mut()
            .get_mut(&(stream as usize))
            .and_then(|q| q.pop_front())
    }) {
        return event;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        assert!(Instant::now() < deadline, "timed out waiting for event");
        let result = poll(stream, timeout_ms);
        if result.code == 0 {
            let mut iter = result.events.into_iter();
            let first = iter.next().expect("non-empty batch");
            let rest: VecDeque<Value> = iter.collect();
            if !rest.is_empty() {
                EVENT_BACKLOG.with(|b| {
                    b.borrow_mut().insert(stream as usize, rest);
                });
            }
            return first;
        }
        assert_eq!(result.code, 1, "unexpected poll error code {}", result.code);
    }
}

fn emit(runtime: *mut axiom_runtime_t, request_id: u64, chunk: Value) -> i32 {
    let text = cs(&chunk.to_string());
    axiom_provider_emit(runtime, request_id, text.as_ptr())
}

fn complete_ok(runtime: *mut axiom_runtime_t, request_id: u64) -> i32 {
    axiom_provider_complete(runtime, request_id, ptr::null())
}

fn create_session(runtime: *mut axiom_runtime_t, tools: &[&str]) -> u64 {
    let config = json!({
        "profile": {
            "provider_id": "script",
            "model": "fixture",
            "tools": tools
        }
    });
    let text = cs(&config.to_string());
    let mut sid = 0u64;
    assert_eq!(
        axiom_session_create(runtime, text.as_ptr(), &mut sid),
        0,
        "session_create failed: {:?}",
        last_error_text()
    );
    assert!(sid > 0);
    sid
}

fn submit(runtime: *mut axiom_runtime_t, sid: u64, text: &str) -> i32 {
    let input = cs(&json!({"text": text}).to_string());
    let mut tid = 0u64;
    let code = axiom_session_submit(runtime, sid, input.as_ptr(), &mut tid);
    if code == 0 {
        assert!(tid > 0);
    }
    code
}

#[test]
fn version_and_error_surface() {
    assert_eq!(axiom_abi_version(), 1);
    let version = unsafe { CStr::from_ptr(axiom_version()) }
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
    assert_eq!(version, "0.0.1");

    // Null runtime/config validation.
    let null_config = axiom_runtime_create(ptr::null());
    assert!(null_config.is_null());
    assert_eq!(last_error_code(), "invalid_argument");
    // Invalid UTF-8.
    let bad_utf8 = [0xFFu8, 0x00];
    let bad = axiom_runtime_create(bad_utf8.as_ptr() as *const c_char);
    assert!(bad.is_null());
    assert_eq!(last_error_code(), "invalid_argument");
    // Invalid JSON.
    let bad_json = cs("{not json");
    let bad = axiom_runtime_create(bad_json.as_ptr());
    assert!(bad.is_null());
    assert_eq!(last_error_code(), "invalid_argument");
    // Unknown provider kind rejected.
    let bad_kind = cs(&json!({"providers":[{"id":"a","kind":"gemini","api_key":"k"}]}).to_string());
    assert!(axiom_runtime_create(bad_kind.as_ptr()).is_null());

    // Free functions accept NULL.
    axiom_string_free(ptr::null_mut());
    axiom_events_free(ptr::null_mut());
    axiom_runtime_free(ptr::null_mut());
    axiom_stream_close(ptr::null_mut());
    // Null pointer checks return invalid_argument and reset legal outputs.
    let mut sid = 99u64;
    assert_eq!(
        axiom_session_create(ptr::null_mut(), ptr::null(), &mut sid),
        -1
    );
    assert_eq!(sid, 0);
    let mut out: *mut c_char = std::ptr::dangling_mut::<c_char>();
    assert_eq!(axiom_session_list(ptr::null_mut(), &mut out), -1);
    assert!(out.is_null());
    let mut turn = 7u64;
    assert_eq!(
        axiom_session_submit(ptr::null_mut(), 1, ptr::null(), &mut turn),
        -1
    );
    assert_eq!(turn, 0);
    assert_eq!(axiom_stream_poll(ptr::null_mut(), 0, ptr::null_mut()), -1);
    assert_eq!(axiom_tool_unregister(ptr::null_mut(), ptr::null()), -1);
    assert_eq!(axiom_provider_complete(ptr::null_mut(), 1, ptr::null()), -1);

    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    // Missing required out pointer.
    let cfg = cs(&json!({"profile":{"provider_id":"x","model":"m"}}).to_string());
    assert_eq!(
        axiom_session_create(runtime, cfg.as_ptr(), ptr::null_mut()),
        -1
    );
    assert_eq!(last_error_code(), "invalid_argument");
    let mut list: *mut c_char = ptr::null_mut();
    assert_eq!(axiom_stream_poll(ptr::null_mut(), 10, &mut list), -1);
    assert!(list.is_null());
    axiom_runtime_free(runtime);
}

fn run_full_flow() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), -1);
    let tool_spec = cs(&json!({
        "name":"echo",
        "description":"Echo",
        "parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}
    })
    .to_string());
    assert_eq!(axiom_tool_register(runtime, tool_spec.as_ptr()), 0);
    assert_eq!(axiom_tool_register(runtime, tool_spec.as_ptr()), -1);
    let sid = create_session(runtime, &["echo"]);
    let stream = axiom_session_subscribe(runtime, sid, 0);
    assert!(!stream.is_null());
    // session.created is already available.
    let first = poll_event(stream, 500);
    assert_eq!(first["type"], "session.created");
    assert_eq!(first["seq"], 1);
    assert_eq!(first["turn_id"], Value::Null);
    // Timeout while idle returns 1 and NULL.
    let idle = poll(stream, 30);
    assert_eq!(idle.code, 1);
    let idle0 = poll(stream, 0);
    assert_eq!(idle0.code, 1);

    let input = cs(&json!({"text":"回显 AxIom"}).to_string());
    let mut turn_id = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid, input.as_ptr(), &mut turn_id),
        0
    );
    assert_eq!(turn_id, 1);
    // Same session rejects a concurrent turn with session_busy (-4).
    let mut second_turn = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid, input.as_ptr(), &mut second_turn),
        -4
    );
    assert_eq!(last_error_code(), "session_busy");
    assert_eq!(second_turn, 0);

    let mut all_events = vec![first];
    let mut provider_requests = 0usize;
    let mut terminal = false;
    while !terminal {
        let event = poll_event(stream, 500);
        let ty = event["type"].as_str().unwrap().to_owned();
        match ty.as_str() {
            "provider.request" => {
                provider_requests += 1;
                let rid = event["data"]["request_id"].as_u64().unwrap();
                if provider_requests == 1 {
                    // Split the tool call arguments across two deltas.
                    assert_eq!(
                        emit(
                            runtime,
                            rid,
                            json!({"type":"tool_call_delta","index":0,"id":"call_1","name":"echo","arguments_delta":"{\"text\":"})
                        ),
                        0
                    );
                    assert_eq!(
                        emit(
                            runtime,
                            rid,
                            json!({"type":"tool_call_delta","index":0,"arguments_delta":"\"AxIom\"}"})
                        ),
                        0
                    );
                    assert_eq!(
                        emit(
                            runtime,
                            rid,
                            json!({"type":"usage","usage":{"input_tokens":3,"output_tokens":2}})
                        ),
                        0
                    );
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"finish","reason":"tool_calls"})),
                        0
                    );
                    assert_eq!(complete_ok(runtime, rid), 0);
                    assert_eq!(
                        complete_ok(runtime, rid),
                        -3,
                        "duplicate complete is not_found"
                    );
                } else {
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"text_delta","delta":"AxIom"})),
                        0
                    );
                    assert_eq!(
                        emit(
                            runtime,
                            rid,
                            json!({"type":"usage","usage":{"input_tokens":5,"output_tokens":1}})
                        ),
                        0
                    );
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"finish","reason":"stop"})),
                        0
                    );
                    assert_eq!(complete_ok(runtime, rid), 0);
                }
            }
            "tool.invocation_requested" => {
                let inv = event["data"]["invocation_id"].as_u64().unwrap();
                let result = cs(&json!({"is_error":false,"result":"AxIom"}).to_string());
                assert_eq!(axiom_tool_complete(runtime, inv, result.as_ptr()), 0);
                assert_eq!(axiom_tool_complete(runtime, inv, result.as_ptr()), -3);
                // Invalid ToolOutput JSON (both result and error) is invalid_argument.
                let invalid = cs(
                    &json!({"is_error":false,"result":1,"error":{"code":"internal","message":"x"}})
                        .to_string(),
                );
                assert_eq!(
                    axiom_tool_complete(runtime, inv + 100, invalid.as_ptr()),
                    -1
                );
            }
            "turn.completed" => {
                terminal = true;
            }
            "turn.failed" | "turn.cancelled" => panic!("unexpected terminal event {event}"),
            _ => {}
        }
        all_events.push(event);
    }
    assert_eq!(provider_requests, 2);
    let terminals = all_events
        .iter()
        .filter(|e| {
            matches!(
                e["type"].as_str(),
                Some("turn.completed" | "turn.failed" | "turn.cancelled")
            )
        })
        .count();
    assert_eq!(terminals, 1);
    let types: Vec<&str> = all_events
        .iter()
        .map(|e| e["type"].as_str().unwrap())
        .collect();
    assert_eq!(
        types,
        vec![
            "session.created",
            "turn.started",
            "iteration.started",
            "provider.request",
            "message.completed",
            "tool.invocation_requested",
            "tool.completed",
            "iteration.started",
            "provider.request",
            "text.delta",
            "message.completed",
            "turn.completed",
        ]
    );
    let completed = all_events.last().unwrap();
    assert_eq!(completed["data"]["reason"], "complete");
    assert_eq!(
        completed["data"]["final_message"]["content"][0]["text"],
        "AxIom"
    );
    assert_eq!(completed["data"]["usage"]["input_tokens"], 8);
    assert_eq!(completed["data"]["usage"]["output_tokens"], 3);
    // Non-ASCII input appears in message.completed request history event / exported messages.
    let mut messages_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(
        axiom_session_export_messages(runtime, sid, &mut messages_ptr),
        0
    );
    let messages_json = unsafe { text_of(messages_ptr) };
    axiom_string_free(messages_ptr);
    let messages: Vec<Value> = serde_json::from_str(&messages_json).unwrap();
    let roles: Vec<&str> = messages
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, vec!["user", "assistant", "tool", "assistant"]);
    assert_eq!(messages[0]["content"][0]["text"], "回显 AxIom");
    assert_eq!(messages[3]["content"][0]["text"], "AxIom");
    assert_eq!(messages[2]["tool_call_id"], "call_1");
    assert!(messages_json.contains("回显 AxIom"));

    // Session list.
    let mut list_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(axiom_session_list(runtime, &mut list_ptr), 0);
    let list_text = unsafe { text_of(list_ptr) };
    axiom_string_free(list_ptr);
    assert_eq!(
        serde_json::from_str::<Value>(&list_text).unwrap(),
        json!([sid])
    );

    // Invalid UTF-8 submit name input.
    let bad_name = [0xFFu8, 0x00];
    assert_eq!(
        axiom_tool_unregister(runtime, bad_name.as_ptr() as *const c_char),
        -1
    );
    assert_eq!(last_error_code(), "invalid_argument");
    // Unknown bridge IDs.
    assert_eq!(
        emit(runtime, 999, json!({"type":"text_delta","delta":"x"})),
        -3
    );
    assert_eq!(complete_ok(runtime, 999), -3);
    // Invalid chunk JSON.
    let bad_chunk = cs("{\"type\":\"bogus\"}");
    assert_eq!(axiom_provider_emit(runtime, 1, bad_chunk.as_ptr()), -1);
    let bad_error = cs(&json!({"code":"internal","message":"x"}).to_string());
    assert_eq!(axiom_provider_complete(runtime, 1, bad_error.as_ptr()), -1);

    // Close stream, delete session, export deleted session fails.
    axiom_stream_close(stream);
    assert_eq!(axiom_session_delete(runtime, sid), 0);
    let mut out: *mut c_char = ptr::null_mut();
    assert_eq!(axiom_session_export_messages(runtime, sid, &mut out), -3);
    assert!(out.is_null());
    axiom_runtime_free(runtime);
}

#[test]
fn full_bridge_and_tool_flow_over_c_abi() {
    run_full_flow();
}

#[test]
fn session_set_context_over_c_abi() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let context = cs("APP-STATE");
    // Null runtime.
    assert_eq!(
        axiom_session_set_context(ptr::null_mut(), 1, context.as_ptr()),
        -1
    );
    // Unknown session.
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    assert_eq!(
        axiom_session_set_context(runtime, 999, context.as_ptr()),
        -3
    );
    assert_eq!(last_error_code(), "not_found");
    // Valid set and clear.
    let sid = create_session(runtime, &[]);
    assert_eq!(axiom_session_set_context(runtime, sid, context.as_ptr()), 0);
    assert_eq!(axiom_session_set_context(runtime, sid, ptr::null()), 0);
    axiom_runtime_free(runtime);
}

#[test]
fn session_restore_and_list_info_over_c_abi() {
    // Run one text-only bridge turn on a first runtime and export its history.
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    let sid = create_session(runtime, &[]);
    let stream = axiom_session_subscribe(runtime, sid, 0);
    assert!(!stream.is_null());
    assert_eq!(poll_event(stream, 500)["type"], "session.created");
    assert_eq!(submit(runtime, sid, "persist me"), 0);
    loop {
        let event = poll_event(stream, 500);
        match event["type"].as_str().unwrap() {
            "provider.request" => {
                let rid = event["data"]["request_id"].as_u64().unwrap();
                assert_eq!(
                    emit(runtime, rid, json!({"type":"text_delta","delta":"stored"})),
                    0
                );
                assert_eq!(
                    emit(
                        runtime,
                        rid,
                        json!({"type":"usage","usage":{"input_tokens":2,"output_tokens":1}})
                    ),
                    0
                );
                assert_eq!(
                    emit(runtime, rid, json!({"type":"finish","reason":"stop"})),
                    0
                );
                assert_eq!(complete_ok(runtime, rid), 0);
            }
            "turn.completed" => break,
            "turn.failed" | "turn.cancelled" => panic!("unexpected terminal event {event}"),
            _ => {}
        }
    }
    let mut exported_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(
        axiom_session_export_messages(runtime, sid, &mut exported_ptr),
        0
    );
    let exported_json = unsafe { text_of(exported_ptr) };
    axiom_string_free(exported_ptr);
    axiom_stream_close(stream);
    axiom_runtime_free(runtime);

    // Fresh runtime restores the session with its preserved ID and inline history.
    let runtime2 = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime2.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime2, bridge.as_ptr()), 0);
    let profile = json!({"provider_id":"script","model":"fixture","tools":[]});
    let messages: Value = serde_json::from_str(&exported_json).unwrap();
    let restore = cs(&json!({
        "session_id": sid,
        "profile": profile,
        "messages": messages
    })
    .to_string());
    // Null out parameter is rejected and resets nothing.
    assert_eq!(
        axiom_session_restore(runtime2, restore.as_ptr(), ptr::null_mut()),
        -1
    );
    let mut restored_id = 0u64;
    assert_eq!(
        axiom_session_restore(runtime2, restore.as_ptr(), &mut restored_id),
        0,
        "session_restore failed: {:?}",
        last_error_text()
    );
    assert_eq!(restored_id, sid);

    let mut restored_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(
        axiom_session_export_messages(runtime2, sid, &mut restored_ptr),
        0
    );
    let restored_json = unsafe { text_of(restored_ptr) };
    axiom_string_free(restored_ptr);
    assert_eq!(restored_json, exported_json);

    // Session list info includes the restored session and its profile.
    let mut info_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(axiom_session_list_info(runtime2, &mut info_ptr), 0);
    let info_text = unsafe { text_of(info_ptr) };
    axiom_string_free(info_ptr);
    let info: Value = serde_json::from_str(&info_text).unwrap();
    let entries = info
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {info_text}"));
    assert_eq!(entries.len(), 1, "expected one session: {info_text}");
    assert_eq!(entries[0]["session_id"], json!(sid));
    assert_eq!(entries[0]["profile"]["provider_id"], "script");
    assert_eq!(entries[0]["profile"]["model"], "fixture");
    assert_eq!(entries[0]["profile"]["tools"], json!([]));

    // Duplicate restore is rejected with invalid_state.
    let mut dup_id = 0u64;
    assert_eq!(
        axiom_session_restore(runtime2, restore.as_ptr(), &mut dup_id),
        -2
    );
    assert_eq!(dup_id, 0);
    assert_eq!(last_error_code(), "invalid_state");
    axiom_runtime_free(runtime2);
}

#[test]
fn session_restore_rejects_oversized_history_over_c_abi() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    let big = "a".repeat(axiom_core::MAX_HISTORY_BYTES);
    let restore = cs(&json!({
        "session_id": 7u64,
        "profile": {"provider_id":"script","model":"fixture","tools":[]},
        "messages": [
            {"role":"user","content":[{"type":"text","text":big}],"tool_calls":[]},
            {"role":"assistant","content":[{"type":"text","text":"ok"}],"tool_calls":[]}
        ]
    })
    .to_string());
    let mut restored_id = 0u64;
    assert_eq!(
        axiom_session_restore(runtime, restore.as_ptr(), &mut restored_id),
        -1
    );
    assert_eq!(restored_id, 0);
    assert_eq!(last_error_code(), "invalid_argument");
    let err = last_error_text();
    assert!(
        err["message"]
            .as_str()
            .unwrap_or("")
            .contains("MAX_HISTORY_BYTES"),
        "unexpected error: {err}"
    );
    let mut list_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(axiom_session_list(runtime, &mut list_ptr), 0);
    let list_json = unsafe { text_of(list_ptr) };
    axiom_string_free(list_ptr);
    assert_eq!(list_json, "[]", "no session may be registered");
    axiom_runtime_free(runtime);
}

#[test]
fn session_list_info_after_delete_over_c_abi() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    let first = create_session(runtime, &[]);
    let second = create_session(runtime, &[]);
    assert_eq!(axiom_session_delete(runtime, first), 0);

    let mut info_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(axiom_session_list_info(runtime, &mut info_ptr), 0);
    let info_text = unsafe { text_of(info_ptr) };
    axiom_string_free(info_ptr);
    let info: Value = serde_json::from_str(&info_text).unwrap();
    let entries = info
        .as_array()
        .unwrap_or_else(|| panic!("not an array: {info_text}"));
    assert_eq!(
        entries.len(),
        1,
        "expected one remaining session: {info_text}"
    );
    assert_eq!(entries[0]["session_id"], json!(second));
    assert_eq!(entries[0]["profile"]["provider_id"], "script");
    assert_eq!(entries[0]["profile"]["model"], "fixture");
    assert_eq!(entries[0]["profile"]["tools"], json!([]));
    axiom_runtime_free(runtime);
}

#[test]
fn cancel_flow_late_completion_and_shutdown_wakeup() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    let tool_spec = cs(&json!({
        "name":"echo","description":"Echo",
        "parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"]}
    })
    .to_string());
    assert_eq!(axiom_tool_register(runtime, tool_spec.as_ptr()), 0);
    let sid = create_session(runtime, &["echo"]);
    let stream = axiom_session_subscribe(runtime, sid, 0);
    assert_eq!(poll_event(stream, 500)["type"], "session.created");
    assert_eq!(submit(runtime, sid, "cancel me"), 0);
    // Consume until provider.request.
    let mut events = Vec::new();
    let request_id = loop {
        let event = poll_event(stream, 500);
        events.push(event.clone());
        if event["type"] == "provider.request" {
            break event["data"]["request_id"].as_u64().unwrap();
        }
    };
    assert_eq!(
        emit(
            runtime,
            request_id,
            json!({"type":"tool_call_delta","index":0,"id":"call_1","name":"echo","arguments_delta":"{\"text\":\"x\"}"})
        ),
        0
    );
    assert_eq!(
        emit(
            runtime,
            request_id,
            json!({"type":"finish","reason":"tool_calls"})
        ),
        0
    );
    assert_eq!(complete_ok(runtime, request_id), 0);
    let invocation = loop {
        let event = poll_event(stream, 500);
        events.push(event.clone());
        if event["type"] == "tool.invocation_requested" {
            break event["data"]["invocation_id"].as_u64().unwrap();
        }
    };
    let turn_id = 1u64;
    assert_eq!(axiom_session_cancel(runtime, sid, turn_id), 0);
    let mut saw_cancelled_tool = false;
    let mut terminal_count = 0;
    while terminal_count == 0 {
        let event = poll_event(stream, 500);
        if event["type"] == "tool.completed" {
            assert_eq!(event["data"]["is_error"], true);
            assert_eq!(event["data"]["error"]["code"], "cancelled");
            saw_cancelled_tool = true;
        }
        if event["type"] == "turn.cancelled" {
            terminal_count += 1;
        }
        events.push(event);
    }
    assert!(saw_cancelled_tool);
    // Late completion finds no active invocation and does not change history.
    let late = cs(&json!({"is_error":false,"result":"late"}).to_string());
    assert_eq!(axiom_tool_complete(runtime, invocation, late.as_ptr()), -3);
    let mut messages_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(
        axiom_session_export_messages(runtime, sid, &mut messages_ptr),
        0
    );
    let text = unsafe { text_of(messages_ptr) };
    axiom_string_free(messages_ptr);
    assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), json!([]));

    // Shutdown wakes a blocking poll in another thread.
    let sid2 = create_session(runtime, &["echo"]);
    let stream2 = axiom_session_subscribe(runtime, sid2, 0);
    // Drain session.created.
    assert_eq!(poll_event(stream2, 500)["type"], "session.created");
    assert_eq!(submit(runtime, sid2, "wait"), 0);
    // Let provider.request and per-iteration events be drained until no immediate events remain.
    loop {
        let result = poll(stream2, 30);
        if result.code == 1 {
            break;
        }
        assert_eq!(result.code, 0);
    }
    let stream_ptr = stream2 as usize;
    let handle = std::thread::spawn(move || {
        let stream = stream_ptr as *mut axiom_stream_t;
        let mut out: *mut c_char = ptr::null_mut();
        let started = Instant::now();
        let code = axiom_stream_poll(stream, 5000, &mut out);
        // Shutdown closes the bus, but the cancelled turn's terminal events may be emitted
        // just before the close and delivered as a final batch. Both outcomes are correct
        // wake-ups: `1`/`0` with events (batch or timeout after cancellation) or `-2` with
        // `invalid_state` once the bus is closed. TLS is only set on the error path.
        (code, out as usize, started.elapsed())
    });
    std::thread::sleep(Duration::from_millis(100));
    let shutdown_started = Instant::now();
    assert_eq!(axiom_runtime_shutdown(runtime), 0);
    assert!(shutdown_started.elapsed() < Duration::from_secs(2));
    let (code, out, elapsed) = handle.join().unwrap();
    // The poll must wake promptly on shutdown: either the stream closed (invalid_state) or
    // the cancelled turn produced its final batch / timeout before the 5s deadline.
    assert!(
        code == -2 || code == 1 || code == 0,
        "poll woke with unexpected code {code}"
    );
    if code == -2 {
        assert_eq!(out, 0);
    }
    assert!(
        elapsed < Duration::from_secs(2),
        "poll woke promptly: {elapsed:?}"
    );
    axiom_stream_close(stream);
    axiom_stream_close(stream2);
    assert_eq!(axiom_runtime_shutdown(runtime), 0);
    axiom_runtime_free(runtime);
}

#[test]
fn tls_last_error_isolation_between_threads() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    let sid = create_session(runtime, &[]);
    let ptr = runtime as usize;
    let a = std::thread::spawn(move || {
        let rt = ptr as *mut axiom_runtime_t;
        let bad = cs("{bad");
        let mut turn = 0u64;
        let code = axiom_session_submit(rt, sid, bad.as_ptr(), &mut turn);
        assert_eq!(code, -1);
        let text = last_error_text();
        assert_eq!(text["code"], "invalid_argument");
        assert!(text["message"].as_str().unwrap().contains("JSON"));
    });
    let b = std::thread::spawn(move || {
        let rt = ptr as *mut axiom_runtime_t;
        let blank = cs(&json!({"text":"   "}).to_string());
        let mut turn = 0u64;
        let code = axiom_session_submit(rt, sid, blank.as_ptr(), &mut turn);
        assert_eq!(code, -1);
        let text = last_error_text();
        assert_eq!(text["code"], "invalid_argument");
        assert!(text["message"].as_str().unwrap().contains("blank"));
    });
    a.join().unwrap();
    b.join().unwrap();
    // Main thread's last error was not overwritten by either worker thread.
    assert_eq!(last_error_code(), "");
    axiom_runtime_free(runtime);
}

static LOG_CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
static LOG_RECORDS: Mutex<Vec<(i32, String, String, String)>> = Mutex::new(Vec::new());

extern "C" fn test_log_callback(
    level: i32,
    target: *const c_char,
    message: *const c_char,
    fields_json: *const c_char,
) {
    LOG_CALL_COUNT.fetch_add(1, Ordering::SeqCst);
    let read = |p: *const c_char| {
        if p.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(p) }
                .to_str()
                .unwrap_or("")
                .to_owned()
        }
    };
    let target = read(target);
    let message = read(message);
    let fields_json = read(fields_json);
    LOG_RECORDS
        .lock()
        .unwrap()
        .push((level, target, message, fields_json));
}

#[test]
fn log_callback_lifecycle_and_disable() {
    LOG_RECORDS.lock().unwrap().clear();
    LOG_CALL_COUNT.store(0, Ordering::SeqCst);
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let callback: axiom_log_callback_t = Some(test_log_callback);
    assert_eq!(axiom_set_log_callback(runtime, callback), 0);
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    let sid = create_session(runtime, &[]);
    let stream = axiom_session_subscribe(runtime, sid, 0);
    assert_eq!(poll_event(stream, 500)["type"], "session.created");
    let sentinel = "C-LOG-SENTINEL-55";
    assert_eq!(submit(runtime, sid, sentinel), 0);
    let mut events = Vec::new();
    let mut terminal = false;
    while !terminal {
        let event = poll_event(stream, 500);
        match event["type"].as_str().unwrap() {
            "provider.request" => {
                let rid = event["data"]["request_id"].as_u64().unwrap();
                assert_eq!(
                    emit(runtime, rid, json!({"type":"text_delta","delta":"ok"})),
                    0
                );
                assert_eq!(
                    emit(
                        runtime,
                        rid,
                        json!({"type":"usage","usage":{"input_tokens":1,"output_tokens":1}})
                    ),
                    0
                );
                assert_eq!(
                    emit(runtime, rid, json!({"type":"finish","reason":"stop"})),
                    0
                );
                assert_eq!(complete_ok(runtime, rid), 0);
            }
            "turn.completed" => terminal = true,
            _ => {}
        }
        events.push(event);
    }
    let count_after_first = LOG_CALL_COUNT.load(Ordering::SeqCst);
    assert!(count_after_first > 0, "log callback must be invoked");
    let records = LOG_RECORDS.lock().unwrap().clone();
    assert!(
        records
            .iter()
            .any(|(l, t, _, _)| *l == 2 && t == "axiom.session")
    );
    assert!(
        records
            .iter()
            .any(|(l, t, _, _)| *l == 2 && t == "axiom.turn")
    );
    for (level, target, message, fields) in &records {
        assert!((0..=4).contains(level));
        assert!(!target.is_empty());
        assert!(!message.is_empty());
        let parsed: Value = serde_json::from_str(fields).expect("fields_json is valid JSON");
        assert!(parsed.is_object());
        assert!(!target.contains(sentinel));
        assert!(!message.contains(sentinel));
        assert!(!fields.contains(sentinel));
    }
    // Disable callback (NULL) and ensure no further callbacks fire.
    assert_eq!(axiom_set_log_callback(runtime, None), 0);
    let count_disabled = LOG_CALL_COUNT.load(Ordering::SeqCst);
    let _ = events;
    // Run a second turn with the callback disabled.
    assert_eq!(submit(runtime, sid, "second"), 0);
    loop {
        let event = poll_event(stream, 500);
        if event["type"] == "provider.request" {
            let rid = event["data"]["request_id"].as_u64().unwrap();
            assert_eq!(
                emit(runtime, rid, json!({"type":"text_delta","delta":"ok2"})),
                0
            );
            assert_eq!(
                emit(runtime, rid, json!({"type":"finish","reason":"stop"})),
                0
            );
            assert_eq!(complete_ok(runtime, rid), 0);
        }
        if matches!(
            event["type"].as_str(),
            Some("turn.completed" | "turn.failed" | "turn.cancelled")
        ) {
            break;
        }
    }
    assert_eq!(LOG_CALL_COUNT.load(Ordering::SeqCst), count_disabled);
    axiom_stream_close(stream);
    axiom_runtime_free(runtime);
    // Unregistering with NULL runtime fails cleanly.
    assert_eq!(axiom_set_log_callback(ptr::null_mut(), None), -1);
    // Silence unused import warning on some cfgs.
    let _: Option<Arc<Mutex<Vec<()>>>> = None;
}

static INFLIGHT_ENTERED: AtomicBool = AtomicBool::new(false);
static INFLIGHT_RELEASE: AtomicBool = AtomicBool::new(false);
static INFLIGHT_UNREGISTERED: AtomicBool = AtomicBool::new(false);
static INFLIGHT_COUNT: AtomicUsize = AtomicUsize::new(0);

extern "C" fn blocking_log_callback(
    _level: i32,
    _target: *const c_char,
    _message: *const c_char,
    _fields_json: *const c_char,
) {
    INFLIGHT_COUNT.fetch_add(1, Ordering::SeqCst);
    INFLIGHT_ENTERED.store(true, Ordering::SeqCst);
    while !INFLIGHT_RELEASE.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn unregister_log_callback_waits_for_in_flight_callback() {
    INFLIGHT_ENTERED.store(false, Ordering::SeqCst);
    INFLIGHT_RELEASE.store(false, Ordering::SeqCst);
    INFLIGHT_UNREGISTERED.store(false, Ordering::SeqCst);
    INFLIGHT_COUNT.store(0, Ordering::SeqCst);

    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    assert_eq!(
        axiom_set_log_callback(runtime, Some(blocking_log_callback)),
        0
    );

    let runtime_addr = runtime as usize;
    let creator = std::thread::spawn(move || {
        let runtime = runtime_addr as *mut axiom_runtime_t;
        create_session(runtime, &[])
    });

    let deadline = Instant::now() + Duration::from_secs(2);
    while !INFLIGHT_ENTERED.load(Ordering::SeqCst) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        INFLIGHT_ENTERED.load(Ordering::SeqCst),
        "log callback must be entered by session creation"
    );

    let unregister = std::thread::spawn(move || {
        let runtime = runtime_addr as *mut axiom_runtime_t;
        let code = axiom_set_log_callback(runtime, None);
        INFLIGHT_UNREGISTERED.store(true, Ordering::SeqCst);
        code
    });
    std::thread::sleep(Duration::from_millis(50));
    assert!(
        !INFLIGHT_UNREGISTERED.load(Ordering::SeqCst),
        "unregister must wait while callback is blocked"
    );

    INFLIGHT_RELEASE.store(true, Ordering::SeqCst);
    let sid = creator.join().unwrap();
    assert!(sid > 0);
    assert_eq!(unregister.join().unwrap(), 0);
    assert!(INFLIGHT_UNREGISTERED.load(Ordering::SeqCst));

    let count_after_unregister = INFLIGHT_COUNT.load(Ordering::SeqCst);
    let _ = create_session(runtime, &[]);
    assert_eq!(
        INFLIGHT_COUNT.load(Ordering::SeqCst),
        count_after_unregister,
        "no callback may run after unregister returns"
    );
    axiom_runtime_free(runtime);
}

#[test]
fn tool_progress_and_cancel_invocation_over_c_abi() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    let tool_spec = cs(&json!({
        "name":"echo",
        "description":"Echo",
        "parameters":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}
    })
    .to_string());
    assert_eq!(axiom_tool_register(runtime, tool_spec.as_ptr()), 0);
    let sid = create_session(runtime, &["echo"]);
    let stream = axiom_session_subscribe(runtime, sid, 0);
    assert!(!stream.is_null());
    let first = poll_event(stream, 500);
    assert_eq!(first["type"], "session.created");

    let input = cs(&json!({"text":"progress"}).to_string());
    let mut turn_id = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid, input.as_ptr(), &mut turn_id),
        0
    );

    // Validation errors.
    assert_eq!(
        axiom_tool_progress(ptr::null_mut(), 1, cs("x").as_ptr()),
        -1
    );
    assert_eq!(axiom_session_cancel_invocation(ptr::null_mut(), 1, 1), -1);
    assert_eq!(axiom_tool_progress(runtime, 9999, cs("x").as_ptr()), -3);
    assert_eq!(last_error_code(), "not_found");

    let mut provider_requests = 0usize;
    let mut invocation_id = None;
    let mut progress_seq = None;
    let mut completed_seq = None;
    let mut terminal = false;
    while !terminal {
        let event = poll_event(stream, 500);
        let ty = event["type"].as_str().unwrap().to_owned();
        match ty.as_str() {
            "provider.request" => {
                provider_requests += 1;
                let rid = event["data"]["request_id"].as_u64().unwrap();
                if provider_requests == 1 {
                    assert_eq!(
                        emit(
                            runtime,
                            rid,
                            json!({"type":"tool_call_delta","index":0,"id":"call_1","name":"echo","arguments_delta":"{\"text\":\"A\"}"})
                        ),
                        0
                    );
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"finish","reason":"tool_calls"})),
                        0
                    );
                    assert_eq!(complete_ok(runtime, rid), 0);
                } else {
                    let messages = event["data"]["request"]["messages"].as_array().unwrap();
                    let tool_msg = messages
                        .iter()
                        .find(|m| m["role"] == "tool")
                        .expect("tool message in second request");
                    assert!(
                        tool_msg["content"][0]["text"]
                            .as_str()
                            .unwrap()
                            .contains("cancelled")
                    );
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"text_delta","delta":"done"})),
                        0
                    );
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"finish","reason":"stop"})),
                        0
                    );
                    assert_eq!(complete_ok(runtime, rid), 0);
                }
            }
            "tool.invocation_requested" => {
                let inv = event["data"]["invocation_id"].as_u64().unwrap();
                invocation_id = Some(inv);
                assert_eq!(axiom_tool_progress(runtime, inv, cs("step 1").as_ptr()), 0);
                assert_eq!(axiom_tool_progress(runtime, inv, cs("").as_ptr()), -1);
                assert_eq!(last_error_code(), "invalid_argument");
            }
            "tool.progress" => {
                assert_eq!(event["data"]["delta"], "step 1");
                assert_eq!(event["data"]["tool_call_id"], "call_1");
                progress_seq = Some(event["seq"].as_u64().unwrap());
                let inv = event["data"]["invocation_id"].as_u64().unwrap();
                assert_eq!(axiom_session_cancel_invocation(runtime, sid, inv), 0);
                // Wrong session and unknown invocation are not_found.
                assert_eq!(axiom_session_cancel_invocation(runtime, sid + 100, inv), -3);
            }
            "tool.completed" => {
                let inv = event["data"]["invocation_id"].as_u64().unwrap();
                assert_eq!(Some(inv), invocation_id);
                assert_eq!(event["data"]["is_error"], true);
                assert_eq!(event["data"]["error"]["code"], "cancelled");
                completed_seq = Some(event["seq"].as_u64().unwrap());
                let late = cs("{\"is_error\":false,\"result\":\"late\"}");
                assert_eq!(axiom_tool_complete(runtime, inv, late.as_ptr()), -3);
            }
            "turn.completed" => terminal = true,
            _ => {}
        }
    }
    assert_eq!(provider_requests, 2);
    assert!(invocation_id.is_some());
    assert!(progress_seq.unwrap() < completed_seq.unwrap());
    axiom_stream_close(stream);
    axiom_runtime_free(runtime);
}

fn register_hook(runtime: *mut axiom_runtime_t, config: Value) -> std::result::Result<u64, i32> {
    let text = cs(&config.to_string());
    let mut id = 12345u64;
    let code = axiom_hook_register(runtime, text.as_ptr(), &mut id);
    if code == 0 {
        assert!(id > 0);
        Ok(id)
    } else {
        assert_eq!(id, 0, "out_hook_id must be reset to 0 before validation");
        Err(code)
    }
}

fn respond_hook(runtime: *mut axiom_runtime_t, request_id: u64, response: Value) -> i32 {
    let text = cs(&response.to_string());
    axiom_hook_respond(runtime, request_id, text.as_ptr())
}

#[test]
fn hook_and_action_exports_over_c_abi() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);

    // NULL and out-param validation.
    assert_eq!(
        axiom_hook_register(
            ptr::null_mut(),
            cs("{\"kind\":\"prompt_source\"}").as_ptr(),
            &mut 1u64
        ),
        -1
    );
    let mut out = 777u64;
    assert_eq!(
        axiom_hook_register(
            runtime,
            cs("{\"kind\":\"prompt_source\"}").as_ptr(),
            ptr::null_mut()
        ),
        -1
    );
    assert_eq!(out, 777);
    let bad_json = cs("{bad");
    out = 777;
    assert_eq!(
        axiom_hook_register(runtime, bad_json.as_ptr(), &mut out),
        -1
    );
    assert_eq!(out, 0);
    assert_eq!(last_error_code(), "invalid_argument");
    assert_eq!(
        register_hook(runtime, json!({"kind":"prompt_source","extra":1})),
        Err(-1)
    );
    assert_eq!(
        register_hook(
            runtime,
            json!({"kind":"prompt_source","approval_policy":{}})
        ),
        Err(-1)
    );
    assert_eq!(
        register_hook(runtime, json!({"kind":"before_iteration"})),
        Err(-1)
    );
    assert_eq!(
        register_hook(runtime, json!({"kind":"after_iteration"})),
        Err(-1)
    );
    assert_eq!(
        register_hook(runtime, json!({"kind":"tool_provider"})),
        Err(-1)
    );
    assert_eq!(axiom_hook_unregister(runtime, 0), -1);
    assert_eq!(axiom_hook_unregister(runtime, 999), -3);
    assert_eq!(respond_hook(runtime, 0, json!({"result": {}})), -1);
    assert_eq!(
        respond_hook(
            runtime,
            1,
            json!({"result": {}, "error": {"code":"internal","message":"x"}})
        ),
        -1
    );
    assert_eq!(last_error_code(), "invalid_argument");
    assert_eq!(axiom_hook_respond(runtime, 1, ptr::null()), -1);
    assert_eq!(
        axiom_action_register(ptr::null_mut(), cs("{}").as_ptr()),
        -1
    );
    assert_eq!(axiom_action_register(runtime, cs("{bad").as_ptr()), -1);
    assert_eq!(axiom_action_unregister(runtime, cs("").as_ptr()), -1);
    assert_eq!(
        axiom_action_unregister(ptr::null_mut(), cs("x").as_ptr()),
        -1
    );
    assert_eq!(axiom_action_unregister(runtime, cs("").as_ptr()), -1);
    assert_eq!(axiom_action_unregister(runtime, cs("missing").as_ptr()), -3);

    // Prompt-source hook flow: validation-before-consume, respond, duplicate, late reply.
    let prompt_hook = register_hook(runtime, json!({"kind":"prompt_source"})).unwrap();
    let sid = create_session(runtime, &[]);
    let stream = axiom_session_subscribe(runtime, sid, 0);
    assert!(!stream.is_null());
    assert_eq!(poll_event(stream, 500)["type"], "session.created");
    let input = cs(&json!({"text":"go"}).to_string());
    let mut turn_id = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid, input.as_ptr(), &mut turn_id),
        0
    );
    assert_eq!(poll_event(stream, 500)["type"], "turn.started");
    let hook_event = poll_event(stream, 500);
    assert_eq!(hook_event["type"], "hook.request");
    assert_eq!(hook_event["data"]["kind"], "prompt_source");
    assert_eq!(hook_event["data"]["hook_id"], prompt_hook);
    let request_id = hook_event["data"]["request_id"].as_u64().unwrap();

    // Wrong shape for the kind: invalid_argument, request stays pending.
    assert_eq!(
        respond_hook(
            runtime,
            request_id,
            json!({"result": {"fragments": "nope"}})
        ),
        -1
    );
    assert_eq!(last_error_code(), "invalid_argument");
    assert_eq!(
        respond_hook(runtime, 9999, json!({"result": {"fragments": []}})),
        -3
    );
    let fragments = json!({"result": {"fragments": [{
        "role": "system",
        "content": [{"type": "text", "text": "C-SYS"}],
        "tool_calls": []
    }]}});
    assert_eq!(respond_hook(runtime, request_id, fragments), 0);
    assert_eq!(
        respond_hook(runtime, request_id, json!({"result": {"fragments": []}})),
        -3
    );
    assert_eq!(last_error_code(), "not_found");

    // Provider request carries the fragment; complete the turn.
    let provider_event = loop {
        let event = poll_event(stream, 500);
        if event["type"] == "provider.request" {
            break event;
        }
        assert_eq!(event["type"], "iteration.started");
    };
    let messages = &provider_event["data"]["request"]["messages"];
    assert_eq!(messages[0]["role"], "system");
    assert_eq!(messages[0]["content"][0]["text"], "C-SYS");
    let rid = provider_event["data"]["request_id"].as_u64().unwrap();
    assert_eq!(
        emit(runtime, rid, json!({"type":"text_delta","delta":"done"})),
        0
    );
    assert_eq!(
        emit(runtime, rid, json!({"type":"finish","reason":"stop"})),
        0
    );
    assert_eq!(complete_ok(runtime, rid), 0);
    let terminal = loop {
        let event = poll_event(stream, 500);
        if event["type"] == "turn.completed" || event["type"] == "turn.failed" {
            break event;
        }
    };
    assert_eq!(terminal["type"], "turn.completed");
    assert_eq!(axiom_hook_unregister(runtime, prompt_hook), 0);
    assert_eq!(axiom_hook_unregister(runtime, prompt_hook), -3);

    // Action + approval hook flow: allow executes the host tool.
    let write_spec = json!({
        "name": "write_tool",
        "description": "Write",
        "parameters": {"type":"object","properties":{"text":{"type":"string"}},
                       "required":["text"],"additionalProperties":false}
    });
    let action = json!({"tool": write_spec, "title": "Write tool", "risk": "write"});
    assert_eq!(
        axiom_action_register(runtime, cs(&action.to_string()).as_ptr()),
        0
    );
    assert_eq!(
        axiom_action_register(runtime, cs(&action.to_string()).as_ptr()),
        -1
    );
    assert_eq!(last_error_code(), "invalid_argument");
    let approval = register_hook(
        runtime,
        json!({"kind":"on_tool_call","approval_policy":{"auto_allow":["read"]}}),
    )
    .unwrap();
    let sid2 = create_session(runtime, &["write_tool"]);
    let stream2 = axiom_session_subscribe(runtime, sid2, 0);
    assert_eq!(poll_event(stream2, 500)["type"], "session.created");
    let mut turn2 = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid2, input.as_ptr(), &mut turn2),
        0
    );
    let mut saw_approval = false;
    let mut completed_tool = false;
    let mut terminal2 = false;
    let mut provider_requests = 0usize;
    while !terminal2 {
        let event = poll_event(stream2, 500);
        let ty = event["type"].as_str().unwrap().to_owned();
        match ty.as_str() {
            "provider.request" => {
                provider_requests += 1;
                let rid = event["data"]["request_id"].as_u64().unwrap();
                if provider_requests == 1 {
                    assert_eq!(
                        emit(
                            runtime,
                            rid,
                            json!({
                                "type":"tool_call_delta","index":0,"id":"call_1",
                                "name":"write_tool","arguments_delta":"{\"text\":\"W\"}"
                            })
                        ),
                        0
                    );
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"finish","reason":"tool_calls"})),
                        0
                    );
                    assert_eq!(complete_ok(runtime, rid), 0);
                } else {
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"text_delta","delta":"ok"})),
                        0
                    );
                    assert_eq!(
                        emit(runtime, rid, json!({"type":"finish","reason":"stop"})),
                        0
                    );
                    assert_eq!(complete_ok(runtime, rid), 0);
                }
            }
            "hook.request" => {
                saw_approval = true;
                let data = &event["data"];
                assert_eq!(data["kind"], "on_tool_call");
                assert_eq!(data["hook_id"], approval);
                assert_eq!(data["payload"]["approval"]["title"], "Write tool");
                assert_eq!(data["payload"]["approval"]["risk"], "write");
                let req_id = data["request_id"].as_u64().unwrap();
                assert_eq!(respond_hook(runtime, req_id, json!({"result": {}})), 0);
            }
            "tool.invocation_requested" => {
                let inv = event["data"]["invocation_id"].as_u64().unwrap();
                assert_eq!(
                    axiom_tool_complete(
                        runtime,
                        inv,
                        cs("{\"is_error\":false,\"result\":\"W-ok\"}").as_ptr()
                    ),
                    0
                );
            }
            "tool.completed" => {
                completed_tool = event["data"]["is_error"] == false;
            }
            "turn.completed" => terminal2 = true,
            "turn.failed" => panic!("unexpected turn.failed: {event}"),
            _ => {}
        }
    }
    assert!(saw_approval);
    assert!(completed_tool);
    assert_eq!(provider_requests, 2);
    assert_eq!(
        axiom_action_unregister(runtime, cs("write_tool").as_ptr()),
        0
    );
    assert_eq!(
        axiom_action_unregister(runtime, cs("write_tool").as_ptr()),
        -3
    );
    axiom_stream_close(stream);
    axiom_stream_close(stream2);

    // Shutdown rejects hook/action entry points with invalid_state.
    assert_eq!(axiom_runtime_shutdown(runtime), 0);
    assert_eq!(
        register_hook(runtime, json!({"kind":"prompt_source"})),
        Err(-2)
    );
    assert_eq!(axiom_hook_unregister(runtime, 1), -2);
    assert_eq!(respond_hook(runtime, 1, json!({"result": {}})), -2);
    assert_eq!(
        axiom_action_register(runtime, cs(&action.to_string()).as_ptr()),
        -2
    );
    assert_eq!(
        axiom_action_unregister(runtime, cs("write_tool").as_ptr()),
        -2
    );
    axiom_runtime_free(runtime);
}

#[test]
fn hook_queue_full_maps_to_turn_failed_over_c_abi() {
    let runtime = axiom_runtime_create(cs("{\"event_capacity\":1}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);
    assert!(register_hook(runtime, json!({"kind":"prompt_source"})).unwrap() > 0);
    let session_cfg = cs(&json!({
        "profile": {"provider_id":"script","model":"fixture","tools":[]}
    })
    .to_string());
    let mut sid_a = 0u64;
    assert_eq!(
        axiom_session_create(runtime, session_cfg.as_ptr(), &mut sid_a),
        0
    );
    let stream_a = axiom_session_subscribe(runtime, sid_a, 0);
    assert!(!stream_a.is_null());
    assert_eq!(poll_event(stream_a, 500)["type"], "session.created");
    let input = cs(&json!({"text":"a"}).to_string());
    let mut turn_a = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid_a, input.as_ptr(), &mut turn_a),
        0
    );
    let pending_request = loop {
        let event = poll_event(stream_a, 500);
        if event["type"] == "hook.request" {
            break event["data"]["request_id"].as_u64().unwrap();
        }
    };
    let mut sid_b = 0u64;
    assert_eq!(
        axiom_session_create(runtime, session_cfg.as_ptr(), &mut sid_b),
        0
    );
    let stream_b = axiom_session_subscribe(runtime, sid_b, 0);
    assert_eq!(poll_event(stream_b, 500)["type"], "session.created");
    let mut turn_b = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid_b, input.as_ptr(), &mut turn_b),
        0
    );
    let failed = loop {
        let event = poll_event(stream_b, 500);
        if event["type"] == "turn.failed" {
            break event;
        }
    };
    assert_eq!(failed["data"]["error"]["code"], "invalid_state");
    assert_eq!(failed["data"]["error"]["message"], "hook_queue_full");
    // A's request remains answerable even though B failed.
    assert_eq!(
        respond_hook(
            runtime,
            pending_request,
            json!({"result": {"fragments": []}})
        ),
        0
    );
    axiom_stream_close(stream_a);
    axiom_stream_close(stream_b);
    axiom_runtime_free(runtime);
}

#[test]
fn image_parts_pass_through_over_c_abi() {
    let runtime = axiom_runtime_create(cs("{}").as_ptr());
    assert!(!runtime.is_null());
    let bridge = cs(&json!({"id":"script"}).to_string());
    assert_eq!(axiom_provider_register_bridge(runtime, bridge.as_ptr()), 0);

    let sentinel = "U0VOVElORUxfWFla";
    let image = json!({
        "type": "image",
        "source": {"kind": "base64", "media_type": "image/png", "data": sentinel},
        "detail": "auto"
    });
    let init_image = json!({
        "type": "image",
        "source": {"kind": "base64", "media_type": "image/png", "data": sentinel}
    });
    let config = json!({
        "profile": {"provider_id": "script", "model": "fixture", "tools": []},
        "initial_messages": [
            {
                "role": "user",
                "content": [{"type": "text", "text": "init"}, init_image],
                "tool_calls": []
            },
            {
                "role": "assistant",
                "content": [{"type": "text", "text": "ready"}],
                "tool_calls": []
            }
        ]
    });
    let config = cs(&config.to_string());
    let mut sid = 0u64;
    assert_eq!(
        axiom_session_create(runtime, config.as_ptr(), &mut sid),
        0,
        "session_create failed: {:?}",
        last_error_text()
    );
    let stream = axiom_session_subscribe(runtime, sid, 0);
    assert!(!stream.is_null());
    let first = poll_event(stream, 500);
    assert_eq!(first["type"], "session.created");
    assert_eq!(first["schema_version"], 2);

    let input = cs(&json!({
        "text": "look",
        "images": [image]
    })
    .to_string());
    let mut turn_id = 0u64;
    assert_eq!(
        axiom_session_submit(runtime, sid, input.as_ptr(), &mut turn_id),
        0,
        "submit failed: {:?}",
        last_error_text()
    );

    let mut provider_request = None;
    let mut other_events = Vec::new();
    for _ in 0..32 {
        let event = poll_event(stream, 500);
        if event["type"] == "provider.request" {
            provider_request = Some(event);
            break;
        }
        other_events.push(event);
    }
    let request_event = provider_request.expect("provider.request event");
    let request = &request_event["data"]["request"];
    assert_eq!(request["messages"][0]["content"][1], init_image);
    assert_eq!(
        request["messages"][2]["content"],
        json!([{"type": "text", "text": "look"}, image])
    );
    let req_id = request_event["data"]["request_id"].as_u64().unwrap();
    assert_eq!(
        emit(
            runtime,
            req_id,
            json!({"type": "text_delta", "delta": "ok"})
        ),
        0
    );
    assert_eq!(
        emit(runtime, req_id, json!({"type": "finish", "reason": "stop"})),
        0
    );
    assert_eq!(complete_ok(runtime, req_id), 0);

    let mut terminal = None;
    for _ in 0..32 {
        let event = poll_event(stream, 500);
        if matches!(
            event["type"].as_str(),
            Some("turn.completed" | "turn.failed" | "turn.cancelled")
        ) {
            terminal = Some(event);
            break;
        }
        other_events.push(event);
    }
    let terminal = terminal.expect("terminal event");
    assert_eq!(terminal["type"], "turn.completed", "{terminal}");
    assert!(!terminal.to_string().contains(sentinel));
    for event in &other_events {
        assert!(
            !event.to_string().contains(sentinel),
            "image bytes leaked into event {event}"
        );
    }

    let mut exported_ptr: *mut c_char = ptr::null_mut();
    assert_eq!(
        axiom_session_export_messages(runtime, sid, &mut exported_ptr),
        0
    );
    let exported_text = unsafe { text_of(exported_ptr) };
    axiom_string_free(exported_ptr);
    let exported: Value = serde_json::from_str(&exported_text).unwrap();
    let messages = exported.as_array().unwrap();
    assert_eq!(messages.len(), 4);
    assert_eq!(messages[0]["content"][1], init_image);
    assert_eq!(
        messages[2]["content"],
        json!([{"type": "text", "text": "look"}, image])
    );
    assert_eq!(
        messages[3]["content"],
        json!([{"type": "text", "text": "ok"}])
    );

    axiom_stream_close(stream);
    axiom_runtime_free(runtime);
}
