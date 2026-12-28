//! The headers of a request and its response.

use core::slice;

use ngx::ffi::{ngx_list_t, ngx_str_t, ngx_table_elt_t};

pub unsafe fn bytes<'a>(s: ngx_str_t) -> &'a [u8] {
    if s.len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(s.data, s.len) }
    }
}

/// The lines of a list of headers.
pub unsafe fn lines<'a>(list: *mut ngx_list_t) -> impl Iterator<Item = &'a mut ngx_table_elt_t> {
    let mut part = unsafe { &raw mut (*list).part };
    let mut i = 0;
    core::iter::from_fn(move || unsafe {
        while !part.is_null() && i >= (*part).nelts {
            part = (*part).next;
            i = 0;
        }
        let line = part.as_mut()?.elts.cast::<ngx_table_elt_t>().add(i);
        i += 1;
        Some(&mut *line)
    })
    // Those without a hash were removed.
    .filter(|line| line.hash != 0)
}

pub unsafe fn is(line: &ngx_table_elt_t, name: &str) -> bool {
    unsafe { bytes(line.key) }.eq_ignore_ascii_case(name.as_bytes())
}

pub fn contains(value: &[u8], word: &[u8]) -> bool {
    value
        .split(|&c| c == b',')
        .any(|v| v.trim_ascii().eq_ignore_ascii_case(word))
}
