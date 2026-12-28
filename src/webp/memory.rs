//! What a worker holds of images, and how much that is.

use std::sync::atomic::{AtomicUsize, Ordering};

static HELD: AtomicUsize = AtomicUsize::new(0);

/// For the tests that make or count buffers: there is only one count.
#[cfg(test)]
pub static ALONE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// An image, or as much as has come in. Counts until it is dropped, on
/// whichever thread.
#[derive(Default)]
pub struct Buffer {
    data: Vec<u8>,
    counted: usize,
}

impl Buffer {
    /// Takes one that is there already, whatever is held.
    pub fn from_vec(data: Vec<u8>) -> Self {
        let counted = data.capacity();
        HELD.fetch_add(counted, Ordering::Relaxed);
        Self { data, counted }
    }

    /// Makes room for `len` bytes in all, unless the worker then held more
    /// than `limit`, or there is no memory.
    #[must_use]
    pub fn reserve(&mut self, len: usize, limit: usize) -> bool {
        let more = len.saturating_sub(self.data.capacity());
        if more == 0 {
            return true;
        }
        let before = HELD.fetch_add(more, Ordering::Relaxed);
        if before.saturating_add(more) > limit || self.data.try_reserve_exact(len - self.data.len()).is_err() {
            HELD.fetch_sub(more, Ordering::Relaxed);
            return false;
        }
        self.counted += more;
        true
    }

    #[must_use]
    pub fn push(&mut self, bytes: &[u8], limit: usize) -> bool {
        let len = self.data.len() + bytes.len();
        let room = self.data.capacity();
        // Twice the room each time, or as much as is needed if that is too much.
        if len > room && !self.reserve(len.max(2 * room), limit) && !self.reserve(len, limit) {
            return false;
        }
        self.data.extend_from_slice(bytes);
        true
    }
}

impl core::ops::Deref for Buffer {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.data
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        HELD.fetch_sub(self.counted, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_what_is_held() {
        let _alone = ALONE.lock();
        let held = || HELD.load(Ordering::Relaxed);
        assert_eq!(held(), 0);
        let mut a = Buffer::default();
        assert!(a.push(&[1; 1000], 5000) && a.push(&[2; 1000], 5000));
        assert!((2000..=5000).contains(&held()));
        let mut b = Buffer::default();
        assert!(!b.push(&[3; 4000], 5000) && b.is_empty());
        assert!(b.push(&[3; 2000], 5000));
        // No room to double, but for what is needed.
        assert!(b.push(&[4; 900], 5000));
        assert_eq!((b.len(), b[1999], b[2000]), (2900, 3, 4));
        assert!(!a.push(&[5; 3000], 5000) && a.len() == 2000);
        let c = Buffer::from_vec(vec![0; 9000]);
        assert!(held() >= 13900);
        drop((a, b, c));
        assert_eq!(held(), 0);
    }
}
