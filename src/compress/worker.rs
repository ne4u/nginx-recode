//! What a worker process has of its own: its threads, and which responses wait
//! for them.

use core::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use ngx::ffi::{NGX_LOG_ALERT, ngx_cycle_t, ngx_event_t};
use ngx::ngx_log_error;

use super::Ctx;
use super::encoder::{Encoder, Settings, Then};
use crate::guard;
use crate::pool::{Job, Pool};
use crate::wake::{Bell, Line};

/// How much less than the worker a thread gets of a busy processor. Less than
/// for images: here the response is on its way already.
const NICE: i32 = 5;
/// How much work may wait for each thread, in nanoseconds. With more, new
/// responses are compressed less, and at once.
const BACKLOG: u64 = 100_000_000;
/// How long the end of a worker may wait for its threads.
const CLOSE: Duration = Duration::from_secs(3);

/// A piece of a response.
pub struct Piece {
    /// None: it is the first one.
    pub encoder: Option<Encoder>,
    pub settings: Settings,
    /// Of the whole response, if known.
    pub len: Option<u64>,
    pub input: Vec<u8>,
    pub then: Then,
    /// To panic instead, for the tests.
    pub panic: bool,
}

/// The encoder for the next piece, and what this one became.
pub type Packed = Result<(Encoder, Vec<u8>), String>;

impl Job for Piece {
    type Done = Packed;

    fn run(self, _stop: &Arc<AtomicBool>) -> Packed {
        guard::guard(|| {
            assert!(!self.panic, "asked to, in compress-thread");
            let mut encoder = match self.encoder {
                Some(encoder) => encoder,
                None => Encoder::new(&self.settings, self.len)?,
            };
            let mut out = Vec::new();
            encoder.whole_step(&self.input, self.then, &mut out)?;
            Ok((encoder, out))
        })
        .and_then(|result| result.map_err(str::to_owned))
    }
}

struct Worker {
    pool: Pool<Piece>,
    threads: u64,
    /// Those with a piece at a thread, and what it costs. nginx's thread only,
    /// and until `forget`.
    away: HashMap<u64, (*mut Ctx, u64)>,
    backlog: u64,
    last_id: u64,
    /// Those whose piece is back, on their way to be resumed.
    back: Line<Ctx>,
    bell: Bell,
}

thread_local! {
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
    /// What all encoders of this worker take, about. nginx's thread only.
    static HELD: Cell<usize> = const { Cell::new(0) };
}

/// A part of `compress_memory`, until it is dropped.
pub struct Share(usize);

impl Share {
    /// None: there is not as much left of `limit`.
    pub fn of(limit: usize, size: usize) -> Option<Self> {
        let held = HELD.get().checked_add(size).filter(|&held| held <= limit)?;
        HELD.set(held);
        Some(Self(size))
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        HELD.set(HELD.get() - self.0);
    }
}

fn with<T>(f: impl FnOnce(&mut Worker) -> T) -> Option<T> {
    WORKER.with_borrow_mut(|w| w.as_mut().map(f))
}

/// # Safety
///
/// For nginx's `init_process`.
pub unsafe fn init(cycle: *mut ngx_cycle_t, threads: usize) -> Result<(), &'static str> {
    let (bell, ring) = unsafe { Bell::new(cycle, on_done)? };
    WORKER.set(Some(Worker {
        pool: Pool::new("recode-text", threads, NICE, ring),
        threads: threads as u64,
        away: HashMap::new(),
        backlog: 0,
        last_id: 0,
        back: Line::new(),
        bell,
    }));
    Ok(())
}

/// # Safety
///
/// For nginx's `exit_process`.
pub unsafe fn exit() {
    if let Some(mut worker) = WORKER.take() {
        worker.pool.close(CLOSE);
        unsafe { worker.bell.close() };
    }
}

/// Whether there are threads at all.
pub fn is_there() -> bool {
    with(|_| ()).is_some()
}

/// Whether new work would have to wait for long.
pub fn is_busy() -> bool {
    with(|w| w.backlog > BACKLOG * w.threads).unwrap_or(true)
}

/// Has a thread compress it: `super::take_back` gets the result. Without a
/// thread, the piece comes back.
///
/// `ctx` must be there until [`forget`].
pub fn submit(ctx: *mut Ctx, piece: Piece, cost: u64) -> Result<(), Option<Piece>> {
    let mut piece = Some(piece);
    with(|w| {
        w.last_id += 1;
        let id = w.last_id;
        w.pool.submit(id, piece.take()?).map_err(|p| piece = Some(p)).ok()?;
        w.away.insert(id, (ctx, cost));
        w.backlog += cost;
        Some(())
    })
    .flatten()
    .ok_or(piece)
}

/// `ctx` is about to go, or wants no more results. This looks for its address,
/// so that nobody has to remember whether a thread has something of it: a result
/// for one that is gone would end up in the memory of another.
pub fn forget(ctx: *mut Ctx) {
    with(|w| {
        for (id, (_, cost)) in w.away.extract_if(|_, (whose, _)| *whose == ctx) {
            w.backlog -= cost;
            w.pool.cancel(id);
        }
        w.back.remove(ctx);
    });
}

/// Called by nginx when threads have finished something.
unsafe extern "C" fn on_done(ev: *mut ngx_event_t) {
    unsafe {
        Bell::quiet(ev);
        let collected = guard::guard(|| {
            let done = with(|w| {
                let mut done = Vec::new();
                for (id, packed) in w.pool.done() {
                    // Else the client has left.
                    let Some((ctx, cost)) = w.away.remove(&id) else {
                        continue;
                    };
                    w.backlog -= cost;
                    done.push((ctx, packed));
                }
                done
            });
            // That changes our state, too, if one has failed.
            for (ctx, packed) in done.unwrap_or_default() {
                super::take_back(ctx, packed);
                with(|w| w.back.push(ctx));
            }
        });
        if let Err(said) = collected {
            ngx_log_error!(NGX_LOG_ALERT, (*ev).log, "recode: compress done: {said}");
        }
        // One at a time: each may end others that are in this line.
        while let Some(ctx) = with(|w| w.back.next()).flatten() {
            super::go_on(ctx);
        }
    }
}
