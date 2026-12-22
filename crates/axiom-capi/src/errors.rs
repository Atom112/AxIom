//! Thread-local last-error storage and panic boundary helpers.

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::os::raw::c_char;
use std::panic::{AssertUnwindSafe, catch_unwind};

use axiom_core::{AxiomError, ErrorCode, Result};

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::new("{}").expect("static"));
}

/// Stores the thread-local error JSON. Never leaks secrets; uses the stable wire format.
pub(crate) fn set_last_error(error: &AxiomError) {
    let json = serde_json::json!({
        "code": error.code.as_str(),
        "message": error.message,
    });
    let text = json.to_string().replace('\0', " ");
    if let Ok(cstr) = CString::new(text) {
        LAST_ERROR.with(|cell| {
            *cell.borrow_mut() = cstr;
        });
    }
}

/// Borrowed pointer valid until the next non-query call on this thread.
pub(crate) fn last_error_ptr() -> *const c_char {
    LAST_ERROR.with(|cell| cell.borrow().as_ptr())
}

/// Runs an FFI closure with panic isolation, mapping panics to `internal`.
pub(crate) fn catch_result<T>(
    f: impl FnOnce() -> Result<T>,
) -> std::result::Result<T, i32> {
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => {
            set_last_error(&error);
            Err(error.code.to_i32())
        }
        Err(_) => {
            let error = AxiomError::new(ErrorCode::Internal, "panic in FFI boundary");
            set_last_error(&error);
            Err(error.code.to_i32())
        }
    }
}

/// Runs an FFI closure returning an i32 status code.
pub(crate) fn catch_code(f: impl FnOnce() -> Result<()>) -> i32 {
    match catch_result(f) {
        Ok(()) => 0,
        Err(code) => code,
    }
}

pub(crate) fn cstr<'a>(ptr: *const c_char, what: &str) -> Result<&'a str> {
    if ptr.is_null() {
        return Err(AxiomError::invalid_argument(format!("{what} is null")));
    }
    // SAFETY: caller guarantees a valid NUL-terminated string for the duration of the call.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str()
        .map_err(|_| AxiomError::invalid_argument(format!("{what} is not valid UTF-8")))
}

pub(crate) fn to_c_string(text: String) -> Result<*mut c_char> {
    let sanitized = text.replace('\0', " ");
    CString::new(sanitized)
        .map(|c| c.into_raw())
        .map_err(|_| AxiomError::internal("failed to allocate C string"))
}

pub(crate) fn free_c_string(ptr: *mut c_char) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: pointers returned by this library are allocated with `CString::into_raw` and
    // freed exactly once by their paired free function; NULL is a no-op.
    unsafe {
        drop(CString::from_raw(ptr));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catch_result_maps_panics_to_internal() {
        let code = catch_result::<()>(|| panic!("injected panic")).unwrap_err();
        assert_eq!(code, ErrorCode::Internal.to_i32());
        let ptr = last_error_ptr();
        let text = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap();
        assert!(text.contains("\"code\":\"internal\""));
    }

    #[test]
    fn free_null_is_safe() {
        free_c_string(std::ptr::null_mut());
    }
}
