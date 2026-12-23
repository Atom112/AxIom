//! Opaque C handles. Owners are boxed on the C side and never expose Rust layouts.

use std::os::raw::c_char;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

use axiom_runtime::{EventStream, Runtime};

/// Opaque runtime handle.
// `axiom_runtime_t` is the frozen C ABI type name from include/axiom/axiom.h.
#[allow(non_camel_case_types)]
pub struct axiom_runtime_t {
    pub(crate) runtime: Runtime,
    pub(crate) log_callback: Mutex<Option<Arc<crate::logging::CallbackState>>>,
}

impl axiom_runtime_t {
    pub(crate) fn new(runtime: Runtime) -> Self {
        Self {
            runtime,
            log_callback: Mutex::new(None),
        }
    }
}

/// Opaque event stream handle.
// `axiom_stream_t` is the frozen C ABI type name from include/axiom/axiom.h.
#[allow(non_camel_case_types)]
pub struct axiom_stream_t {
    pub(crate) stream: Mutex<Option<EventStream>>,
    pub(crate) polling: AtomicBool,
}

impl axiom_stream_t {
    pub(crate) fn new(stream: EventStream) -> Self {
        Self {
            stream: Mutex::new(Some(stream)),
            polling: AtomicBool::new(false),
        }
    }
}

/// Optional C log callback. `NULL` unregisters the callback.
// `axiom_log_callback_t` is the frozen C ABI type name from include/axiom/axiom.h.
#[allow(non_camel_case_types)]
pub type axiom_log_callback_t = Option<
    extern "C" fn(
        level: i32,
        target: *const c_char,
        message: *const c_char,
        fields_json: *const c_char,
    ),
>;
