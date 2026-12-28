//! zstd and brotli, right before gzip gets the response.
//!
//! The same way of working as nginx's gzip filter: what comes in goes through
//! an encoder into a few buffers, and while the client has not taken those,
//! the input stays where it is. What would take long goes to a thread, encoder
//! and all, and the response waits for it as for a slow client.

#[cfg_attr(test, allow(dead_code))]
mod encoder;
#[cfg(not(test))]
mod files;
#[cfg(not(test))]
mod worker;

#[cfg(not(test))]
pub use filter::*;

#[cfg(not(test))]
mod filter {
    use core::ffi::{c_char, c_void};
    use core::mem::{MaybeUninit, offset_of, zeroed};
    use core::{ptr, slice};

    use ngx::ffi::*;
    use ngx::{ngx_conf_log_error, ngx_log_debug_mask, ngx_log_error};

    use super::encoder::{Algorithm, Encoder, Settings, Then, ZSTD_WINDOW};
    use super::files;
    use super::worker::{self, Packed, Piece, Share};
    use crate::accept::{self, Encodings};
    use crate::chain::{Next, guarded};
    use crate::conf::*;
    use crate::headers::bytes;
    use crate::pool::Job;
    use crate::{guard, variables, wake};

    static NEXT: Next = Next::new();

    const OK: ngx_int_t = NGX_OK as ngx_int_t;
    const ERROR: ngx_int_t = NGX_ERROR as ngx_int_t;
    const AGAIN: ngx_int_t = NGX_AGAIN as ngx_int_t;

    /// In `r->connection->buffered`, as the gzip filter does it. Only one of
    /// the two ever has the response.
    const HELD: u32 = NGX_HTTP_GZIP_BUFFERED;

    /// What may take longer than this is for a thread, in nanoseconds. To hand
    /// it over and back costs a tenth of that at most.
    const LONG: u64 = 500_000;
    /// How much of a response a thread compresses at once.
    const PIECE: usize = 256 << 10;
    /// How much to wait for, to learn the length of a response that does not
    /// tell it. The encoders would hold that much, too.
    const GATHER: usize = 32 << 10;

    // ---------------------------------------------------- configuration

    #[repr(C)]
    struct MainConf {
        threads: ngx_int_t,
        /// How much a worker may take for encoders.
        memory: usize,
        /// Whether any location compresses.
        used: bool,
        /// Whether any location has precompressed files.
        files: bool,
    }

    /// Directives of one algorithm.
    #[repr(C)]
    pub struct Half {
        on: ngx_flag_t,
        level: ngx_int_t,
        window: usize,
        min_length: usize,
        buffers: ngx_bufs_t,
        types: ngx_hash_t,
        types_keys: *mut ngx_array_t,
        /// One of [`FILES`].
        pub files: ngx_uint_t,
    }

    #[repr(C)]
    pub struct LocConf {
        pub zstd: Half,
        pub brotli: Half,
    }

    const NO_LEVEL: ngx_int_t = ngx_int_t::MIN;

    pub const FILES_OFF: ngx_uint_t = 0;
    pub const FILES_ALWAYS: ngx_uint_t = 2;

    static mut FILES: [ngx_conf_enum_t; 4] = {
        // nginx compares up to the zero at the end.
        const fn value(name: &'static core::ffi::CStr, value: ngx_uint_t) -> ngx_conf_enum_t {
            let name = ngx_str_t {
                len: name.count_bytes(),
                data: name.as_ptr().cast_mut().cast(),
            };
            ngx_conf_enum_t { name, value }
        }
        [
            value(c"off", FILES_OFF),
            value(c"on", 1),
            value(c"always", FILES_ALWAYS),
            ngx_conf_enum_t {
                name: ngx_str_t {
                    len: 0,
                    data: ptr::null_mut(),
                },
                value: 0,
            },
        ]
    };

    const MANY: usize = NGX_HTTP_MAIN_CONF | NGX_HTTP_SRV_CONF | NGX_HTTP_LOC_CONF | NGX_CONF_1MORE;
    const TWO: usize = ANYWHERE | NGX_CONF_TAKE2;

    const fn with_post(mut command: ngx_command_t, post: *mut c_void) -> ngx_command_t {
        command.post = post;
        command
    }

    macro_rules! commands {
        ($half:ident: $on:literal $level:literal $window:literal $min:literal $buffers:literal $types:literal $files:literal) => {
            [
                command(
                    $on,
                    FLAG,
                    ngx_conf_set_flag_slot,
                    LOC,
                    offset_of!(LocConf, $half.on),
                ),
                command($level, VALUE, set_level, LOC, offset_of!(LocConf, $half.level)),
                command(
                    $window,
                    VALUE,
                    ngx_conf_set_size_slot,
                    LOC,
                    offset_of!(LocConf, $half.window),
                ),
                command(
                    $min,
                    VALUE,
                    ngx_conf_set_size_slot,
                    LOC,
                    offset_of!(LocConf, $half.min_length),
                ),
                command(
                    $buffers,
                    TWO,
                    ngx_conf_set_bufs_slot,
                    LOC,
                    offset_of!(LocConf, $half.buffers),
                ),
                with_post(
                    command(
                        $types,
                        MANY,
                        ngx_http_types_slot,
                        LOC,
                        offset_of!(LocConf, $half.types_keys),
                    ),
                    (&raw mut ngx_http_html_default_types).cast(),
                ),
                with_post(
                    command(
                        $files,
                        VALUE,
                        ngx_conf_set_enum_slot,
                        LOC,
                        offset_of!(LocConf, $half.files),
                    ),
                    (&raw mut FILES).cast(),
                ),
            ]
        };
    }

    /// One after the other in memory, as nginx reads them.
    #[repr(C)]
    struct Commands {
        zstd: [ngx_command_t; 7],
        brotli: [ngx_command_t; 7],
        rest: [ngx_command_t; 3],
    }

    #[rustfmt::skip]
    static mut COMMANDS: Commands = Commands {
        zstd: commands!(zstd: c"zstd" c"zstd_comp_level" c"zstd_window" c"zstd_min_length" c"zstd_buffers"
                        c"zstd_types" c"zstd_static"),
        brotli: commands!(brotli: c"brotli" c"brotli_comp_level" c"brotli_window" c"brotli_min_length"
                          c"brotli_buffers" c"brotli_types" c"brotli_static"),
        rest: [
            command(c"compress_threads", GLOBAL, ngx_conf_set_num_slot, MAIN, offset_of!(MainConf, threads)),
            command(c"compress_memory", GLOBAL, ngx_conf_set_size_slot, MAIN, offset_of!(MainConf, memory)),
            ngx_command_t::empty(),
        ],
    };

    static MODULE_CTX: ngx_http_module_t = ngx_http_module_t {
        preconfiguration: Some(add_variables),
        postconfiguration: Some(init),
        create_main_conf: Some(create_main),
        init_main_conf: Some(init_main),
        create_srv_conf: None,
        merge_srv_conf: None,
        create_loc_conf: Some(create_loc),
        merge_loc_conf: Some(merge_loc),
    };

    #[allow(non_upper_case_globals)]
    pub static mut ngx_http_recode_compress_filter_module: ngx_module_t = ngx_module_t {
        ctx: &raw const MODULE_CTX as _,
        commands: &raw mut COMMANDS as _,
        type_: NGX_HTTP_MODULE as _,
        init_process: Some(init_process),
        exit_process: Some(exit_process),
        ..ngx_module_t::default()
    };

    fn ctx_index() -> usize {
        // SAFETY: nginx sets it before it calls anything of ours.
        unsafe { ngx_http_recode_compress_filter_module.ctx_index }
    }

    /// A number that may be negative, which nginx's own function does not take.
    unsafe extern "C" fn set_level(cf: *mut ngx_conf_t, cmd: *mut ngx_command_t, conf: *mut c_void) -> *mut c_char {
        unsafe {
            let level = conf.byte_add((*cmd).offset).cast::<ngx_int_t>();
            if *level != NO_LEVEL {
                return c"is duplicate".as_ptr().cast_mut();
            }
            let value = *(*(*cf).args).elts.cast::<ngx_str_t>().add(1);
            match str::from_utf8(bytes(value)).ok().and_then(|v| v.parse().ok()) {
                Some(value) if value != NO_LEVEL => *level = value,
                _ => return c"invalid number".as_ptr().cast_mut(),
            }
        }
        ptr::null_mut()
    }

    unsafe extern "C" fn create_main(cf: *mut ngx_conf_t) -> *mut c_void {
        unsafe {
            let conf = ngx_pcalloc((*cf).pool, size_of::<MainConf>()).cast::<MainConf>();
            if let Some(conf) = conf.as_mut() {
                conf.threads = UNSET;
                conf.memory = usize::MAX;
            }
            conf.cast()
        }
    }

    unsafe extern "C" fn init_main(cf: *mut ngx_conf_t, conf: *mut c_void) -> *mut c_char {
        let conf = unsafe { &mut *conf.cast::<MainConf>() };
        set_default(&mut conf.threads, UNSET, 2);
        set_default(&mut conf.memory, usize::MAX, 128 << 20);
        if !in_range(cf, "compress_threads", conf.threads, 0, 64) {
            return conf_error();
        }
        ptr::null_mut()
    }

    unsafe extern "C" fn create_loc(cf: *mut ngx_conf_t) -> *mut c_void {
        unsafe {
            let conf = ngx_pcalloc((*cf).pool, size_of::<LocConf>()).cast::<LocConf>();
            if let Some(conf) = conf.as_mut() {
                for half in [&mut conf.zstd, &mut conf.brotli] {
                    half.on = UNSET;
                    half.level = NO_LEVEL;
                    half.window = usize::MAX;
                    half.min_length = usize::MAX;
                    half.files = ngx_uint_t::MAX;
                }
            }
            conf.cast()
        }
    }

    unsafe extern "C" fn merge_loc(cf: *mut ngx_conf_t, parent: *mut c_void, child: *mut c_void) -> *mut c_char {
        unsafe {
            let (parent, conf) = (&mut *parent.cast::<LocConf>(), &mut *child.cast::<LocConf>());
            // The defaults are those of the modules that this one replaces.
            let fine = merge_half(cf, "zstd", &mut parent.zstd, &mut conf.zstd, 1, 20)
                && merge_half(cf, "brotli", &mut parent.brotli, &mut conf.brotli, 6, 19)
                && in_range(cf, "zstd_comp_level", conf.zstd.level, -131_072, 22)
                && in_range(cf, "brotli_comp_level", conf.brotli.level, 0, 11)
                && is_window(cf, "zstd_window", conf.zstd.window, ZSTD_WINDOW)
                && is_window(cf, "brotli_window", conf.brotli.window, 24);
            if !fine {
                return conf_error();
            }
            let http = (*cf).ctx.cast::<ngx_http_conf_ctx_t>();
            let main = &mut *(*(*http).main_conf.add(ctx_index())).cast::<MainConf>();
            main.used |= conf.zstd.on != 0 || conf.brotli.on != 0;
            main.files |= conf.zstd.files != FILES_OFF || conf.brotli.files != FILES_OFF;
        }
        ptr::null_mut()
    }

    unsafe fn merge_half(
        cf: *mut ngx_conf_t,
        name: &str,
        parent: &mut Half,
        half: &mut Half,
        level: ngx_int_t,
        window: u32,
    ) -> bool {
        merge(&mut half.on, parent.on, UNSET, 0);
        merge(&mut half.level, parent.level, NO_LEVEL, level);
        merge(&mut half.window, parent.window, usize::MAX, 1 << window);
        merge(&mut half.min_length, parent.min_length, usize::MAX, 20);
        merge(&mut half.files, parent.files, ngx_uint_t::MAX, FILES_OFF);
        if half.buffers.num == 0 {
            half.buffers = match parent.buffers {
                ngx_bufs_t { num: 0, .. } => ngx_bufs_t { num: 8, size: 16 << 10 },
                of_parent => of_parent,
            };
        }
        if half.buffers.num < 1 || !(64..=1 << 24).contains(&half.buffers.size) {
            ngx_conf_log_error!(
                NGX_LOG_EMERG,
                cf,
                "\"{name}_buffers\" must have between 64 bytes and 16m each"
            );
            return false;
        }
        unsafe {
            ngx_http_merge_types(
                cf,
                &mut half.types_keys,
                &mut half.types,
                &mut parent.types_keys,
                &mut parent.types,
                (&raw mut ngx_http_html_default_types).cast(),
            )
            .is_null()
        }
    }

    fn is_window(cf: *mut ngx_conf_t, name: &str, size: usize, most: u32) -> bool {
        let fine = size.is_power_of_two() && (10..=most).contains(&size.trailing_zeros());
        if !fine {
            ngx_conf_log_error!(
                NGX_LOG_EMERG,
                cf,
                "\"{name}\" must be a power of two between 1k and {}m",
                1 << (most - 20)
            );
        }
        fine
    }

    unsafe extern "C" fn init(cf: *mut ngx_conf_t) -> ngx_int_t {
        guard::install();
        unsafe {
            NEXT.install(Some(header_filter), Some(body_filter));
            let http = (*cf).ctx.cast::<ngx_http_conf_ctx_t>();
            if (*(*(*http).main_conf.add(ctx_index())).cast::<MainConf>()).files {
                let core = *(*http).main_conf.add(ngx_http_core_module.ctx_index);
                let phases = &mut (*core.cast::<ngx_http_core_main_conf_t>()).phases;
                let phase = &mut phases[ngx_http_phases_NGX_HTTP_CONTENT_PHASE as usize];
                let handler = ngx_array_push(&mut phase.handlers).cast::<ngx_http_handler_pt>();
                if handler.is_null() {
                    return ERROR;
                }
                handler.write(Some(files::handler));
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
            if !conf.used || conf.threads == 0 {
                return OK;
            }
            let why = match guard::guard(|| worker::init(cycle, conf.threads as usize)) {
                Ok(Ok(())) => return OK,
                Ok(Err(why)) => why.to_owned(),
                Err(said) => said,
            };
            ngx_log_error!(
                NGX_LOG_ALERT,
                (*cycle).log,
                "recode: responses will be compressed without threads: {why}"
            );
            OK
        }
    }

    unsafe extern "C" fn exit_process(_cycle: *mut ngx_cycle_t) {
        let _ = guard::guard(|| unsafe { worker::exit() });
    }

    // ---------------------------------------------------- variables

    /// Not $zstd_ratio and $brotli_ratio: nginx would refuse to load this
    /// module next to the old ones.
    const VARIABLES: [&str; 5] = [
        "compress_ratio",
        "compress_in",
        "compress_out",
        "compress_saved",
        "gzip_saved",
    ];

    unsafe extern "C" fn add_variables(cf: *mut ngx_conf_t) -> ngx_int_t {
        unsafe { variables::add(cf, &VARIABLES, variable) }
    }

    unsafe extern "C" fn variable(r: *mut ngx_http_request_t, v: *mut ngx_variable_value_t, which: usize) -> ngx_int_t {
        unsafe {
            if which == 4 {
                return variables::answer(r, v, gzip_saved(r).map(|n| n.to_string()).as_deref());
            }
            // Only once all of it was compressed.
            let ctx = ctx_of((*r).main).as_ref().filter(|ctx| ctx.state == State::Done);
            let text = ctx.map(|ctx| match which {
                0 => {
                    let hundredths = 100 * ctx.bytes_in / ctx.bytes_out.max(1);
                    format!("{}.{:02}", hundredths / 100, hundredths % 100)
                }
                1 => ctx.bytes_in.to_string(),
                2 => ctx.bytes_out.to_string(),
                // Never less than nothing: a sum of these must not go down,
                // which would look like a restart of nginx.
                _ => ctx.bytes_in.saturating_sub(ctx.bytes_out).to_string(),
            });
            variables::answer(r, v, text.as_deref())
        }
    }

    /// What nginx's gzip made smaller. It only has a variable for how many times.
    unsafe fn gzip_saved(r: *mut ngx_http_request_t) -> Option<u64> {
        unsafe {
            let r = (*r).main;
            let Some(Response::Gzip {
                bytes_in,
                complete: true,
            }) = response_of(r).as_ref()
            else {
                return None;
            };
            let c = &*(*r).connection;
            if c.error() != 0 {
                return None;
            }
            let sent = u64::try_from(c.sent).ok()?.checked_sub((*r).header_size as u64)?;
            Some(bytes_in.saturating_sub(sent))
        }
    }

    // ---------------------------------------------------- a request

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Going,
        /// A thread has the encoder.
        Away,
        /// What comes after the end goes on, and that is nothing.
        Done,
        /// The client has got a part, and gets no more.
        Failed,
    }

    /// Of a request whose response gets smaller.
    enum Response {
        /// Here. A thread knows it by its address.
        Ours(Box<Ctx>),
        /// By gzip, right after us. We count what it gets.
        Gzip { bytes_in: u64, complete: bool },
    }

    /// Of a response that is compressed.
    pub struct Ctx {
        r: *mut ngx_http_request_t,
        state: State,
        settings: Settings,
        /// None before the first input, and while a thread has it.
        encoder: Option<Encoder>,
        /// Of the whole response, if known.
        len: Option<u64>,

        /// Not compressed yet: links of ours to buffers of whoever made them.
        input: *mut ngx_chain_t,
        /// The start of the response, until it is clear what to do with it.
        first: Vec<u8>,
        /// The encoder has a part of the first buffer, and wants to be asked
        /// again with the rest of it.
        amid: bool,
        /// There was input since the last flush.
        dirty: bool,
        /// How much of it is only collected, in `first` or by the encoder.
        held: usize,
        /// How many of the next buffers are for the encoder that is here.
        near: usize,
        /// How much the encoder has compressed since the last flush.
        put_off: usize,
        /// Of the memory for encoders. None: this one is small.
        share: Option<Share>,
        /// No threads for this one.
        here: bool,

        /// From a thread, and how much of it went into buffers.
        packed: Vec<u8>,
        packed_at: usize,
        /// What comes after it.
        then: Then,

        /// Of our own buffers: the one being filled, those to be sent, those
        /// that were but the client has not got yet, and those to use again.
        filling: *mut ngx_buf_t,
        out: *mut ngx_chain_t,
        busy: *mut ngx_chain_t,
        free: *mut ngx_chain_t,
        made: ngx_int_t,
        /// All of them are busy.
        full: bool,

        bytes_in: u64,
        bytes_out: u64,
    }

    unsafe fn response_of(r: *mut ngx_http_request_t) -> *mut Response {
        unsafe { (*(*r).ctx.add(ctx_index())).cast() }
    }

    unsafe fn ctx_of(r: *mut ngx_http_request_t) -> *mut Ctx {
        match unsafe { response_of(r).as_mut() } {
            Some(Response::Ours(ctx)) => &raw mut **ctx,
            _ => ptr::null_mut(),
        }
    }

    /// Until the request ends. False: there is no memory.
    unsafe fn keep(r: *mut ngx_http_request_t, response: Response) -> bool {
        unsafe {
            let cleanup = ngx_pool_cleanup_add((*r).pool, 0);
            if cleanup.is_null() {
                return false;
            }
            let response = Box::into_raw(Box::new(response));
            (*cleanup).handler = Some(drop_response);
            (*cleanup).data = response.cast();
            *(*r).ctx.add(ctx_index()) = response.cast();
            true
        }
    }

    unsafe extern "C" fn drop_response(response: *mut c_void) {
        unsafe {
            let mut response = Box::from_raw(response.cast::<Response>());
            if let Response::Ours(ctx) = &mut *response {
                stop(&raw mut **ctx);
            }
        }
    }

    unsafe fn memory_limit(r: *mut ngx_http_request_t) -> usize {
        unsafe { (*(*(*r).main_conf.add(ctx_index())).cast::<MainConf>()).memory }
    }

    pub unsafe fn loc_conf<'a>(r: *mut ngx_http_request_t) -> &'a mut LocConf {
        unsafe { &mut *(*(*r).loc_conf.add(ctx_index())).cast() }
    }

    /// What tells our buffers from others.
    fn tag() -> ngx_buf_tag_t {
        (&raw mut ngx_http_recode_compress_filter_module).cast()
    }

    /// What the client takes.
    pub unsafe fn accepted(r: *mut ngx_http_request_t) -> Encodings {
        let mut line = unsafe { (*r).headers_in.accept_encoding };
        accept::encodings(core::iter::from_fn(|| unsafe {
            let this = line.as_ref()?;
            line = this.next;
            Some(bytes(this.value))
        }))
    }

    /// False: there is no memory.
    pub unsafe fn add_encoding(r: *mut ngx_http_request_t, algorithm: Algorithm) -> bool {
        const NAME: &[u8] = b"Content-Encoding";
        unsafe {
            let line = ngx_list_push(&raw mut (*r).headers_out.headers).cast::<ngx_table_elt_t>();
            let Some(line) = line.as_mut() else { return false };
            *line = zeroed();
            line.hash = 1;
            let value = algorithm.name();
            line.key = ngx_str_t {
                len: NAME.len(),
                data: NAME.as_ptr().cast_mut(),
            };
            line.value = ngx_str_t {
                len: value.len(),
                data: value.as_ptr().cast_mut(),
            };
            (*r).headers_out.content_encoding = line;
            true
        }
    }

    /// How to compress a response, if at all.
    unsafe fn choose(r: *mut ngx_http_request_t) -> Option<Settings> {
        unsafe {
            let conf = loc_conf(r);
            if conf.zstd.on == 0 && conf.brotli.on == 0 {
                return None;
            }
            let out = &(*r).headers_out;
            let encoded = !out.content_encoding.is_null() && (*out.content_encoding).value.len != 0;
            // The same ones as gzip.
            const STATUS: [ngx_uint_t; 4] = [
                NGX_HTTP_OK as _,
                NGX_HTTP_MULTI_STATUS as _,
                NGX_HTTP_FORBIDDEN as _,
                NGX_HTTP_NOT_FOUND as _,
            ];
            if encoded || (*r).header_only() != 0 || !STATUS.contains(&out.status) {
                return None;
            }
            let len = usize::try_from(out.content_length_n).unwrap_or(usize::MAX);
            let takes = |half: &mut Half| {
                half.on != 0 && len >= half.min_length && !ngx_http_test_content_type(r, &mut half.types).is_null()
            };
            let (zstd, brotli) = (takes(&mut conf.zstd), takes(&mut conf.brotli));
            if !zstd && !brotli {
                return None;
            }
            // With the directive of that name, `Vary` goes to all clients.
            (*r).set_gzip_vary(1);
            if !ptr::eq(r, (*r).main) {
                return None;
            }
            let client = accepted(r);
            let zstd = if zstd { client.zstd } else { 0 };
            let brotli = if brotli { client.brotli } else { 0 };
            let (algorithm, half) = match (zstd, brotli) {
                (0, 0) => return None,
                _ if zstd >= brotli => (Algorithm::Zstd, &conf.zstd),
                _ => (Algorithm::Brotli, &conf.brotli),
            };
            Some(Settings::new(
                algorithm,
                half.level as i32,
                half.window.trailing_zeros(),
            ))
        }
    }

    /// Gets ready to compress. False: the response goes on as it is.
    unsafe fn start(r: *mut ngx_http_request_t) -> bool {
        unsafe {
            let Some(settings) = choose(r) else { return false };
            let len = u64::try_from((*r).headers_out.content_length_n).ok();
            let ctx = Box::new(Ctx {
                r,
                state: State::Going,
                settings,
                encoder: None,
                len,
                input: ptr::null_mut(),
                first: Vec::new(),
                amid: false,
                dirty: false,
                held: 0,
                near: 0,
                put_off: 0,
                share: None,
                here: !worker::is_there(),
                packed: Vec::new(),
                packed_at: 0,
                then: Then::GoOn,
                filling: ptr::null_mut(),
                out: ptr::null_mut(),
                busy: ptr::null_mut(),
                free: ptr::null_mut(),
                made: 0,
                full: false,
                bytes_in: 0,
                bytes_out: 0,
            });
            if !keep(r, Response::Ours(ctx)) {
                return false;
            }
            if !add_encoding(r, settings.algorithm) {
                *(*r).ctx.add(ctx_index()) = ptr::null_mut();
                return false;
            }

            // The copy filter has to read files.
            (*r).set_main_filter_need_in_memory(1);
            let out = &mut (*r).headers_out;
            for h in [&mut out.content_length, &mut out.accept_ranges] {
                if let Some(h) = h.as_mut() {
                    h.hash = 0;
                }
                *h = ptr::null_mut();
            }
            out.content_length_n = -1;
            (*r).set_allow_ranges(0);
            ngx_http_weak_etag(r);
            true
        }
    }

    unsafe extern "C" fn header_filter(r: *mut ngx_http_request_t) -> ngx_int_t {
        unsafe {
            guarded(r, "compress header", || {
                ngx_log_debug_mask!(DebugMask::Http, (*(*r).connection).log, "recode compress header");
                #[cfg(feature = "test-hooks")]
                crate::hooks::panic_if_asked(r, "compress-header");
                start(r)
            });
            let encoded = !(*r).headers_out.content_encoding.is_null();
            let rc = NEXT.header(r);
            let encoding = (*r).headers_out.content_encoding.as_ref();
            if !encoded && encoding.is_some_and(|h| bytes(h.value) == b"gzip") {
                let _ = guard::guard(|| {
                    keep(
                        r,
                        Response::Gzip {
                            bytes_in: 0,
                            complete: false,
                        },
                    )
                });
            }
            rc
        }
    }

    unsafe extern "C" fn body_filter(r: *mut ngx_http_request_t, input: *mut ngx_chain_t) -> ngx_int_t {
        unsafe {
            if let Some(Response::Gzip { bytes_in, complete }) = response_of(r).as_mut() {
                let mut link = input;
                while let Some(this) = link.as_ref() {
                    // As gzip wants it.
                    *bytes_in += in_memory(&*this.buf).len() as u64;
                    *complete |= (*this.buf).last_buf() != 0;
                    link = this.next;
                }
            }
            let ctx = ctx_of(r);
            guarded(r, "compress body", || {
                ngx_log_debug_mask!(DebugMask::Http, (*(*r).connection).log, "recode compress body");
                #[cfg(feature = "test-hooks")]
                crate::hooks::panic_if_asked(r, "compress-body");
            });
            if ctx.is_null() || (*ctx).state == State::Done || (*r).header_only() != 0 {
                return NEXT.body(r, input);
            }
            if (*ctx).state == State::Failed {
                return ERROR;
            }
            if !input.is_null() {
                (*(*r).connection).set_buffered((*(*r).connection).buffered() | HELD);
                if ngx_chain_add_copy((*r).pool, &mut (*ctx).input, input) != OK {
                    return fail(ctx, "no memory");
                }
            }
            go(ctx)
        }
    }

    unsafe fn append(chain: &mut *mut ngx_chain_t, link: *mut ngx_chain_t) {
        unsafe {
            let mut at: *mut *mut ngx_chain_t = chain;
            while !(*at).is_null() {
                at = &raw mut (**at).next;
            }
            *at = link;
        }
    }

    /// The copy filter sees to it that all is in memory.
    unsafe fn in_memory<'a>(b: &ngx_buf_t) -> &'a [u8] {
        if b.temporary() != 0 || b.memory() != 0 || b.mmap() != 0 {
            unsafe { slice::from_raw_parts(b.pos, b.last.offset_from(b.pos) as usize) }
        } else {
            &[]
        }
    }

    unsafe fn fail(ctx: *mut Ctx, why: &str) -> ngx_int_t {
        unsafe {
            let log = (*(*(*ctx).r).connection).log;
            ngx_log_error!(NGX_LOG_ALERT, log, "recode: compress: {why}");
            stop(ctx);
        }
        ERROR
    }

    /// The client gets no more of it.
    unsafe fn stop(ctx: *mut Ctx) {
        unsafe {
            let _ = guard::guard(|| worker::forget(ctx));
            (*ctx).state = State::Failed;
            (*ctx).encoder = None;
            (*ctx).share = None;
        }
    }

    /// Compresses and sends what is possible now.
    unsafe fn go(ctx: *mut Ctx) -> ngx_int_t {
        unsafe {
            let r = (*ctx).r;
            // Whether the filters after us have something to send of before.
            let mut ask = !(*ctx).busy.is_null();
            loop {
                if !(*ctx).full {
                    match guarded(r, "compress", || fill(&mut *ctx)) {
                        Some(Ok(())) => {}
                        Some(Err(why)) => return fail(ctx, why),
                        None => return fail(ctx, "stopped after a panic"),
                    }
                }
                if (*ctx).out.is_null() && !ask {
                    let waits = !(*ctx).busy.is_null() || (*ctx).state == State::Away;
                    return if waits { AGAIN } else { OK };
                }
                let rc = NEXT.body(r, (*ctx).out);
                if rc == ERROR {
                    // The client has left. Nothing to say about that.
                    stop(ctx);
                    return ERROR;
                }
                let ctx = &mut *ctx;
                ngx_chain_update_chains((*r).pool, &mut ctx.free, &mut ctx.busy, &mut ctx.out, tag());
                if ctx.state == State::Done {
                    return rc;
                }
                if ctx.full && ctx.free.is_null() {
                    return AGAIN;
                }
                ctx.full = false;
                ask = false;
            }
        }
    }

    /// Compresses until there is no input, no room, or a thread at work.
    unsafe fn fill(ctx: &mut Ctx) -> Result<(), &'static str> {
        unsafe {
            loop {
                if ctx.state != State::Going {
                    return Ok(());
                }
                if ctx.packed_at < ctx.packed.len() {
                    let Some(room) = room(ctx)? else { return Ok(()) };
                    let rest = &ctx.packed[ctx.packed_at..];
                    let n = rest.len().min(room.len());
                    ptr::copy_nonoverlapping(rest.as_ptr(), room.as_mut_ptr().cast(), n);
                    ctx.packed_at += n;
                    filled(ctx, n)?;
                    continue;
                }
                if ctx.then != Then::GoOn {
                    let then = core::mem::replace(&mut ctx.then, Then::GoOn);
                    mark(ctx, then)?;
                    continue;
                }
                let Some(link) = ctx.input.as_mut() else { return Ok(()) };
                if !ctx.amid && ctx.near == 0 && hand_over(ctx)? {
                    continue;
                }

                let b = &mut *link.buf;
                let data = in_memory(b);
                let then = then_of(b);
                if data.is_empty() && !ctx.amid {
                    match then {
                        Then::GoOn => {
                            pop(ctx);
                            continue;
                        }
                        Then::Flush if !ctx.dirty => {
                            pop(ctx);
                            mark(ctx, then)?;
                            continue;
                        }
                        _ => {}
                    }
                }
                let Some(room) = room(ctx)? else { return Ok(()) };
                let mut encoder = match ctx.encoder.take() {
                    Some(encoder) => encoder,
                    None => Encoder::new(&ctx.settings, ctx.len)?,
                };
                let mut rest = data;
                let (n, all) = encoder.step(&mut rest, then, room)?;
                ctx.encoder = Some(encoder);
                take(ctx, b, data.len() - rest.len());
                ctx.amid = !all;
                if all {
                    worked(ctx, then);
                    pop(ctx);
                }
                filled(ctx, n)?;
                if all {
                    mark(ctx, then)?;
                }
            }
        }
    }

    unsafe fn debug(ctx: &Ctx, what: &str) {
        unsafe {
            ngx_log_debug_mask!(DebugMask::Http, (*(*ctx.r).connection).log, "recode compress: {what}");
        }
    }

    fn then_of(b: &ngx_buf_t) -> Then {
        if b.last_buf() != 0 {
            Then::End
        } else if b.flush() != 0 {
            Then::Flush
        } else {
            Then::GoOn
        }
    }

    /// The first `n` bytes of a buffer are done with.
    unsafe fn take(ctx: &mut Ctx, b: &mut ngx_buf_t, n: usize) {
        ctx.bytes_in += n as u64;
        ctx.dirty |= n != 0;
        ctx.held += n;
        unsafe { b.pos = b.pos.add(n) };
        if b.in_file() != 0 && b.pos == b.last {
            b.file_pos = b.file_last;
        }
    }

    /// The encoder has got all that was held, and `then`. Returns how much of it
    /// that made it compress.
    fn worked(ctx: &mut Ctx, then: Then) -> usize {
        let work = ctx.settings.work(ctx.held, 0, then);
        ctx.held -= work;
        ctx.put_off = if then == Then::GoOn { ctx.put_off + work } else { 0 };
        work
    }

    /// The first buffer of the input is done with.
    unsafe fn pop(ctx: &mut Ctx) {
        unsafe {
            let link = ctx.input;
            ctx.input = (*link).next;
            ctx.near = ctx.near.saturating_sub(1);
            free_link(ctx, link);
        }
    }

    unsafe fn free_link(ctx: &Ctx, link: *mut ngx_chain_t) {
        unsafe {
            let pool = (*ctx.r).pool;
            (*link).next = (*pool).chain;
            (*pool).chain = link;
        }
    }

    /// Collects the start of a response, and gives to a thread what would take
    /// long. False: the input is for the encoder that is here.
    unsafe fn hand_over(ctx: &mut Ctx) -> Result<bool, &'static str> {
        unsafe {
            let (mut len, mut then, mut links) = (0, Then::GoOn, 0);
            let mut at = ctx.input;
            while then == Then::GoOn
                && let Some(link) = at.as_ref()
            {
                len += in_memory(&*link.buf).len();
                then = then_of(&*link.buf);
                at = link.next;
                links += 1;
            }

            let settings = ctx.settings;
            if ctx.encoder.is_none() && then == Then::GoOn {
                // As long as an expensive encoder would only collect it, too:
                // to set that up takes long, and its level is final.
                let enough = if !ctx.here && settings.cost(settings.block()) > LONG {
                    settings.needs(settings.block())
                } else if ctx.len.is_none() {
                    GATHER
                } else {
                    0
                };
                if ctx.held + len < enough {
                    let mut first = core::mem::take(&mut ctx.first);
                    first.reserve(len);
                    collect(ctx, &mut first, enough);
                    ctx.first = first;
                    return Ok(true);
                }
            }

            if ctx.encoder.is_none() && then == Then::End {
                // Also for the encoder, which may get this in more than one piece.
                ctx.len = Some((ctx.held + len) as u64);
            }
            if ctx.encoder.is_none() && ctx.share.is_none() {
                // This is the last moment: its level and window are final.
                ctx.share = Share::of(memory_limit(ctx.r), settings.memory(ctx.len));
                if ctx.share.is_none() {
                    debug(ctx, "no memory for more");
                    ctx.settings = settings.small();
                }
            }
            let settings = ctx.settings;
            let work = settings.work(ctx.held, len, then);
            let mut long = !ctx.here && settings.cost_of_next(work, ctx.put_off) > LONG;
            if long && ctx.encoder.is_none() && worker::is_busy() {
                debug(ctx, "threads are busy");
                ctx.settings = settings.cheap();
                ctx.here = true;
                long = false;
            }
            if !long && ctx.first.is_empty() {
                // All of them, or this would look at each again for each.
                ctx.near = links;
                return Ok(false);
            }

            let mut input = core::mem::take(&mut ctx.first);
            // With less, a thread would only collect a block of that size. That costs
            // nothing, and others would take it for idle.
            let most = settings.needs(PIECE);
            input.reserve(len.min(most.saturating_sub(input.len())));
            then = collect(ctx, &mut input, most);
            #[cfg(feature = "test-hooks")]
            let panic = crate::hooks::asked(ctx.r, "compress-thread");
            #[cfg(not(feature = "test-hooks"))]
            let panic = false;
            let put_off = ctx.put_off;
            let work = worked(ctx, then);
            let mut piece = Piece {
                encoder: ctx.encoder.take(),
                settings: ctx.settings,
                len: ctx.len,
                input,
                then,
                panic,
            };
            ctx.then = then;
            if long {
                match worker::submit(ctx, piece, ctx.settings.cost_of_next(work, put_off)) {
                    Ok(()) => {
                        ctx.state = State::Away;
                        debug(ctx, "to a thread");
                        return Ok(true);
                    }
                    // None could be started.
                    Err(Some(back)) => piece = back,
                    Err(None) => return Err("lost a piece"),
                }
                ctx.here = true;
            }
            match accept_packed(ctx, piece.run(&Default::default())) {
                None => Ok(true),
                Some(why) => {
                    ngx_log_error!(NGX_LOG_ALERT, (*(*ctx.r).connection).log, "recode: compress: {why}");
                    Err("failed on the worker")
                }
            }
        }
    }

    /// Copies input, up to the next flush or the end, or until there are `most`
    /// bytes. Whoever made it can go on then.
    unsafe fn collect(ctx: &mut Ctx, into: &mut Vec<u8>, most: usize) -> Then {
        unsafe {
            while into.len() < most
                && let Some(link) = ctx.input.as_mut()
            {
                let b = &mut *link.buf;
                let data = in_memory(b);
                let n = data.len().min(most - into.len());
                into.extend_from_slice(&data[..n]);
                take(ctx, b, n);
                if n == data.len() {
                    let then = then_of(b);
                    pop(ctx);
                    if then != Then::GoOn {
                        return then;
                    }
                }
            }
            Then::GoOn
        }
    }

    fn accept_packed(ctx: &mut Ctx, packed: Packed) -> Option<String> {
        match packed {
            Ok((encoder, packed)) => {
                ctx.encoder = Some(encoder);
                ctx.packed = packed;
                ctx.packed_at = 0;
                ctx.state = State::Going;
                None
            }
            Err(why) => {
                ctx.state = State::Failed;
                Some(why)
            }
        }
    }

    /// A thread is done with its piece.
    ///
    /// # Safety
    ///
    /// `ctx` must be there.
    pub unsafe fn take_back(ctx: *mut Ctx, packed: Packed) {
        unsafe {
            if let Some(why) = accept_packed(&mut *ctx, packed) {
                fail(ctx, &why);
            }
        }
    }

    /// Sends what [`take_back`] got, and lets nginx go on. `ctx` may be gone
    /// after that.
    ///
    /// # Safety
    ///
    /// Only from an event, not from inside a filter.
    pub unsafe fn go_on(ctx: *mut Ctx) {
        unsafe {
            let r = (*ctx).r;
            // By ourselves: with little to send, nginx's proxy would wait for
            // more from its server before it asks for output.
            if (*ctx).state == State::Failed || go(ctx) == ERROR {
                (*(*r).connection).set_error(1);
            }
            wake::resume(r);
        }
    }

    /// Where the encoder can write to. None: the client has to take something
    /// first.
    unsafe fn room<'a>(ctx: &mut Ctx) -> Result<Option<&'a mut [MaybeUninit<u8>]>, &'static str> {
        unsafe {
            let pool = (*ctx.r).pool;
            if ctx.filling.is_null() {
                let conf = loc_conf(ctx.r);
                let buffers = match ctx.settings.algorithm {
                    Algorithm::Zstd => conf.zstd.buffers,
                    Algorithm::Brotli => conf.brotli.buffers,
                };
                if let Some(link) = ctx.free.as_mut() {
                    ctx.filling = link.buf;
                    ctx.free = link.next;
                    free_link(ctx, link);
                    (*ctx.filling).set_flush(0);
                } else if ctx.made < buffers.num {
                    // What does not get smaller gets a little larger.
                    let most = ctx.len.map_or(u64::MAX, |len| len.saturating_add(len / 128 + 64));
                    let size = buffers.size.min(usize::try_from(most).unwrap_or(usize::MAX));
                    ctx.filling = ngx_create_temp_buf(pool, size);
                    if ctx.filling.is_null() {
                        return Err("no memory");
                    }
                    (*ctx.filling).tag = tag();
                    (*ctx.filling).set_recycled(1);
                    ctx.made += 1;
                } else {
                    ctx.full = true;
                    return Ok(None);
                }
            }
            let b = &*ctx.filling;
            Ok(Some(slice::from_raw_parts_mut(
                b.last.cast(),
                b.end.offset_from(b.last) as usize,
            )))
        }
    }

    /// `n` bytes were written to [`room`].
    unsafe fn filled(ctx: &mut Ctx, n: usize) -> Result<(), &'static str> {
        unsafe {
            ctx.bytes_out += n as u64;
            let b = &mut *ctx.filling;
            b.last = b.last.add(n);
            if b.last == b.end {
                push(ctx, ctx.filling)?;
                ctx.filling = ptr::null_mut();
            }
        }
        Ok(())
    }

    unsafe fn push(ctx: &mut Ctx, b: *mut ngx_buf_t) -> Result<(), &'static str> {
        unsafe {
            let link = ngx_alloc_chain_link((*ctx.r).pool);
            if link.is_null() {
                return Err("no memory");
            }
            (*link).buf = b;
            (*link).next = ptr::null_mut();
            append(&mut ctx.out, link);
        }
        Ok(())
    }

    /// All before a flush or the end is compressed.
    unsafe fn mark(ctx: &mut Ctx, then: Then) -> Result<(), &'static str> {
        if then == Then::GoOn {
            return Ok(());
        }
        unsafe {
            let mut b = ctx.filling;
            if !b.is_null() && (*b).last != (*b).pos {
                ctx.filling = ptr::null_mut();
            } else {
                // An empty one must not have memory.
                b = ngx_pcalloc((*ctx.r).pool, size_of::<ngx_buf_t>()).cast();
                if b.is_null() {
                    return Err("no memory");
                }
            }
            (*b).set_flush((then == Then::Flush).into());
            (*b).set_last_buf((then == Then::End).into());
            push(ctx, b)?;
            ctx.dirty = false;
            if then == Then::End {
                ctx.state = State::Done;
                ctx.encoder = None;
                ctx.share = None;
                ctx.packed = Vec::new();
            }
            if ctx.input.is_null() {
                let connection = &mut *(*ctx.r).connection;
                connection.set_buffered(connection.buffered() & !HELD);
            }
        }
        Ok(())
    }
}
