//! What animated GIF and PNG have in common: a canvas on which one frame after
//! the other is drawn.

use crate::pixels::memory;
use crate::{Fail, Options, check_size};

/// Pixels of the canvas of an animation. A small file can have a large one,
/// and each frame costs as much as an image of that size.
pub const MAX_CANVAS: u64 = 4_000_000;

/// Milliseconds: what fits into a WebP for one frame, and for all.
const MAX_DELAY: u64 = 1 << 24;
const MAX_TIME: u64 = 1 << 30;

/// Where a frame goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Place {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
}

/// What to do with a frame when the next one comes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dispose {
    Keep,
    /// Its place becomes transparent.
    Clear,
    /// Its place becomes what it was before.
    Undo,
}

pub struct Head {
    pub width: u32,
    pub height: u32,
    pub frames: usize,
    /// How often it plays; 0 is for ever.
    pub plays: u32,
    /// To be kept pixel by pixel.
    pub lossless: bool,
    pub icc: Option<Vec<u8>>,
}

impl Head {
    /// Whether to begin with it at all.
    pub fn check(&self, o: &Options) -> Result<(), Fail> {
        check_size(self.width, self.height, o)?;
        let canvas = u64::from(self.width) * u64::from(self.height);
        if self.frames > 1 && (canvas > MAX_CANVAS || self.frames as u64 > o.max_animation_pixels / canvas) {
            return Err(Fail::Skip("too much of an animation"));
        }
        Ok(())
    }
}

/// An animation that is being played.
pub trait Movie {
    fn head(&self) -> &Head;
    /// Draws the next one of `head().frames`. Returns how long it is to be
    /// seen, in microseconds.
    fn next(&mut self) -> Result<u64, Fail>;
    /// All that is to be seen now, in RGBA.
    fn canvas(&self) -> &[u8];
    /// After the last one, whether the file is good to its end.
    fn finish(&mut self) -> Result<(), Fail>;
}

pub struct Canvas {
    pub px: Vec<u8>,
    width: usize,
    height: usize,
    /// How it looked before the frame that is to be undone.
    before: Vec<u8>,
    last: Option<(Place, Dispose)>,
}

impl Canvas {
    pub fn new(head: &Head) -> Result<Self, Fail> {
        let (width, height) = (head.width as usize, head.height as usize);
        Ok(Self {
            px: memory(width * height * 4)?,
            width,
            height,
            before: Vec::new(),
            last: None,
        })
    }

    /// Makes room for a frame.
    pub fn begin(&mut self, at: Place, dispose: Dispose) -> Result<(), Fail> {
        // Browsers do not agree on frames that reach beyond the canvas.
        if at.width == 0 || at.height == 0 || at.x + at.width > self.width || at.y + at.height > self.height {
            return Err(Fail::Skip("a frame beyond the canvas"));
        }
        match self.last.replace((at, dispose)) {
            Some((old, Dispose::Clear)) => {
                for y in 0..old.height {
                    self.row(old, y).fill(0);
                }
            }
            Some((_, Dispose::Undo)) => core::mem::swap(&mut self.px, &mut self.before),
            Some((_, Dispose::Keep)) | None => {}
        }
        if dispose == Dispose::Undo {
            if self.before.is_empty() {
                self.before = memory(self.px.len())?;
            }
            self.before.copy_from_slice(&self.px);
        }
        Ok(())
    }

    /// One row of a place that `begin` has accepted.
    pub fn row(&mut self, at: Place, y: usize) -> &mut [u8] {
        let start = ((at.y + y) * self.width + at.x) * 4;
        &mut self.px[start..start + at.width * 4]
    }
}

/// How long a frame is to be seen, in microseconds. Browsers take what is as
/// good as nothing for a tenth of a second.
pub fn delay(micros: u64) -> u64 {
    if micros < 11_000 { 100_000 } else { micros }
}

/// The times of frames in whole milliseconds, without adding up what each one
/// is off by.
#[derive(Default)]
pub struct Clock(u64);

impl Clock {
    pub fn now(&self) -> i32 {
        ((self.0 + 500) / 1000) as i32
    }

    pub fn add(&mut self, micros: u64) -> Result<(), Fail> {
        self.0 += micros;
        if micros / 1000 >= MAX_DELAY || self.0 / 1000 >= MAX_TIME {
            return Err(Fail::Skip("too long an animation"));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn times_do_not_drift() {
        let mut clock = Clock::default();
        let mut seen = Vec::new();
        for _ in 0..30 {
            seen.push(clock.now());
            clock.add(33_333).unwrap();
        }
        assert_eq!(seen[..5], [0, 33, 67, 100, 133]);
        assert_eq!(clock.now(), 1000);
        assert!(clock.add(MAX_DELAY * 1000).is_err());
        assert_eq!([0, 10_999, 11_000].map(delay), [100_000, 100_000, 11_000]);
    }

    #[test]
    fn frames_go() {
        let head = Head {
            width: 3,
            height: 1,
            frames: 9,
            plays: 0,
            lossless: false,
            icc: None,
        };
        let mut c = Canvas::new(&head).unwrap();
        let mut seen = Vec::new();
        for (x, width, color, dispose) in [
            (0, 3, 1, Dispose::Keep),
            (0, 1, 2, Dispose::Undo),
            (1, 1, 3, Dispose::Undo),
            (2, 1, 4, Dispose::Clear),
            (1, 1, 5, Dispose::Keep),
            (0, 1, 6, Dispose::Keep),
        ] {
            let at = Place {
                x,
                y: 0,
                width,
                height: 1,
            };
            c.begin(at, dispose).unwrap();
            c.row(at, 0).fill(color);
            seen.push([c.px[0], c.px[4], c.px[8]]);
        }
        assert_eq!(seen, [[1, 1, 1], [2, 1, 1], [1, 3, 1], [1, 1, 4], [1, 5, 0], [6, 5, 0]]);
        for (x, y, width, height) in [(1, 0, 3, 1), (0, 1, 1, 1), (0, 0, 0, 1), (0, 0, 1, 2)] {
            assert!(c.begin(Place { x, y, width, height }, Dispose::Keep).is_err());
        }
    }
}
