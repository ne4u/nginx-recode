//! What a worker process has of its own: the images that are on their way, and
//! who waits for them.

use core::cell::RefCell;
use core::ptr;
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use ngx::ffi::{
    NGX_LOG_ALERT, NGX_LOG_INFO, ngx_close_connection, ngx_connection_t, ngx_cycle_t, ngx_event_t, ngx_get_connection,
    ngx_handle_read_event, ngx_log_t, ngx_time,
};
use ngx::ngx_log_error;
use recode_image::Options;

use super::cache::{Cache, Found, Key};
use super::memory::Buffer;
use super::pool::{Outcome, Pool, Work};
use super::zone::ZoneLock;
use super::{Answer, Ctx, State};
use crate::guard;

/// Seconds until an image that took too long is tried again.
const LATER: u32 = 600;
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
    pool: Pool,
    cache: Option<Cache<ZoneLock>>,
    jobs: HashMap<Key, Job>,
    max_jobs: usize,
    last_id: u64,
    /// Those with an answer, on their way to be woken.
    woken: VecDeque<*mut Ctx>,
    connection: *mut ngx_connection_t,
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
        let log = (*cycle).log;
        let fd = libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC);
        if fd < 0 {
            return Err("eventfd() failed");
        }
        let connection = ngx_get_connection(fd, log);
        if connection.is_null() {
            libc::close(fd);
            return Err("no connection is left");
        }
        (*connection).log = log;
        let read = (*connection).read;
        (*read).handler = Some(on_done);
        (*read).log = log;
        if ngx_handle_read_event(read, 0) != 0 {
            ngx_close_connection(connection);
            return Err("cannot wait for events");
        }
        let notify = move || {
            let one = 1u64;
            // It can only fail when it was notified already.
            libc::write(fd, (&raw const one).cast(), size_of::<u64>());
        };
        WORKER.set(Some(Worker {
            pool: Pool::new(threads, notify),
            cache,
            jobs: HashMap::new(),
            max_jobs: threads + queue,
            last_id: 0,
            woken: VecDeque::new(),
            connection,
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
        // The threads that are left, if any, only write to it.
        unsafe { ngx_close_connection(worker.connection) };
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
            id,
            image: image.clone(),
            options,
            limit,
            panic,
        };
        if !w.pool.submit(work) {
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
    with(|w| w.woken.retain(|&c| !ptr::eq(c, ctx)));
}

/// Called by nginx when threads have finished something.
unsafe extern "C" fn on_done(ev: *mut ngx_event_t) {
    unsafe {
        let connection = (*ev).data.cast::<ngx_connection_t>();
        let mut count = 0u64;
        libc::read((*connection).fd, (&raw mut count).cast(), size_of::<u64>());

        if let Err(said) = guard::guard(|| with(|w| w.collect((*ev).log))) {
            // Those who wait have their timers.
            ngx_log_error!(NGX_LOG_ALERT, (*ev).log, "recode: webp done: {said}");
        }
        // One at a time: each may end others, that wait or are about to be woken.
        while let Some(ctx) = with(|w| w.woken.pop_front()).flatten() {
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
                Outcome::NotNow(why) => {
                    ngx_log_error!(NGX_LOG_INFO, log, "recode: image not converted: {why}");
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
                        Answer::Original => "SKIPPED",
                        Answer::Webp(_) if i == 0 => "CONVERTED",
                        Answer::Webp(_) => "SHARED",
                    };
                    (*ctx).state = State::Ready(answer.clone());
                    super::stop_timer(ctx);
                }
                self.woken.push_back(ctx);
            }
        }
    }
}

fn now() -> u32 {
    ngx_time() as u32
}
