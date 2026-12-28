//! No file may crash a conversion, take long, or take much memory.
#![no_main]

use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use libfuzzer_sys::fuzz_target;
use recode_image::{Options, Stop, convert, decode, play};

fuzz_target!(|data: &[u8]| {
    // The first byte picks the options.
    let Some((&how, file)) = data.split_first() else { return };
    let o = Options {
        method: how & 3,
        png_lossless: how & 4 != 0,
        max_pixels: 1 << 16,
        max_animation_pixels: 1 << 18,
        ..Options::default()
    };
    let stop = Stop::new(Arc::new(AtomicBool::new(false)), None);
    if let Ok(px) = decode(file, &o, &stop) {
        let size = px.width as usize * px.height as usize;
        assert_eq!(px.data.len(), size * if px.alpha { 4 } else { 3 });
        assert!(size <= 1 << 16);
    }
    let (mut size, mut all, mut last) = (0, 0, 0);
    let _ = play(file, &o, &stop, |canvas, time| {
        if let Some(canvas) = canvas {
            assert!(size == 0 || size == canvas.len());
            size = canvas.len();
            all += size;
        }
        assert!(time >= last);
        last = time;
        Ok(())
    });
    assert!(all <= 4 << 18);
    if let Ok(webp) = convert(file, &o, &stop) {
        assert!(webp.len() < file.len() && webp.starts_with(b"RIFF"));
    }
});
