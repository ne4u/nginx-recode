//! zstd and brotli, a piece at a time. Knows nothing of nginx.

use core::cell::Cell;
use core::mem::MaybeUninit;

use mbrotli::Quality;
use mzstd::{CompressionParams, Level, LongDistanceMatching, Strategy};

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
            (Algorithm::Brotli, ..=1) => self.brotli_window(None),
            (Algorithm::Brotli, 2..=3) => 14,
            (Algorithm::Brotli, 4..=8) => 16,
            (Algorithm::Brotli, _) => self.window.clamp(16, 18),
        }
    }

    /// How much input makes an encoder compress `len` bytes, which are whole
    /// blocks: brotli keeps a full one until it has seen that more follows.
    pub fn needs(&self, len: usize) -> usize {
        len + usize::from(self.algorithm == Algorithm::Brotli)
    }

    /// How much gets compressed at once when an encoder that has collected
    /// `held` bytes gets `len` more.
    pub fn work(&self, held: usize, len: usize, then: Then) -> usize {
        match then {
            Then::GoOn => (held + len).saturating_sub(self.needs(0)) / self.block() * self.block(),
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
            1_700, 2_700, 4_700, 5_300, 7_200, 13_000, 15_000, 16_000, 19_000, 23_000, 290_000, 650_000,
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
            Algorithm::Zstd => self.zstd_memory(len),
            Algorithm::Brotli => self.brotli_memory(len),
        }
    }

    /// Its tables, its window, and what it needs for a block.
    fn zstd_memory(&self, len: Option<u64>) -> usize {
        let Ok(level) = Level::try_from(self.level) else {
            return usize::MAX;
        };
        let (window, hint) = self.zstd_size(len);
        let params = CompressionParams::for_level(level, hint.into(), 0);
        let table = |log: Option<u32>| 4 << log.unwrap_or(0).min(window + 1);
        let chains = match params.strategy() {
            Some(Strategy::Fast) => 0,
            _ => table(params.chain_log()),
        };
        let parser = if self.level >= 13 { 600 << 10 } else { 0 };
        let block = 1 << window.min(17);
        table(params.hash_log()) + chains + parser + (1 << window) + 6 * block + (32 << 10)
    }

    /// Its window, and the length that it chooses its tables for.
    fn zstd_size(&self, len: Option<u64>) -> (u32, u32) {
        let window = window_for(self.window.min(ZSTD_WINDOW), 10, len);
        // Without any, its tables are for a window of 8 MB: 86 MB of them at
        // level 19.
        let hint = len.unwrap_or(1 << window).min(i32::MAX as u64);
        (window, hint as u32)
    }

    /// Fits what was measured with windows of 64 kB to 16 MB, and responses of
    /// 5 kB to 20 MB.
    fn brotli_memory(&self, len: Option<u64>) -> usize {
        let len = len.map_or(usize::MAX, |len| usize::try_from(len).unwrap_or(usize::MAX));
        let window = 1 << self.brotli_window(None);
        // What it keeps of the input, and has found in there.
        let input = len.min(2 * window) / 2 * 9;
        let start = len.min(64 << 10);
        let small = len <= start || window <= 64 << 10;
        let tables = match self.level {
            ..=0 => 50 << 10,
            1 => 640 << 10,
            2..=3 => 330 << 10,
            4..=8 if small => (640 << 10) + 11 * start,
            4 => 1_700 << 10,
            5 => 2_500 << 10,
            6 => 3_800 << 10,
            7 => 9_500 << 10,
            8 if len <= 128 << 10 => 4_000 << 10,
            8 => 17_600 << 10,
            9 if small => (1_900 << 10) + 8 * start,
            9 if len <= 128 << 10 => 4_600 << 10,
            9 if len <= 256 << 10 => 13_900 << 10,
            9 => 35_700 << 10,
            level => {
                let block = len.min(self.block()) * if level == 10 { 52 } else { 90 };
                (1 << 20) + block + 8 * len.min(window)
            }
        };
        tables + input
    }

    /// At levels 0 and 1, this is only how much it collects, and all of that
    /// would be compressed at once.
    fn brotli_window(&self, len: Option<u64>) -> u32 {
        let most = if self.level <= 1 {
            self.window.min(16)
        } else {
            self.window
        };
        window_for(most, 10, len)
    }

    /// The same, but with about as much memory as gzip takes.
    pub fn small(mut self) -> Self {
        self.level = self.level.min(match self.algorithm {
            Algorithm::Zstd => 1,
            Algorithm::Brotli => 0,
        });
        self.window = self.window.min(16);
        self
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
    Zstd(Zstd),
    Brotli(Box<mbrotli::EncoderSessionOwned>),
}

pub struct Encoder {
    inner: Inner,
}

pub type Failed = &'static str;

/// How much an encoder may hold that is kept for the next response.
const SPARE: usize = 5 << 20;

thread_local! {
    /// The last one that was done. Its memory would go back to the system, only
    /// to be fetched again page by page: up to half the time of a response.
    static LAST: Cell<Option<mzstd::Compressor>> = const { Cell::new(None) };
}

/// None only while it is dropped.
struct Zstd(Option<mzstd::EncoderSessionOwned>);

impl Drop for Zstd {
    fn drop(&mut self) {
        if let Some(session) = self.0.take()
            // Never one that has failed, or stopped halfway.
            && session.is_finished()
        {
            let done = session.into_compressor();
            if done.retained_bytes() <= SPARE {
                // An error: the thread is about to end.
                let _ = LAST.try_with(|last| last.set(Some(done)));
            }
        }
    }
}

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
        const SETTING: Failed = "zstd does not take a setting";
        let (window, hint) = settings.zstd_size(len);
        let config = mzstd::EncoderConfig::new()
            .with_level(Level::try_from(settings.level).map_err(|_| SETTING)?)
            .with_params(CompressionParams::default().with_window_log(window))
            // Not as the size itself, as it fails if that is wrong.
            .with_size_hint(Some(hint))
            // No level here has any use for it, and it has lost data before:
            // GHSA-5p53-vq4f-66pr.
            .with_long_distance_matching(LongDistanceMatching::Disabled);
        // It never gives memory back, and `memory` would not know of that. But it
        // grows a little when it is used again, and has to fit then, too.
        let most = settings.memory(len) / 2 * 3;
        let compressor = match LAST.take() {
            Some(mut last) if last.retained_bytes() <= most => last.reconfigure(config).map(|()| last),
            other => {
                LAST.set(other);
                mzstd::Compressor::new(config)
            }
        };
        let session = compressor
            .map_err(|_| SETTING)?
            .into_session(mzstd::InputSize::Unknown.into());
        Ok(Self {
            inner: Inner::Zstd(Zstd(Some(session))),
        })
    }

    fn brotli(settings: &Settings, len: Option<u64>) -> Result<Self, Failed> {
        const SETTING: Failed = "brotli does not take a setting";
        let level = u8::try_from(settings.level.max(0)).map_err(|_| SETTING)?;
        let config = mbrotli::EncoderConfig::new()
            .with_quality(Quality::try_from(level).map_err(|_| SETTING)?)
            .with_window(mbrotli::Window::standard(settings.brotli_window(len) as u8).map_err(|_| SETTING)?);
        // Like C's size hint: it chooses the tables, and may be wrong.
        let size = len.map_or(mbrotli::InputSize::Unknown, |len| {
            mbrotli::InputSize::Exact(len.min(BROTLI_HINT))
        });
        let session = mbrotli::Compressor::new(config)
            .map_err(|_| SETTING)?
            .into_session(size.into())
            .map_err(|_| "no memory for brotli")?;
        Ok(Self {
            inner: Inner::Brotli(Box::new(session)),
        })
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
        let (taken, written, finished, waits) = match &mut self.inner {
            Inner::Zstd(Zstd(session)) => {
                let session = session.as_mut().ok_or("zstd is gone")?;
                let how = match then {
                    Then::GoOn => mzstd::Operation::Continue,
                    Then::Flush => mzstd::Operation::Flush,
                    Then::End => mzstd::Operation::End,
                };
                let done = session.process_uninit(input, room, how).map_err(|_| "zstd failed")?;
                let status = done.status;
                (
                    done.consumed,
                    done.produced,
                    status == mzstd::EncoderStatus::Finished,
                    status == mzstd::EncoderStatus::NeedsInput,
                )
            }
            Inner::Brotli(session) => {
                let how = match then {
                    Then::GoOn => mbrotli::Operation::Process,
                    Then::Flush => mbrotli::Operation::Flush,
                    Then::End => mbrotli::Operation::Finish,
                };
                let done = session.process_uninit(input, room, how).map_err(|_| "brotli failed")?;
                let status = done.status;
                (
                    done.consumed,
                    done.produced,
                    status == mbrotli::EncoderStatus::Finished,
                    status == mbrotli::EncoderStatus::NeedsInput,
                )
            }
        };
        *input = &input[taken..];
        let all = match then {
            Then::End => finished,
            _ => input.is_empty() && waits,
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

/// The smallest window that has room for all of `len`, up to `most`.
fn window_for(most: u32, least: u32, len: Option<u64>) -> u32 {
    let needed = len.map_or(most, |len| u64::BITS - len.max(1).leading_zeros());
    needed.clamp(least, most.max(least))
}

#[cfg(test)]
mod tests {
    use core::ptr;
    use std::alloc::{GlobalAlloc, Layout, System};

    use brotlic_sys as br;
    use zstd_sys as zs;

    use super::*;

    thread_local! {
        /// Bytes that this thread holds, and the most it held.
        static HELD: Cell<(isize, isize)> = const { Cell::new((0, 0)) };
    }

    struct Counting;

    impl Counting {
        fn add(n: isize) {
            let (now, most) = HELD.get();
            HELD.set((now + n, most.max(now + n)));
        }
    }

    // SAFETY: all of it is the system's.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            Self::add(layout.size() as isize);
            unsafe { System.alloc(layout) }
        }
        unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
            Self::add(layout.size() as isize);
            unsafe { System.alloc_zeroed(layout) }
        }
        unsafe fn dealloc(&self, p: *mut u8, layout: Layout) {
            Self::add(-(layout.size() as isize));
            unsafe { System.dealloc(p, layout) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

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
            let data = text(5000);
            let mut out = Vec::with_capacity(10_000);
            let before = HELD.get().0;
            HELD.set((before, before));
            let mut e = Encoder::new(&s, len).unwrap();
            e.whole_step(&data, Then::GoOn, &mut out).unwrap();
            HELD.get().1 - before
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
            (Algorithm::Brotli, 1, 19),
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

    /// What a thread gets is work, and not only collected there.
    #[test]
    fn needs_no_more_than_that() {
        for s in all() {
            for len in [s.block(), 256 << 10] {
                assert_eq!(s.work(0, s.needs(len), Then::GoOn), len, "{s:?}");
                assert_eq!(s.work(0, s.needs(len) - 1, Then::GoOn), len - s.block(), "{s:?}");
            }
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
        let data = text(400_000);
        for s in all() {
            for len in [5000, 60_000, 100_000, data.len()] {
                let mut out = Vec::with_capacity(len + 10_000);
                LAST.take();
                let before = HELD.get().0;
                HELD.set((before, before));
                let mut e = Encoder::new(&s, Some(len as u64)).unwrap();
                // As much at once as the filter gets.
                for piece in data[..len].chunks(32 << 10) {
                    e.whole_step(piece, Then::GoOn, &mut out).unwrap();
                }
                e.whole_step(&[], Then::End, &mut out).unwrap();
                let really = (HELD.get().1 - before) as usize;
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

    /// The next response of that size gets it. But the memory of a large one must
    /// not stay with a small one, for which `memory` counts far less.
    #[test]
    fn a_spare_one_has_to_fit() {
        let data = text(600_000);
        let zstd = |level, window| Settings::new(Algorithm::Zstd, level, window);
        for (small, len) in [(zstd(3, 20), 5000), (zstd(1, 16), data.len())] {
            let mut out = Vec::with_capacity(data.len() * 2);
            LAST.take();
            let before = HELD.get().0;
            for turn in 0..8 {
                let mut large = Encoder::new(&zstd(6, 20), Some(data.len() as u64)).unwrap();
                assert!(LAST.take().is_none(), "not used again in turn {turn}");
                out.clear();
                large.whole_step(&data, Then::End, &mut out).unwrap();
                drop(large);
                assert!(HELD.get().0 - before > 2 << 20, "nothing was kept");
            }
            let mut e = Encoder::new(&small, Some(len as u64)).unwrap();
            e.whole_step(&data[..len], Then::GoOn, &mut out).unwrap();
            LAST.take();
            let (really, guess) = ((HELD.get().0 - before) as usize, small.memory(Some(len as u64)));
            assert!(really < 2 * guess, "{small:?} {len}: {guess}, {really}");
        }
    }

    /// From level 2 on, mbrotli does what Google's encoder does.
    #[test]
    fn the_same_as_google() {
        let data = text(300_000);
        for s in all().filter(|s| s.algorithm == Algorithm::Brotli && s.level >= 2) {
            for len in [1, 5000, 70_000, data.len()] {
                let mut ours = Vec::new();
                let mut e = Encoder::new(&s, Some(len as u64)).unwrap();
                e.whole_step(&data[..len], Then::End, &mut ours).unwrap();
                let mut theirs = vec![0u8; len + 1000];
                // SAFETY: both buffers have their real sizes.
                let n = unsafe {
                    let state = br::BrotliEncoderCreateInstance(None, None, ptr::null_mut());
                    for (what, value) in [
                        (br::BrotliEncoderParameter_BROTLI_PARAM_QUALITY, s.level as u32),
                        (
                            br::BrotliEncoderParameter_BROTLI_PARAM_LGWIN,
                            window_for(s.window, 10, Some(len as u64)),
                        ),
                        (br::BrotliEncoderParameter_BROTLI_PARAM_SIZE_HINT, len as u32),
                    ] {
                        assert_ne!(br::BrotliEncoderSetParameter(state, what, value), 0);
                    }
                    let (mut left, mut from) = (len, data.as_ptr());
                    let (mut room, mut to) = (theirs.len(), theirs.as_mut_ptr());
                    br::BrotliEncoderCompressStream(
                        state,
                        br::BrotliEncoderOperation_BROTLI_OPERATION_FINISH,
                        &mut left,
                        &mut from,
                        &mut room,
                        &mut to,
                        ptr::null_mut(),
                    );
                    assert_ne!(br::BrotliEncoderIsFinished(state), 0);
                    br::BrotliEncoderDestroyInstance(state);
                    theirs.len() - room
                };
                assert!(ours == theirs[..n], "{s:?} {len}: {} and {n}", ours.len());
            }
        }
    }

    /// The same, for all levels of zstd.
    #[test]
    fn the_same_as_facebook() {
        let data = text(300_000);
        for s in all().filter(|s| s.algorithm == Algorithm::Zstd) {
            for len in [1, 5000, 70_000, data.len()] {
                let mut ours = Vec::with_capacity(len + 10_000);
                let mut e = Encoder::new(&s, Some(len as u64)).unwrap();
                e.whole_step(&data[..len], Then::End, &mut ours).unwrap();
                let mut theirs = vec![0u8; len + 10_000];
                // SAFETY: both buffers have their real sizes.
                let n = unsafe {
                    let ctx = zs::ZSTD_createCCtx();
                    for (what, value) in [
                        (zs::ZSTD_cParameter::ZSTD_c_compressionLevel, s.level),
                        (
                            zs::ZSTD_cParameter::ZSTD_c_windowLog,
                            window_for(s.window, 10, Some(len as u64)) as i32,
                        ),
                        // ZSTD_c_srcSizeHint
                        (zs::ZSTD_cParameter::ZSTD_c_experimentalParam7, len as i32),
                    ] {
                        assert_eq!(zs::ZSTD_isError(zs::ZSTD_CCtx_setParameter(ctx, what, value)), 0);
                    }
                    let mut from = zs::ZSTD_inBuffer {
                        src: data.as_ptr().cast(),
                        size: len,
                        pos: 0,
                    };
                    let mut to = zs::ZSTD_outBuffer {
                        dst: theirs.as_mut_ptr().cast(),
                        size: theirs.len(),
                        pos: 0,
                    };
                    let how = zs::ZSTD_EndDirective::ZSTD_e_end;
                    assert_eq!(zs::ZSTD_compressStream2(ctx, &mut to, &mut from, how), 0);
                    zs::ZSTD_freeCCtx(ctx);
                    to.pos
                };
                assert!(ours == theirs[..n], "{s:?} {len}: {} and {n}", ours.len());
            }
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
