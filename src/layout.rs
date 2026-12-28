//! Whether the generated bindings agree with the C compiler.
//!
//! Angie checks a module's version and a list of build options when it loads
//! it, but cannot see a structure that bindgen got wrong.

use core::mem::{offset_of, size_of, zeroed};

use ngx::ffi::*;

unsafe extern "C" {
    fn recode_layout(what: ngx_uint_t) -> usize;
    fn recode_request_bit(r: *mut ngx_http_request_t, what: ngx_uint_t) -> ngx_uint_t;
    fn recode_buf_bit(b: *mut ngx_buf_t, what: ngx_uint_t) -> ngx_uint_t;
    fn recode_event_bit(ev: *mut ngx_event_t, what: ngx_uint_t) -> ngx_uint_t;
    fn recode_connection_bit(c: *mut ngx_connection_t, what: ngx_uint_t) -> ngx_uint_t;
    fn recode_open_file_bit(of: *mut ngx_open_file_info_t, what: ngx_uint_t) -> ngx_uint_t;
    fn recode_value_bit(v: *mut ngx_variable_value_t, what: ngx_uint_t) -> ngx_uint_t;
}

#[test]
fn sizes_and_offsets() {
    let rust = [
        ("request", size_of::<ngx_http_request_t>()),
        ("request.connection", offset_of!(ngx_http_request_t, connection)),
        ("request.ctx", offset_of!(ngx_http_request_t, ctx)),
        ("request.loc_conf", offset_of!(ngx_http_request_t, loc_conf)),
        ("request.pool", offset_of!(ngx_http_request_t, pool)),
        ("request.headers_in", offset_of!(ngx_http_request_t, headers_in)),
        ("request.headers_out", offset_of!(ngx_http_request_t, headers_out)),
        ("request.args", offset_of!(ngx_http_request_t, args)),
        ("request.out", offset_of!(ngx_http_request_t, out)),
        ("request.main", offset_of!(ngx_http_request_t, main)),
        ("headers_out", size_of::<ngx_http_headers_out_t>()),
        ("connection", size_of::<ngx_connection_t>()),
        ("connection.log", offset_of!(ngx_connection_t, log)),
        ("buf", size_of::<ngx_buf_t>()),
        ("module", size_of::<ngx_module_t>()),
        ("http_module", size_of::<ngx_http_module_t>()),
        ("request.main_conf", offset_of!(ngx_http_request_t, main_conf)),
        ("request.upstream", offset_of!(ngx_http_request_t, upstream)),
        (
            "request.write_event_handler",
            offset_of!(ngx_http_request_t, write_event_handler),
        ),
        (
            "headers_out.content_length_n",
            offset_of!(ngx_http_headers_out_t, content_length_n),
        ),
        (
            "headers_out.content_type_len",
            offset_of!(ngx_http_headers_out_t, content_type_len),
        ),
        (
            "upstream.peer.connection",
            offset_of!(ngx_http_upstream_t, peer.connection),
        ),
        ("core.send_timeout", offset_of!(ngx_http_core_loc_conf_t, send_timeout)),
        ("event", size_of::<ngx_event_t>()),
        ("table_elt", size_of::<ngx_table_elt_t>()),
        ("shm_zone.data", offset_of!(ngx_shm_zone_t, data)),
        ("slab_pool.mutex", offset_of!(ngx_slab_pool_t, mutex)),
        ("slab_pool.pfree", offset_of!(ngx_slab_pool_t, pfree)),
        ("command", size_of::<ngx_command_t>()),
        (
            "headers_in.accept_encoding",
            offset_of!(ngx_http_headers_in_t, accept_encoding),
        ),
        (
            "headers_out.content_encoding",
            offset_of!(ngx_http_headers_out_t, content_encoding),
        ),
        ("hash", size_of::<ngx_hash_t>()),
        ("bufs", size_of::<ngx_bufs_t>()),
        ("open_file_info", size_of::<ngx_open_file_info_t>()),
        ("open_file_info.size", offset_of!(ngx_open_file_info_t, size)),
        ("file", size_of::<ngx_file_t>()),
        ("connection.write", offset_of!(ngx_connection_t, write)),
        ("pool.chain", offset_of!(ngx_pool_t, chain)),
        ("core_main.phases", offset_of!(ngx_http_core_main_conf_t, phases)),
        (
            "core.open_file_cache",
            offset_of!(ngx_http_core_loc_conf_t, open_file_cache),
        ),
        ("core.gzip_vary", offset_of!(ngx_http_core_loc_conf_t, gzip_vary)),
        ("request.header_size", offset_of!(ngx_http_request_t, header_size)),
        ("connection.sent", offset_of!(ngx_connection_t, sent)),
    ];
    for (i, (name, size)) in rust.into_iter().enumerate() {
        assert_eq!(size, unsafe { recode_layout(i as ngx_uint_t) }, "{name}");
    }
}

/// One bit field set through the bindings, and which one C then sees.
macro_rules! seen {
    ($type:ty, $read:ident, $count:expr, $( $set:ident ),+) => {{
        let mut wrong = Vec::new();
        for (i, (name, set)) in [
            $( (stringify!($set), (|s: &mut $type| s.$set(1)) as fn(&mut $type)) ),+
        ].into_iter().enumerate() {
            let mut s: $type = unsafe { zeroed() };
            set(&mut s);
            let bits: Vec<_> = (0..$count).filter(|&n| unsafe { $read(&mut s, n) } != 0).collect();
            if bits != [i as ngx_uint_t] {
                wrong.push(format!("{name}: C sees {bits:?}, not [{i}]"));
            }
        }
        wrong
    }};
}

#[test]
fn bit_fields_of_a_request() {
    let wrong = seen!(
        ngx_http_request_t,
        recode_request_bit,
        12,
        set_header_only,
        set_filter_need_in_memory,
        set_main_filter_need_in_memory,
        set_allow_ranges,
        set_gzip_vary,
        set_gzip_ok,
        set_done,
        set_buffered,
        set_root_tested,
        set_error_page,
        set_subrequest_ranges,
        set_subrequest_in_memory
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bit_fields_of_a_buffer() {
    let wrong = seen!(
        ngx_buf_t,
        recode_buf_bit,
        8,
        set_temporary,
        set_memory,
        set_in_file,
        set_flush,
        set_last_buf,
        set_last_in_chain,
        set_mmap,
        set_recycled
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bit_fields_of_an_event() {
    let wrong = seen!(
        ngx_event_t,
        recode_event_bit,
        3,
        set_timer_set,
        set_timedout,
        set_posted
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bit_fields_of_a_connection() {
    let wrong = seen!(ngx_connection_t, recode_connection_bit, 2, set_buffered, set_error);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bit_fields_of_an_open_file() {
    let wrong = seen!(
        ngx_open_file_info_t,
        recode_open_file_bit,
        4,
        set_errors,
        set_events,
        set_is_file,
        set_is_directio
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn bit_fields_of_a_variable() {
    let wrong = seen!(
        ngx_variable_value_t,
        recode_value_bit,
        4,
        set_valid,
        set_no_cacheable,
        set_not_found,
        set_len
    );
    assert!(wrong.is_empty(), "{wrong:#?}");
}
