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
    case 29: return offsetof(ngx_http_headers_in_t, accept_encoding);
    case 30: return offsetof(ngx_http_headers_out_t, content_encoding);
    case 31: return sizeof(ngx_hash_t);
    case 32: return sizeof(ngx_bufs_t);
    case 33: return sizeof(ngx_open_file_info_t);
    case 34: return offsetof(ngx_open_file_info_t, size);
    case 35: return sizeof(ngx_file_t);
    case 36: return offsetof(ngx_connection_t, write);
    case 37: return offsetof(ngx_pool_t, chain);
    case 38: return offsetof(ngx_http_core_main_conf_t, phases);
    case 39: return offsetof(ngx_http_core_loc_conf_t, open_file_cache);
    case 40: return offsetof(ngx_http_core_loc_conf_t, gzip_vary);
    case 41: return offsetof(ngx_http_request_t, header_size);
    case 42: return offsetof(ngx_connection_t, sent);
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
    case 8: return r->root_tested;
    case 9: return r->error_page;
    case 10: return r->subrequest_ranges;
    case 11: return r->subrequest_in_memory;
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
recode_connection_bit(ngx_connection_t *c, ngx_uint_t what)
{
    switch (what) {
    case 0: return c->buffered == 1;
    case 1: return c->error;
    }

    return 0;
}


ngx_uint_t
recode_open_file_bit(ngx_open_file_info_t *of, ngx_uint_t what)
{
    switch (what) {
    case 0: return of->errors;
    case 1: return of->events;
    case 2: return of->is_file;
    case 3: return of->is_directio;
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
    case 7: return b->recycled;
    }

    return 0;
}
