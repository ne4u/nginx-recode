//! The threads that convert, beside the one that serves all connections of a
//! worker.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Builder, JoinHandle, sleep};
use std::time::{Duration, Instant};

use recode_image::{Fail, Options, Stop, convert};

use super::memory::Buffer;
use crate::guard;

/// How much less than the worker a thread gets of a busy processor.
const NICE: i32 = 10;

pub struct Work {
    pub id: u64,
    pub image: Arc<Buffer>,
    pub options: Options,
    /// How long it may take, once it has begun.
    pub limit: Duration,
    /// To panic instead, for the tests.
    pub panic: bool,
}

pub enum Outcome {
    Webp(Buffer),
    /// This image will never do.
    Never(String),
    /// Not now: it took too long, or there was no memory.
    NotNow(&'static str),
    Panicked(String),
}

#[derive(Default)]
struct Queue {
    waiting: VecDeque<(Work, Arc<AtomicBool>)>,
    running: Vec<(u64, Arc<AtomicBool>)>,
    done: Vec<(u64, Outcome)>,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    more: Condvar,
    /// Called on a thread of the pool when something is done.
    notify: Box<dyn Fn() + Send + Sync>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    threads: Vec<JoinHandle<()>>,
    max: usize,
}

impl Pool {
    /// Starts no thread before there is work for it.
    pub fn new(max: usize, notify: impl Fn() + Send + Sync + 'static) -> Self {
        let shared = Shared {
            queue: Mutex::default(),
            more: Condvar::new(),
            notify: Box::new(notify),
        };
        Self {
            shared: Arc::new(shared),
            threads: Vec::new(),
            max,
        }
    }

    /// False if there is no thread to do it.
    pub fn submit(&mut self, work: Work) -> bool {
        let mut queue = self.shared.lock();
        queue.waiting.push_back((work, Arc::default()));
        let wanted = (queue.waiting.len() + queue.running.len()).min(self.max);
        drop(queue);
        if self.threads.len() < wanted {
            match self.start() {
                Ok(thread) => self.threads.push(thread),
                Err(_) if self.threads.is_empty() => {
                    self.shared.lock().waiting.clear();
                    return false;
                }
                Err(_) => {}
            }
        }
        self.shared.more.notify_one();
        true
    }

    /// Nobody wants it any more.
    pub fn cancel(&self, id: u64) {
        let mut queue = self.shared.lock();
        queue.waiting.retain(|(work, _)| work.id != id);
        if let Some((_, stop)) = queue.running.iter().find(|(running, _)| *running == id) {
            stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn done(&self) -> Vec<(u64, Outcome)> {
        core::mem::take(&mut self.shared.lock().done)
    }

    /// Stops them all. Does not wait for ever: what is left ends with the process.
    pub fn close(&mut self, wait: Duration) {
        let mut queue = self.shared.lock();
        queue.closed = true;
        queue.waiting.clear();
        for (_, stop) in &queue.running {
            stop.store(true, Ordering::Relaxed);
        }
        drop(queue);
        self.shared.more.notify_all();
        let until = Instant::now() + wait;
        while self.threads.iter().any(|t| !t.is_finished()) && Instant::now() < until {
            sleep(Duration::from_millis(1));
        }
    }

    fn start(&self) -> std::io::Result<JoinHandle<()>> {
        let shared = self.shared.clone();
        // nginx wants its signals on its own thread, and a new one has the
        // mask of the thread that made it.
        // SAFETY: plain calls with memory of our own.
        let before = unsafe {
            let (mut all, mut before) = (core::mem::zeroed(), core::mem::zeroed());
            libc::sigfillset(&mut all);
            for signal in [libc::SIGILL, libc::SIGFPE, libc::SIGSEGV, libc::SIGBUS] {
                libc::sigdelset(&mut all, signal);
            }
            libc::pthread_sigmask(libc::SIG_BLOCK, &all, &mut before);
            before
        };
        let thread = Builder::new().name("recode-webp".into()).spawn(move || run(&shared));
        // SAFETY: as above.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &before, core::ptr::null_mut()) };
        thread
    }
}

fn run(shared: &Shared) {
    // SAFETY: on Linux, 0 is this thread and not the whole process.
    unsafe {
        let now = libc::getpriority(libc::PRIO_PROCESS, 0);
        libc::setpriority(libc::PRIO_PROCESS, 0, (now + NICE).min(19));
    }
    let mut queue = shared.lock();
    loop {
        if queue.closed {
            return;
        }
        let Some((work, stop)) = queue.waiting.pop_front() else {
            queue = shared.more.wait(queue).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        queue.running.push((work.id, stop.clone()));
        drop(queue);

        let id = work.id;
        let outcome = work_on(work, &stop);

        queue = shared.lock();
        queue.running.retain(|(running, _)| *running != id);
        // Else it was cancelled.
        if !stop.load(Ordering::Relaxed) {
            queue.done.push((id, outcome));
            drop(queue);
            (shared.notify)();
            queue = shared.lock();
        }
    }
}

fn work_on(work: Work, stop: &Arc<AtomicBool>) -> Outcome {
    let stop = Stop::new(stop.clone(), Some(Instant::now() + work.limit));
    let result = guard::guard(|| {
        assert!(!work.panic, "asked to, in convert");
        convert(&work.image, &work.options, &stop)
    });
    match result {
        Ok(Ok(webp)) => Outcome::Webp(Buffer::from_vec(webp)),
        Ok(Err(Fail::Skip(why))) => Outcome::Never(why.into()),
        Ok(Err(Fail::Bad(why))) => Outcome::Never(why),
        Ok(Err(Fail::NoMemory)) => Outcome::NotNow("out of memory"),
        Ok(Err(Fail::Stopped)) => Outcome::NotNow("took too long"),
        Err(said) => Outcome::Panicked(said),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, channel};

    use super::super::memory::ALONE;
    use super::*;

    /// A PNG of `side` x `side` gray pixels, uncompressed.
    fn png(side: usize) -> Arc<Buffer> {
        let mut raw = Vec::new();
        for y in 0..side {
            raw.push(0);
            raw.extend((0..side).map(|x| (x * y / 7) as u8));
        }
        let mut z = vec![0x78, 1];
        let blocks = raw.chunks(65535).count();
        for (i, b) in raw.chunks(65535).enumerate() {
            z.push((i + 1 == blocks).into());
            z.extend((b.len() as u16).to_le_bytes());
            z.extend((!(b.len() as u16)).to_le_bytes());
            z.extend(b);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for &v in &raw {
            a = (a + u32::from(v)) % 65521;
            b = (b + a) % 65521;
        }
        z.extend((b << 16 | a).to_be_bytes());
        let mut file = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut head = [side as u32, side as u32]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect::<Vec<_>>();
        head.extend([8, 0, 0, 0, 0]);
        for (kind, data) in [(b"IHDR", &head), (b"IDAT", &z), (b"IEND", &Vec::new())] {
            file.extend((data.len() as u32).to_be_bytes());
            let mut crc = !0u32;
            for &v in kind.iter().chain(data) {
                crc ^= u32::from(v);
                for _ in 0..8 {
                    crc = crc >> 1 ^ if crc & 1 == 1 { 0xedb8_8320 } else { 0 };
                }
            }
            file.extend(kind);
            file.extend(data);
            file.extend((!crc).to_be_bytes());
        }
        Arc::new(Buffer::from_vec(file))
    }

    fn work(id: u64, image: &Arc<Buffer>) -> Work {
        let options = Options {
            method: 6,
            ..Options::default()
        };
        Work {
            id,
            image: image.clone(),
            options,
            limit: Duration::from_secs(30),
            panic: false,
        }
    }

    fn pool(max: usize) -> (Pool, Receiver<()>) {
        let (tell, told) = channel();
        (Pool::new(max, move || tell.send(()).unwrap()), told)
    }

    #[test]
    fn converts_and_reports() {
        let _alone = ALONE.lock();
        let (mut p, told) = pool(2);
        let image = png(100);
        assert!(p.threads.is_empty());
        for id in 0..6 {
            assert!(p.submit(work(id, &image)));
        }
        assert!(p.submit(Work {
            image: Arc::new(Buffer::from_vec(b"text".to_vec())),
            ..work(6, &image)
        }));
        assert!(p.submit(Work {
            panic: true,
            ..work(7, &image)
        }));
        assert!(p.submit(Work {
            limit: Duration::ZERO,
            ..work(8, &image)
        }));
        assert_eq!(p.threads.len(), 2);
        let mut done = Vec::new();
        while done.len() < 9 {
            told.recv_timeout(Duration::from_secs(20)).unwrap();
            done.extend(p.done());
        }
        done.sort_by_key(|(id, _)| *id);
        for (id, outcome) in &done {
            assert!(
                match outcome {
                    Outcome::Webp(b) => *id < 6 && b.starts_with(b"RIFF"),
                    Outcome::Never(_) => *id == 6,
                    Outcome::Panicked(said) => *id == 7 && said.contains("asked to"),
                    Outcome::NotNow(_) => *id == 8,
                },
                "{id}"
            );
        }
        p.close(Duration::from_secs(5));
        assert!(p.threads.iter().all(JoinHandle::is_finished));
    }

    #[test]
    fn cancels_what_runs_and_what_waits() {
        let _alone = ALONE.lock();
        let (mut p, told) = pool(1);
        let (large, small) = (png(3000), png(50));
        p.submit(work(1, &large));
        p.submit(work(2, &large));
        p.submit(work(3, &small));
        while p.shared.lock().running.is_empty() {
            sleep(Duration::from_millis(1));
        }
        p.cancel(2);
        p.cancel(1);
        told.recv_timeout(Duration::from_secs(20)).unwrap();
        assert_eq!(p.done().iter().map(|(id, _)| *id).collect::<Vec<_>>(), [3]);

        // What still runs does not hold up the end.
        p.submit(work(4, &large));
        while p.shared.lock().running.is_empty() {
            sleep(Duration::from_millis(1));
        }
        let start = Instant::now();
        p.close(Duration::from_secs(20));
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        assert!(p.done().is_empty());
        assert_eq!(Arc::strong_count(&large), 1);
    }
}
