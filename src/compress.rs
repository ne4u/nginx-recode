//! zstd and brotli, right before gzip gets the response. Passes everything through so far.

use core::ptr;

use ngx::ffi::{
    NGX_HTTP_MODULE, NGX_OK, ngx_chain_t, ngx_conf_t, ngx_http_module_t, ngx_http_request_t, ngx_int_t, ngx_module_t,
};
use ngx::ngx_log_debug_mask;

use crate::chain::{Next, guarded};
use crate::guard;

static NEXT: Next = Next::new();

static MODULE_CTX: ngx_http_module_t = ngx_http_module_t {
    preconfiguration: None,
    postconfiguration: Some(init),
    create_main_conf: None,
    init_main_conf: None,
    create_srv_conf: None,
    merge_srv_conf: None,
    create_loc_conf: None,
    merge_loc_conf: None,
};

#[allow(non_upper_case_globals)]
pub static mut ngx_http_recode_compress_filter_module: ngx_module_t = ngx_module_t {
    ctx: &raw const MODULE_CTX as _,
    commands: ptr::null_mut(),
    type_: NGX_HTTP_MODULE as _,
    ..ngx_module_t::default()
};

unsafe extern "C" fn init(_cf: *mut ngx_conf_t) -> ngx_int_t {
    guard::install();
    unsafe { NEXT.install(Some(header_filter), Some(body_filter)) };
    NGX_OK as ngx_int_t
}

unsafe extern "C" fn header_filter(r: *mut ngx_http_request_t) -> ngx_int_t {
    unsafe {
        guarded(r, "compress header", || {
            ngx_log_debug_mask!(DebugMask::Http, (*(*r).connection).log, "recode compress header");
            #[cfg(feature = "test-hooks")]
            crate::hooks::panic_if_asked(r, "compress-header");
        });
        NEXT.header(r)
    }
}

unsafe extern "C" fn body_filter(r: *mut ngx_http_request_t, input: *mut ngx_chain_t) -> ngx_int_t {
    unsafe {
        guarded(r, "compress body", || {
            ngx_log_debug_mask!(DebugMask::Http, (*(*r).connection).log, "recode compress body");
            #[cfg(feature = "test-hooks")]
            crate::hooks::panic_if_asked(r, "compress-body");
        });
        NEXT.body(r, input)
    }
}
