//! Images as WebP, where nginx has its image filter.
//!
//! The header of an image is held back, and its body collected. Then a thread
//! converts it while the request waits, as one whose client is slow: with a bit
//! in `r->buffered`. The answer, WebP or the original, goes out when nginx asks
//! for more output, which [`wake`] makes it do.

mod accept;
mod cache;
mod memory;
mod pool;
#[cfg(not(test))]
mod worker;
#[cfg(not(test))]
mod zone;

#[cfg(not(test))]
pub use filter::*;

#[cfg(not(test))]
mod filter {
    use core::ffi::{CStr, c_char, c_void};
    use core::mem::{offset_of, zeroed};
    use core::{ptr, slice};
    use std::sync::Arc;
    use std::time::Duration;

    use ngx::ffi::*;
    use ngx::{ngx_conf_log_error, ngx_log_debug_mask, ngx_log_error};
    use recode_image::{Format, Options};

    use super::cache::Key;
    use super::memory::Buffer;
    use super::worker::{self, Start};
    use super::{accept, zone};
    use crate::chain::{Next, guarded};
    use crate::guard;

    static NEXT: Next = Next::new();

    const OK: ngx_int_t = NGX_OK as ngx_int_t;
    const ERROR: ngx_int_t = NGX_ERROR as ngx_int_t;
    const AGAIN: ngx_int_t = NGX_AGAIN as ngx_int_t;

    /// In `r->buffered`. The image filter has the same one, but uses it in
    /// `r->connection->buffered` only.
    const HELD: u32 = 0x08;

    // ---------------------------------------------------- configuration

    #[repr(C)]
    struct MainConf {
        threads: ngx_int_t,
        queue: ngx_int_t,
        memory: usize,
        cache: usize,
        zone: *mut ngx_shm_zone_t,
        /// Whether any location converts images.
        used: bool,
    }

    #[repr(C)]
    struct LocConf {
        on: ngx_flag_t,
        quality: ngx_int_t,
        method: ngx_int_t,
        png_lossless: ngx_flag_t,
        min_length: usize,
        max_length: usize,
        max_pixels: ngx_int_t,
        max_animation_pixels: ngx_int_t,
        timeout: ngx_msec_t,
    }

    const UNSET: ngx_int_t = -1;

    const fn command(name: &'static CStr, kind: usize, slot: Slot, conf: usize, offset: usize) -> ngx_command_t {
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

    type Slot = unsafe extern "C" fn(*mut ngx_conf_t, *mut ngx_command_t, *mut c_void) -> *mut c_char;

    const ANYWHERE: usize = NGX_HTTP_MAIN_CONF | NGX_HTTP_SRV_CONF | NGX_HTTP_LOC_CONF | NGX_HTTP_LIF_CONF;
    const FLAG: usize = ANYWHERE | NGX_CONF_FLAG;
    const VALUE: usize = ANYWHERE | NGX_CONF_TAKE1;
    const GLOBAL: usize = NGX_HTTP_MAIN_CONF | NGX_CONF_TAKE1;
    const MAIN: usize = offset_of!(ngx_http_conf_ctx_t, main_conf);
    const LOC: usize = offset_of!(ngx_http_conf_ctx_t, loc_conf);

    static mut COMMANDS: [ngx_command_t; 14] = [
        command(c"webp", FLAG, ngx_conf_set_flag_slot, LOC, offset_of!(LocConf, on)),
        command(
            c"webp_quality",
            VALUE,
            ngx_conf_set_num_slot,
            LOC,
            offset_of!(LocConf, quality),
        ),
        command(
            c"webp_method",
            VALUE,
            ngx_conf_set_num_slot,
            LOC,
            offset_of!(LocConf, method),
        ),
        command(
            c"webp_png_lossless",
            FLAG,
            ngx_conf_set_flag_slot,
            LOC,
            offset_of!(LocConf, png_lossless),
        ),
        command(
            c"webp_min_length",
            VALUE,
            ngx_conf_set_size_slot,
            LOC,
            offset_of!(LocConf, min_length),
        ),
        command(
            c"webp_max_length",
            VALUE,
            ngx_conf_set_size_slot,
            LOC,
            offset_of!(LocConf, max_length),
        ),
        command(
            c"webp_max_pixels",
            VALUE,
            ngx_conf_set_num_slot,
            LOC,
            offset_of!(LocConf, max_pixels),
        ),
        command(
            c"webp_animation_max_pixels",
            VALUE,
            ngx_conf_set_num_slot,
            LOC,
            offset_of!(LocConf, max_animation_pixels),
        ),
        command(
            c"webp_timeout",
            VALUE,
            ngx_conf_set_msec_slot,
            LOC,
            offset_of!(LocConf, timeout),
        ),
        command(
            c"webp_threads",
            GLOBAL,
            ngx_conf_set_num_slot,
            MAIN,
            offset_of!(MainConf, threads),
        ),
        command(
            c"webp_queue",
            GLOBAL,
            ngx_conf_set_num_slot,
            MAIN,
            offset_of!(MainConf, queue),
        ),
        command(
            c"webp_memory",
            GLOBAL,
            ngx_conf_set_size_slot,
            MAIN,
            offset_of!(MainConf, memory),
        ),
        command(
            c"webp_cache",
            GLOBAL,
            ngx_conf_set_size_slot,
            MAIN,
            offset_of!(MainConf, cache),
        ),
        ngx_command_t::empty(),
    ];

    static MODULE_CTX: ngx_http_module_t = ngx_http_module_t {
        preconfiguration: Some(add_variable),
        postconfiguration: Some(init),
        create_main_conf: Some(create_main),
        init_main_conf: Some(init_main),
        create_srv_conf: None,
        merge_srv_conf: None,
        create_loc_conf: Some(create_loc),
        merge_loc_conf: Some(merge_loc),
    };

    #[allow(non_upper_case_globals)]
    pub static mut ngx_http_recode_webp_filter_module: ngx_module_t = ngx_module_t {
        ctx: &raw const MODULE_CTX as _,
        commands: &raw mut COMMANDS as _,
        type_: NGX_HTTP_MODULE as _,
        #[cfg(feature = "test-hooks")]
        init_module: Some(crate::hooks::log_modules),
        init_process: Some(init_process),
        exit_process: Some(exit_process),
        ..ngx_module_t::default()
    };

    fn ctx_index() -> usize {
        // SAFETY: nginx sets it before it calls anything of ours.
        unsafe { ngx_http_recode_webp_filter_module.ctx_index }
    }

    unsafe extern "C" fn create_main(cf: *mut ngx_conf_t) -> *mut c_void {
        unsafe {
            let conf = ngx_pcalloc((*cf).pool, size_of::<MainConf>()).cast::<MainConf>();
            if let Some(conf) = conf.as_mut() {
                conf.threads = UNSET;
                conf.queue = UNSET;
                conf.memory = usize::MAX;
                conf.cache = usize::MAX;
            }
            conf.cast()
        }
    }

    unsafe extern "C" fn init_main(cf: *mut ngx_conf_t, conf: *mut c_void) -> *mut c_char {
        let conf = unsafe { &mut *conf.cast::<MainConf>() };
        set_default(&mut conf.threads, UNSET, 2);
        set_default(&mut conf.queue, UNSET, 64);
        set_default(&mut conf.memory, usize::MAX, 128 << 20);
        set_default(&mut conf.cache, usize::MAX, 32 << 20);
        if !in_range(cf, "webp_threads", conf.threads, 1, 64)
            || !in_range(cf, "webp_queue", conf.queue, 0, 100_000)
            || (conf.cache != 0 && !in_range(cf, "webp_cache", conf.cache as ngx_int_t, 1 << 20, 1 << 40))
        {
            return conf_error();
        }
        ptr::null_mut()
    }

    unsafe extern "C" fn create_loc(cf: *mut ngx_conf_t) -> *mut c_void {
        unsafe {
            let conf = ngx_pcalloc((*cf).pool, size_of::<LocConf>()).cast::<LocConf>();
            if !conf.is_null() {
                conf.write(LocConf {
                    on: UNSET,
                    quality: UNSET,
                    method: UNSET,
                    png_lossless: UNSET,
                    min_length: usize::MAX,
                    max_length: usize::MAX,
                    max_pixels: UNSET,
                    max_animation_pixels: UNSET,
                    timeout: ngx_msec_t::MAX,
                });
            }
            conf.cast()
        }
    }

    unsafe extern "C" fn merge_loc(cf: *mut ngx_conf_t, parent: *mut c_void, child: *mut c_void) -> *mut c_char {
        let (parent, conf) = unsafe { (&*parent.cast::<LocConf>(), &mut *child.cast::<LocConf>()) };
        let or = Options::default();
        merge(&mut conf.on, parent.on, UNSET, 0);
        merge(&mut conf.quality, parent.quality, UNSET, or.quality as ngx_int_t);
        merge(&mut conf.method, parent.method, UNSET, or.method.into());
        merge(
            &mut conf.png_lossless,
            parent.png_lossless,
            UNSET,
            or.png_lossless.into(),
        );
        merge(&mut conf.min_length, parent.min_length, usize::MAX, 1 << 10);
        merge(&mut conf.max_length, parent.max_length, usize::MAX, 10 << 20);
        merge(
            &mut conf.max_pixels,
            parent.max_pixels,
            UNSET,
            or.max_pixels as ngx_int_t,
        );
        merge(
            &mut conf.max_animation_pixels,
            parent.max_animation_pixels,
            UNSET,
            or.max_animation_pixels as ngx_int_t,
        );
        merge(&mut conf.timeout, parent.timeout, ngx_msec_t::MAX, 5000);
        if !in_range(cf, "webp_quality", conf.quality, 0, 100)
            || !in_range(cf, "webp_method", conf.method, 0, 6)
            || !in_range(cf, "webp_max_pixels", conf.max_pixels, 1, 16383 * 16383)
            || !in_range(
                cf,
                "webp_animation_max_pixels",
                conf.max_animation_pixels,
                0,
                10_000_000_000,
            )
            || !in_range(cf, "webp_max_length", conf.max_length as ngx_int_t, 1, 1 << 30)
            || !in_range(cf, "webp_timeout", conf.timeout as ngx_int_t, 1, 3_600_000)
        {
            return conf_error();
        }
        if conf.on != 0 {
            unsafe {
                let http = (*cf).ctx.cast::<ngx_http_conf_ctx_t>();
                (*(*(*http).main_conf.add(ctx_index())).cast::<MainConf>()).used = true;
            }
        }
        ptr::null_mut()
    }

    fn set_default<T: PartialEq>(value: &mut T, unset: T, default: T) {
        if *value == unset {
            *value = default;
        }
    }

    fn merge<T: PartialEq + Copy>(value: &mut T, parent: T, unset: T, default: T) {
        set_default(value, unset, parent);
        set_default(value, unset, default);
    }

    /// What nginx's NGX_CONF_ERROR is.
    fn conf_error() -> *mut c_char {
        ptr::without_provenance_mut(usize::MAX)
    }

    fn in_range(cf: *mut ngx_conf_t, name: &str, value: ngx_int_t, least: ngx_int_t, most: ngx_int_t) -> bool {
        let ok = (least..=most).contains(&value);
        if !ok {
            ngx_conf_log_error!(NGX_LOG_EMERG, cf, "\"{name}\" must be between {least} and {most}");
        }
        ok
    }

    unsafe extern "C" fn init(cf: *mut ngx_conf_t) -> ngx_int_t {
        guard::install();
        unsafe {
            NEXT.install(Some(header_filter), Some(body_filter));
            let http = (*cf).ctx.cast::<ngx_http_conf_ctx_t>();
            let conf = &mut *(*(*http).main_conf.add(ctx_index())).cast::<MainConf>();
            if conf.used && conf.cache != 0 {
                let tag = (&raw mut ngx_http_recode_webp_filter_module).cast();
                conf.zone = zone::add(cf, conf.cache, tag);
                if conf.zone.is_null() {
                    return ERROR;
                }
            }
        }
        OK
    }

    unsafe extern "C" fn init_process(cycle: *mut ngx_cycle_t) -> ngx_int_t {
        unsafe {
            // Not in the cache manager.
            if ngx_process == NGX_PROCESS_HELPER as ngx_uint_t {
                return OK;
            }
            let http = *(*cycle).conf_ctx.add(ngx_http_module.index);
            let Some(http) = http.cast::<ngx_http_conf_ctx_t>().as_ref() else {
                return OK;
            };
            let conf = &*(*http.main_conf.add(ctx_index())).cast::<MainConf>();
            if !conf.used {
                return OK;
            }
            let made = guard::guard(|| {
                let cache = if conf.zone.is_null() {
                    None
                } else {
                    zone::cache(conf.zone)
                };
                worker::init(cycle, conf.threads as usize, conf.queue as usize, cache)
            });
            let why = match made {
                Ok(Ok(())) => return OK,
                Ok(Err(why)) => why.to_owned(),
                Err(said) => said,
            };
            // The worker serves the originals.
            ngx_log_error!(
                NGX_LOG_ALERT,
                (*cycle).log,
                "recode: images will not be converted: {why}"
            );
            OK
        }
    }

    unsafe extern "C" fn exit_process(_cycle: *mut ngx_cycle_t) {
        let _ = guard::guard(|| unsafe { worker::exit() });
    }

    // ---------------------------------------------------- $webp_status

    unsafe extern "C" fn add_variable(cf: *mut ngx_conf_t) -> ngx_int_t {
        const NAME: &[u8] = b"webp_status";
        unsafe {
            let mut name = ngx_str_t {
                len: NAME.len(),
                data: NAME.as_ptr().cast_mut(),
            };
            let Some(var) = ngx_http_add_variable(cf, &mut name, NGX_HTTP_VAR_NOCACHEABLE as ngx_uint_t).as_mut()
            else {
                return ERROR;
            };
            var.get_handler = Some(status_variable);
        }
        OK
    }

    unsafe extern "C" fn status_variable(
        r: *mut ngx_http_request_t,
        v: *mut ngx_variable_value_t,
        _data: usize,
    ) -> ngx_int_t {
        unsafe {
            let status = ctx_of((*r).main).as_ref().map_or("", |ctx| ctx.status);
            let v = &mut *v;
            v.set_valid(1);
            v.set_no_cacheable(0);
            v.set_not_found(status.is_empty().into());
            v.set_len(status.len() as _);
            v.data = status.as_ptr().cast_mut();
        }
        OK
    }

    // ---------------------------------------------------- a request

    #[derive(Clone)]
    pub enum Answer {
        Webp(Arc<Buffer>),
        Original,
    }

    pub enum State {
        /// The body is coming in.
        Reading,
        /// For a thread, with a timer.
        Waiting,
        /// To be sent as soon as nginx asks for output.
        Ready(Answer),
        /// All that comes goes on.
        Passing,
    }

    /// Of a request whose response is, or was, held.
    pub struct Ctx {
        r: *mut ngx_http_request_t,
        pub state: State,
        /// What has come in. It stays here until the request ends, or until
        /// WebP goes out instead.
        pub image: Arc<Buffer>,
        hasher: blake3::Hasher,
        /// Once it is Waiting.
        key: Key,
        timer: ngx_event_t,
        /// What is being sent.
        webp: Option<Arc<Buffer>>,
        pub status: &'static str,
    }

    unsafe fn ctx_of(r: *mut ngx_http_request_t) -> *mut Ctx {
        unsafe { (*(*r).ctx.add(ctx_index())).cast() }
    }

    unsafe fn loc_conf<'a>(r: *mut ngx_http_request_t) -> &'a LocConf {
        unsafe { &*(*(*r).loc_conf.add(ctx_index())).cast() }
    }

    /// How much a worker may hold.
    unsafe fn memory_limit(r: *mut ngx_http_request_t) -> usize {
        unsafe { (*(*(*r).main_conf.add(ctx_index())).cast::<MainConf>()).memory }
    }

    unsafe fn bytes<'a>(s: ngx_str_t) -> &'a [u8] {
        if s.len == 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(s.data, s.len) }
        }
    }

    /// The lines of a list of headers.
    unsafe fn lines<'a>(list: *mut ngx_list_t) -> impl Iterator<Item = &'a mut ngx_table_elt_t> {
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

    unsafe fn is(line: &ngx_table_elt_t, name: &str) -> bool {
        unsafe { bytes(line.key) }.eq_ignore_ascii_case(name.as_bytes())
    }

    fn contains(value: &[u8], word: &[u8]) -> bool {
        value
            .split(|&c| c == b',')
            .any(|v| v.trim_ascii().eq_ignore_ascii_case(word))
    }

    /// What is an image to convert, by what the server says of it. Whether the
    /// client takes WebP is another question.
    unsafe fn is_candidate(r: *mut ngx_http_request_t, conf: &LocConf) -> bool {
        unsafe {
            let out = &(*r).headers_out;
            if out.status != NGX_HTTP_OK as ngx_uint_t || !ptr::eq(r, (*r).main) {
                return false;
            }
            let kind = bytes(ngx_str_t {
                len: out.content_type_len.min(out.content_type.len),
                ..out.content_type
            });
            // What it is in fact, the content says.
            const KINDS: [&[u8]; 7] = [
                b"image/jpeg",
                b"image/png",
                b"image/gif",
                b"image/apng",
                b"image/jpg",
                b"image/pjpeg",
                b"image/vnd.mozilla.apng",
            ];
            if !KINDS.iter().any(|k| kind.eq_ignore_ascii_case(k)) {
                return false;
            }
            if let Ok(len) = usize::try_from(out.content_length_n)
                && !(conf.min_length..=conf.max_length).contains(&len)
            {
                return false;
            }
            if !out.content_encoding.is_null() && (*out.content_encoding).value.len != 0 {
                return false;
            }
            !lines(&raw mut (*r).headers_out.headers)
                .any(|h| is(h, "Cache-Control") && contains(bytes(h.value), b"no-transform"))
        }
    }

    unsafe fn is_wanted(r: *mut ngx_http_request_t) -> bool {
        unsafe {
            (*r).method == NGX_HTTP_GET as ngx_uint_t
                && (*r).header_only() == 0
                // A part of what: that would have to be the same each time.
                && (*r).headers_in.range.is_null()
                && lines(&raw mut (*r).headers_in.headers)
                    .any(|h| is(h, "Accept") && accept::takes_webp(bytes(h.value)))
        }
    }

    /// Caches must not give one client what was made for another.
    unsafe fn add_vary(r: *mut ngx_http_request_t) -> bool {
        unsafe {
            let headers = &raw mut (*r).headers_out.headers;
            if lines(headers)
                .any(|h| is(h, "Vary") && (contains(bytes(h.value), b"Accept") || contains(bytes(h.value), b"*")))
            {
                return true;
            }
            let line = ngx_list_push(headers).cast::<ngx_table_elt_t>();
            let Some(line) = line.as_mut() else { return false };
            *line = zeroed();
            add_to_ngx_table(line, (*r).pool, "Vary", "Accept").is_some()
        }
    }

    /// Whether to hold the response back.
    unsafe fn hold(r: *mut ngx_http_request_t) -> bool {
        unsafe {
            let conf = loc_conf(r);
            if conf.on == 0 || !is_candidate(r, conf) || !add_vary(r) || !is_wanted(r) {
                return false;
            }
            let ctx = Box::into_raw(Box::new(Ctx {
                r,
                state: State::Reading,
                image: Arc::default(),
                hasher: blake3::Hasher::new(),
                key: Key::default(),
                timer: zeroed(),
                webp: None,
                status: "",
            }));
            let cleanup = ngx_pool_cleanup_add((*r).pool, 0);
            if cleanup.is_null() {
                drop(Box::from_raw(ctx));
                return false;
            }
            (*cleanup).handler = Some(drop_ctx);
            (*cleanup).data = ctx.cast();
            *(*r).ctx.add(ctx_index()) = ctx.cast();

            if let Ok(len) = usize::try_from((*r).headers_out.content_length_n)
                && !collected(ctx).reserve(len, memory_limit(r))
            {
                (*ctx).state = State::Passing;
                (*ctx).status = "BUSY";
                return false;
            }
            // The copy filter has to read files, and the range filter to keep
            // out: it has seen the body before it sees the header.
            (*r).set_main_filter_need_in_memory(1);
            (*r).set_filter_need_in_memory(1);
            (*r).set_allow_ranges(0);
            true
        }
    }

    /// While it is Reading, nobody else has it.
    unsafe fn collected<'a>(ctx: *mut Ctx) -> &'a mut Buffer {
        unsafe { Arc::get_mut(&mut (*ctx).image).expect("not shared yet") }
    }

    unsafe extern "C" fn drop_ctx(ctx: *mut c_void) {
        unsafe {
            let ctx = ctx.cast::<Ctx>();
            stop_timer(ctx);
            let _ = guard::guard(|| worker::forget(ctx, &(*ctx).key));
            drop(Box::from_raw(ctx));
        }
    }

    pub unsafe fn stop_timer(ctx: *mut Ctx) {
        unsafe {
            if (*ctx).timer.timer_set() != 0 {
                ngx_del_timer(&raw mut (*ctx).timer);
            }
        }
    }

    unsafe extern "C" fn header_filter(r: *mut ngx_http_request_t) -> ngx_int_t {
        unsafe {
            let held = guarded(r, "webp header", || {
                ngx_log_debug_mask!(DebugMask::Http, (*(*r).connection).log, "recode webp header");
                #[cfg(feature = "test-hooks")]
                crate::hooks::panic_if_asked(r, "webp-header");
                let ctx = ctx_of(r);
                if ctx.is_null() {
                    return hold(r);
                }
                // An error page instead of what was held.
                worker::forget(ctx, &(*ctx).key);
                stop_timer(ctx);
                release(r);
                (*ctx).state = State::Passing;
                false
            });
            if held.is_none() {
                *(*r).ctx.add(ctx_index()) = ptr::null_mut();
            }
            // The body filter sends it later.
            if held == Some(true) { OK } else { NEXT.header(r) }
        }
    }

    unsafe fn release(r: *mut ngx_http_request_t) {
        unsafe { (*r).set_buffered((*r).buffered() & !HELD) };
    }

    enum Read {
        More,
        Whole,
        /// Send what there is, and `input` from here on.
        GiveUp(&'static str),
        /// The same, but there is nothing more.
        GiveUpWhole(&'static str),
    }

    unsafe extern "C" fn body_filter(r: *mut ngx_http_request_t, mut input: *mut ngx_chain_t) -> ngx_int_t {
        unsafe {
            let ctx = ctx_of(r);
            let state = guarded(r, "webp body", || {
                ngx_log_debug_mask!(DebugMask::Http, (*(*r).connection).log, "recode webp body");
                #[cfg(feature = "test-hooks")]
                crate::hooks::panic_if_asked(r, "webp-body");
            });
            if ctx.is_null() {
                return NEXT.body(r, input);
            }
            match &(*ctx).state {
                State::Passing => return NEXT.body(r, input),
                State::Waiting => return AGAIN,
                State::Ready(answer) => {
                    let answer = answer.clone();
                    return send(r, ctx, answer, true, ptr::null_mut());
                }
                State::Reading => {}
            }
            let step = match state {
                Some(()) => guarded(r, "webp body", || read(r, ctx, &mut input)),
                None => None,
            };
            let (why, last) = match step {
                Some(Read::More) => return OK,
                Some(Read::Whole) => return begin(r, ctx),
                Some(Read::GiveUp(why)) => (why, false),
                Some(Read::GiveUpWhole(why)) => (why, true),
                None => ("SKIPPED", false),
            };
            (*ctx).status = why;
            send(
                r,
                ctx,
                Answer::Original,
                last,
                if last { ptr::null_mut() } else { input },
            )
        }
    }

    /// Takes in what there is of the body, and moves `input` on past it.
    unsafe fn read(r: *mut ngx_http_request_t, ctx: *mut Ctx, input: &mut *mut ngx_chain_t) -> Read {
        unsafe {
            let (conf, limit) = (loc_conf(r), memory_limit(r));
            let image = collected(ctx);
            while let Some(link) = input.as_ref() {
                let b = &mut *link.buf;
                let in_memory = b.temporary() != 0 || b.memory() != 0 || b.mmap() != 0;
                if b.in_file() != 0 && !in_memory {
                    return Read::GiveUp("SKIPPED");
                }
                let n = if in_memory {
                    b.last.offset_from(b.pos) as usize
                } else {
                    0
                };
                if n != 0 {
                    if image.len() + n > conf.max_length {
                        return Read::GiveUp("SKIPPED");
                    }
                    let new = slice::from_raw_parts(b.pos, n);
                    if !image.push(new, limit) {
                        return Read::GiveUp("BUSY");
                    }
                    (*ctx).hasher.update(new);
                    b.pos = b.last;
                    if b.in_file() != 0 {
                        b.file_pos = b.file_last;
                    }
                }
                // From here on this one is empty, and must not go on: nginx takes
                // an empty buffer with memory for a mistake.
                if b.last_buf() != 0 {
                    let len = (*r).headers_out.content_length_n;
                    let whole = image.len() >= conf.min_length && (len < 0 || len as usize == image.len());
                    return if whole && Format::of(image).is_some() {
                        Read::Whole
                    } else {
                        Read::GiveUpWhole("SKIPPED")
                    };
                }
                if n == 0 && b.flush() != 0 && upstream_broke_off(r) {
                    return Read::GiveUp("SKIPPED");
                }
                *input = link.next;
                if image.len() >= Format::NEEDS && image.len() - n < Format::NEEDS && Format::of(image).is_none() {
                    return Read::GiveUp("SKIPPED");
                }
            }
            Read::More
        }
    }

    /// nginx has a flush, and no end, for a response that was cut short. It
    /// also has one for a header that comes before the body.
    unsafe fn upstream_broke_off(r: *mut ngx_http_request_t) -> bool {
        unsafe { (*r).upstream.as_ref().is_some_and(|u| u.peer.connection.is_null()) }
    }

    /// The image is here: gets the answer, or waits for it.
    unsafe fn begin(r: *mut ngx_http_request_t, ctx: *mut Ctx) -> ngx_int_t {
        unsafe {
            let started = guarded(r, "webp begin", || {
                let conf = loc_conf(r);
                let options = Options {
                    quality: conf.quality as f32,
                    method: conf.method as u8,
                    png_lossless: conf.png_lossless != 0,
                    max_pixels: conf.max_pixels as u64,
                    max_animation_pixels: conf.max_animation_pixels as u64,
                };
                // All that makes the result another one.
                (*ctx)
                    .hasher
                    .update(&[conf.quality as u8, options.method, options.png_lossless.into()]);
                (*ctx).hasher.update(&options.max_pixels.to_le_bytes());
                (*ctx).hasher.update(&options.max_animation_pixels.to_le_bytes());
                (*ctx).key = *(*ctx).hasher.finalize().as_bytes();
                let limit = Duration::from_millis(conf.timeout as u64);
                #[cfg(feature = "test-hooks")]
                let panic = crate::hooks::asked(r, "convert");
                #[cfg(not(feature = "test-hooks"))]
                let panic = false;
                worker::start(ctx, (*ctx).key, options, limit, panic)
            });
            match started.flatten() {
                Some(Start::Wait) => {
                    (*ctx).state = State::Waiting;
                    (*r).set_buffered((*r).buffered() | HELD);
                    let core = *(*r).loc_conf.add(ngx_http_core_module.ctx_index);
                    // nginx takes a client for gone after that time without output.
                    let patience = (*core.cast::<ngx_http_core_loc_conf_t>()).send_timeout / 10 * 9;
                    let timer = &raw mut (*ctx).timer;
                    (*timer).data = ctx.cast();
                    (*timer).handler = Some(on_timeout);
                    (*timer).log = (*(*r).connection).log;
                    ngx_add_timer(timer, loc_conf(r).timeout.min(patience).max(1));
                    AGAIN
                }
                Some(Start::Answer(answer, status)) => {
                    (*ctx).status = status;
                    send(r, ctx, answer, true, ptr::null_mut())
                }
                None => {
                    (*ctx).status = "SKIPPED";
                    send(r, ctx, Answer::Original, true, ptr::null_mut())
                }
            }
        }
    }

    unsafe extern "C" fn on_timeout(ev: *mut ngx_event_t) {
        unsafe {
            let ctx = (*ev).data.cast::<Ctx>();
            guarded((*ctx).r, "webp timeout", || worker::leave(ctx, &(*ctx).key, true));
            (*ctx).status = "TIMEOUT";
            (*ctx).state = State::Ready(Answer::Original);
            wake(ctx);
        }
    }

    /// Makes nginx ask for output. `ctx` may be gone after that.
    ///
    /// # Safety
    ///
    /// Only from an event, not from inside a filter.
    pub unsafe fn wake(ctx: *mut Ctx) {
        unsafe {
            let r = (*ctx).r;
            let connection = (*r).connection;
            if let Some(handler) = (*r).write_event_handler {
                handler(r);
            }
            ngx_http_run_posted_requests(connection);
        }
    }

    /// Sends the header, the WebP or what there is of the original, and `rest`.
    unsafe fn send(
        r: *mut ngx_http_request_t,
        ctx: *mut Ctx,
        answer: Answer,
        last: bool,
        rest: *mut ngx_chain_t,
    ) -> ngx_int_t {
        unsafe {
            release(r);
            (*ctx).state = State::Passing;
            let body: &[u8] = match answer {
                Answer::Webp(webp) => {
                    set_headers(r, webp.len());
                    (*ctx).image = Arc::default();
                    (*ctx).webp.insert(webp)
                }
                Answer::Original => &(*ctx).image,
            };
            // Both stay in `ctx`, and that until the request ends.
            let range = body.as_ptr_range();

            let rc = NEXT.header(r);
            if rc == ERROR || rc > OK || (*r).header_only() != 0 {
                return if rc > OK { ERROR } else { rc };
            }
            let mut out = rest;
            if !body.is_empty() || last {
                let b = ngx_pcalloc((*r).pool, size_of::<ngx_buf_t>()).cast::<ngx_buf_t>();
                out = ngx_alloc_chain_link((*r).pool);
                if b.is_null() || out.is_null() {
                    return ERROR;
                }
                (*b).pos = range.start.cast_mut();
                (*b).last = range.end.cast_mut();
                (*b).start = (*b).pos;
                (*b).end = (*b).last;
                // Without it, the end of nothing.
                (*b).set_memory((!body.is_empty()).into());
                (*b).set_last_buf(last.into());
                (*b).set_last_in_chain(last.into());
                // It has waited long enough.
                (*b).set_flush((!last).into());
                (*out).buf = b;
                (*out).next = rest;
            }
            if out.is_null() { OK } else { NEXT.body(r, out) }
        }
    }

    unsafe fn set_headers(r: *mut ngx_http_request_t, len: usize) {
        const WEBP: &[u8] = b"image/webp";
        unsafe {
            // Of the original.
            for name in ["Content-MD5", "Digest", "Content-Digest", "Repr-Digest"] {
                lines(&raw mut (*r).headers_out.headers)
                    .filter(|h| is(h, name))
                    .for_each(|h| h.hash = 0);
            }
            let out = &mut (*r).headers_out;
            out.content_type = ngx_str_t {
                len: WEBP.len(),
                data: WEBP.as_ptr().cast_mut(),
            };
            out.content_type_len = WEBP.len();
            out.content_type_lowcase = ptr::null_mut();
            out.content_type_hash = 0;
            for h in [&mut out.content_length, &mut out.accept_ranges] {
                if let Some(h) = h.as_mut() {
                    h.hash = 0;
                }
                *h = ptr::null_mut();
            }
            out.content_length_n = len as off_t;
            ngx_http_weak_etag(r);
        }
    }
}
