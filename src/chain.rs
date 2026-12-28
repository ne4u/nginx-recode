//! Our place in nginx's chain of output filters.

use core::cell::UnsafeCell;

use ngx::ffi::{
    NGX_LOG_ALERT, ngx_chain_t, ngx_http_output_body_filter_pt, ngx_http_output_header_filter_pt, ngx_http_request_t,
    ngx_http_top_body_filter, ngx_http_top_header_filter, ngx_int_t,
};
use ngx::ngx_log_error;

use crate::guard;

/// The filters that come after one of ours.
pub struct Next {
    header: UnsafeCell<ngx_http_output_header_filter_pt>,
    body: UnsafeCell<ngx_http_output_body_filter_pt>,
}

// Written while nginx reads its configuration, on its only thread, and then
// only read.
unsafe impl Sync for Next {}

impl Next {
    pub const fn new() -> Self {
        Self {
            header: UnsafeCell::new(None),
            body: UnsafeCell::new(None),
        }
    }

    /// Puts the two filters at the head of the chain.
    ///
    /// # Safety
    ///
    /// Only while nginx reads its configuration.
    pub unsafe fn install(&self, header: ngx_http_output_header_filter_pt, body: ngx_http_output_body_filter_pt) {
        unsafe {
            *self.header.get() = ngx_http_top_header_filter;
            ngx_http_top_header_filter = header;
            *self.body.get() = ngx_http_top_body_filter;
            ngx_http_top_body_filter = body;
        }
    }

    /// # Safety
    ///
    /// `r` must be a live request.
    pub unsafe fn header(&self, r: *mut ngx_http_request_t) -> ngx_int_t {
        unsafe { (*self.header.get()).expect("installed")(r) }
    }

    /// # Safety
    ///
    /// `r` must be a live request and `input` a chain of its, or null.
    pub unsafe fn body(&self, r: *mut ngx_http_request_t, input: *mut ngx_chain_t) -> ngx_int_t {
        unsafe { (*self.body.get()).expect("installed")(r, input) }
    }
}

/// Runs `f`, or logs why it panicked and returns `None`.
///
/// # Safety
///
/// `r` must be a live request.
pub unsafe fn guarded<T>(r: *mut ngx_http_request_t, what: &str, f: impl FnOnce() -> T) -> Option<T> {
    match guard::guard(f) {
        Ok(v) => Some(v),
        Err(said) => {
            let log = unsafe { (*(*r).connection).log };
            ngx_log_error!(NGX_LOG_ALERT, log, "recode: {what}: {said}");
            None
        }
    }
}
