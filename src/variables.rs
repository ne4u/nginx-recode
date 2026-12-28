//! Variables for logs and counters.

use core::ptr;

use ngx::ffi::*;

pub type Getter = unsafe extern "C" fn(*mut ngx_http_request_t, *mut ngx_variable_value_t, usize) -> ngx_int_t;

const OK: ngx_int_t = NGX_OK as ngx_int_t;
const ERROR: ngx_int_t = NGX_ERROR as ngx_int_t;

fn string(s: &'static str) -> ngx_str_t {
    ngx_str_t {
        len: s.len(),
        data: s.as_ptr().cast_mut(),
    }
}

/// `get` is called with the place of the variable in `names`.
///
/// # Safety
///
/// Only while nginx reads its configuration, before the first directive.
pub unsafe fn add(cf: *mut ngx_conf_t, names: &[&'static str], get: Getter) -> ngx_int_t {
    for (i, name) in names.iter().enumerate() {
        let mut name = string(name);
        let var = unsafe { ngx_http_add_variable(cf, &mut name, NGX_HTTP_VAR_NOCACHEABLE as ngx_uint_t).as_mut() };
        let Some(var) = var else {
            return ERROR;
        };
        var.get_handler = Some(get);
        var.data = i;
    }
    OK
}

/// What a [`Getter`] returns. Without a value, a log shows `-`.
///
/// # Safety
///
/// As called by nginx.
pub unsafe fn answer(r: *mut ngx_http_request_t, v: *mut ngx_variable_value_t, text: Option<&str>) -> ngx_int_t {
    unsafe {
        let v = &mut *v;
        v.set_no_cacheable(0);
        let Some(text) = text else {
            v.set_not_found(1);
            return OK;
        };
        let data = ngx_pnalloc((*r).pool, text.len()).cast::<u8>();
        if data.is_null() {
            return ERROR;
        }
        ptr::copy_nonoverlapping(text.as_ptr(), data, text.len());
        v.set_valid(1);
        v.set_not_found(0);
        v.set_len(text.len() as _);
        v.data = data;
    }
    OK
}
