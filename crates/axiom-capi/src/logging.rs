//! Adapter from the runtime log sink to the single permitted host callback.

use std::ffi::CString;
use std::os::raw::c_char;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use axiom_core::event::DiagnosticLevel;
use axiom_runtime::{LogRecord, Runtime};

use crate::handles::axiom_log_callback_t;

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

/// Installs or removes a log callback. Strings are borrowed and only valid during the callback.
pub(crate) fn set_log_callback(runtime: &Runtime, callback: axiom_log_callback_t) {
    match callback {
        None => runtime.set_log_sink(None),
        Some(cb) => {
            let sink = Arc::new(move |record: &LogRecord| {
                let level = level_to_i32(record.level);
                let target = safe_cstring(record.target.clone());
                let message = safe_cstring(record.message.clone());
                let fields = serde_json::to_string(&record.fields).unwrap_or_else(|_| "{}".into());
                let fields = safe_cstring(fields);
                let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
                    cb(
                        level,
                        target.as_ptr(),
                        message.as_ptr(),
                        fields.as_ptr(),
                    );
                }));
            });
            runtime.set_log_sink(Some(sink));
        }
    }
}

#[allow(dead_code)]
fn _callback_type(_: *const c_char) {}
