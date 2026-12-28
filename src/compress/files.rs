//! Files that were compressed before: `page.html.zst` or `page.html.br` instead
//! of `page.html`. What nginx's gzip_static does, for the two others.

use core::mem::zeroed;
use core::ptr;

use ngx::ffi::*;
use ngx::ngx_log_error;

use super::encoder::Algorithm;
use super::{FILES_ALWAYS, FILES_OFF, accepted, add_encoding, loc_conf};
use crate::chain::guarded;

const DECLINED: ngx_int_t = NGX_DECLINED as ngx_int_t;
const FAILED: ngx_int_t = NGX_HTTP_INTERNAL_SERVER_ERROR as ngx_int_t;

/// For the phase that makes the content, before nginx looks for the file
/// itself.
pub unsafe extern "C" fn handler(r: *mut ngx_http_request_t) -> ngx_int_t {
    unsafe {
        let conf = loc_conf(r);
        if conf.zstd.files == FILES_OFF && conf.brotli.files == FILES_OFF {
            return DECLINED;
        }
        if (*r).method & (NGX_HTTP_GET | NGX_HTTP_HEAD) as ngx_uint_t == 0
            || (*r).uri.as_bytes().last().is_none_or(|&c| c == b'/')
            || !ptr::eq(r, (*r).main)
        {
            return DECLINED;
        }
        let client = guarded(r, "compress files", || accepted(r)).unwrap_or_default();
        let core = &*(*(*r).loc_conf.add(ngx_http_core_module.ctx_index)).cast::<ngx_http_core_loc_conf_t>();

        // Those that the client wants more come first.
        let mut kinds = [
            (Algorithm::Zstd, conf.zstd.files, client.zstd, ".zst\0"),
            (Algorithm::Brotli, conf.brotli.files, client.brotli, ".br\0"),
        ];
        if client.brotli > client.zstd {
            kinds.swap(0, 1);
        }
        let mut path: ngx_str_t = zeroed();
        let mut end = ptr::null_mut::<u8>();
        for (algorithm, files, weight, extension) in kinds {
            let takes = weight != 0 || files == FILES_ALWAYS;
            // Whether there is one matters to `Vary`, too.
            if files == FILES_OFF || !takes && core.gzip_vary == 0 {
                continue;
            }
            if end.is_null() {
                let mut root = 0;
                end = ngx_http_map_uri_to_path(r, &mut path, &mut root, ".zst".len());
                if end.is_null() {
                    return FAILED;
                }
            }
            ptr::copy_nonoverlapping(extension.as_ptr(), end, extension.len());
            path.len = end.offset_from(path.data) as usize + extension.len() - 1;

            let mut file = match open(r, core, &mut path) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(status) => return status,
            };
            if files != FILES_ALWAYS {
                (*r).set_gzip_vary(1);
            }
            if takes {
                return send(r, algorithm, &mut file, path);
            }
        }
        DECLINED
    }
}

/// None: there is no such file.
unsafe fn open(
    r: *mut ngx_http_request_t,
    core: &ngx_http_core_loc_conf_t,
    path: &mut ngx_str_t,
) -> Result<Option<ngx_open_file_info_t>, ngx_int_t> {
    unsafe {
        let core = ptr::from_ref(core).cast_mut();
        let log = (*(*r).connection).log;
        let mut file: ngx_open_file_info_t = zeroed();
        file.read_ahead = (*core).read_ahead;
        file.directio = (*core).directio;
        file.valid = (*core).open_file_cache_valid;
        file.min_uses = (*core).open_file_cache_min_uses;
        file.set_errors((*core).open_file_cache_errors as _);
        file.set_events((*core).open_file_cache_events as _);
        if ngx_http_set_disable_symlinks(r, core, path, &mut file) != NGX_OK as ngx_int_t {
            return Err(FAILED);
        }
        if ngx_open_cached_file((*core).open_file_cache, path, &mut file, (*r).pool) != NGX_OK as ngx_int_t {
            return match file.err {
                0 => Err(FAILED),
                NGX_ENOENT | NGX_ENOTDIR | NGX_ENAMETOOLONG => Ok(None),
                err => {
                    // Not one of ours, or behind a link that is not allowed.
                    let level = match err {
                        NGX_EACCES | NGX_EMLINK | NGX_ELOOP => NGX_LOG_ERR,
                        _ => NGX_LOG_CRIT,
                    };
                    let what = core::ffi::CStr::from_ptr(file.failed.cast()).to_string_lossy();
                    let why = std::io::Error::from_raw_os_error(err);
                    ngx_log_error!(level, log, "recode: {what} \"{path}\" failed: {why}");
                    Ok(None)
                }
            };
        }
        if file.is_file() == 0 {
            return Ok(None);
        }
        Ok(Some(file))
    }
}

unsafe fn send(
    r: *mut ngx_http_request_t,
    algorithm: Algorithm,
    file: &mut ngx_open_file_info_t,
    path: ngx_str_t,
) -> ngx_int_t {
    const OK: ngx_int_t = NGX_OK as ngx_int_t;
    unsafe {
        (*r).set_root_tested(((*r).error_page() == 0).into());
        let rc = ngx_http_discard_request_body(r);
        if rc != OK {
            return rc;
        }
        let log = (*(*r).connection).log;
        (*log).action = c"sending response to client".as_ptr().cast_mut().cast();

        (*r).headers_out.status = NGX_HTTP_OK as ngx_uint_t;
        (*r).headers_out.content_length_n = file.size;
        (*r).headers_out.last_modified_time = file.mtime;
        // The type is that of the file without the extension.
        if ngx_http_set_etag(r) != OK || ngx_http_set_content_type(r) != OK || !add_encoding(r, algorithm) {
            return FAILED;
        }
        (*r).set_allow_ranges(1);

        // All of it before the header goes out.
        let b = ngx_pcalloc((*r).pool, size_of::<ngx_buf_t>()).cast::<ngx_buf_t>();
        let of = ngx_pcalloc((*r).pool, size_of::<ngx_file_t>()).cast::<ngx_file_t>();
        if b.is_null() || of.is_null() {
            return FAILED;
        }
        let rc = ngx_http_send_header(r);
        if rc == NGX_ERROR as ngx_int_t || rc > OK || (*r).header_only() != 0 {
            return rc;
        }
        (*b).file = of;
        (*b).file_pos = 0;
        (*b).file_last = file.size;
        (*b).set_in_file((file.size != 0).into());
        (*b).set_last_buf(1);
        (*b).set_last_in_chain(1);
        (*of).fd = file.fd;
        (*of).name = path;
        (*of).log = log;
        (*of).set_directio(file.is_directio());
        let mut out = ngx_chain_t {
            buf: b,
            next: ptr::null_mut(),
        };
        ngx_http_output_filter(r, &mut out)
    }
}
