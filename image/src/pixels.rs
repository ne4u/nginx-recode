use crate::Fail;

/// 8 bits for each of red, green, blue and, with `alpha`, the opacity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub alpha: bool,
    pub data: Vec<u8>,
    /// The color profile.
    pub icc: Option<Vec<u8>>,
}

/// Zeroed memory, or an error where `vec!` would end the process.
pub fn memory(len: usize) -> Result<Vec<u8>, Fail> {
    let mut v = Vec::new();
    v.try_reserve_exact(len).map_err(|_| Fail::NoMemory)?;
    v.resize(len, 0);
    Ok(v)
}

/// The side of the squares in which an image is turned: going down a column
/// of a large image is slow, as every pixel is in another page.
const SQUARE: usize = 32;

/// Turns `w` x `h` pixels of `N` bytes the way that the EXIF orientation says.
/// Returns them with their new size.
pub fn turn<const N: usize>(
    from: Vec<u8>,
    w: usize,
    h: usize,
    orientation: u8,
) -> Result<(Vec<u8>, usize, usize), Fail> {
    if orientation <= 1 {
        return Ok((from, w, h));
    }
    let sideways = orientation >= 5;
    let mirror_x = matches!(orientation, 2 | 3 | 7 | 8);
    let mirror_y = matches!(orientation, 3 | 4 | 6 | 7);
    let (nw, nh) = if sideways { (h, w) } else { (w, h) };
    let mut to = memory(from.len())?;
    for top in (0..nh).step_by(SQUARE) {
        for left in (0..nw).step_by(SQUARE) {
            for y in top..nh.min(top + SQUARE) {
                for x in left..nw.min(left + SQUARE) {
                    let (mut sx, mut sy) = if sideways { (y, x) } else { (x, y) };
                    if mirror_x {
                        sx = w - 1 - sx;
                    }
                    if mirror_y {
                        sy = h - 1 - sy;
                    }
                    let (at, src) = ((y * nw + x) * N, (sy * w + sx) * N);
                    to[at..at + N].copy_from_slice(&from[src..src + N]);
                }
            }
        }
    }
    Ok((to, nw, nh))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_all_ways() {
        // a b c      in the eight orientations of the EXIF standard
        // d e f
        for (orientation, want, size) in [
            (1, "abcdef", (3, 2)),
            (2, "cbafed", (3, 2)),
            (3, "fedcba", (3, 2)),
            (4, "defabc", (3, 2)),
            (5, "adbecf", (2, 3)),
            (6, "daebfc", (2, 3)),
            (7, "fcebda", (2, 3)),
            (8, "cfbead", (2, 3)),
        ] {
            let (got, w, h) = turn::<1>(b"abcdef".to_vec(), 3, 2, orientation).unwrap();
            assert_eq!(String::from_utf8(got).unwrap(), want, "{orientation}");
            assert_eq!((w, h), size);
        }
    }

    #[test]
    fn squares_leave_nothing_out() {
        let (w, h) = (SQUARE * 2 + 5, SQUARE + 3);
        let px: Vec<u8> = (0..w * h * 3).map(|i| (i % 251) as u8).collect();
        for (there, back) in [(2, 2), (3, 3), (4, 4), (5, 5), (6, 8), (7, 7), (8, 6)] {
            let (a, aw, ah) = turn::<3>(px.clone(), w, h, there).unwrap();
            let (b, bw, bh) = turn::<3>(a, aw, ah, back).unwrap();
            assert!(b == px && (bw, bh) == (w, h), "{there}");
        }
    }
}
