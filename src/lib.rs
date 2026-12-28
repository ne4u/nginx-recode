//! Response filters for Angie and nginx: zstd, brotli and images as WebP.
//!
//! Two filter modules in one library, because they belong in different places
//! of the filter chain: images are converted where nginx has its image filter,
//! and text is compressed next to gzip.

// All that refers to symbols of nginx exists only inside nginx, so the unit
// tests are built without it.
#[cfg_attr(test, allow(dead_code))]
mod accept;
#[cfg(not(test))]
mod chain;
#[cfg_attr(test, allow(dead_code))]
mod compress;
#[cfg(not(test))]
mod conf;
mod guard;
#[cfg(not(test))]
mod headers;
#[cfg(all(not(test), feature = "test-hooks"))]
mod hooks;
#[cfg(test)]
mod layout;
#[cfg_attr(test, allow(dead_code))]
mod pool;
#[cfg(not(test))]
mod variables;
#[cfg(not(test))]
mod wake;
#[cfg_attr(test, allow(dead_code))]
mod webp;

/// What `load_module` reads.
#[cfg(not(test))]
mod exports {
    use core::ffi::c_char;
    use core::ptr;

    use ngx::ffi::ngx_module_t;

    use crate::compress::ngx_http_recode_compress_filter_module;
    use crate::webp::ngx_http_recode_webp_filter_module;

    #[unsafe(no_mangle)]
    #[allow(non_upper_case_globals)]
    pub static mut ngx_modules: [*const ngx_module_t; 3] = [
        &raw const ngx_http_recode_compress_filter_module,
        &raw const ngx_http_recode_webp_filter_module,
        ptr::null(),
    ];

    #[unsafe(no_mangle)]
    #[allow(non_upper_case_globals)]
    pub static mut ngx_module_names: [*const c_char; 3] = [
        c"ngx_http_recode_compress_filter_module".as_ptr(),
        c"ngx_http_recode_webp_filter_module".as_ptr(),
        ptr::null(),
    ];

    /// A module is put before the earliest loaded one of those that follow its
    /// own name here. Responses pass the modules from the last to the first, so
    /// a filter gets what those after it in this list have made.
    ///
    /// Without an order, a module goes to the very end and would see a body
    /// before the copy filter has read it from its file.
    ///
    /// Both land on the far side of the copy filter, and of xngin, which sits
    /// right next to that one: agents see the body as the server sent it.
    #[unsafe(no_mangle)]
    #[allow(non_upper_case_globals)]
    pub static mut ngx_module_order: [*const c_char; 17] = [
        c"ngx_http_recode_compress_filter_module".as_ptr(),
        c"ngx_http_postpone_filter_module".as_ptr(),
        c"ngx_http_ssi_filter_module".as_ptr(),
        c"ngx_http_charset_filter_module".as_ptr(),
        c"ngx_http_xslt_filter_module".as_ptr(),
        c"ngx_http_image_filter_module".as_ptr(),
        c"ngx_http_recode_webp_filter_module".as_ptr(),
        c"ngx_http_sub_filter_module".as_ptr(),
        c"ngx_http_addition_filter_module".as_ptr(),
        c"ngx_http_gunzip_filter_module".as_ptr(),
        c"ngx_http_userid_filter_module".as_ptr(),
        c"ngx_http_headers_filter_module".as_ptr(),
        c"ngx_http_copy_filter_module".as_ptr(),
        c"ngx_http_range_body_filter_module".as_ptr(),
        c"ngx_http_not_modified_filter_module".as_ptr(),
        c"ngx_http_slice_filter_module".as_ptr(),
        ptr::null(),
    ];
}
