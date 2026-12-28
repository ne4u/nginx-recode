//! JPEG, PNG and GIF images as WebP. Knows nothing of nginx, and may take long:
//! run it on a thread of its own.
//!
//! An image is only converted if the result looks the same. What WebP cannot
//! say, or what browsers do not agree on, is an [`Fail::Skip`], and the caller
//! goes on with the original.

mod anim;
mod encode;
mod exif;
mod gif;
mod jpeg;
mod pixels;
mod png;
mod stop;

use anim::{Clock, Movie};
pub use pixels::Pixels;
pub use stop::Stop;

/// The largest side that WebP can have.
pub const MAX_SIDE: u32 = 16383;

#[derive(Clone, Debug, PartialEq)]
pub struct Options {
    /// 0 to 100, for the lossy images.
    pub quality: f32,
    /// 0 to 6: more work for smaller files.
    pub method: u8,
    /// Keeps every pixel of a PNG as it is.
    pub png_lossless: bool,
    /// Images with more pixels are left alone: a file of some kB can have many.
    pub max_pixels: u64,
    /// The same for the pixels of all frames of an animation together, each
    /// taken as large as the whole.
    pub max_animation_pixels: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            quality: 80.0,
            method: 4,
            png_lossless: false,
            max_pixels: 16_000_000,
            max_animation_pixels: 32_000_000,
        }
    }
}

/// Why there is no WebP.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Fail {
    /// A fine image, but not one to convert.
    Skip(&'static str),
    /// Damaged, or not what it says it is.
    Bad(String),
    /// [`Stop`] said so.
    Stopped,
    NoMemory,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Jpeg,
    Png,
    Gif,
}

impl Format {
    /// How many bytes [`Format::of`] wants to see.
    pub const NEEDS: usize = 8;

    /// Goes by the first bytes, whatever the server calls it.
    pub fn of(data: &[u8]) -> Option<Self> {
        if data.starts_with(b"\xff\xd8\xff") {
            Some(Self::Jpeg)
        } else if data.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Self::Png)
        } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
            Some(Self::Gif)
        } else {
            None
        }
    }
}

/// What is in a file.
enum Image<'a> {
    Still(Pixels),
    Movie(Box<dyn Movie + 'a>),
}

fn load<'a>(data: &'a [u8], o: &Options, stop: &'a Stop) -> Result<Image<'a>, Fail> {
    let mut movie: Box<dyn Movie> = match Format::of(data) {
        Some(Format::Jpeg) => return jpeg::load(data, o, stop).map(Image::Still),
        Some(Format::Png) => match png::load(data, o, stop)? {
            png::Png::Still(px) => return Ok(Image::Still(px)),
            png::Png::Animated(png) => png,
        },
        Some(Format::Gif) => Box::new(gif::Gif::open(data, o, stop)?),
        None => return Err(Fail::Skip("neither JPEG, PNG nor GIF")),
    };
    if movie.head().frames > 1 {
        return Ok(Image::Movie(movie));
    }
    movie.next()?;
    movie.finish()?;
    let mut data = pixels::memory(movie.canvas().len())?;
    data.copy_from_slice(movie.canvas());
    let head = movie.head();
    Ok(Image::Still(Pixels {
        width: head.width,
        height: head.height,
        alpha: true,
        data,
        icc: head.icc.clone(),
    }))
}

/// A decoder that was interrupted calls it a read error.
fn or_stopped<T>(result: Result<T, Fail>, stop: &Stop) -> Result<T, Fail> {
    result.map_err(|e| if stop.now() { Fail::Stopped } else { e })
}

/// The pixels as they are to be shown, turned upright. Not for animations.
pub fn decode(data: &[u8], o: &Options, stop: &Stop) -> Result<Pixels, Fail> {
    match or_stopped(load(data, o, stop), stop)? {
        Image::Still(px) => Ok(px),
        Image::Movie(_) => Err(Fail::Skip("an animation")),
    }
}

/// Plays an animation: `each` gets all that is to be seen, in RGBA, and the
/// milliseconds when that begins, and at last nothing and the end. Returns how
/// often to play it, where 0 is for ever.
pub fn play(
    data: &[u8],
    o: &Options,
    stop: &Stop,
    mut each: impl FnMut(Option<&[u8]>, i32) -> Result<(), Fail>,
) -> Result<u32, Fail> {
    match or_stopped(load(data, o, stop), stop)? {
        Image::Still(_) => Err(Fail::Skip("not an animation")),
        Image::Movie(mut movie) => {
            or_stopped(frames(movie.as_mut(), stop, &mut each), stop)?;
            Ok(movie.head().plays)
        }
    }
}

type Each<'a> = dyn FnMut(Option<&[u8]>, i32) -> Result<(), Fail> + 'a;

fn frames(movie: &mut dyn Movie, stop: &Stop, each: &mut Each) -> Result<(), Fail> {
    let mut clock = Clock::default();
    for _ in 0..movie.head().frames {
        if stop.now() {
            return Err(Fail::Stopped);
        }
        let delay = movie.next()?;
        each(Some(movie.canvas()), clock.now())?;
        clock.add(delay)?;
    }
    movie.finish()?;
    each(None, clock.now())
}

/// `data` as WebP, if that is smaller.
pub fn convert(data: &[u8], o: &Options, stop: &Stop) -> Result<Vec<u8>, Fail> {
    let result = load(data, o, stop).and_then(|image| match image {
        Image::Still(px) => {
            let way = match Format::of(data) {
                Some(Format::Png) if o.png_lossless => encode::Way::Lossless,
                // Those of few colors are often smaller that way.
                Some(Format::Gif) => encode::Way::Smaller,
                _ => encode::Way::Lossy,
            };
            encode::still(px, o, way, data.len(), stop)
        }
        Image::Movie(mut movie) => encode::movie(movie.as_mut(), o, data.len(), stop),
    });
    or_stopped(result, stop)
}

fn check_size(w: u32, h: u32, o: &Options) -> Result<(), Fail> {
    if w == 0 || h == 0 {
        Err(Fail::Bad("no pixels".into()))
    } else if w > MAX_SIDE || h > MAX_SIDE || u64::from(w) * u64::from(h) > o.max_pixels {
        Err(Fail::Skip("too many pixels"))
    } else {
        Ok(())
    }
}

/// What a color profile is for, or `None` if it is not one.
fn profile_space(icc: &[u8]) -> Option<&[u8]> {
    (icc.len() >= 128 && &icc[36..40] == b"acsp").then(|| &icc[16..20])
}

/// The profile to pass on for pixels that were `gray` before they became RGB.
fn profile(icc: Option<Vec<u8>>, gray: bool, rgb_fits_gray: bool) -> Result<Option<Vec<u8>>, Fail> {
    let Some(icc) = icc else { return Ok(None) };
    match profile_space(&icc) {
        Some(b"RGB ") if !gray || rgb_fits_gray => Ok(Some(icc)),
        // It would have to become one for RGB.
        Some(b"GRAY") if gray => Err(Fail::Skip("a profile for gray")),
        // Browsers, too, ignore one that does not fit.
        _ => Ok(None),
    }
}
