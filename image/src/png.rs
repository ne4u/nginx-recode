use png::{ColorType, Decoder, DecodingError, Limits, Reader, Transformations};

use crate::anim::{Canvas, Dispose, Head, Movie, Place, delay};
use crate::pixels::memory;
use crate::stop::Source;
use crate::{Fail, Options, Pixels, Stop, check_size, exif, profile};

/// For what the decoder keeps besides the pixels, a color profile for example.
const SIDE_MEMORY: usize = 16 << 20;

fn bad(e: DecodingError) -> Fail {
    Fail::Bad(format!("PNG: {e}"))
}

/// The chunks of a file.
struct Chunks<'a>(&'a [u8]);

struct Chunk<'a> {
    kind: &'a [u8],
    data: &'a [u8],
    both: &'a [u8],
    checksum: u32,
}

impl Chunk<'_> {
    /// The fuzzer cannot find the right one, and tries what comes after it.
    fn check(&self) -> Result<(), Fail> {
        if cfg!(fuzzing) || crc32fast::hash(self.both) == self.checksum {
            Ok(())
        } else {
            Err(Fail::Bad("PNG: a wrong checksum".into()))
        }
    }
}

impl<'a> Iterator for Chunks<'a> {
    type Item = Chunk<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let (len, rest) = self.0.split_first_chunk::<4>()?;
        let len = usize::try_from(u32::from_be_bytes(*len)).ok()?;
        let (both, rest) = rest.split_at_checked(len.checked_add(4)?)?;
        let (checksum, rest) = rest.split_first_chunk()?;
        self.0 = rest;
        let (kind, data) = both.split_at(4);
        Some(Chunk {
            kind,
            data,
            both,
            checksum: u32::from_be_bytes(*checksum),
        })
    }
}

/// What the chunks say of an animation.
#[derive(Default)]
struct Animation {
    frames: u32,
    plays: u32,
    /// The fcTL chunks.
    controls: Vec<Control>,
    /// The image before the first frame is for those who cannot play it.
    other_first: bool,
}

struct Control {
    at: Place,
    dispose: Dispose,
    delay: u64,
    /// Transparent pixels let see what is below.
    blend: bool,
}

impl Control {
    fn of(data: &[u8]) -> Option<Self> {
        let (numbers, rest) = data.split_first_chunk::<20>()?;
        let &[n0, n1, d0, d1, dispose, blend] = rest else {
            return None;
        };
        let number = |i: usize| u32::from_be_bytes(numbers.as_chunks().0[i]) as usize;
        let per = match u16::from_be_bytes([d0, d1]) {
            0 => 100,
            n => u64::from(n),
        };
        Some(Self {
            at: Place {
                width: number(1),
                height: number(2),
                x: number(3),
                y: number(4),
            },
            dispose: match dispose {
                0 => Dispose::Keep,
                1 => Dispose::Clear,
                2 => Dispose::Undo,
                _ => return None,
            },
            delay: (u64::from(u16::from_be_bytes([n0, n1])) * 1_000_000 + per / 2) / per,
            blend: match blend {
                0 => false,
                1 => true,
                _ => return None,
            },
        })
    }
}

/// Whether the pixels, and a color profile, say all of how the image looks.
/// WebP has no place for the other ways to describe colors, and browsers do
/// not agree on whether a PNG is to be turned.
fn check_plain(file: &[u8]) -> Result<Option<Animation>, Fail> {
    /// What sRGB is in the terms of cHRM: white, red, green, blue.
    const SRGB: [u32; 8] = [31270, 32900, 64000, 33000, 30000, 60000, 15000, 6000];
    // Within a hundredth.
    let near = |v: &[u8; 4], want: u32| u32::from_be_bytes(*v).abs_diff(want) <= 1000;
    let (mut known, mut odd, mut pixels) = (false, false, false);
    let mut animation = None::<Animation>;
    for chunk in Chunks(&file[8..]) {
        let data = chunk.data;
        // The decoder looks at those of the others that matter.
        if matches!(chunk.kind, b"acTL" | b"fcTL" | b"fdAT") {
            chunk.check()?;
        }
        match chunk.kind {
            b"IDAT" => {
                if let Some(a) = &mut animation
                    && !pixels
                {
                    a.other_first = a.controls.is_empty();
                }
                pixels = true;
            }
            b"fcTL" => {
                if let Some(a) = &mut animation {
                    let control = Control::of(data).ok_or_else(|| Fail::Bad("PNG: a frame that cannot be".into()))?;
                    a.controls.try_reserve(1).map_err(|_| Fail::NoMemory)?;
                    a.controls.push(control);
                }
            }
            // This one may also come after the pixels.
            b"eXIf" if exif::orientation(data) != 1 => return Err(Fail::Skip("a PNG to be turned")),
            _ if pixels => {}
            // The decoder, too, goes by the first one that makes sense.
            b"acTL" if animation.is_none() => {
                if let &[f0, f1, f2, f3, p0, p1, p2, p3] = data
                    && f0 | p0 < 0x80
                    && [f0, f1, f2, f3] != [0; 4]
                {
                    animation = Some(Animation {
                        frames: u32::from_be_bytes([f0, f1, f2, f3]),
                        plays: u32::from_be_bytes([p0, p1, p2, p3]),
                        ..Animation::default()
                    });
                }
            }
            // sRGB in full range.
            b"cICP" if data != [1, 13, 0, 1] => return Err(Fail::Skip("a PNG in other colors than sRGB")),
            // These count more than the two below.
            b"cICP" | b"iCCP" | b"sRGB" => known = true,
            b"gAMA" => odd |= data.first_chunk().is_some_and(|v| !near(v, 45455)),
            b"cHRM" if data.len() == 32 => {
                odd |= data.as_chunks().0.iter().zip(SRGB).any(|(v, want)| !near(v, want));
            }
            _ => {}
        }
    }
    if odd && !known {
        return Err(Fail::Skip("a PNG in other colors than sRGB"));
    }
    match &animation {
        Some(a) if a.controls.len() != a.frames as usize => Err(Fail::Bad("PNG: frames are missing".into())),
        _ => Ok(animation),
    }
}

/// The pixels of a file, in the order of the file.
struct Decoded<'a> {
    png: Reader<Source<'a>>,
    color: ColorType,
}

impl<'a> Decoded<'a> {
    fn open(file: &'a [u8], stop: &'a Stop, check: impl FnOnce(u32, u32) -> Result<(), Fail>) -> Result<Self, Fail> {
        let mut decoder = Decoder::new_with_limits(Source::new(file, stop), Limits { bytes: SIDE_MEMORY });
        decoder.set_ignore_text_chunk(true);
        decoder.set_transformations(Transformations::normalize_to_color8());
        let info = decoder.read_header_info().map_err(bad)?;
        check(info.width, info.height)?;
        let png = decoder.read_info().map_err(bad)?;
        let (color, _) = png.output_color_type();
        Ok(Self { png, color })
    }

    fn alpha(&self) -> bool {
        matches!(self.color, ColorType::Rgba | ColorType::GrayscaleAlpha)
    }

    fn icc(&self) -> Result<Option<Vec<u8>>, Fail> {
        let gray = matches!(self.color, ColorType::Grayscale | ColorType::GrayscaleAlpha);
        // An RGB profile in a gray PNG is an error, which browsers see as well.
        let icc = self.png.info().icc_profile.as_ref().map(|icc| icc.to_vec());
        profile(icc, gray, false)
    }

    /// Room for any of the images in it.
    fn memory(&self) -> Result<Vec<u8>, Fail> {
        memory(self.png.output_buffer_size().ok_or(Fail::Skip("too many pixels"))?)
    }
}

pub enum Png<'a> {
    Still(Pixels),
    Animated(Box<Apng<'a>>),
}

pub fn load<'a>(file: &'a [u8], o: &Options, stop: &'a Stop) -> Result<Png<'a>, Fail> {
    match check_plain(file)? {
        None => still(file, o, stop).map(Png::Still),
        Some(animation) => Apng::open(file, animation, o, stop).map(|a| Png::Animated(Box::new(a))),
    }
}

fn still(file: &[u8], o: &Options, stop: &Stop) -> Result<Pixels, Fail> {
    let mut size = (0, 0);
    let mut file = Decoded::open(file, stop, |w, h| {
        size = (w, h);
        check_size(w, h, o)
    })?;
    let (w, h) = size;
    let (icc, alpha) = (file.icc()?, file.alpha());
    let mut px = file.memory()?;
    file.png.next_frame(&mut px).map_err(bad)?;
    // Whether the end is there, too.
    file.png.finish().map_err(bad)?;

    let data = match file.color {
        ColorType::Rgb | ColorType::Rgba => px,
        ColorType::Grayscale => gray_to_color::<1, 3>(&px)?,
        ColorType::GrayscaleAlpha => gray_to_color::<2, 4>(&px)?,
        ColorType::Indexed => return Err(Fail::Bad("PNG: a palette is left".into())),
    };
    if data.len() != w as usize * h as usize * if alpha { 4 } else { 3 } {
        return Err(Fail::Bad("PNG: unexpected size".into()));
    }
    Ok(Pixels {
        width: w,
        height: h,
        alpha,
        data,
        icc,
    })
}

/// An animated PNG.
pub struct Apng<'a> {
    head: Head,
    file: Decoded<'a>,
    controls: std::vec::IntoIter<Control>,
    canvas: Canvas,
    /// One frame, as it comes.
    px: Vec<u8>,
    first: bool,
    other_first: bool,
}

impl<'a> Apng<'a> {
    fn open(file: &'a [u8], animation: Animation, o: &Options, stop: &'a Stop) -> Result<Self, Fail> {
        let mut head = Head {
            width: 0,
            height: 0,
            frames: animation.controls.len(),
            plays: animation.plays,
            lossless: o.png_lossless,
            icc: None,
        };
        let file = Decoded::open(file, stop, |w, h| {
            (head.width, head.height) = (w, h);
            head.check(o)
        })?;
        head.icc = file.icc()?;
        Ok(Self {
            canvas: Canvas::new(&head)?,
            px: file.memory()?,
            head,
            file,
            controls: animation.controls.into_iter(),
            first: true,
            other_first: animation.other_first,
        })
    }
}

impl Movie for Apng<'_> {
    fn head(&self) -> &Head {
        &self.head
    }

    fn next(&mut self) -> Result<u64, Fail> {
        let frame = self
            .controls
            .next()
            .ok_or(Fail::Bad("PNG: frames are missing".into()))?;
        let Place { width, height, .. } = frame.at;
        // The standard wants the first one in full, and nothing before it.
        let dispose = match frame.dispose {
            Dispose::Undo if self.first => Dispose::Clear,
            other => other,
        };
        if self.first && self.other_first {
            self.file.png.next_frame(&mut self.px).map_err(bad)?;
        }
        self.first = false;
        self.canvas.begin(frame.at, dispose)?;
        let got = self.file.png.next_frame(&mut self.px).map_err(bad)?;
        if (got.width as usize, got.height as usize) != (width, height) {
            return Err(Fail::Bad("PNG: a frame of another size".into()));
        }
        // The decoder leaves the rows of an interlaced one as far apart as those
        // of the whole image.
        let row = if self.file.png.info().interlaced {
            self.px.len() / self.head.height as usize
        } else {
            got.line_size
        };
        for (y, from) in self.px.chunks_exact(row).take(height).enumerate() {
            let to = self.canvas.row(frame.at, y).as_chunks_mut::<4>().0.iter_mut();
            match self.file.color {
                ColorType::Rgb => to
                    .zip(from.as_chunks().0)
                    .for_each(|(to, &[r, g, b])| *to = [r, g, b, 255]),
                ColorType::Grayscale => to.zip(from).for_each(|(to, &v)| *to = [v, v, v, 255]),
                ColorType::Rgba => to
                    .zip(from.as_chunks().0)
                    .for_each(|(to, px)| put(to, *px, frame.blend)),
                ColorType::GrayscaleAlpha => to
                    .zip(from.as_chunks().0)
                    .for_each(|(to, &[v, a])| put(to, [v, v, v, a], frame.blend)),
                ColorType::Indexed => return Err(Fail::Bad("PNG: a palette is left".into())),
            }
        }
        Ok(delay(frame.delay))
    }

    fn canvas(&self) -> &[u8] {
        &self.canvas.px
    }

    fn finish(&mut self) -> Result<(), Fail> {
        self.file.png.finish().map_err(bad)
    }
}

/// One pixel onto another, as the standard says.
fn put(to: &mut [u8; 4], px: [u8; 4], blend: bool) {
    let (above, below) = (u32::from(px[3]), u32::from(to[3]));
    if !blend || above == 255 || below == 0 {
        *to = px;
    } else if above != 0 {
        // Opacities, in 255ths of 255ths.
        let (above, below) = (above * 255, below * (255 - above));
        let all = above + below;
        for (to, new) in to.iter_mut().zip(px).take(3) {
            *to = ((u32::from(new) * above + u32::from(*to) * below + all / 2) / all) as u8;
        }
        to[3] = ((all + 127) / 255) as u8;
    }
}

fn gray_to_color<const FROM: usize, const TO: usize>(gray: &[u8]) -> Result<Vec<u8>, Fail> {
    let mut px = memory(gray.len() / FROM * TO)?;
    for (to, from) in px.as_chunks_mut::<TO>().0.iter_mut().zip(gray.as_chunks::<FROM>().0) {
        to[..3].fill(from[0]);
        if FROM == 2 {
            to[3] = from[1];
        }
    }
    Ok(px)
}
