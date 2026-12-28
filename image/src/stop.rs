use std::io::{self, BufRead, Cursor, Read, Seek, SeekFrom};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

/// Ends a conversion that nobody waits for any more, or that takes too long.
#[derive(Clone, Debug, Default)]
pub struct Stop {
    flag: Arc<AtomicBool>,
    until: Option<Instant>,
}

impl Stop {
    pub fn new(flag: Arc<AtomicBool>, until: Option<Instant>) -> Self {
        Self { flag, until }
    }

    pub fn now(&self) -> bool {
        self.flag.load(Ordering::Relaxed) || self.until.is_some_and(|t| Instant::now() >= t)
    }
}

impl zune_jpeg::CancelCheck for Stop {
    fn is_cancelled(&self) -> bool {
        self.now()
    }
}

/// For the decoders that cannot be told to stop: they get the file in small
/// pieces, and an error when it is time. A piece holds a few megabytes of
/// pixels at the most, which take milliseconds.
pub struct Source<'a> {
    data: Cursor<&'a [u8]>,
    stop: &'a Stop,
}

const PIECE: usize = 4096;

impl<'a> Source<'a> {
    pub fn new(data: &'a [u8], stop: &'a Stop) -> Self {
        Self {
            data: Cursor::new(data),
            stop,
        }
    }
}

impl BufRead for Source<'_> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.stop.now() {
            return Err(io::Error::other("stopped"));
        }
        let rest = self.data.fill_buf()?;
        Ok(&rest[..rest.len().min(PIECE)])
    }

    fn consume(&mut self, n: usize) {
        self.data.consume(n);
    }
}

impl Read for Source<'_> {
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        let n = to.len().min(PIECE);
        if self.stop.now() {
            return Err(io::Error::other("stopped"));
        }
        self.data.read(&mut to[..n])
    }
}

impl Seek for Source<'_> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        self.data.seek(to)
    }
}
