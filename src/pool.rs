//! Threads beside the one that serves all connections of a worker.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread::{Builder, JoinHandle, sleep};
use std::time::{Duration, Instant};

pub trait Job: Send + 'static {
    type Done: Send + 'static;

    /// `stop` is set once nobody wants it any more. Must not panic.
    fn run(self, stop: &Arc<AtomicBool>) -> Self::Done;
}

struct Queue<J: Job> {
    waiting: VecDeque<(u64, J, Arc<AtomicBool>)>,
    running: Vec<(u64, Arc<AtomicBool>)>,
    done: Vec<(u64, J::Done)>,
    closed: bool,
}

struct Shared<J: Job> {
    queue: Mutex<Queue<J>>,
    more: Condvar,
    /// How much less than the worker a thread gets of a busy processor.
    nice: i32,
    /// Called on a thread of the pool when something is done.
    notify: Box<dyn Fn() + Send + Sync>,
}

impl<J: Job> Shared<J> {
    fn lock(&self) -> MutexGuard<'_, Queue<J>> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

pub struct Pool<J: Job> {
    shared: Arc<Shared<J>>,
    threads: Vec<JoinHandle<()>>,
    name: &'static str,
    max: usize,
}

impl<J: Job> Pool<J> {
    /// Starts no thread before there is work for it.
    pub fn new(name: &'static str, max: usize, nice: i32, notify: impl Fn() + Send + Sync + 'static) -> Self {
        let queue = Queue {
            waiting: VecDeque::new(),
            running: Vec::new(),
            done: Vec::new(),
            closed: false,
        };
        let shared = Shared {
            queue: Mutex::new(queue),
            more: Condvar::new(),
            nice,
            notify: Box::new(notify),
        };
        Self {
            shared: Arc::new(shared),
            threads: Vec::new(),
            name,
            max,
        }
    }

    /// Gives the job back if there is no thread to do it.
    pub fn submit(&mut self, id: u64, job: J) -> Result<(), J> {
        let mut queue = self.shared.lock();
        queue.waiting.push_back((id, job, Arc::default()));
        let wanted = (queue.waiting.len() + queue.running.len()).min(self.max);
        drop(queue);
        if self.threads.len() < wanted {
            match self.start() {
                Ok(thread) => self.threads.push(thread),
                Err(_) if self.threads.is_empty() => {
                    // Nobody else can have taken it.
                    if let Some((_, job, _)) = self.shared.lock().waiting.pop_back() {
                        return Err(job);
                    }
                }
                Err(_) => {}
            }
        }
        self.shared.more.notify_one();
        Ok(())
    }

    /// Nobody wants it any more.
    pub fn cancel(&self, id: u64) {
        let mut queue = self.shared.lock();
        queue.waiting.retain(|(waiting, ..)| *waiting != id);
        if let Some((_, stop)) = queue.running.iter().find(|(running, _)| *running == id) {
            stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn done(&self) -> Vec<(u64, J::Done)> {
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
        let thread = Builder::new().name(self.name.into()).spawn(move || run(&shared));
        // SAFETY: as above.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &before, core::ptr::null_mut()) };
        thread
    }
}

fn run<J: Job>(shared: &Shared<J>) {
    // SAFETY: on Linux, 0 is this thread and not the whole process.
    unsafe {
        let now = libc::getpriority(libc::PRIO_PROCESS, 0);
        libc::setpriority(libc::PRIO_PROCESS, 0, (now + shared.nice).min(19));
    }
    let mut queue = shared.lock();
    loop {
        if queue.closed {
            return;
        }
        let Some((id, job, stop)) = queue.waiting.pop_front() else {
            queue = shared.more.wait(queue).unwrap_or_else(PoisonError::into_inner);
            continue;
        };
        queue.running.push((id, stop.clone()));
        drop(queue);

        let done = job.run(&stop);

        queue = shared.lock();
        queue.running.retain(|(running, _)| *running != id);
        if stop.load(Ordering::Relaxed) {
            // It was cancelled. To free what it made takes time.
            drop(queue);
            drop(done);
        } else {
            queue.done.push((id, done));
            drop(queue);
            (shared.notify)();
        }
        queue = shared.lock();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Receiver, Sender, channel};

    use super::*;

    /// Tells that it runs, and does so until it is stopped or told to go on.
    struct Hold(Sender<u64>, Option<Receiver<()>>, u64);

    impl Job for Hold {
        type Done = u64;

        fn run(self, stop: &Arc<AtomicBool>) -> u64 {
            self.0.send(self.2).unwrap();
            while let Some(go_on) = &self.1
                && !stop.load(Ordering::Relaxed)
                && go_on.recv_timeout(Duration::from_millis(1)).is_err()
            {}
            self.2 * 10
        }
    }

    const LONG: Duration = Duration::from_secs(20);

    #[test]
    fn does_all_with_few_threads() {
        let (tell, told) = channel();
        let (runs, _keep) = channel();
        let mut p = Pool::new("test", 2, 0, move || tell.send(()).unwrap());
        assert!(p.threads.is_empty());
        for id in 0..50 {
            assert!(p.submit(id, Hold(runs.clone(), None, id)).is_ok());
        }
        assert_eq!(p.threads.len(), 2);
        let mut done = Vec::new();
        while done.len() < 50 {
            told.recv_timeout(LONG).unwrap();
            done.extend(p.done());
        }
        done.sort_unstable();
        assert!(done.iter().enumerate().all(|(i, d)| *d == (i as u64, 10 * i as u64)));
        p.close(LONG);
        assert!(p.threads.iter().all(JoinHandle::is_finished));
    }

    #[test]
    fn cancels_what_runs_and_what_waits() {
        let (tell, told) = channel();
        let (runs, running) = channel();
        let mut p = Pool::new("test", 1, 0, move || tell.send(()).unwrap());
        let (_keep, never) = channel();
        let _ = p.submit(1, Hold(runs.clone(), Some(never), 1));
        for id in 2..4 {
            let _ = p.submit(id, Hold(runs.clone(), None, id));
        }
        assert_eq!(running.recv_timeout(LONG), Ok(1));
        p.cancel(2);
        p.cancel(1);
        told.recv_timeout(LONG).unwrap();
        assert_eq!(p.done(), [(3, 30)]);
        assert_eq!(running.try_iter().collect::<Vec<_>>(), [3]);

        // What still runs does not hold up the end.
        let (_keep, never) = channel();
        let _ = p.submit(4, Hold(runs, Some(never), 4));
        assert_eq!(running.recv_timeout(LONG), Ok(4));
        let start = Instant::now();
        p.close(LONG);
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
        assert!(p.done().is_empty());
    }
}
