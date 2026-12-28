//! zstd and brotli, a piece at a time. Knows nothing of nginx.

use core::ffi::c_int;
use core::mem::MaybeUninit;
use core::ptr::{self, NonNull};

use brotlic_sys as br;
use zstd_sys as zs;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Algorithm {
    Zstd,
    Brotli,
}

impl Algorithm {
    /// Its name in Content-Encoding.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Brotli => "br",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Settings {
    pub algorithm: Algorithm,
    pub level: i32,
    /// How far back it may look, as a power of two.
    pub window: u32,
}

/// What brotli is told of the length, at most. From 1 MB on, levels 4 to 9 would
/// take tables of 4 MB and more, for a result that is 1% smaller.
const BROTLI_HINT: u64 = (1 << 20) - 1;

/// The largest window that a browser takes for zstd, RFC 9659.
pub const ZSTD_WINDOW: u32 = 23;

impl Settings {
    pub fn new(algorithm: Algorithm, level: i32, window: u32) -> Self {
        let level = match (algorithm, level) {
            // To zstd, that is its default. Here, a lower level has to be less work.
            (Algorithm::Zstd, 0) => 3,
            _ => level,
        };
        Self {
            algorithm,
            level,
            window,
        }
    }

    /// How much input an encoder collects before it compresses that, unless it
    /// is told to flush.
    pub fn block(&self) -> usize {
        1 << match (self.algorithm, self.level) {
            (Algorithm::Zstd, _) => self.window.min(17),
            (Algorithm::Brotli, ..=1) => 0,
            (Algorithm::Brotli, 2..=3) => 14,
            (Algorithm::Brotli, 4..=8) => 16,
            (Algorithm::Brotli, _) => self.window.clamp(16, 18),
        }
    }

    /// How much gets compressed at once when an encoder that has collected
    /// `held` bytes gets `len` more.
    pub fn work(&self, held: usize, len: usize, then: Then) -> usize {
        match then {
            Then::GoOn => (held + len) / self.block() * self.block(),
            _ => held + len,
        }
    }

    /// About how long it takes to compress `len` bytes, in nanoseconds.
    /// Measured on an Apple M3 Pro with 1.6 MB of JavaScript and JSON. It only has
    /// to tell what is for a thread, and a server may well take longer.
    pub fn cost(&self, len: usize) -> u64 {
        const ZSTD: [u64; 19] = [
            1_600, 2_100, 2_400, 2_400, 5_200, 7_400, 8_400, 11_000, 11_000, 13_000, 17_000, 17_000, 39_000, 39_000,
            53_000, 84_000, 95_000, 150_000, 150_000,
        ];
        const BROTLI: [u64; 12] = [
            1_700, 2_700, 4_700, 5_300, 7_200, 13_000, 15_000, 16_000, 19_000, 23_000, 360_000, 970_000,
        ];
        let (table, first) = match self.algorithm {
            Algorithm::Zstd => (&ZSTD[..], 1),
            Algorithm::Brotli => (&BROTLI[..], 0),
        };
        let at = usize::try_from(self.level - first).unwrap_or(0).min(table.len() - 1);
        len as u64 * table[at] / 1024
    }

    /// The same for the next `work` bytes of a response. From level 4 on, brotli
    /// puts a part of its work off until it has up to 1 MB, or must give all that
    /// it has got. `put_off` is how much it has compressed since then.
    pub fn cost_of_next(&self, work: usize, put_off: usize) -> u64 {
        let late = match self.algorithm {
            Algorithm::Brotli if self.level >= 4 && work != 0 => self.cost(put_off) / 4,
            _ => 0,
        };
        self.cost(work) + late
    }

    /// About how much memory an encoder takes for `len` bytes, or for any amount.
    pub fn memory(&self, len: Option<u64>) -> usize {
        match self.algorithm {
            // SAFETY: the parameters are our own, and freed here.
            Algorithm::Zstd => unsafe {
                let params = zs::ZSTD_createCCtxParams();
                if params.is_null() {
                    return usize::MAX;
                }
                for (what, value) in self.zstd_parameters(len) {
                    zs::ZSTD_CCtxParams_setParameter(params, what, value);
                }
                let size = zs::ZSTD_estimateCStreamSize_usingCCtxParams(params);
                zs::ZSTD_freeCCtxParams(params);
                if zs::ZSTD_isError(size) != 0 { usize::MAX } else { size }
            },
            Algorithm::Brotli => {
                let window = window_for(self.window, 10, len) as c_int;
                let most = len.map_or(BROTLI_HINT, |len| len.min(BROTLI_HINT));
                // SAFETY: it only calculates.
                let size = unsafe { br::BrotliEncoderEstimatePeakMemoryUsage(self.level, window, most as usize) };
                // From level 10 on, that has 200 MB for what takes about as much
                // as all the rest.
                if self.level < 10 {
                    size
                } else {
                    size.saturating_sub(200 << 20) * 2
                }
            }
        }
    }

    /// The same, but with no more memory than gzip takes.
    pub fn small(mut self) -> Self {
        self.level = self.level.min(1);
        self.window = self.window.min(16);
        self
    }

    fn zstd_parameters(&self, len: Option<u64>) -> [(zs::ZSTD_cParameter, c_int); 3] {
        let window = window_for(self.window.min(ZSTD_WINDOW), 10, len);
        // Not the size itself, as zstd fails if that is wrong. Without any, its
        // tables are for a window of 8 MB: 86 MB of them at level 19.
        let hint = len.unwrap_or(1 << window);
        [
            (zs::ZSTD_cParameter::ZSTD_c_compressionLevel, self.level),
            (zs::ZSTD_cParameter::ZSTD_c_windowLog, window as c_int),
            // ZSTD_c_srcSizeHint
            (
                zs::ZSTD_cParameter::ZSTD_c_experimentalParam7,
                c_int::try_from(hint).unwrap_or(c_int::MAX),
            ),
        ]
    }

    /// The same, but fast enough for any amount.
    pub fn cheap(mut self) -> Self {
        self.level = self.level.min(match self.algorithm {
            Algorithm::Zstd => 3,
            Algorithm::Brotli => 4,
        });
        self
    }
}

/// What to do after the input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Then {
    /// More is to come, and the encoder may wait for it.
    GoOn,
    /// The client needs all that there was so far.
    Flush,
    End,
}

enum Inner {
    Zstd(NonNull<zs::ZSTD_CCtx>),
    Brotli(NonNull<br::BrotliEncoderState>),
}

pub struct Encoder {
    inner: Inner,
}

// SAFETY: neither library ties its state to a thread.
unsafe impl Send for Encoder {}

pub type Failed = &'static str;

impl Encoder {
    /// `len`: how much there will be, if known. A wrong one costs memory or
    /// size, and nothing else.
    pub fn new(settings: &Settings, len: Option<u64>) -> Result<Self, Failed> {
        match settings.algorithm {
            Algorithm::Zstd => Self::zstd(settings, len),
            Algorithm::Brotli => Self::brotli(settings, len),
        }
    }

    fn zstd(settings: &Settings, len: Option<u64>) -> Result<Self, Failed> {
        // SAFETY: a context of our own, which `new` owns from here on.
        let ctx = NonNull::new(unsafe { zs::ZSTD_createCCtx() }).ok_or("no memory for zstd")?;
        let new = Self {
            inner: Inner::Zstd(ctx),
        };
        for (what, value) in settings.zstd_parameters(len) {
            // SAFETY: as above.
            let code = unsafe { zs::ZSTD_CCtx_setParameter(ctx.as_ptr(), what, value) };
            if unsafe { zs::ZSTD_isError(code) } != 0 {
                return Err("zstd does not take a setting");
            }
        }
        Ok(new)
    }

    fn brotli(settings: &Settings, len: Option<u64>) -> Result<Self, Failed> {
        // SAFETY: an instance of our own, which `new` owns from here on. Without
        // functions for memory, it uses malloc().
        let state = NonNull::new(unsafe { br::BrotliEncoderCreateInstance(None, None, ptr::null_mut()) })
            .ok_or("no memory for brotli")?;
        let new = Self {
            inner: Inner::Brotli(state),
        };
        let window = window_for(settings.window, 10, len);
        for (what, value) in [
            (
                br::BrotliEncoderParameter_BROTLI_PARAM_QUALITY,
                settings.level.max(0) as u32,
            ),
            (br::BrotliEncoderParameter_BROTLI_PARAM_LGWIN, window),
            (
                br::BrotliEncoderParameter_BROTLI_PARAM_SIZE_HINT,
                len.unwrap_or(0).min(BROTLI_HINT) as u32,
            ),
        ] {
            // SAFETY: as above.
            if unsafe { br::BrotliEncoderSetParameter(state.as_ptr(), what, value) } == 0 {
                return Err("brotli does not take a setting");
            }
        }
        Ok(new)
    }

    /// Takes from the front of `input`, and writes to `room`. Returns how much
    /// that was, and whether it was all. If not, call it again with more room,
    /// the rest of `input`, and the same `then`.
    pub fn step(
        &mut self,
        input: &mut &[u8],
        then: Then,
        room: &mut [MaybeUninit<u8>],
    ) -> Result<(usize, bool), Failed> {
        let (space, start) = (room.len(), room.as_mut_ptr().cast::<u8>());
        let written;
        let all = match self.inner {
            Inner::Zstd(ctx) => {
                let mut from = zs::ZSTD_inBuffer {
                    src: input.as_ptr().cast(),
                    size: input.len(),
                    pos: 0,
                };
                let mut to = zs::ZSTD_outBuffer {
                    dst: start.cast(),
                    size: space,
                    pos: 0,
                };
                let how = match then {
                    Then::GoOn => zs::ZSTD_EndDirective::ZSTD_e_continue,
                    Then::Flush => zs::ZSTD_EndDirective::ZSTD_e_flush,
                    Then::End => zs::ZSTD_EndDirective::ZSTD_e_end,
                };
                // SAFETY: both buffers are ours, with their real sizes.
                let left = unsafe { zs::ZSTD_compressStream2(ctx.as_ptr(), &mut to, &mut from, how) };
                if unsafe { zs::ZSTD_isError(left) } != 0 {
                    return Err("zstd failed");
                }
                *input = &input[from.pos..];
                written = to.pos;
                match then {
                    // It may have more to give.
                    Then::GoOn => input.is_empty() && written < space,
                    _ => left == 0,
                }
            }
            Inner::Brotli(state) => {
                let (mut from, mut left) = (input.as_ptr(), input.len());
                let (mut to, mut space_left) = (start, space);
                let how = match then {
                    Then::GoOn => br::BrotliEncoderOperation_BROTLI_OPERATION_PROCESS,
                    Then::Flush => br::BrotliEncoderOperation_BROTLI_OPERATION_FLUSH,
                    Then::End => br::BrotliEncoderOperation_BROTLI_OPERATION_FINISH,
                };
                let state = state.as_ptr();
                // SAFETY: as above.
                let fine = unsafe {
                    br::BrotliEncoderCompressStream(
                        state,
                        how,
                        &mut left,
                        &mut from,
                        &mut space_left,
                        &mut to,
                        ptr::null_mut(),
                    )
                };
                if fine == 0 {
                    return Err("brotli failed");
                }
                *input = &input[input.len() - left..];
                written = space - space_left;
                // SAFETY: as above.
                let more = unsafe { br::BrotliEncoderHasMoreOutput(state) } != 0;
                match then {
                    Then::End => unsafe { br::BrotliEncoderIsFinished(state) != 0 },
                    _ => input.is_empty() && !more,
                }
            }
        };
        Ok((written, all))
    }

    /// All of `input` at once, for a thread.
    pub fn whole_step(&mut self, mut input: &[u8], then: Then, out: &mut Vec<u8>) -> Result<(), Failed> {
        out.reserve(input.len() / 3 + 1024);
        loop {
            let (written, all) = self.step(&mut input, then, out.spare_capacity_mut())?;
            // SAFETY: the library has written that many bytes.
            unsafe { out.set_len(out.len() + written) };
            if all {
                return Ok(());
            }
            if out.capacity() - out.len() < 1024 {
                out.reserve(16 << 10);
            }
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: nobody else has them.
        unsafe {
            match self.inner {
                Inner::Zstd(ctx) => {
                    zs::ZSTD_freeCCtx(ctx.as_ptr());
                }
                Inner::Brotli(state) => br::BrotliEncoderDestroyInstance(state.as_ptr()),
            }
        }
    }
}

/// The smallest window that has room for all of `len`, up to `most`.
fn window_for(most: u32, least: u32, len: Option<u64>) -> u32 {
    let needed = len.map_or(most, |len| u64::BITS - len.max(1).leading_zeros());
    needed.clamp(least, most.max(least))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Something like a page: words that repeat, and numbers that do not.
    fn text(len: usize) -> Vec<u8> {
        let mut seed = 1u32;
        let mut text = Vec::with_capacity(len + 40);
        while text.len() < len {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            text.extend(format!("<li class=\"item-{}\">{seed:x}</li>\n", seed >> 16 & 63).bytes());
        }
        text.truncate(len);
        text
    }

    fn unpack(algorithm: Algorithm, packed: &[u8], len: usize) -> Vec<u8> {
        let mut out = vec![0; len + 1];
        let n = match algorithm {
            // SAFETY: both get buffers with their real sizes.
            Algorithm::Zstd => unsafe {
                let ctx = zs::ZSTD_createDCtx();
                let mut to = zs::ZSTD_outBuffer {
                    dst: out.as_mut_ptr().cast(),
                    size: out.len(),
                    pos: 0,
                };
                let mut from = zs::ZSTD_inBuffer {
                    src: packed.as_ptr().cast(),
                    size: packed.len(),
                    pos: 0,
                };
                // As browsers do it, with a limit for the window.
                zs::ZSTD_DCtx_setParameter(ctx, zs::ZSTD_dParameter::ZSTD_d_windowLogMax, ZSTD_WINDOW as i32);
                let left = zs::ZSTD_decompressStream(ctx, &mut to, &mut from);
                zs::ZSTD_freeDCtx(ctx);
                assert_eq!((left, from.pos), (0, packed.len()), "not one whole frame");
                to.pos
            },
            Algorithm::Brotli => unsafe {
                let mut n = out.len();
                let how = br::BrotliDecoderDecompress(packed.len(), packed.as_ptr(), &mut n, out.as_mut_ptr());
                assert_eq!(how, br::BrotliDecoderResult_BROTLI_DECODER_RESULT_SUCCESS);
                n
            },
        };
        out.truncate(n);
        out
    }

    fn all() -> impl Iterator<Item = Settings> {
        let of = |algorithm, window| {
            move |level| Settings {
                algorithm,
                level,
                window,
            }
        };
        [-5, 1, 2, 3, 6, 9, 13, 19, 22]
            .into_iter()
            .map(of(Algorithm::Zstd, 20))
            .chain((0..=11).map(of(Algorithm::Brotli, 19)))
    }

    #[test]
    fn whole() {
        for s in all() {
            for len in [0, 1, 100, 5000, 300_000] {
                let data = text(len);
                for told in [None, Some(len as u64), Some(7), Some(1 << 40)] {
                    let mut out = Vec::new();
                    let mut e = Encoder::new(&s, told).unwrap();
                    e.whole_step(&data, Then::End, &mut out).unwrap();
                    assert!(unpack(s.algorithm, &out, len) == data, "{s:?} {len} {told:?}");
                    assert!(out.len() < len / 2 + 100, "{s:?} {len}: {}", out.len());
                }
            }
        }
    }

    /// In pieces, with flushes, and with little room.
    #[test]
    fn pieces() {
        let data = text(150_000);
        for (n, s) in all().enumerate() {
            let (mut e, mut out, mut at) = (Encoder::new(&s, None).unwrap(), Vec::new(), 0);
            let mut turn = n;
            while at < data.len() {
                let end = data.len().min(at + [1, 700, 20_000, 0, 65_536][turn % 5]);
                let then = match turn % 3 {
                    _ if end == data.len() => Then::End,
                    0 => Then::Flush,
                    _ => Then::GoOn,
                };
                let mut input = &data[at..end];
                loop {
                    let mut room = [MaybeUninit::uninit(); 333];
                    let (n, all) = e.step(&mut input, then, &mut room).unwrap();
                    // SAFETY: that many were written.
                    out.extend(room[..n].iter().map(|b| unsafe { b.assume_init() }));
                    if all {
                        break;
                    }
                    assert!(n == room.len() || !input.is_empty() || n != 0, "{s:?} gets nowhere");
                }
                assert!(input.is_empty());
                (at, turn) = (end, turn + 1);
            }
            assert!(unpack(s.algorithm, &out, data.len()) == data, "{s:?}");
        }
    }

    /// After a flush, a client can read all that there was.
    #[test]
    fn flushes() {
        let data = text(10_000);
        for s in all() {
            let (mut e, mut out) = (Encoder::new(&s, None).unwrap(), Vec::new());
            e.whole_step(&data, Then::Flush, &mut out).unwrap();
            let mut got = vec![0; 20_000];
            // SAFETY: both get buffers with their real sizes.
            let n = unsafe {
                match s.algorithm {
                    Algorithm::Zstd => {
                        let ctx = zs::ZSTD_createDCtx();
                        let mut to = zs::ZSTD_outBuffer {
                            dst: got.as_mut_ptr().cast(),
                            size: got.len(),
                            pos: 0,
                        };
                        let mut from = zs::ZSTD_inBuffer {
                            src: out.as_ptr().cast(),
                            size: out.len(),
                            pos: 0,
                        };
                        while from.pos < from.size {
                            assert_eq!(zs::ZSTD_isError(zs::ZSTD_decompressStream(ctx, &mut to, &mut from)), 0);
                        }
                        zs::ZSTD_freeDCtx(ctx);
                        to.pos
                    }
                    Algorithm::Brotli => {
                        let state = br::BrotliDecoderCreateInstance(None, None, ptr::null_mut());
                        let (mut left, mut from) = (out.len(), out.as_ptr());
                        let (mut room, mut to) = (got.len(), got.as_mut_ptr());
                        br::BrotliDecoderDecompressStream(
                            state,
                            &mut left,
                            &mut from,
                            &mut room,
                            &mut to,
                            ptr::null_mut(),
                        );
                        br::BrotliDecoderDestroyInstance(state);
                        got.len() - room
                    }
                }
            };
            assert!(got[..n] == data, "{s:?}: {n}");
        }
    }

    /// Small responses are most of them, and each has an encoder of its own.
    #[test]
    fn memory_goes_by_the_length() {
        let held = |level, len: Option<u64>| {
            let s = Settings {
                algorithm: Algorithm::Zstd,
                level,
                window: 20,
            };
            let mut e = Encoder::new(&s, len).unwrap();
            e.whole_step(&text(5000), Then::GoOn, &mut Vec::new()).unwrap();
            let Inner::Zstd(ctx) = e.inner else { unreachable!() };
            // SAFETY: it is ours.
            unsafe { zs::ZSTD_sizeof_CCtx(ctx.as_ptr()) }
        };
        assert!(held(3, Some(5000)) < 200 << 10, "{}", held(3, Some(5000)));
        assert!(held(3, None) < 3 << 20, "{}", held(3, None));
        assert!(held(19, None) < 32 << 20, "{}", held(19, None));
    }

    #[test]
    fn windows() {
        for (most, len, want) in [
            (20, None, 20),
            (20, Some(0), 10),
            (20, Some(1023), 10),
            (20, Some(1024), 11),
            (20, Some(100_000), 17),
            (20, Some(1 << 40), 20),
            (15, Some(100_000), 15),
        ] {
            assert_eq!(window_for(most, 10, len), want, "{most} {len:?}");
        }
    }

    /// The time goes where `work` says, and nowhere else.
    #[test]
    fn works_a_block_at_a_time() {
        let data = text(600_000);
        for (algorithm, level, window) in [
            (Algorithm::Zstd, 19, 20),
            (Algorithm::Zstd, 19, 15),
            (Algorithm::Brotli, 9, 19),
            (Algorithm::Brotli, 11, 19),
            (Algorithm::Brotli, 11, 17),
        ] {
            let s = Settings {
                algorithm,
                level,
                window,
            };
            let (mut e, mut held) = (Encoder::new(&s, None).unwrap(), 0);
            let (mut idle, mut idle_bytes, mut busy, mut busy_bytes) = (0, 0, 0, 0);
            for (i, piece) in data.chunks(10_000).enumerate() {
                let then = if i % 13 == 12 { Then::Flush } else { Then::GoOn };
                let work = s.work(held, piece.len(), then);
                let start = std::time::Instant::now();
                e.whole_step(piece, then, &mut Vec::new()).unwrap();
                let took = start.elapsed().as_nanos();
                if work == 0 {
                    (idle, idle_bytes) = (idle + took, idle_bytes + piece.len());
                } else {
                    (busy, busy_bytes) = (busy + took, busy_bytes + work);
                }
                held = held + piece.len() - work;
            }
            assert!(
                idle * 20 < busy,
                "{s:?}: {idle} ns for {idle_bytes}, {busy} ns for {busy_bytes}"
            );
        }
    }

    /// Nothing may be guessed as short that is long: the last piece of a response
    /// can have the work of all that came before it.
    #[test]
    fn what_is_put_off() {
        let data = text(1_000_000);
        for (level, len) in [(4, 600_000), (5, 150_000), (6, 600_000), (6, data.len()), (9, 600_000)] {
            let s = Settings {
                algorithm: Algorithm::Brotli,
                level,
                window: 19,
            };
            let chunks = len.div_ceil(32 << 10);
            let mut steps = vec![(f64::MAX, 0.); chunks];
            // The best of some, as other tests want the processor, too.
            for _ in 0..4 {
                let (mut e, mut held, mut put_off) = (Encoder::new(&s, Some(len as u64)).unwrap(), 0, 0);
                for (piece, step) in data[..len].chunks(32 << 10).zip(&mut steps) {
                    let last = piece.as_ptr_range().end == data[..len].as_ptr_range().end;
                    let then = if last { Then::End } else { Then::GoOn };
                    let work = s.work(held, piece.len(), then);
                    let start = std::time::Instant::now();
                    e.whole_step(piece, then, &mut Vec::new()).unwrap();
                    step.0 = start.elapsed().as_secs_f64().min(step.0);
                    step.1 = s.cost_of_next(work, put_off) as f64;
                    (held, put_off) = (held + piece.len() - work, put_off + work);
                }
            }
            let (took, guess) = steps.iter().fold((0., 0.), |(t, g), s| (t + s.0, g + s.1));
            for (i, step) in steps.iter().enumerate() {
                let (took, guess) = (step.0 / took, step.1 / guess);
                assert!(
                    took < 4. * guess + 0.05,
                    "{s:?} {len}, step {i} of {chunks}: {took:.3}, not {guess:.3}"
                );
            }
        }
    }

    #[test]
    fn memory_is_about_right() {
        use core::ffi::c_void;
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        static NOW: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        extern "C" fn get(_: *mut c_void, n: usize) -> *mut c_void {
            MOST.fetch_max(NOW.fetch_add(n, Relaxed) + n, Relaxed);
            // SAFETY: room for the size before what brotli gets.
            unsafe {
                let p = libc::malloc(n + 16).cast::<usize>();
                p.write(n);
                p.add(2).cast()
            }
        }
        extern "C" fn put(_: *mut c_void, p: *mut c_void) {
            // SAFETY: it is from `get`.
            unsafe {
                if let Some(p) = NonNull::new(p.cast::<usize>()) {
                    NOW.fetch_sub(p.sub(2).read(), Relaxed);
                    libc::free(p.sub(2).as_ptr().cast());
                }
            }
        }
        let data = text(400_000);
        for s in all().chain(all().filter(|s| s.level > 1).map(Settings::small).take(1)) {
            for len in [5000, 60_000, data.len()] {
                let mut e = Encoder::new(&s, Some(len as u64)).unwrap();
                if let Inner::Brotli(_) = e.inner {
                    // SAFETY: as in `brotli`, with functions that count.
                    unsafe {
                        let state = br::BrotliEncoderCreateInstance(Some(get), Some(put), ptr::null_mut());
                        for (what, value) in [
                            (br::BrotliEncoderParameter_BROTLI_PARAM_QUALITY, s.level as u32),
                            (
                                br::BrotliEncoderParameter_BROTLI_PARAM_LGWIN,
                                window_for(s.window, 10, Some(len as u64)),
                            ),
                            (
                                br::BrotliEncoderParameter_BROTLI_PARAM_SIZE_HINT,
                                (len as u64).min(BROTLI_HINT) as u32,
                            ),
                        ] {
                            br::BrotliEncoderSetParameter(state, what, value);
                        }
                        e = Encoder {
                            inner: Inner::Brotli(NonNull::new(state).unwrap()),
                        };
                    }
                }
                // As much at once as the filter gets.
                for piece in data[..len].chunks(32 << 10) {
                    e.whole_step(piece, Then::GoOn, &mut Vec::new()).unwrap();
                }
                e.whole_step(&[], Then::End, &mut Vec::new()).unwrap();
                let really = match e.inner {
                    // SAFETY: it is ours.
                    Inner::Zstd(ctx) => unsafe { zs::ZSTD_sizeof_CCtx(ctx.as_ptr()) },
                    Inner::Brotli(_) => MOST.swap(0, Relaxed),
                };
                drop(e);
                let guess = s.memory(Some(len as u64));
                // Too much is better than not enough.
                assert!(
                    really < 2 * guess + (400 << 10) && guess < 4 * really + (400 << 10),
                    "{s:?} {len}: {guess}, {really}"
                );
                assert!(
                    guess <= s.memory(None) * 5 / 4,
                    "{s:?} {len}: {guess} of {}",
                    s.memory(None)
                );
            }
            assert!(s.small().memory(None) < 700 << 10, "{s:?}: {}", s.small().memory(None));
        }
    }

    #[test]
    fn zero_is_the_default_of_zstd() {
        let zero = Settings::new(Algorithm::Zstd, 0, 20);
        assert_eq!(zero, Settings::new(Algorithm::Zstd, 3, 20));
        assert_eq!(zero.small().level, 1);
        assert_eq!(Settings::new(Algorithm::Brotli, 0, 19).level, 0);
    }

    #[test]
    fn cheap_is_cheap() {
        for s in all() {
            assert!(s.cheap().cost(64 << 10) < 500_000 && s.cheap().level <= s.level);
        }
    }
}
