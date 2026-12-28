//! What both filters need for their directives.

use core::ffi::{CStr, c_char, c_void};
use core::mem::offset_of;
use core::ptr;

use ngx::ffi::*;
use ngx::ngx_conf_log_error;

/// Of a number or a flag that nobody has set.
pub const UNSET: ngx_int_t = -1;

pub const fn command(name: &'static CStr, kind: usize, slot: Slot, conf: usize, offset: usize) -> ngx_command_t {
    ngx_command_t {
        name: ngx_str_t {
            len: name.count_bytes(),
            // nginx also wants the zero at its end.
            data: name.as_ptr().cast_mut().cast(),
        },
        type_: kind,
        set: Some(slot),
        conf,
        offset,
        post: ptr::null_mut(),
    }
}

pub type Slot = unsafe extern "C" fn(*mut ngx_conf_t, *mut ngx_command_t, *mut c_void) -> *mut c_char;

pub const ANYWHERE: usize = NGX_HTTP_MAIN_CONF | NGX_HTTP_SRV_CONF | NGX_HTTP_LOC_CONF | NGX_HTTP_LIF_CONF;
pub const FLAG: usize = ANYWHERE | NGX_CONF_FLAG;
pub const VALUE: usize = ANYWHERE | NGX_CONF_TAKE1;
pub const GLOBAL: usize = NGX_HTTP_MAIN_CONF | NGX_CONF_TAKE1;
pub const MAIN: usize = offset_of!(ngx_http_conf_ctx_t, main_conf);
pub const LOC: usize = offset_of!(ngx_http_conf_ctx_t, loc_conf);

pub fn set_default<T: PartialEq>(value: &mut T, unset: T, default: T) {
    if *value == unset {
        *value = default;
    }
}

pub fn merge<T: PartialEq + Copy>(value: &mut T, parent: T, unset: T, default: T) {
    set_default(value, unset, parent);
    set_default(value, unset, default);
}

/// What nginx's NGX_CONF_ERROR is.
pub fn conf_error() -> *mut c_char {
    ptr::without_provenance_mut(usize::MAX)
}

pub fn in_range(cf: *mut ngx_conf_t, name: &str, value: ngx_int_t, least: ngx_int_t, most: ngx_int_t) -> bool {
    let ok = (least..=most).contains(&value);
    if !ok {
        ngx_conf_log_error!(NGX_LOG_EMERG, cf, "\"{name}\" must be between {least} and {most}");
    }
    ok
}
