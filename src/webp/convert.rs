//! What the threads do with an image.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use recode_image::{Fail, Options, Stop, convert};

use super::memory::Buffer;
use crate::guard;
use crate::pool::Job;

pub struct Work {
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

impl Job for Work {
    type Done = Outcome;

    fn run(self, stop: &Arc<AtomicBool>) -> Outcome {
        let stop = Stop::new(stop.clone(), Some(Instant::now() + self.limit));
        let result = guard::guard(|| {
            assert!(!self.panic, "asked to, in convert");
            convert(&self.image, &self.options, &stop)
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
}

#[cfg(test)]
mod tests {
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

    #[test]
    fn converts_and_reports() {
        let _alone = ALONE.lock();
        let image = png(100);
        let run = |image: &Arc<Buffer>, limit, panic, stop: bool| {
            Work {
                image: image.clone(),
                options: Options::default(),
                limit,
                panic,
            }
            .run(&Arc::new(stop.into()))
        };
        let long = Duration::from_secs(30);
        assert!(matches!(run(&image, long, false, false), Outcome::Webp(b) if b.starts_with(b"RIFF")));
        assert!(matches!(run(&image, long, true, false), Outcome::Panicked(said) if said.contains("asked to")));
        assert!(matches!(run(&image, Duration::ZERO, false, false), Outcome::NotNow(_)));
        assert!(matches!(run(&image, long, false, true), Outcome::NotNow(_)));
        let text = Arc::new(Buffer::from_vec(b"text".to_vec()));
        assert!(matches!(run(&text, long, false, false), Outcome::Never(_)));
    }
}
