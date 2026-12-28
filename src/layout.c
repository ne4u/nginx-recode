/*
 * How the C compiler lays out the structures of nginx that the Rust side uses.
 * src/layout.rs compares it with the generated bindings.
 */
#include <ngx_config.h>
#include <ngx_core.h>
#include <ngx_http.h>


size_t
recode_layout(ngx_uint_t what)
{
    switch (what) {
    case 0: return sizeof(ngx_http_request_t);
    case 1: return offsetof(ngx_http_request_t, connection);
    case 2: return offsetof(ngx_http_request_t, ctx);
    case 3: return offsetof(ngx_http_request_t, loc_conf);
    case 4: return offsetof(ngx_http_request_t, pool);
    case 5: return offsetof(ngx_http_request_t, headers_in);
    case 6: return offsetof(ngx_http_request_t, headers_out);
    case 7: return offsetof(ngx_http_request_t, args);
    case 8: return offsetof(ngx_http_request_t, out);
    case 9: return offsetof(ngx_http_request_t, main);
    case 10: return sizeof(ngx_http_headers_out_t);
    case 11: return sizeof(ngx_connection_t);
    case 12: return offsetof(ngx_connection_t, log);
    case 13: return sizeof(ngx_buf_t);
    case 14: return sizeof(ngx_module_t);
    case 15: return sizeof(ngx_http_module_t);
    case 16: return offsetof(ngx_http_request_t, main_conf);
    case 17: return offsetof(ngx_http_request_t, upstream);
    case 18: return offsetof(ngx_http_request_t, write_event_handler);
    case 19: return offsetof(ngx_http_headers_out_t, content_length_n);
    case 20: return offsetof(ngx_http_headers_out_t, content_type_len);
    case 21: return offsetof(ngx_http_upstream_t, peer.connection);
    case 22: return offsetof(ngx_http_core_loc_conf_t, send_timeout);
    case 23: return sizeof(ngx_event_t);
    case 24: return sizeof(ngx_table_elt_t);
    case 25: return offsetof(ngx_shm_zone_t, data);
    case 26: return offsetof(ngx_slab_pool_t, mutex);
    case 27: return offsetof(ngx_slab_pool_t, pfree);
    case 28: return sizeof(ngx_command_t);
    }

    return 0;
}


/* Bit fields, each written by Rust and read here. */

ngx_uint_t
recode_request_bit(ngx_http_request_t *r, ngx_uint_t what)
{
    switch (what) {
    case 0: return r->header_only;
    case 1: return r->filter_need_in_memory;
    case 2: return r->main_filter_need_in_memory;
    case 3: return r->allow_ranges;
    case 4: return r->gzip_vary;
    case 5: return r->gzip_ok;
    case 6: return r->done;
    case 7: return r->buffered == 1;
    }

    return 0;
}


ngx_uint_t
recode_event_bit(ngx_event_t *ev, ngx_uint_t what)
{
    switch (what) {
    case 0: return ev->timer_set;
    case 1: return ev->timedout;
    case 2: return ev->posted;
    }

    return 0;
}


ngx_uint_t
recode_value_bit(ngx_variable_value_t *v, ngx_uint_t what)
{
    switch (what) {
    case 0: return v->valid;
    case 1: return v->no_cacheable;
    case 2: return v->not_found;
    case 3: return v->len == 1;
    }

    return 0;
}


ngx_uint_t
recode_buf_bit(ngx_buf_t *b, ngx_uint_t what)
{
    switch (what) {
    case 0: return b->temporary;
    case 1: return b->memory;
    case 2: return b->in_file;
    case 3: return b->flush;
    case 4: return b->last_buf;
    case 5: return b->last_in_chain;
    case 6: return b->mmap;
    }

    return 0;
}
