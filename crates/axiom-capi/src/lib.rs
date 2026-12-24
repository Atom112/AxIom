//! AxIom stable C ABI (v1). All pointers and `unsafe` live in this crate only.
//!
//! Rules: all strings are UTF-8 and NUL-terminated; outputs are Rust-allocated and must be freed
//! with the paired free function; handles are opaque; every entry point catches panics and writes
//! the thread-local last error.

// The extern "C" entry points take raw pointers on purpose: they are the C ABI boundary. Safety is
// a per-entry contract documented in ABI.md (callers own handle lifetimes and output pointers);
// each wrapper validates NULL and defers to the runtime instead of relying on Rust `unsafe` rules.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

mod errors;
mod handles;
mod json;
mod logging;

pub use handles::{axiom_log_callback_t, axiom_runtime_t, axiom_stream_t};

use std::ffi::c_char;
use std::ptr;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axiom_core::event::Event;
use axiom_core::{
    ActionConfig, AgentProfile, AxiomError, BridgeConfig, HookConfig, HookId, HookRequestId,
    HookResponse, InvocationId, Message, ProviderError, RequestId, Result, RuntimeConfig,
    SessionConfig, SessionId, StreamChunk, ToolOutput, ToolSpec, TurnId, TurnInput,
};
use axiom_runtime::Runtime;

use crate::errors::{catch_code, catch_result, cstr, free_c_string, last_error_ptr, to_c_string};
use crate::json::{parse_json, to_json};

/// Success status code.
pub const AXIOM_OK: i32 = 0;
/// Poll timeout status code.
pub const AXIOM_POLL_TIMEOUT: i32 = 1;
/// Error code: invalid argument.
pub const AXIOM_ERROR_INVALID_ARGUMENT: i32 = -1;
/// Error code: invalid state.
pub const AXIOM_ERROR_INVALID_STATE: i32 = -2;
/// Error code: not found.
pub const AXIOM_ERROR_NOT_FOUND: i32 = -3;
/// Error code: session busy.
pub const AXIOM_ERROR_SESSION_BUSY: i32 = -4;
/// Error code: provider error.
pub const AXIOM_ERROR_PROVIDER_ERROR: i32 = -5;
/// Error code: cancelled.
pub const AXIOM_ERROR_CANCELLED: i32 = -6;
/// Error code: internal error.
pub const AXIOM_ERROR_INTERNAL: i32 = -7;
/// Error code: ABI mismatch.
pub const AXIOM_ERROR_ABI_MISMATCH: i32 = -8;
/// Error code: permission denied.
pub const AXIOM_ERROR_PERMISSION_DENIED: i32 = -9;

const ABI_VERSION: u32 = 1;
const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\0");

/// Returns the ABI version (`1`). Never panics; returns 0 on an unexpected failure.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_abi_version() -> u32 {
    std::panic::catch_unwind(|| ABI_VERSION).unwrap_or_default()
}

/// Returns the static semver string. Borrowed; do not free.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_version() -> *const c_char {
    VERSION.as_ptr() as *const c_char
}

/// Returns the thread-local last error JSON `{code,message}` (borrowed; do not free).
#[unsafe(no_mangle)]
pub extern "C" fn axiom_last_error(_runtime: *const axiom_runtime_t) -> *const c_char {
    last_error_ptr()
}

/// Creates a runtime from a `RuntimeConfig` JSON string. Returns NULL on error.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_runtime_create(config_json: *const c_char) -> *mut axiom_runtime_t {
    match catch_result(|| {
        let text = cstr(config_json, "config_json")?;
        let config: RuntimeConfig = parse_json(text, "runtime config")?;
        let runtime = Runtime::new(config)?;
        Ok(Box::into_raw(Box::new(axiom_runtime_t::new(runtime))))
    }) {
        Ok(ptr) => ptr,
        Err(_) => ptr::null_mut(),
    }
}

/// Stops accepting work, cancels sessions, wakes waiters, and reaps the manager thread.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_runtime_shutdown(runtime: *mut axiom_runtime_t) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        handle.runtime.shutdown()
    })
}

/// Releases a runtime handle. A NULL pointer is a no-op. The handle must not be used afterwards.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_runtime_free(runtime: *mut axiom_runtime_t) {
    if runtime.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: created by `axiom_runtime_create` and freed exactly once by the host.
        let boxed = unsafe { Box::from_raw(runtime) };
        let _ = boxed.runtime.shutdown();
        drop(boxed);
    }));
}

/// Creates a session from a `SessionConfig` JSON string.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_create(
    runtime: *mut axiom_runtime_t,
    session_config_json: *const c_char,
    out_session_id: *mut u64,
) -> i32 {
    if !out_session_id.is_null() {
        unsafe { *out_session_id = 0 };
    }
    catch_code(|| {
        if out_session_id.is_null() {
            return Err(AxiomError::invalid_argument("out_session_id is null"));
        }
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(session_config_json, "session_config_json")?;
        let config: SessionConfig = parse_json(text, "session config")?;
        let id = handle.runtime.create_session(config)?;
        unsafe { *out_session_id = id.get() };
        Ok(())
    })
}

/// Deletes an idle session.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_delete(runtime: *mut axiom_runtime_t, session_id: u64) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let id = SessionId::new(session_id)?;
        handle.runtime.delete_session(id)
    })
}

/// Restores a session with a preserved ID and inline committed history (default memory store).
///
/// `restore_json` is `{"session_id": u64, "profile": AgentProfile, "messages": [Message]}`.
/// Uses `Runtime::import_session`; custom stores are rejected with `invalid_state`.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_restore(
    runtime: *mut axiom_runtime_t,
    restore_json: *const c_char,
    out_session_id: *mut u64,
) -> i32 {
    if !out_session_id.is_null() {
        unsafe { *out_session_id = 0 };
    }
    #[derive(serde::Deserialize)]
    struct RestoreSessionJson {
        session_id: u64,
        profile: AgentProfile,
        messages: Vec<Message>,
    }
    catch_code(|| {
        if out_session_id.is_null() {
            return Err(AxiomError::invalid_argument("out_session_id is null"));
        }
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(restore_json, "restore_json")?;
        let restore: RestoreSessionJson = parse_json(text, "session restore")?;
        let id = SessionId::new(restore.session_id)?;
        let id = handle
            .runtime
            .import_session(id, restore.profile, restore.messages)?;
        unsafe { *out_session_id = id.get() };
        Ok(())
    })
}

/// Lists session IDs as a JSON array string (free with `axiom_string_free`).
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_list(
    runtime: *mut axiom_runtime_t,
    out_sessions_json: *mut *mut c_char,
) -> i32 {
    if !out_sessions_json.is_null() {
        unsafe { *out_sessions_json = ptr::null_mut() };
    }
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        if out_sessions_json.is_null() {
            return Err(AxiomError::invalid_argument("out_sessions_json is null"));
        }
        let ids = handle.runtime.list_sessions();
        let json = to_json(&ids)?;
        let ptr = to_c_string(json)?;
        unsafe { *out_sessions_json = ptr };
        Ok(())
    })
}

/// Lists `{session_id, profile}` objects as a JSON array string (free with `axiom_string_free`).
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_list_info(
    runtime: *mut axiom_runtime_t,
    out_json: *mut *mut c_char,
) -> i32 {
    if !out_json.is_null() {
        unsafe { *out_json = ptr::null_mut() };
    }
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        if out_json.is_null() {
            return Err(AxiomError::invalid_argument("out_json is null"));
        }
        let mut entries = Vec::new();
        for id in handle.runtime.list_sessions() {
            let profile = handle.runtime.session(id)?.profile();
            entries.push(serde_json::json!({
                "session_id": id.get(),
                "profile": profile,
            }));
        }
        let json = to_json(&entries)?;
        let ptr = to_c_string(json)?;
        unsafe { *out_json = ptr };
        Ok(())
    })
}

/// Subscribes the single event consumer for a session. Returns NULL on error.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_subscribe(
    runtime: *mut axiom_runtime_t,
    session_id: u64,
    after_seq: u64,
) -> *mut axiom_stream_t {
    match catch_result(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let id = SessionId::new(session_id)?;
        let session = handle.runtime.session(id)?;
        let stream = session.subscribe(after_seq)?;
        Ok(Box::into_raw(Box::new(axiom_stream_t::new(stream))))
    }) {
        Ok(ptr) => ptr,
        Err(_) => ptr::null_mut(),
    }
}

/// Submits a turn from a `TurnInput` JSON string.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_submit(
    runtime: *mut axiom_runtime_t,
    session_id: u64,
    input_json: *const c_char,
    out_turn_id: *mut u64,
) -> i32 {
    if !out_turn_id.is_null() {
        unsafe { *out_turn_id = 0 };
    }
    catch_code(|| {
        if out_turn_id.is_null() {
            return Err(AxiomError::invalid_argument("out_turn_id is null"));
        }
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(input_json, "input_json")?;
        let input: TurnInput = parse_json(text, "turn input")?;
        let id = SessionId::new(session_id)?;
        let turn = handle.runtime.session(id)?.submit(input)?;
        unsafe { *out_turn_id = turn.get() };
        Ok(())
    })
}

/// Requests cancellation of an active or queued turn.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_cancel(
    runtime: *mut axiom_runtime_t,
    session_id: u64,
    turn_id: u64,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let sid = SessionId::new(session_id)?;
        let tid = TurnId::new(turn_id)?;
        handle.runtime.session(sid)?.cancel(tid)
    })
}

/// Cancels one active tool invocation without cancelling its turn.
///
/// Unknown, completed, or other-session invocations return `not_found`; a host invocation whose
/// result was already submitted returns `invalid_state`.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_cancel_invocation(
    runtime: *mut axiom_runtime_t,
    session_id: u64,
    invocation_id: u64,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let sid = SessionId::new(session_id)?;
        let iid = InvocationId::new(invocation_id)?;
        handle.runtime.cancel_invocation(sid, iid)
    })
}

/// Sets or clears the temporary session-level system context; `context = NULL` clears it.
/// Effective from the next turn that starts and never persisted to history.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_set_context(
    runtime: *mut axiom_runtime_t,
    session_id: u64,
    context: *const c_char,
) -> i32 {
    catch_code(|| {
        // SAFETY: the host passes a live handle created by `axiom_runtime_create` (or NULL) and
        // serializes free against all calls on the same pointer.
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let sid = SessionId::new(session_id)?;
        let session = handle.runtime.session(sid)?;
        if context.is_null() {
            session.set_context(None)
        } else {
            let text = cstr(context, "context")?;
            session.set_context(Some(text.to_owned()))
        }
    })
}

/// Exports committed messages as a JSON array string (free with `axiom_string_free`).
#[unsafe(no_mangle)]
pub extern "C" fn axiom_session_export_messages(
    runtime: *mut axiom_runtime_t,
    session_id: u64,
    out_messages_json: *mut *mut c_char,
) -> i32 {
    if !out_messages_json.is_null() {
        unsafe { *out_messages_json = ptr::null_mut() };
    }
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        if out_messages_json.is_null() {
            return Err(AxiomError::invalid_argument("out_messages_json is null"));
        }
        let sid = SessionId::new(session_id)?;
        let messages = handle.runtime.session(sid)?.export_messages();
        let json = to_json(&messages)?;
        let ptr = to_c_string(json)?;
        unsafe { *out_messages_json = ptr };
        Ok(())
    })
}

struct PollingGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for PollingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Polls the next event batch (<=64 events).
/// Returns `0` with JSON array in `out_events_json`, `1` on timeout with NULL, or a negative code.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_stream_poll(
    stream: *mut axiom_stream_t,
    timeout_ms: u32,
    out_events_json: *mut *mut c_char,
) -> i32 {
    if !out_events_json.is_null() {
        unsafe { *out_events_json = ptr::null_mut() };
    }
    match catch_result(|| -> Result<i32> {
        let handle = unsafe { stream.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("stream is null"))?;
        if out_events_json.is_null() {
            return Err(AxiomError::invalid_argument("out_events_json is null"));
        }
        if handle
            .polling
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(AxiomError::invalid_state(
                "stream already has a poll in progress",
            ));
        }
        let _guard = PollingGuard(&handle.polling);
        let mut guard = handle
            .stream
            .lock()
            .map_err(|_| AxiomError::internal("stream lock poisoned"))?;
        let event_stream = guard
            .as_mut()
            .ok_or_else(|| AxiomError::invalid_state("stream is closed"))?;
        let batch = event_stream.poll(Duration::from_millis(u64::from(timeout_ms)))?;
        match batch {
            None => Ok(1),
            Some(events) => {
                let refs: Vec<&Event> = events.iter().map(|e| &**e).collect();
                let json = to_json(&refs)?;
                let ptr = to_c_string(json)?;
                unsafe { *out_events_json = ptr };
                Ok(0)
            }
        }
    }) {
        Ok(code) => code,
        Err(code) => code,
    }
}

/// Closes a stream and frees its handle. A NULL pointer is a no-op.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_stream_close(stream: *mut axiom_stream_t) {
    if stream.is_null() {
        return;
    }
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        // SAFETY: created by `axiom_session_subscribe` and closed exactly once by the host.
        let boxed = unsafe { Box::from_raw(stream) };
        let mut guard = boxed.stream.lock().unwrap_or_else(|e| e.into_inner());
        let event_stream = guard.take();
        drop(guard);
        drop(event_stream);
    }));
}

/// Registers a host-driven tool from a `ToolSpec` JSON string.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_tool_register(
    runtime: *mut axiom_runtime_t,
    tool_spec_json: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(tool_spec_json, "tool_spec_json")?;
        let spec: ToolSpec = parse_json(text, "tool spec")?;
        handle.runtime.register_host_tool(spec)
    })
}

/// Unregisters a tool by UTF-8 name.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_tool_unregister(runtime: *mut axiom_runtime_t, name: *const c_char) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let name = cstr(name, "name")?;
        handle.runtime.unregister_tool(name)
    })
}

/// Completes a host tool invocation from a `ToolOutput` JSON string.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_tool_complete(
    runtime: *mut axiom_runtime_t,
    invocation_id: u64,
    result_json: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(result_json, "result_json")?;
        let output: ToolOutput = parse_json(text, "ToolOutput")?;
        let id = InvocationId::new(invocation_id)?;
        handle.runtime.complete_tool(id, output)
    })
}

/// Emits a `tool.progress` delta for an active tool invocation.
///
/// Empty or oversized deltas return `invalid_argument`; unknown or completed invocations return
/// `not_found`; a full progress queue returns `invalid_state` with message
/// `tool_progress_queue_full` (yield and resend the same delta).
#[unsafe(no_mangle)]
pub extern "C" fn axiom_tool_progress(
    runtime: *mut axiom_runtime_t,
    invocation_id: u64,
    delta: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(delta, "delta")?;
        let id = InvocationId::new(invocation_id)?;
        handle.runtime.tool_progress(id, text)
    })
}

/// Registers a host hook from a `HookConfig` JSON string.
///
/// Writes the new hook ID to `out_hook_id` (reset to `0` before validation). Phase 1 accepts
/// `prompt_source` and `on_tool_call`; the other kinds fail with `invalid_argument`.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_hook_register(
    runtime: *mut axiom_runtime_t,
    hook_config_json: *const c_char,
    out_hook_id: *mut u64,
) -> i32 {
    if !out_hook_id.is_null() {
        unsafe { *out_hook_id = 0 };
    }
    catch_code(|| {
        if out_hook_id.is_null() {
            return Err(AxiomError::invalid_argument("out_hook_id is null"));
        }
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(hook_config_json, "hook_config_json")?;
        let config: HookConfig = parse_json(text, "hook config")?;
        let id = handle.runtime.register_host_hook(config)?;
        unsafe { *out_hook_id = id.get() };
        Ok(())
    })
}

/// Unregisters a host hook by ID; future turn snapshots no longer include it.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_hook_unregister(runtime: *mut axiom_runtime_t, hook_id: u64) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let id = HookId::new(hook_id)?;
        handle.runtime.unregister_host_hook(id)
    })
}

/// Answers a pending `hook.request` from a `HookResponse` JSON string.
///
/// Structural validation happens before the request is consumed: an invalid response returns
/// `invalid_argument` and leaves the request pending so the host may resend a corrected reply.
/// Unknown, expired, cancelled, or duplicate IDs return `not_found`.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_hook_respond(
    runtime: *mut axiom_runtime_t,
    request_id: u64,
    response_json: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(response_json, "response_json")?;
        let response: HookResponse = parse_json(text, "hook response")?;
        let id = HookRequestId::new(request_id)?;
        handle.runtime.hook_respond(id, response)
    })
}

/// Atomically registers a host action from an `ActionConfig` JSON string: the host tool and its
/// approval metadata.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_action_register(
    runtime: *mut axiom_runtime_t,
    action_json: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(action_json, "action_json")?;
        let action: ActionConfig = parse_json(text, "action config")?;
        handle.runtime.register_action(action)
    })
}

/// Unregisters a host action by UTF-8 tool name and removes its host tool.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_action_unregister(
    runtime: *mut axiom_runtime_t,
    name: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let name = cstr(name, "name")?;
        handle.runtime.unregister_action(name)
    })
}

/// Registers a provider bridge from a `BridgeConfig` JSON string.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_provider_register_bridge(
    runtime: *mut axiom_runtime_t,
    bridge_config_json: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(bridge_config_json, "bridge_config_json")?;
        let config: BridgeConfig = parse_json(text, "bridge config")?;
        handle.runtime.register_provider_bridge(config)
    })
}

/// Emits a `StreamChunk` JSON object for a bridge request.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_provider_emit(
    runtime: *mut axiom_runtime_t,
    request_id: u64,
    chunk_json: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let text = cstr(chunk_json, "chunk_json")?;
        let chunk: StreamChunk = parse_json(text, "StreamChunk")?;
        let id = RequestId::new(request_id)?;
        handle.runtime.provider_emit(id, chunk)
    })
}

/// Completes a bridge request. `error_json_or_null = NULL` means success.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_provider_complete(
    runtime: *mut axiom_runtime_t,
    request_id: u64,
    error_json_or_null: *const c_char,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        let error = if error_json_or_null.is_null() {
            None
        } else {
            let text = cstr(error_json_or_null, "error_json_or_null")?;
            let err: ProviderError = parse_json(text, "ProviderError")?;
            Some(err)
        };
        let id = RequestId::new(request_id)?;
        handle.runtime.provider_complete(id, error)
    })
}

/// Installs or removes (`NULL`) the runtime log callback.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_set_log_callback(
    runtime: *mut axiom_runtime_t,
    callback: axiom_log_callback_t,
) -> i32 {
    catch_code(|| {
        let handle = unsafe { runtime.as_ref() }
            .ok_or_else(|| AxiomError::invalid_argument("runtime is null"))?;
        logging::set_log_callback(handle, callback);
        Ok(())
    })
}

/// Frees strings returned by `axiom_session_list` / `axiom_session_export_messages`. NULL safe.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_string_free(ptr: *mut c_char) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| free_c_string(ptr)));
}

/// Frees poll batch JSON strings returned by `axiom_stream_poll`. NULL safe.
#[unsafe(no_mangle)]
pub extern "C" fn axiom_events_free(ptr: *mut c_char) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| free_c_string(ptr)));
}
