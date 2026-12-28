//! The Accept header, RFC 9110 section 12.5.1.

/// Whether one line of it names image/webp. Wildcards do not count: browsers
/// send them whatever they can show.
pub fn takes_webp(line: &[u8]) -> bool {
    split(line, b',').any(|element| {
        let mut parts = split(element, b';');
        let name = parts.next().unwrap_or_default();
        if !name.eq_ignore_ascii_case(b"image/webp") {
            return false;
        }
        let mut weights = parts.filter_map(|p| match p {
            [b'q' | b'Q', b'=', weight @ ..] => Some(weight),
            _ => None,
        });
        match (weights.next(), weights.next()) {
            (None, _) => true,
            (Some(weight), None) => is_positive(weight),
            // Two are ambiguous.
            _ => false,
        }
    })
}

/// "0" ["." 0*3DIGIT] / "1" ["." 0*3"0"], and not zero.
fn is_positive(weight: &[u8]) -> bool {
    let (one, digits) = match weight {
        [first @ (b'0' | b'1')] => return *first == b'1',
        [first @ (b'0' | b'1'), b'.', digits @ ..] if digits.len() <= 3 => (*first == b'1', digits),
        _ => return false,
    };
    digits.iter().all(u8::is_ascii_digit) && digits.iter().any(|&d| d != b'0') != one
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
    use super::takes_webp;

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
}
