//! Converted images, in memory that all workers share.
//!
//! The memory is cut into blocks. An entry is a list of blocks, the first of
//! which also has the entry's head. Everything refers to blocks by number, and
//! each number is checked before use, so that nothing in there can make a
//! worker read or write elsewhere.
//!
//! A block that was never used is not written to either: the system only gives
//! memory for what was. So the cache takes as much as there was in it at most.
//!
//! The lock is held to find or to link an entry, but not while an image is
//! copied. An entry that is being copied is pinned, and stays where it is.

use core::mem::size_of;
use core::ptr;

pub type Key = [u8; 32];

const BLOCK: usize = 4096;
const NONE: u32 = u32::MAX;
/// Of the first block of an entry, and of the others, is not for the image.
const FIRST: usize = 128;
const OTHER: usize = 8;
/// Seconds after which a pin was left by a worker that died.
const PIN: u32 = 60;

const MAGIC: u64 = u64::from_le_bytes(*b"recode 3");

#[repr(C)]
#[derive(Clone, Copy)]
struct Head {
    magic: u64,
    blocks: u32,
    buckets: u32,
    /// Someone has the lock, or died with it.
    changing: u32,
    /// Counts how often everything was dropped.
    generation: u32,
    /// The list of those that were given back.
    free: u32,
    /// This block and all behind it were never used, and are in no list.
    unused: u32,
    /// Of both kinds.
    free_count: u32,
    newest: u32,
    oldest: u32,
    /// How many entries there have been since then.
    made: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Entry {
    /// The next block. In the same place in every block.
    next: u32,
    /// The next entry with the same bucket.
    chain: u32,
    newer: u32,
    older: u32,
    key: Key,
    len: u32,
    pins: u32,
    pinned_at: u32,
    /// Seconds, or 0 for never.
    expires: u32,
    /// No other one gets it, not even for the same image in the same place.
    number: u64,
}

const _: () = assert!(size_of::<Entry>() <= FIRST && size_of::<Head>().is_multiple_of(8));

/// Among processes.
pub trait Lock {
    fn lock(&self);
    fn unlock(&self);
}

struct Unlock<'a, L: Lock>(&'a L);

impl<L: Lock> Drop for Unlock<'_, L> {
    fn drop(&mut self) {
        self.0.unlock();
    }
}

pub struct Cache<L> {
    base: *mut u8,
    lock: L,
    blocks: u32,
    buckets: u32,
}

#[derive(Debug, PartialEq)]
pub enum Found {
    Webp(Vec<u8>),
    /// The original is to be sent.
    Original,
}

/// How many blocks an image of `len` bytes takes.
fn blocks_for(len: usize) -> usize {
    1 + len.saturating_sub(BLOCK - FIRST).div_ceil(BLOCK - OTHER)
}

impl<L: Lock> Cache<L> {
    /// Uses `size` bytes at `base`, with what is there if that is a cache of
    /// the same size.
    ///
    /// # Safety
    ///
    /// The memory must be there as long as the cache, aligned to 8 bytes, and
    /// used by nothing but such caches with the same lock.
    pub unsafe fn new(base: *mut u8, size: usize, lock: L) -> Option<Self> {
        // 8: `block` may round up.
        let rest = size.checked_sub(size_of::<Head>() + 8)?;
        let blocks = u32::try_from(rest / (BLOCK + 4))
            .ok()
            .filter(|n| (4..NONE).contains(n))?;
        let cache = Self {
            base,
            lock,
            blocks,
            buckets: blocks,
        };
        cache.lock.lock();
        let unlock = Unlock(&cache.lock);
        let head = cache.head();
        if head.magic != MAGIC || head.blocks != blocks {
            cache.reset(0);
        }
        drop(unlock);
        Some(cache)
    }

    /// The largest image it takes: some have to have a place beside it.
    fn max_blocks(&self) -> usize {
        self.blocks as usize / 4
    }

    pub fn get(&self, key: &Key, now: u32) -> Option<Found> {
        let (at, len, generation, number) = self.change(|head| {
            let (at, mut entry) = self.find(key)?;
            if entry.expires != 0 && now >= entry.expires {
                if self.is_free(&entry, now) {
                    self.remove(head, at);
                }
                return None;
            }
            self.unlink(head, &entry);
            self.link(head, at, &mut entry);
            if entry.len != 0 {
                entry.pins += 1;
                entry.pinned_at = now;
            }
            self.set_entry(at, &entry);
            Some((at, entry.len as usize, head.generation, entry.number))
        })?;
        if len == 0 {
            return Some(Found::Original);
        }
        let image = self.copy_out(at, len);
        let same = self.change(|head| {
            // After PIN seconds, others may have dropped it, and made it anew.
            let found = self
                .find(key)
                .filter(|&(place, entry)| place == at && entry.number == number);
            let same = head.generation == generation && found.is_some();
            if let Some((_, mut entry)) = found.filter(|_| same) {
                entry.pins = entry.pins.saturating_sub(1);
                self.set_entry(at, &entry);
            }
            same
        });
        image.filter(|_| same).map(Found::Webp)
    }

    /// Keeps `image`, or that there is none and the original is to be sent.
    pub fn put(&self, key: &Key, image: Option<&[u8]>, expires: u32, now: u32) {
        let image = image.unwrap_or_default();
        let wanted = blocks_for(image.len());
        if wanted > self.max_blocks() {
            return;
        }
        let taken = self.change(|head| {
            let room = self.find(key).is_none() && self.make_room(head, wanted, now);
            room.then(|| (self.take(head, wanted), head.generation))
        });
        let Some((at, generation)) = taken else { return };

        // Nobody else knows of these blocks. If we die here, they are lost
        // until the next restart.
        let copied = self.copy_in(at, image);

        self.change(|head| {
            if head.generation != generation {
                return;
            }
            if !copied || self.find(key).is_some() {
                self.give_back(head, at);
                return;
            }
            let bucket = self.bucket(key);
            head.made += 1;
            let mut entry = Entry {
                next: self.next(at),
                chain: self.read(bucket),
                newer: NONE,
                older: NONE,
                key: *key,
                len: image.len() as u32,
                pins: 0,
                pinned_at: 0,
                expires,
                number: head.made,
            };
            self.link(head, at, &mut entry);
            self.set_entry(at, &entry);
            self.write(bucket, at);
        });
    }

    /// Runs `f` with the lock. If it panics, or the process dies, the next one
    /// who comes starts with an empty cache.
    fn change<T>(&self, f: impl FnOnce(&mut Head) -> T) -> T {
        self.lock.lock();
        let _unlock = Unlock(&self.lock);
        let mut head = self.head();
        if head.changing != 0 {
            self.reset(head.generation.wrapping_add(1));
            head = self.head();
        }
        head.changing = 1;
        self.set_head(&head);
        let result = f(&mut head);
        head.changing = 0;
        self.set_head(&head);
        result
    }

    // ------------------------------------------------ with the lock

    fn reset(&self, generation: u32) {
        for i in 0..self.buckets {
            self.write(size_of::<Head>() + 4 * i as usize, NONE);
        }
        self.set_head(&Head {
            magic: MAGIC,
            blocks: self.blocks,
            buckets: self.buckets,
            changing: 0,
            generation,
            free: NONE,
            unused: 0,
            free_count: self.blocks,
            newest: NONE,
            oldest: NONE,
            made: 0,
        });
    }

    fn find(&self, key: &Key) -> Option<(u32, Entry)> {
        let mut at = self.read(self.bucket(key));
        // As many steps as there are blocks: never in a circle.
        for _ in 0..self.blocks {
            if at >= self.blocks {
                return None;
            }
            let entry = self.entry(at);
            if entry.key == *key {
                return Some((at, entry));
            }
            at = entry.chain;
        }
        None
    }

    fn is_free(&self, entry: &Entry, now: u32) -> bool {
        entry.pins == 0 || now.saturating_sub(entry.pinned_at) > PIN
    }

    /// Drops the entries that were not used for longest.
    fn make_room(&self, head: &mut Head, wanted: usize, now: u32) -> bool {
        let mut at = head.oldest;
        while (head.free_count as usize) < wanted {
            if at >= self.blocks {
                return false;
            }
            let entry = self.entry(at);
            if self.is_free(&entry, now) {
                self.remove(head, at);
            }
            at = entry.newer;
        }
        true
    }

    fn remove(&self, head: &mut Head, at: u32) {
        let entry = self.entry(at);
        let bucket = self.bucket(&entry.key);
        let mut before = self.read(bucket);
        if before == at {
            self.write(bucket, entry.chain);
        } else {
            for _ in 0..self.blocks {
                let mut other = self.entry(before);
                if other.chain == at {
                    other.chain = entry.chain;
                    self.set_entry(before, &other);
                    break;
                }
                before = other.chain;
            }
        }
        self.unlink(head, &entry);
        self.give_back(head, at);
    }

    /// As the newest one. The caller writes `entry`.
    fn link(&self, head: &mut Head, at: u32, entry: &mut Entry) {
        entry.newer = NONE;
        entry.older = head.newest;
        if head.newest == NONE {
            head.oldest = at;
        } else {
            let mut other = self.entry(head.newest);
            other.newer = at;
            self.set_entry(head.newest, &other);
        }
        head.newest = at;
    }

    fn unlink(&self, head: &mut Head, entry: &Entry) {
        if entry.newer == NONE {
            head.newest = entry.older;
        } else {
            let mut other = self.entry(entry.newer);
            other.older = entry.older;
            self.set_entry(entry.newer, &other);
        }
        if entry.older == NONE {
            head.oldest = entry.newer;
        } else {
            let mut other = self.entry(entry.older);
            other.newer = entry.newer;
            self.set_entry(entry.older, &other);
        }
    }

    /// The first of `n` blocks in a row. There must be as many.
    fn take(&self, head: &mut Head, n: usize) -> u32 {
        let first = self.take_one(head);
        let mut last = first;
        for _ in 1..n {
            let at = self.take_one(head);
            self.set_next(last, at);
            last = at;
        }
        head.free_count -= n as u32;
        self.set_next(last, NONE);
        first
    }

    /// One that was used before, if there is any: it has its memory already.
    fn take_one(&self, head: &mut Head) -> u32 {
        if head.free != NONE {
            let at = head.free;
            head.free = self.next(at);
            return at;
        }
        let at = head.unused;
        assert!(at < self.blocks, "the cache is damaged");
        head.unused = at + 1;
        at
    }

    fn give_back(&self, head: &mut Head, at: u32) {
        let (mut last, mut n) = (at, 1);
        while self.next(last) < self.blocks && n < self.blocks {
            last = self.next(last);
            n += 1;
        }
        self.set_next(last, head.free);
        head.free = at;
        head.free_count += n;
    }

    // ------------------------------------------------ the image

    fn copy_out(&self, mut at: u32, len: usize) -> Option<Vec<u8>> {
        let mut image: Vec<u8> = Vec::new();
        image.try_reserve_exact(len).ok()?;
        let mut skip = FIRST;
        while image.len() < len {
            let n = (len - image.len()).min(BLOCK - skip);
            let from = self.block(at) + skip;
            // SAFETY: `block` has checked `at`, and `from + n` is in that block.
            unsafe {
                let to = image.as_mut_ptr().add(image.len());
                ptr::copy_nonoverlapping(self.base.add(from), to, n);
                image.set_len(image.len() + n);
            }
            at = self.next(at);
            if image.len() < len && at >= self.blocks {
                return None;
            }
            skip = OTHER;
        }
        Some(image)
    }

    fn copy_in(&self, mut at: u32, mut image: &[u8]) -> bool {
        let mut skip = FIRST;
        while !image.is_empty() {
            if at >= self.blocks {
                return false;
            }
            let (now, rest) = image.split_at(image.len().min(BLOCK - skip));
            // SAFETY: as in `copy_out`.
            unsafe { ptr::copy_nonoverlapping(now.as_ptr(), self.base.add(self.block(at) + skip), now.len()) };
            image = rest;
            at = self.next(at);
            skip = OTHER;
        }
        true
    }

    // ------------------------------------------------ the memory

    fn head(&self) -> Head {
        // SAFETY: `new` has seen that there is room for it.
        unsafe { self.base.cast::<Head>().read() }
    }

    fn set_head(&self, head: &Head) {
        // SAFETY: as in `head`.
        unsafe { self.base.cast::<Head>().write(*head) }
    }

    fn bucket(&self, key: &Key) -> usize {
        let hash = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
        size_of::<Head>() + 4 * (hash % self.buckets) as usize
    }

    /// Where a block begins.
    fn block(&self, at: u32) -> usize {
        assert!(at < self.blocks, "the cache is damaged");
        // Rounded up to 8 bytes.
        let blocks = (size_of::<Head>() + 4 * self.buckets as usize).next_multiple_of(8);
        blocks + at as usize * BLOCK
    }

    fn read(&self, at: usize) -> u32 {
        // SAFETY: only called with the place of a bucket or a block.
        unsafe { self.base.add(at).cast::<u32>().read() }
    }

    fn write(&self, at: usize, value: u32) {
        // SAFETY: as in `read`.
        unsafe { self.base.add(at).cast::<u32>().write(value) }
    }

    fn next(&self, at: u32) -> u32 {
        self.read(self.block(at))
    }

    fn set_next(&self, at: u32, next: u32) {
        self.write(self.block(at), next);
    }

    fn entry(&self, at: u32) -> Entry {
        // SAFETY: `block` has checked `at`.
        unsafe { self.base.add(self.block(at)).cast::<Entry>().read() }
    }

    fn set_entry(&self, at: u32, entry: &Entry) {
        // SAFETY: as in `entry`.
        unsafe { self.base.add(self.block(at)).cast::<Entry>().write(*entry) }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    struct Spin<'a>(&'a AtomicBool);

    impl Lock for Spin<'_> {
        fn lock(&self) {
            while self.0.swap(true, Ordering::Acquire) {
                std::thread::yield_now();
            }
        }
        fn unlock(&self) {
            self.0.store(false, Ordering::Release);
        }
    }

    /// Memory with a guard behind it.
    struct Memory(Vec<u64>, usize, AtomicBool);

    impl Memory {
        fn new(size: usize) -> Self {
            Self(vec![u64::MAX; size.div_ceil(8) + 8], size, AtomicBool::new(false))
        }
        fn cache(&self) -> Cache<Spin<'_>> {
            unsafe { Cache::new(self.0.as_ptr().cast_mut().cast(), self.1, Spin(&self.2)) }.unwrap()
        }
    }

    impl Drop for Memory {
        fn drop(&mut self) {
            assert!(
                self.0[self.1.div_ceil(8)..].iter().all(|&v| v == u64::MAX),
                "wrote beyond its memory"
            );
        }
    }

    fn key(n: u32) -> Key {
        let mut k = [0; 32];
        // Few buckets, for long chains.
        k[..4].copy_from_slice(&(n % 5).to_le_bytes());
        k[4..8].copy_from_slice(&n.to_le_bytes());
        k
    }

    fn image(n: u32, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u32 * 7 + n * 13 + i as u32 / 255) as u8)
            .collect()
    }

    /// Every block is in one list, and one only.
    fn check(c: &Cache<Spin<'_>>) -> usize {
        let head = c.head();
        assert_eq!(head.changing, 0);
        let mut seen = vec![false; c.blocks as usize];
        let mut walk = |mut at: u32| {
            let mut n = 0;
            while at != NONE {
                assert!(!core::mem::replace(&mut seen[at as usize], true));
                at = c.next(at);
                n += 1;
            }
            n
        };
        assert_eq!(walk(head.free) + c.blocks - head.unused, head.free_count);
        let (mut at, mut newer, mut entries) = (head.newest, NONE, 0);
        while at != NONE {
            let e = c.entry(at);
            assert_eq!(e.newer, newer);
            assert_eq!(walk(at) as usize, blocks_for(e.len as usize));
            assert_eq!(c.find(&e.key).unwrap().0, at);
            assert_eq!(e.pins, 0);
            (newer, at, entries) = (at, e.older, entries + 1);
        }
        assert_eq!(head.oldest, newer);
        let (used, unused) = seen.split_at_mut(head.unused as usize);
        assert!(!unused.contains(&true), "used, but not counted as such");
        unused.fill(true);
        assert!(used.iter().all(|&s| s), "lost blocks");
        entries
    }

    #[test]
    fn sizes_around_the_blocks() {
        for size in [70_000, 70_001, 70_004, 100_000, 1 << 20] {
            let m = Memory::new(size);
            let c = m.cache();
            let first = BLOCK - FIRST;
            for (n, len) in [
                1,
                first - 1,
                first,
                first + 1,
                first + BLOCK - OTHER,
                first + BLOCK - OTHER + 1,
            ]
            .into_iter()
            .enumerate()
            {
                let n = n as u32;
                c.put(&key(n), Some(&image(n, len)), 0, 1);
                assert_eq!(c.get(&key(n), 1), Some(Found::Webp(image(n, len))), "{len}");
                check(&c);
            }
            // More than a quarter, and none at all.
            c.put(&key(90), Some(&image(9, size / 3)), 0, 1);
            assert_eq!(c.get(&key(90), 1), None);
            c.put(&key(91), None, 0, 1);
            assert_eq!(c.get(&key(91), 1), Some(Found::Original));
            check(&c);
        }
        let (mut small, free) = (vec![0u64; 100], AtomicBool::new(false));
        assert!(unsafe { Cache::new(small.as_mut_ptr().cast(), 800, Spin(&free)) }.is_none());
    }

    /// How many blocks at the end nobody has written to.
    fn untouched(m: &Memory, c: &Cache<Spin<'_>>) -> u32 {
        let end = c.block(c.blocks - 1) + BLOCK;
        let bytes = unsafe { core::slice::from_raw_parts(m.0.as_ptr().cast::<u8>(), end) };
        let blocks = &bytes[c.block(0)..];
        blocks
            .rchunks(BLOCK)
            .take_while(|b| b.iter().all(|&v| v == 0xff))
            .count() as u32
    }

    #[test]
    fn takes_memory_only_for_what_is_in_it() {
        let m = Memory::new(100 * 4100);
        let c = m.cache();
        assert_eq!(untouched(&m, &c), c.blocks);
        assert_eq!((c.get(&key(1), 1), untouched(&m, &c)), (None, c.blocks));
        // Three blocks each.
        for n in 0..4 {
            c.put(&key(n), Some(&image(n, 9000)), 10, 1);
            assert_eq!(untouched(&m, &c), c.blocks - 3 * (n + 1));
        }
        // What was used before is used again, before any other.
        for n in 0..4 {
            assert_eq!(c.get(&key(n), 10), None);
        }
        assert_eq!(check(&c), 0);
        for n in 4..8 {
            c.put(&key(n), Some(&image(n, 9000)), 0, 10);
        }
        assert_eq!((check(&c), untouched(&m, &c)), (4, c.blocks - 12));
        // From both at once.
        c.put(&key(8), None, 11, 10);
        assert_eq!(c.get(&key(8), 11), None);
        c.put(&key(9), Some(&image(9, 9000)), 0, 11);
        assert_eq!(c.get(&key(9), 11), Some(Found::Webp(image(9, 9000))));
        assert_eq!((check(&c), untouched(&m, &c)), (5, c.blocks - 15));
    }

    #[test]
    fn keeps_what_is_used() {
        let m = Memory::new(41 * 4100);
        let c = m.cache();
        for n in 0..100 {
            c.put(&key(n), Some(&image(n, 5000)), 0, 1);
            assert_eq!(c.get(&key(0), 1), Some(Found::Webp(image(0, 5000))));
        }
        assert_eq!(check(&c), 20);
        assert!(c.get(&key(99), 1).is_some() && c.get(&key(82), 1).is_some() && c.get(&key(50), 1).is_none());
        // Another worker, or the next configuration, finds it all.
        assert!(m.cache().get(&key(99), 1).is_some());
    }

    #[test]
    fn expires() {
        let m = Memory::new(1 << 17);
        let c = m.cache();
        c.put(&key(1), None, 100, 40);
        assert_eq!(c.get(&key(1), 99), Some(Found::Original));
        assert_eq!(c.get(&key(1), 100), None);
        assert_eq!(check(&c), 0);
        c.put(&key(1), Some(b"now"), 0, 100);
        assert_eq!(c.get(&key(1), u32::MAX), Some(Found::Webp(b"now".to_vec())));
    }

    #[test]
    fn pinned_entries_stay() {
        let m = Memory::new(17 * 4100);
        let c = m.cache();
        c.put(&key(1), Some(&image(1, 9000)), 0, 1);
        let (at, mut e) = c.find(&key(1)).unwrap();
        (e.pins, e.pinned_at) = (1, 1);
        c.set_entry(at, &e);
        for n in 2..40 {
            c.put(&key(n), Some(&image(n, 9000)), 0, 5);
        }
        assert_eq!(c.find(&key(1)).unwrap().0, at);
        // Whoever pinned it is long dead.
        for n in 40..80 {
            c.put(&key(n), Some(&image(n, 9000)), 0, 2 + PIN);
        }
        assert!(c.find(&key(1)).is_none());
        check(&c);
    }

    struct Late<'a>(Spin<'a>, Cell<u32>, &'a dyn Fn());
    impl Lock for Late<'_> {
        fn lock(&self) {
            self.1.set(self.1.get() + 1);
            // The first is of `new`, the next to find the image.
            if self.1.get() == 3 {
                (self.2)();
            }
            self.0.lock();
        }
        fn unlock(&self) {
            self.0.unlock();
        }
    }

    /// Someone stops for minutes while it copies an image, and others go on.
    #[test]
    fn a_late_reader() {
        let m = Memory::new(17 * 4100);
        let c = m.cache();
        for n in 0..3 {
            c.put(&key(n), Some(&image(n, 9000)), 0, 1);
        }
        let others = || {
            for n in 40..80 {
                c.put(&key(n), Some(&image(n, 5000 + 1000 * (n as usize % 6))), 0, 2 + PIN);
            }
        };
        let lock = Late(Spin(&m.2), Cell::new(0), &others);
        let late = unsafe { Cache::new(m.0.as_ptr().cast_mut().cast(), m.1, lock) }.unwrap();
        assert_eq!(late.get(&key(0), 1), None);
        check(&c);
        for n in 40..80 {
            let found = c.get(&key(n), 2 + PIN);
            assert!(
                found.is_none() || found == Some(Found::Webp(image(n, 5000 + 1000 * (n as usize % 6)))),
                "{n}"
            );
        }
    }

    /// The same, but the image is there again, in the same place.
    #[test]
    fn a_late_reader_of_the_same_image() {
        let m = Memory::new(17 * 4100);
        let c = m.cache();
        c.put(&key(0), Some(&image(0, 9000)), 0, 1);
        let at = c.find(&key(0)).unwrap().0;
        let pins = |n| {
            c.change(|_| {
                let mut entry = c.entry(at);
                entry.pins = n;
                c.set_entry(at, &entry);
            });
        };
        let others = || {
            c.change(|head| c.remove(head, at));
            c.put(&key(0), Some(&image(0, 9000)), 0, 2 + PIN);
            assert_eq!(c.find(&key(0)).unwrap().0, at);
            pins(1);
        };
        let lock = Late(Spin(&m.2), Cell::new(0), &others);
        let late = unsafe { Cache::new(m.0.as_ptr().cast_mut().cast(), m.1, lock) }.unwrap();
        assert_eq!(late.get(&key(0), 1), None);
        assert_eq!(c.entry(at).pins, 1, "that pin is not ours");
        pins(0);
        check(&c);
    }

    #[test]
    fn starts_anew_after_a_death() {
        let m = Memory::new(1 << 17);
        let c = m.cache();
        c.put(&key(1), Some(&image(1, 9000)), 0, 1);
        // With the lock, in the middle of something. nginx takes the lock away.
        c.set_head(&Head {
            changing: 1,
            newest: 12345,
            free: 99999,
            ..c.head()
        });
        assert_eq!(c.get(&key(1), 1), None);
        assert_eq!(check(&c), 0);
        c.put(&key(1), Some(&image(1, 9000)), 0, 1);
        assert_eq!(c.get(&key(1), 1), Some(Found::Webp(image(1, 9000))));

        // A panic does not keep the lock either.
        c.set_head(&Head {
            oldest: 99,
            newest: 99,
            free: 99,
            ..c.head()
        });
        let put = || c.put(&key(2), Some(&image(1, 9000)), 0, 1);
        assert!(std::panic::catch_unwind(core::panic::AssertUnwindSafe(put)).is_err());
        assert_eq!(c.get(&key(1), 1), None);
        assert_eq!(check(&c), 0);
    }

    #[test]
    fn any_damage_is_survived() {
        let seed = Cell::new(1u64);
        let random = |n: usize| {
            seed.set(
                seed.get()
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407),
            );
            (seed.get() >> 33) as usize % n
        };
        for _ in 0..300 {
            let m = Memory::new(1 << 16);
            let c = m.cache();
            for n in 0..30 {
                c.put(&key(n), Some(&image(n, random(12000))), 0, 1);
            }
            for _ in 0..4 {
                let at = size_of::<u64>() + 4 * random(30);
                c.write(
                    if random(2) == 0 {
                        at
                    } else {
                        c.block(random(15) as u32) + 4 * random(20)
                    },
                    random(40) as u32,
                );
            }
            if (c.head().magic, c.head().blocks) != (MAGIC, c.blocks) {
                continue;
            }
            for n in 0..60 {
                let _ = std::panic::catch_unwind(core::panic::AssertUnwindSafe(|| {
                    c.get(&key(n % 35), 1);
                    c.put(&key(n), Some(&image(n, random(12000))), 0, 1);
                }));
                assert!(!m.2.load(Ordering::Relaxed), "the lock was kept");
            }
        }
    }

    #[test]
    fn many_at_once() {
        let m = Memory::new(400_000);
        let len = |n: u32| 1 + (n as usize * 2711) % 20_000;
        std::thread::scope(|s| {
            for t in 0..6u32 {
                let m = &m;
                s.spawn(move || {
                    let c = m.cache();
                    let mut hits = 0;
                    for i in 0..6000u32 {
                        let n = (i * (t + 3) + i / 7) % 60;
                        match c.get(&key(n), 1) {
                            Some(found) => {
                                assert!(found == Found::Webp(image(n, len(n))), "{n}");
                                hits += 1;
                            }
                            None => c.put(&key(n), Some(&image(n, len(n))), 0, 1),
                        }
                    }
                    assert!(hits > 100, "{hits}");
                });
            }
        });
        check(&m.cache());
    }

    #[test]
    fn like_a_map() {
        // As long as it all fits, nothing is forgotten.
        let m = Memory::new(4 << 20);
        let c = m.cache();
        let mut map = HashMap::new();
        for i in 0..200u32 {
            let n = i * 31 % 97;
            c.put(&key(n), Some(&image(i, 10 + i as usize * 17)), 0, 1);
            map.entry(n).or_insert_with(|| image(i, 10 + i as usize * 17));
        }
        for (n, want) in map {
            assert_eq!(c.get(&key(n), 1), Some(Found::Webp(want)));
        }
        assert_eq!(check(&c), 97);
    }
}
