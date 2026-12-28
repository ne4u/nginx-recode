//! GIF. The structure of a file is simple enough to read it here, and so what
//! happens with odd files is ours to say; only its compression is not.

use weezl::BitOrder;
use weezl::decode::Decoder;

use crate::anim::{Canvas, Dispose, Head, Movie, Place, delay};
use crate::pixels::memory;
use crate::{Fail, Options, Stop};

fn bad(why: &str) -> Fail {
    Fail::Bad(format!("GIF: {why}"))
}

fn cut() -> Fail {
    bad("it is cut")
}

/// Takes the file apart.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], Fail> {
        let (taken, rest) = self.0.split_at_checked(n).ok_or_else(cut)?;
        self.0 = rest;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], Fail> {
        let (taken, rest) = self.0.split_first_chunk().ok_or_else(cut)?;
        self.0 = rest;
        Ok(*taken)
    }

    /// The colors, if `flags` say that there are any.
    fn palette(&mut self, flags: u8) -> Result<Option<&'a [[u8; 3]]>, Fail> {
        if flags & 0x80 == 0 {
            return Ok(None);
        }
        Ok(Some(self.take(3 << ((flags & 7) + 1))?.as_chunks().0))
    }

    /// Blocks of up to 255 bytes, until an empty one.
    fn blocks(&mut self) -> Result<Blocks<'a>, Fail> {
        let all = self.0;
        loop {
            let [len] = self.array()?;
            if len == 0 {
                return Ok(Blocks(all));
            }
            self.take(len.into())?;
        }
    }
}

/// Those that `Reader::blocks` has found.
#[derive(Clone)]
struct Blocks<'a>(&'a [u8]);

impl<'a> Iterator for Blocks<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<Self::Item> {
        let (&len, rest) = self.0.split_first()?;
        if len == 0 {
            return None;
        }
        let (block, rest) = rest.split_at_checked(len.into())?;
        self.0 = rest;
        Some(block)
    }
}

struct Frame<'a> {
    at: Place,
    interlaced: bool,
    dispose: Dispose,
    delay: u64,
    /// The color that is none.
    clear: Option<u8>,
    palette: Option<&'a [[u8; 3]]>,
    code_size: u8,
    data: Blocks<'a>,
}

pub struct Gif<'a> {
    head: Head,
    frames: std::vec::IntoIter<Frame<'a>>,
    canvas: Canvas,
    /// The colors of the pixels of a frame, by number.
    indexed: Vec<u8>,
    stop: &'a Stop,
}

/// What an extension says of the next frame.
#[derive(Clone, Copy)]
struct Control {
    dispose: Dispose,
    delay: u64,
    clear: Option<u8>,
}

const NOTHING_SAID: Control = Control {
    dispose: Dispose::Keep,
    delay: 0,
    clear: None,
};

impl<'a> Gif<'a> {
    /// Looks at all of the structure, and at none of the pixels: nothing is
    /// spent on a file that is cut, or on one with too many frames.
    pub fn open(file: &'a [u8], o: &Options, stop: &'a Stop) -> Result<Self, Fail> {
        let mut r = Reader(&file[6..]);
        let [w0, w1, h0, h1, flags, _background, _aspect] = r.array()?;
        let palette = r.palette(flags)?;
        let mut head = Head {
            width: u16::from_le_bytes([w0, w1]).into(),
            height: u16::from_le_bytes([h0, h1]).into(),
            frames: 0,
            plays: 1,
            lossless: false,
            icc: None,
        };
        let mut frames = Vec::new();
        let mut control = NOTHING_SAID;
        // Many have nothing after the last frame, not even the end.
        while let Some((&kind, rest)) = r.0.split_first() {
            r.0 = rest;
            match kind {
                b';' => break,
                b'!' => {
                    let [label] = r.array()?;
                    let mut blocks = r.blocks()?;
                    match (label, blocks.next()) {
                        (0xf9, Some(&[flags, d0, d1, clear, ..])) => control = said(flags, [d0, d1], clear),
                        (0xff, Some(b"NETSCAPE2.0" | b"ANIMEXTS1.0")) => {
                            for block in blocks {
                                if let [1, n0, n1] = *block {
                                    head.plays = plays(u16::from_le_bytes([n0, n1]));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                b',' => {
                    let [x0, x1, y0, y1, w0, w1, h0, h1, flags] = r.array()?;
                    let number = |a, b| usize::from(u16::from_le_bytes([a, b]));
                    let own = r.palette(flags)?;
                    let [code_size] = r.array()?;
                    let Control { dispose, delay, clear } = core::mem::replace(&mut control, NOTHING_SAID);
                    frames.try_reserve(1).map_err(|_| Fail::NoMemory)?;
                    frames.push(Frame {
                        at: Place {
                            x: number(x0, x1),
                            y: number(y0, y1),
                            width: number(w0, w1),
                            height: number(h0, h1),
                        },
                        interlaced: flags & 0x40 != 0,
                        dispose,
                        delay,
                        clear,
                        palette: own.or(palette),
                        code_size,
                        data: r.blocks()?,
                    });
                }
                _ => return Err(bad("neither a frame nor the end")),
            }
        }
        head.frames = frames.len();
        if frames.is_empty() {
            return Err(bad("no frames"));
        }
        head.check(o)?;
        Ok(Self {
            canvas: Canvas::new(&head)?,
            head,
            frames: frames.into_iter(),
            indexed: Vec::new(),
            stop,
        })
    }
}

fn said(flags: u8, delay: [u8; 2], clear: u8) -> Control {
    Control {
        dispose: match flags >> 2 & 7 {
            2 => Dispose::Clear,
            // 4 is a common mistake for 3, and browsers take it as such.
            3 | 4 => Dispose::Undo,
            _ => Dispose::Keep,
        },
        delay: u64::from(u16::from_le_bytes(delay)) * 10_000,
        clear: (flags & 1 != 0).then_some(clear),
    }
}

/// GIF counts how often it is repeated, where 0 is for ever.
fn plays(repeated: u16) -> u32 {
    match repeated {
        0 => 0,
        n => (u32::from(n) + 1).min(65535),
    }
}

impl Movie for Gif<'_> {
    fn head(&self) -> &Head {
        &self.head
    }

    fn next(&mut self) -> Result<u64, Fail> {
        let frame = self.frames.next().ok_or_else(cut)?;
        let at = frame.at;
        self.canvas.begin(at, frame.dispose)?;
        let palette = frame.palette.ok_or(Fail::Skip("a GIF without colors"))?;
        let pixels = at.width * at.height;
        if self.indexed.len() < pixels {
            self.indexed = Vec::new();
            self.indexed = memory(pixels)?;
        }
        let indexed = &mut self.indexed[..pixels];
        unpack(&frame, indexed, self.stop)?;

        // None for those that let see what is below.
        let mut colors = [None; 256];
        for (to, &[r, g, b]) in colors.iter_mut().zip(palette) {
            *to = Some([r, g, b, 255]);
        }
        if let Some(clear) = frame.clear {
            colors[usize::from(clear)] = None;
        }
        let mut rows = indexed.chunks_exact(at.width);
        let passes: &[(usize, usize)] = if frame.interlaced {
            &[(0, 8), (4, 8), (2, 4), (1, 2)]
        } else {
            &[(0, 1)]
        };
        for &(first, step) in passes {
            for y in (first..at.height).step_by(step) {
                let to = self.canvas.row(at, y).as_chunks_mut::<4>().0;
                for (to, &index) in to.iter_mut().zip(rows.next().into_iter().flatten()) {
                    if let Some(color) = colors[usize::from(index)] {
                        *to = color;
                    }
                }
            }
        }
        Ok(delay(frame.delay))
    }

    fn canvas(&self) -> &[u8] {
        &self.canvas.px
    }

    /// `open` has seen all of it.
    fn finish(&mut self) -> Result<(), Fail> {
        Ok(())
    }
}

/// All pixels have to be there; what comes after them does not matter.
fn unpack(frame: &Frame, mut to: &mut [u8], stop: &Stop) -> Result<(), Fail> {
    if !(1..=8).contains(&frame.code_size) {
        return Err(bad("a size of codes that cannot be"));
    }
    let mut lzw = Decoder::new(BitOrder::Lsb, frame.code_size);
    for mut block in frame.data.clone() {
        if stop.now() {
            return Err(Fail::Stopped);
        }
        while !to.is_empty() {
            let result = lzw.decode_bytes(block, to);
            to = &mut to[result.consumed_out..];
            block = &block[result.consumed_in..];
            match result.status {
                Err(_) if !to.is_empty() => return Err(bad("wrong codes")),
                Ok(weezl::LzwStatus::Ok) if result.consumed_in + result.consumed_out != 0 => {}
                _ => break,
            }
        }
        if to.is_empty() {
            return Ok(());
        }
    }
    Err(bad("too few pixels"))
}
