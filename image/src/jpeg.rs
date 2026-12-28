use zune_core::bytestream::ZCursor;
use zune_core::colorspace::ColorSpace;
use zune_core::options::DecoderOptions;
use zune_jpeg::JpegDecoder;
use zune_jpeg::errors::DecodeErrors;

use crate::pixels::{memory, turn};
use crate::{Fail, Options, Pixels, Stop, check_size, exif, profile};

/// Of a progressive file: a tiny one can hold thousands, each of which goes
/// over the whole image.
const MAX_SCANS: usize = 100;

fn bad(e: DecodeErrors) -> Fail {
    match e {
        DecodeErrors::Cancelled => Fail::Stopped,
        e => Fail::Bad(format!("JPEG: {e:?}")),
    }
}

pub fn load(data: &[u8], o: &Options, stop: &Stop) -> Result<Pixels, Fail> {
    let options = DecoderOptions::default()
        // Damaged files stay as they are.
        .set_strict_mode(true)
        // `check_size` has the say.
        .set_max_width(usize::from(u16::MAX))
        .set_max_height(usize::from(u16::MAX))
        .jpeg_set_max_scans(MAX_SCANS)
        .jpeg_set_out_colorspace(ColorSpace::RGB);
    let mut jpeg = JpegDecoder::new_with_options(ZCursor::new(data), options);
    jpeg.set_cancel(stop.clone());
    jpeg.decode_headers().map_err(bad)?;
    let (w, h) = jpeg.dimensions().ok_or(Fail::Bad("JPEG: no size".into()))?;
    check_size(w as u32, h as u32, o)?;
    let gray = match jpeg.input_colorspace() {
        Some(ColorSpace::Luma) => true,
        Some(ColorSpace::YCbCr | ColorSpace::RGB) => false,
        // CMYK needs color management to look right.
        _ => return Err(Fail::Skip("a JPEG in other colors than RGB")),
    };
    let icc = profile(jpeg.icc_profile(), gray, true)?;
    let orientation = jpeg.exif().map_or(1, |e| exif::orientation(e));

    let mut px = memory(w * h * 3)?;
    if jpeg.output_buffer_size() != Some(px.len()) {
        return Err(Fail::Bad("JPEG: unexpected size".into()));
    }
    jpeg.decode_into(&mut px).map_err(bad)?;
    drop(jpeg);
    let (data, w, h) = turn::<3>(px, w, h, orientation)?;
    Ok(Pixels {
        width: w as u32,
        height: h as u32,
        alpha: false,
        data,
        icc,
    })
}
