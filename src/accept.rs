//! The headers Accept and Accept-Encoding, RFC 9110 section 12.5.

/// Whether one line of it names image/webp. Wildcards do not count: browsers
/// send them whatever they can show.
pub fn takes_webp(line: &[u8]) -> bool {
    split(line, b',').any(|element| {
        let (name, weight) = weighted(element);
        name.eq_ignore_ascii_case(b"image/webp") && weight != 0
    })
}

/// How much a client wants each of what we can make, in thousandths. 0: not.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Encodings {
    pub zstd: u16,
    pub brotli: u16,
}

/// From all lines of Accept-Encoding.
pub fn encodings<'a>(lines: impl Iterator<Item = &'a [u8]>) -> Encodings {
    let (mut zstd, mut brotli, mut others) = (None, None, None);
    for line in lines {
        for element in split(line, b',') {
            let (name, weight) = weighted(element);
            let of = match name {
                b"*" => &mut others,
                _ if name.eq_ignore_ascii_case(b"zstd") => &mut zstd,
                _ if name.eq_ignore_ascii_case(b"br") => &mut brotli,
                _ => continue,
            };
            *of = Some(weight);
        }
    }
    Encodings {
        zstd: zstd.or(others).unwrap_or(0),
        brotli: brotli.or(others).unwrap_or(0),
    }
}

/// The name of an element of a list, and its weight.
fn weighted(element: &[u8]) -> (&[u8], u16) {
    let mut parts = split(element, b';');
    let name = parts.next().unwrap_or_default();
    let mut weights = parts.filter_map(|p| match p {
        [b'q' | b'Q', b'=', weight @ ..] => Some(weight),
        _ => None,
    });
    let weight = match (weights.next(), weights.next()) {
        (None, _) => 1000,
        (Some(weight), None) => thousandths(weight).unwrap_or(0),
        // Two are ambiguous.
        _ => 0,
    };
    (name, weight)
}

/// "0" ["." 0*3DIGIT] / "1" ["." 0*3"0"]
fn thousandths(weight: &[u8]) -> Option<u16> {
    let (first, digits) = match weight {
        [first @ (b'0' | b'1')] => (first, &[][..]),
        [first @ (b'0' | b'1'), b'.', digits @ ..] if digits.len() <= 3 => (first, digits),
        _ => return None,
    };
    let mut sum = u16::from(first - b'0');
    for i in 0..3 {
        let digit = digits.get(i).unwrap_or(&b'0');
        sum = sum * 10 + digit.is_ascii_digit().then(|| u16::from(digit - b'0'))?;
    }
    (sum <= 1000).then_some(sum)
}

/// The trimmed pieces between `at`, but for those inside quotes.
fn split(line: &[u8], at: u8) -> impl Iterator<Item = &[u8]> {
    let mut rest = Some(line);
    core::iter::from_fn(move || {
        let line = rest?;
        let (mut quoted, mut escaped) = (false, false);
        let end = line.iter().position(|&c| {
            if escaped {
                escaped = false;
            } else if quoted && c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                quoted = !quoted;
            }
            c == at && !quoted
        });
        rest = end.map(|end| &line[end + 1..]);
        Some(line[..end.unwrap_or(line.len())].trim_ascii())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webp_by_name_only() {
        for yes in [
            "image/webp",
            "image/avif,image/webp,*/*;q=0.8",
            "IMAGE/WEBP;q=0.1",
            "image/webp;q=1.000",
            "image/webp ; Q=0.001 ,text/html",
            "a/b;c=\"image/x,\\\",\", image/webp",
            "image/webp;level=1",
            ",, image/webp",
        ] {
            assert!(takes_webp(yes.as_bytes()), "{yes}");
        }
        for no in [
            "",
            "*/*",
            "image/*",
            "image/webpx",
            "ximage/webp",
            "image/webp;q=0",
            "image/webp;q=0.000",
            "image/webp;q=1.001",
            "image/webp;q=2",
            "image/webp;q=0.0001",
            "image/webp;q=",
            "image/webp;q=x",
            "image/webp;q=1;q=0",
            "a/b;c=\", image/webp",
            "text/html;x=image/webp",
        ] {
            assert!(!takes_webp(no.as_bytes()), "{no}");
        }
    }

    #[test]
    fn encodings_by_weight() {
        let of = |lines: &[&str]| {
            let e = encodings(lines.iter().map(|l| l.as_bytes()));
            (e.zstd, e.brotli)
        };
        for (lines, want) in [
            (&["gzip, deflate, br, zstd"][..], (1000, 1000)),
            (&["gzip, deflate"], (0, 0)),
            (&[""], (0, 0)),
            (&[], (0, 0)),
            (&["ZSTD;q=0.5 , Br ; q=0.8"], (500, 800)),
            (&["gzip", "br", "zstd;q=0.001"], (1, 1000)),
            (&["zstd;q=0, br;q=0.000"], (0, 0)),
            (&["*"], (1000, 1000)),
            (&["br;q=0, *;q=0.3"], (300, 0)),
            (&["*;q=0, br"], (0, 1000)),
            (&["identity;q=1, *;q=0"], (0, 0)),
            (&["br;q=x, zstd;q=1.5"], (0, 0)),
            (&["br;q=0.5;q=1"], (0, 0)),
            (&["zstdx, xbr, x-zstd, brotli"], (0, 0)),
        ] {
            assert_eq!(of(lines), want, "{lines:?}");
        }
    }
}
