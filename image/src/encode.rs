//! libwebp, which is C.

use core::ffi::{c_int, c_void};
use core::marker::PhantomData;
use core::{ptr, slice};

use libwebp_sys as webp;
use webp::WebPEncodingError::{VP8_ENC_ERROR_OUT_OF_MEMORY, VP8_ENC_ERROR_USER_ABORT};

use crate::anim::{Head, Movie};
use crate::{Fail, Options, Pixels, Stop};

/// libwebp cannot be stopped while it packs the transparency. Above method 4,
/// that takes many seconds for more pixels than this.
const SLOW_ALPHA: usize = 4_000_000;
/// Up to how many pixels an image may be tried both ways.
const BOTH: usize = 4_000_000;

fn no_memory() -> Fail {
    Fail::NoMemory
}

/// Where libwebp writes to.
#[derive(Default)]
struct Sink {
    out: Vec<u8>,
    max: usize,
    full: bool,
}

unsafe extern "C" fn write(data: *const u8, len: usize, pic: *const webp::WebPPicture) -> c_int {
    if len == 0 {
        return 1;
    }
    // SAFETY: `still` sets it to its Sink, and libwebp hands over `len` bytes.
    let (sink, data) = unsafe { (&mut *(*pic).custom_ptr.cast::<Sink>(), slice::from_raw_parts(data, len)) };
    if sink.out.len() + len >= sink.max {
        sink.full = true;
        return 0;
    }
    if sink.out.try_reserve(len).is_err() {
        return 0;
    }
    sink.out.extend_from_slice(data);
    1
}

unsafe extern "C" fn progress(_percent: c_int, pic: *const webp::WebPPicture) -> c_int {
    // SAFETY: `Picture::import` sets it to a Stop that outlives the picture.
    let stop = unsafe { &*(*pic).user_data.cast::<Stop>() };
    (!stop.now()).into()
}

struct Picture<'a> {
    pic: webp::WebPPicture,
    /// `pic` refers to it.
    stop: PhantomData<&'a Stop>,
}

impl Drop for Picture<'_> {
    fn drop(&mut self) {
        // SAFETY: made by WebPPictureInit.
        unsafe { webp::WebPPictureFree(&mut self.pic) }
    }
}

impl<'a> Picture<'a> {
    fn new(px: &Pixels, argb: bool, stop: &'a Stop) -> Result<Self, Fail> {
        Self::import(&px.data, px.width, px.height, px.alpha, argb, stop)
    }

    /// One of an animation.
    fn rgba(px: &[u8], width: u32, height: u32, stop: &'a Stop) -> Result<Self, Fail> {
        Self::import(px, width, height, true, true, stop)
    }

    fn import(px: &[u8], width: u32, height: u32, alpha: bool, argb: bool, stop: &'a Stop) -> Result<Self, Fail> {
        let mut pic = webp::WebPPicture::new().map_err(|()| no_memory())?;
        pic.use_argb = argb.into();
        pic.width = width as c_int;
        pic.height = height as c_int;
        pic.writer = Some(write);
        pic.progress_hook = Some(progress);
        pic.user_data = ptr::from_ref(stop).cast_mut().cast::<c_void>();
        let mut it = Self { pic, stop: PhantomData };
        let bytes = if alpha { 4 } else { 3 };
        assert_eq!(px.len(), width as usize * height as usize * bytes);
        let stride = width as c_int * bytes as c_int;
        // SAFETY: the assertion says that all of it is there.
        let ok = unsafe {
            if alpha {
                webp::WebPPictureImportRGBA(&mut it.pic, px.as_ptr(), stride)
            } else {
                webp::WebPPictureImportRGB(&mut it.pic, px.as_ptr(), stride)
            }
        };
        if ok == 0 { Err(no_memory()) } else { Ok(it) }
    }

    fn encode(&mut self, config: &webp::WebPConfig, max: usize) -> Result<Vec<u8>, Fail> {
        let mut sink = Sink { max, ..Sink::default() };
        self.pic.custom_ptr = (&raw mut sink).cast::<c_void>();
        // SAFETY: both pointers are good until the call returns.
        let ok = unsafe { webp::WebPEncode(config, &mut self.pic) };
        self.pic.custom_ptr = ptr::null_mut();
        if ok != 0 {
            Ok(sink.out)
        } else if sink.full {
            Err(Fail::Skip("no smaller as WebP"))
        } else if self.pic.error_code == VP8_ENC_ERROR_USER_ABORT {
            Err(Fail::Stopped)
        } else {
            Err(Fail::Bad(format!("WebP: {:?}", self.pic.error_code)))
        }
    }
}

/// How to write a still image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Way {
    Lossy,
    Lossless,
    /// Both, if it is not too large, and then the smaller one.
    Smaller,
}

fn config(o: &Options, lossless: bool) -> Result<webp::WebPConfig, Fail> {
    let mut config = webp::WebPConfig::new().map_err(|()| no_memory())?;
    config.method = o.method.into();
    config.lossless = lossless.into();
    // With lossless, that is the effort.
    config.quality = if lossless { 75.0 } else { o.quality };
    Ok(config)
}

/// An image of less than `max` bytes.
pub fn still(mut px: Pixels, o: &Options, way: Way, max: usize, stop: &Stop) -> Result<Vec<u8>, Fail> {
    if stop.now() {
        return Err(Fail::Stopped);
    }
    let pixels = px.width as usize * px.height as usize;
    let way = if way == Way::Smaller && pixels > BOTH {
        Way::Lossy
    } else {
        way
    };
    let mut pic = Picture::new(&px, way != Way::Lossy, stop)?;
    px.data = Vec::new();

    // SAFETY: a picture with pixels.
    let slow = pixels > SLOW_ALPHA && unsafe { webp::WebPPictureHasTransparency(&pic.pic) } != 0;
    let mut encode = |lossless, max| {
        let mut config = config(o, lossless)?;
        if slow {
            config.method = config.method.min(4);
        }
        pic.encode(&config, max)
    };
    let out = match way {
        Way::Lossy => encode(false, max)?,
        Way::Lossless => encode(true, max)?,
        Way::Smaller => match encode(true, max) {
            Ok(out) => match encode(false, out.len()) {
                Err(Fail::Skip(_)) => out,
                smaller => smaller?,
            },
            Err(Fail::Skip(_)) => encode(false, max)?,
            Err(e) => return Err(e),
        },
    };
    with_profile(out, px.icc.as_deref(), max)
}

/// libwebp's encoder of animations.
struct Encoder(*mut webp::WebPAnimEncoder);

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: made by WebPAnimEncoderNew, or null.
        unsafe { webp::WebPAnimEncoderDelete(self.0) }
    }
}

/// An animation of less than `max` bytes.
pub fn movie(movie: &mut dyn Movie, o: &Options, max: usize, stop: &Stop) -> Result<Vec<u8>, Fail> {
    let Head {
        width,
        height,
        plays,
        lossless,
        ..
    } = *movie.head();
    let config = config(o, lossless)?;
    // SAFETY: plain memory, which the next call fills.
    let mut options: webp::WebPAnimEncoderOptions = unsafe { core::mem::zeroed() };
    // SAFETY: libwebp gets its own version, and memory that is good.
    let encoder = unsafe {
        let version = webp::WEBP_MUX_ABI_VERSION as c_int;
        if webp::WebPAnimEncoderOptionsInitInternal(&mut options, version) == 0 {
            return Err(no_memory());
        }
        // For each frame what is smaller.
        options.allow_mixed = (!lossless).into();
        options.anim_params.loop_count = plays.min(65535) as c_int;
        Encoder(webp::WebPAnimEncoderNewInternal(
            width as c_int,
            height as c_int,
            &options,
            version,
        ))
    };
    if encoder.0.is_null() {
        return Err(no_memory());
    }

    let mut holes = false;
    let icc = movie.head().icc.clone();
    crate::frames(movie, stop, &mut |canvas, time| {
        let Some(canvas) = canvas else {
            // SAFETY: that is how to say when the last one ends.
            let ok = unsafe { webp::WebPAnimEncoderAdd(encoder.0, ptr::null_mut(), time, ptr::null()) };
            return if ok == 0 { Err(no_memory()) } else { Ok(()) };
        };
        holes = holes || canvas.as_chunks::<4>().0.iter().any(|px| px[3] == 0);
        let mut pic = Picture::rgba(canvas, width, height, stop)?;
        // SAFETY: the encoder keeps nothing of the picture.
        if unsafe { webp::WebPAnimEncoderAdd(encoder.0, &mut pic.pic, time, &config) } == 0 {
            return Err(match pic.pic.error_code {
                VP8_ENC_ERROR_USER_ABORT => Fail::Stopped,
                VP8_ENC_ERROR_OUT_OF_MEMORY => no_memory(),
                e => Fail::Bad(format!("WebP: {e:?}")),
            });
        }
        Ok(())
    })?;

    let mut all = Data::default();
    // SAFETY: an encoder that has seen the end.
    if unsafe { webp::WebPAnimEncoderAssemble(encoder.0, &mut all.0) } == 0 {
        return Err(no_memory());
    }
    let mut out = with_profile(all.copy()?, icc.as_deref(), max)?;
    // libwebp looks for transparent pixels in the frames, but not at what they
    // leave when they are cleared, and viewers then show black there.
    if holes && out.get(12..16) == Some(b"VP8X") {
        out[20] |= webp::WebPFeatureFlags::ALPHA_FLAG as u8;
    }
    Ok(out)
}

/// Memory of libwebp.
struct Data(webp::WebPData);

impl Default for Data {
    fn default() -> Self {
        Self(webp::WebPData {
            bytes: ptr::null(),
            size: 0,
        })
    }
}

impl Drop for Data {
    fn drop(&mut self) {
        // SAFETY: from libwebp, or null.
        unsafe { webp::WebPFree(self.0.bytes.cast_mut().cast()) }
    }
}

impl Data {
    fn copy(&self) -> Result<Vec<u8>, Fail> {
        let mut out = Vec::new();
        out.try_reserve_exact(self.0.size).map_err(|_| no_memory())?;
        if !self.0.bytes.is_null() {
            // SAFETY: libwebp says that it is that long.
            out.extend_from_slice(unsafe { slice::from_raw_parts(self.0.bytes, self.0.size) });
        }
        Ok(out)
    }
}

/// `image` with a color profile, without which the photo of a camera with more
/// colors looks dull.
fn with_profile(image: Vec<u8>, icc: Option<&[u8]>, max: usize) -> Result<Vec<u8>, Fail> {
    let out = match icc {
        None => image,
        Some(icc) => {
            let data = |b: &[u8]| webp::WebPData {
                bytes: b.as_ptr(),
                size: b.len(),
            };
            let (image, icc) = (data(&image), data(icc));
            let mut all = Data::default();
            // SAFETY: the mux only refers to `image` and `icc`, and is gone
            // before them.
            unsafe {
                let mux = webp::WebPMuxCreateInternal(&image, 0, webp::WEBP_MUX_ABI_VERSION as c_int);
                if mux.is_null() {
                    return Err(no_memory());
                }
                let ok = webp::WebPMuxSetChunk(mux, c"ICCP".as_ptr(), &icc, 0) == webp::WebPMuxError::WEBP_MUX_OK
                    && webp::WebPMuxAssemble(mux, &mut all.0) == webp::WebPMuxError::WEBP_MUX_OK;
                webp::WebPMuxDelete(mux);
                if !ok {
                    return Err(no_memory());
                }
            }
            all.copy()?
        }
    };
    if out.len() < max {
        Ok(out)
    } else {
        Err(Fail::Skip("no smaller as WebP"))
    }
}
