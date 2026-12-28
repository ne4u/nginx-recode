//! For the tests: converts files on request, one line of tab separated words
//! after the other on stdin.
//!
//!   convert|decode|play FROM TO [option=value...]
//!
//! and answers each with "ok MILLISECONDS", "skip WHY", "bad WHY" or "stopped".
//! "decode" writes the pixels as they are, and answers with their size. "play"
//! does that for all frames of an animation, and answers with how often it plays,
//! and with the milliseconds when each frame begins and the last one ends.

use std::io::{BufRead, stdin};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use recode_image::{Fail, Options, Stop, convert, decode, play};

fn main() {
    for line in stdin().lock().lines() {
        let line = line.unwrap();
        let mut words = line.split('\t');
        let (what, from, to) = (words.next().unwrap(), words.next().unwrap(), words.next().unwrap());
        let (mut o, mut until) = (Options::default(), None);
        for (name, value) in words.map(|w| w.split_once('=').unwrap()) {
            match name {
                "quality" => o.quality = value.parse().unwrap(),
                "method" => o.method = value.parse().unwrap(),
                "png_lossless" => o.png_lossless = value.parse().unwrap(),
                "max_pixels" => o.max_pixels = value.parse().unwrap(),
                "max_animation_pixels" => o.max_animation_pixels = value.parse().unwrap(),
                "timeout" => until = Some(Instant::now() + Duration::from_millis(value.parse().unwrap())),
                _ => panic!("{name}?"),
            }
        }
        let stop = Stop::new(Arc::new(AtomicBool::new(false)), until);
        let data = std::fs::read(from).unwrap();
        let start = Instant::now();
        let result = match what {
            "decode" => decode(&data, &o, &stop).map(|p| (format!("{} {} {}", p.width, p.height, p.alpha), p.data)),
            "play" => {
                let (mut times, mut all) = (String::new(), Vec::new());
                play(&data, &o, &stop, |canvas, time| {
                    times += &format!(" {time}");
                    all.extend(canvas.unwrap_or_default());
                    Ok(())
                })
                .map(|plays| (format!("{plays}{times}"), all))
            }
            _ => convert(&data, &o, &stop).map(|out| (start.elapsed().as_millis().to_string(), out)),
        };
        match result {
            Ok((said, out)) => {
                std::fs::write(to, out).unwrap();
                println!("ok {said}");
            }
            Err(Fail::Skip(why)) => println!("skip {why}"),
            Err(Fail::Bad(why)) => println!("bad {}", why.replace('\n', " ")),
            Err(Fail::Stopped) => println!("stopped"),
            Err(Fail::NoMemory) => println!("no memory"),
        }
    }
}
