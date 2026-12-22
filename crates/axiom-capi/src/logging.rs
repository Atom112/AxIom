//! Adapter from the runtime log sink to the single permitted host callback.

use std::ffi::CString;
use std::os::raw::c_char;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Condvar, Mutex};

use axiom_core::event::DiagnosticLevel;
use axiom_runtime::LogRecord;

use crate::handles::{axiom_log_callback_t, axiom_runtime_t};

pub(crate) fn level_to_i32(level: DiagnosticLevel) -> i32 {
    match level {
        DiagnosticLevel::Trace => 0,
        DiagnosticLevel::Debug => 1,
        DiagnosticLevel::Info => 2,
        DiagnosticLevel::Warn => 3,
        DiagnosticLevel::Error => 4,
    }
}

fn safe_cstring(text: impl Into<String>) -> CString {
    let text = text.into().replace('\0', " ");
    CString::new(text).unwrap_or_else(|_| CString::new("").expect("empty"))
}

#[derive(Default)]
struct CallbackInFlight {
    active: usize,
    unregistered: bool,
}

struct InFlightGuard<'a> {
    state: &'a Mutex<CallbackInFlight>,
    idle: &'a Condvar,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.active -= 1;
        if state.active == 0 {
            self.idle.notify_all();
        }
    }
}

/// Host callback plus in-flight invocation tracking used to quiesce on unregister.
pub(crate) struct CallbackState {
    callback: axiom_log_callback_t,
    state: Mutex<CallbackInFlight>,
    idle: Condvar,
}

impl CallbackState {
    fn new(callback: axiom_log_callback_t) -> Self {
        Self {
            callback,
            state: Mutex::new(CallbackInFlight::default()),
            idle: Condvar::new(),
        }
    }

    pub(crate) fn invoke(&self, record: &LogRecord) {
        {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if state.unregistered {
                return;
            }
            state.active += 1;
        }
        let _guard = InFlightGuard {
            state: &self.state,
            idle: &self.idle,
        };
        let level = level_to_i32(record.level);
        let target = safe_cstring(record.target.clone());
        let message = safe_cstring(record.message.clone());
        let fields = serde_json::to_string(&record.fields).unwrap_or_else(|_| "{}".into());
        let fields = safe_cstring(fields);
        if let Some(cb) = self.callback {
            let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                cb(
                    level,
                    target.as_ptr(),
                    message.as_ptr(),
                    fields.as_ptr(),
                );
            }));
        }
    }

    /// Marks the callback unregistered and blocks until every in-flight invocation has returned.
    fn quiesce(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.unregistered = true;
        while state.active > 0 {
            state = self.idle.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }
}

/// Installs or removes a log callback. Strings are borrowed and only valid during the callback.
///
/// `set_log_sink` stops new sink clones before `quiesce`: an already-cloned sink either enters
/// `invoke` and increments `active` (so `quiesce` waits for it), or enters after `unregistered`
/// is set and skips the callback. No callback starts after this returns and all prior calls
/// have returned, so the host may unload it immediately afterwards.
pub(crate) fn set_log_callback(handle: &axiom_runtime_t, callback: axiom_log_callback_t) {
    let mut slot = handle.log_callback.lock().unwrap_or_else(|e| e.into_inner());
    match callback {
        None => {
            let old = slot.take();
            handle.runtime.set_log_sink(None);
            drop(slot);
            if let Some(old) = old {
                old.quiesce();
            }
        }
        Some(cb) => {
            let state = Arc::new(CallbackState::new(Some(cb)));
            let sink_state = state.clone();
            let sink = Arc::new(move |record: &LogRecord| sink_state.invoke(record));
            let old = slot.replace(state);
            handle.runtime.set_log_sink(Some(sink));
            drop(slot);
            if let Some(old) = old {
                old.quiesce();
            }
        }
    }
}

#[allow(dead_code)]
fn _callback_type(_: *const c_char) {}
