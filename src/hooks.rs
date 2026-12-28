//! What only the tests need. See the feature "test-hooks".

use core::ffi::CStr;

use ngx::ffi::{NGX_LOG_NOTICE, NGX_OK, ngx_cycle_t, ngx_http_request_t, ngx_int_t};
use ngx::ngx_log_error;

/// Panics for a request with `?recode-panic=<place>`.
///
/// # Safety
///
/// `r` must be a live request.
pub unsafe fn panic_if_asked(r: *mut ngx_http_request_t, place: &str) {
    if unsafe { asked(r, place) } {
        panic!("asked to, in {place}");
    }
}

/// # Safety
///
/// `r` must be a live request.
pub unsafe fn asked(r: *mut ngx_http_request_t, place: &str) -> bool {
    let args = unsafe { (*r).args };
    args.len != 0 && args.as_bytes() == format!("recode-panic={place}").as_bytes()
}

/// Logs the modules in the order that nginx has them.
pub unsafe extern "C" fn log_modules(cycle: *mut ngx_cycle_t) -> ngx_int_t {
    let mut at = unsafe { (*cycle).modules };
    let mut names = Vec::new();
    while let Some(module) = unsafe { (*at).as_ref() } {
        names.push(unsafe { CStr::from_ptr(module.name) }.to_string_lossy());
        at = unsafe { at.add(1) };
    }
    for name in names {
        ngx_log_error!(NGX_LOG_NOTICE, unsafe { (*cycle).log }, "recode module: {name}");
    }
    NGX_OK as ngx_int_t
}
