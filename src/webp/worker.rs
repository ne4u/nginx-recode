//! What a worker process has of its own: the images that are on their way, and
//! who waits for them.

use core::cell::RefCell;
use core::ptr;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use ngx::ffi::{NGX_LOG_ALERT, NGX_LOG_INFO, ngx_cycle_t, ngx_event_t, ngx_log_t, ngx_time};
use ngx::ngx_log_error;
use recode_image::Options;

use super::cache::{Cache, Found, Key};
use super::convert::{Outcome, Work};
use super::memory::Buffer;
use super::zone::ZoneLock;
use super::{Answer, Ctx, State};
use crate::guard;
use crate::pool::Pool;
use crate::wake::{Bell, Line};

/// Seconds until an image that took too long is tried again.
const LATER: u32 = 600;
/// How much less than the worker a thread gets of a busy processor.
const NICE: i32 = 10;
/// How long the end of a worker may wait for a conversion to stop.
const CLOSE: Duration = Duration::from_secs(3);

struct Job {
    id: u64,
    image: Arc<Buffer>,
    /// nginx's thread only, and until `forget` or `leave`.
    waiting: Vec<*mut Ctx>,
    /// Is finished also if nobody waits, for those who come later.
    keep: bool,
}

struct Worker {
    pool: Pool<Work>,
    cache: Option<Cache<ZoneLock>>,
    jobs: HashMap<Key, Job>,
    max_jobs: usize,
    last_id: u64,
    /// Those with an answer, on their way to be woken.
    woken: Line<Ctx>,
    bell: Bell,
}

thread_local! {
    static WORKER: RefCell<Option<Worker>> = const { RefCell::new(None) };
}

fn with<T>(f: impl FnOnce(&mut Worker) -> T) -> Option<T> {
    WORKER.with_borrow_mut(|w| w.as_mut().map(f))
}

pub enum Start {
    Answer(Answer, &'static str),
    /// Until `State::Ready`.
    Wait,
}

/// Sets up a worker.
///
/// # Safety
///
/// For nginx's `init_process`.
pub unsafe fn init(
    cycle: *mut ngx_cycle_t,
    threads: usize,
    queue: usize,
    cache: Option<Cache<ZoneLock>>,
) -> Result<(), &'static str> {
    unsafe {
        let (bell, ring) = Bell::new(cycle, on_done)?;
        WORKER.set(Some(Worker {
            pool: Pool::new("recode-webp", threads, NICE, ring),
            cache,
            jobs: HashMap::new(),
            max_jobs: threads + queue,
            last_id: 0,
            woken: Line::new(),
            bell,
        }));
        Ok(())
    }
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

/// Gets the answer for a whole image, or lets `ctx` wait for it. `None`: there
/// is no worker.
///
/// # Safety
///
/// `ctx` must be there until [`forget`].
pub unsafe fn start(ctx: *mut Ctx, key: Key, options: Options, limit: Duration, panic: bool) -> Option<Start> {
    let image = unsafe { (*ctx).image.clone() };
    with(|w| {
        if let Some(job) = w.jobs.get_mut(&key) {
            job.waiting.push(ctx);
            // Two copies are one too many.
            unsafe { (*ctx).image = job.image.clone() };
            return Start::Wait;
        }
        match w.cached(&key) {
            Some(Found::Webp(webp)) => {
                return Start::Answer(Answer::Webp(Arc::new(Buffer::from_vec(webp))), "HIT");
            }
            Some(Found::Original) => return Start::Answer(Answer::Original, "SKIPPED"),
            None => {}
        }
        if w.jobs.len() >= w.max_jobs {
            return Start::Answer(Answer::Original, "BUSY");
        }
        w.last_id += 1;
        let id = w.last_id;
        let work = Work {
            image: image.clone(),
            options,
            limit,
            panic,
        };
        if w.pool.submit(id, work).is_err() {
            return Start::Answer(Answer::Original, "BUSY");
        }
        w.jobs.insert(
            key,
            Job {
                id,
                image,
                waiting: vec![ctx],
                keep: false,
            },
        );
        Start::Wait
    })
}

/// `ctx` does not wait any longer. With `keep`, the image is converted all the
/// same.
pub fn leave(ctx: *mut Ctx, key: &Key, keep: bool) {
    with(|w| {
        let Some(job) = w.jobs.get_mut(key) else { return };
        job.waiting.retain(|&c| !ptr::eq(c, ctx));
        job.keep |= keep;
        if job.waiting.is_empty() && !job.keep {
            w.pool.cancel(job.id);
            w.jobs.remove(key);
        }
    });
}

/// `ctx` is about to go.
pub fn forget(ctx: *mut Ctx, key: &Key) {
    leave(ctx, key, false);
    with(|w| w.woken.remove(ctx));
}

/// Called by nginx when threads have finished something.
unsafe extern "C" fn on_done(ev: *mut ngx_event_t) {
    unsafe {
        Bell::quiet(ev);
        if let Err(said) = guard::guard(|| with(|w| w.collect((*ev).log))) {
            // Those who wait have their timers.
            ngx_log_error!(NGX_LOG_ALERT, (*ev).log, "recode: webp done: {said}");
        }
        // One at a time: each may end others, that wait or are about to be woken.
        while let Some(ctx) = with(|w| w.woken.next()).flatten() {
            super::wake(ctx);
        }
    }
}

impl Worker {
    fn cached(&self, key: &Key) -> Option<Found> {
        let cache = self.cache.as_ref()?;
        // It is damaged if this panics, and then starts anew.
        guard::guard(|| cache.get(key, now())).ok()?
    }

    fn keep(&self, key: &Key, webp: Option<&[u8]>, expires: u32) {
        if let Some(cache) = &self.cache {
            let _ = guard::guard(|| cache.put(key, webp, expires, now()));
        }
    }

    unsafe fn collect(&mut self, log: *mut ngx_log_t) {
        for (id, outcome) in self.pool.done() {
            // Else everybody has left.
            let Some(key) = self.jobs.iter().find(|(_, job)| job.id == id).map(|(key, _)| *key) else {
                continue;
            };
            let Some(job) = self.jobs.remove(&key) else { continue };
            let mut original = "SKIPPED";
            let answer = match outcome {
                Outcome::Webp(webp) => {
                    self.keep(&key, Some(&webp), 0);
                    Answer::Webp(Arc::new(webp))
                }
                Outcome::Never(why) => {
                    ngx_log_error!(NGX_LOG_INFO, log, "recode: image not converted: {why}");
                    self.keep(&key, None, 0);
                    Answer::Original
                }
                Outcome::TooLong => {
                    ngx_log_error!(NGX_LOG_INFO, log, "recode: image not converted: took too long");
                    self.keep(&key, None, now() + LATER);
                    // The time of who has waited from the start is up as well, and
                    // this can come before their timer.
                    original = "TIMEOUT";
                    Answer::Original
                }
                Outcome::NoMemory => {
                    ngx_log_error!(NGX_LOG_INFO, log, "recode: image not converted: out of memory");
                    self.keep(&key, None, now() + LATER);
                    Answer::Original
                }
                Outcome::Panicked(said) => {
                    ngx_log_error!(NGX_LOG_ALERT, log, "recode: webp convert: {said}");
                    self.keep(&key, None, now() + LATER);
                    Answer::Original
                }
            };
            for (i, ctx) in job.waiting.into_iter().enumerate() {
                unsafe {
                    (*ctx).status = match answer {
                        Answer::Original => original,
                        Answer::Webp(_) if i == 0 => "CONVERTED",
                        Answer::Webp(_) => "SHARED",
                    };
                    (*ctx).state = State::Ready(answer.clone());
                    super::stop_timer(ctx);
                }
                self.woken.push(ctx);
            }
        }
    }
}

fn now() -> u32 {
    ngx_time() as u32
}
