/// The orientation in EXIF data that starts with its TIFF header: 1 to 8, and
/// 1, upright, if there is none.
pub fn orientation(tiff: &[u8]) -> u8 {
    read(tiff).filter(|v| (1..=8).contains(v)).unwrap_or(1)
}

fn read(tiff: &[u8]) -> Option<u8> {
    let little = match tiff.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let short = |at: usize| {
        let b = tiff.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if little {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let long = |at: usize| {
        let b = tiff.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if little {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    };
    let ifd = usize::try_from(long(4)?).ok()?;
    let entries = usize::from(short(ifd)?);
    let tag = (0..entries)
        .map_while(|i| ifd.checked_add(2 + 12 * i))
        .find(|&at| short(at) == Some(0x0112))?;
    // One value of type SHORT.
    (short(tag + 2)? == 3).then(|| short(tag + 8)?.try_into().ok())?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiff(little: bool, tag: u16, kind: u16, value: u16) -> Vec<u8> {
        let s = |v: u16| if little { v.to_le_bytes() } else { v.to_be_bytes() };
        let l = |v: u32| if little { v.to_le_bytes() } else { v.to_be_bytes() };
        let mut t = if little { b"II*\0".to_vec() } else { b"MM\0*".to_vec() };
        t.extend(l(8));
        t.extend(s(2));
        for (tag, kind, value) in [(0x0100, 3, 640), (tag, kind, value)] {
            t.extend(s(tag));
            t.extend(s(kind));
            t.extend(l(1));
            t.extend(s(value));
            t.extend(s(0));
        }
        t.extend(l(0));
        t
    }

    #[test]
    fn finds_the_orientation() {
        for little in [false, true] {
            for v in 1..=8 {
                assert_eq!(orientation(&tiff(little, 0x0112, 3, v)), v as u8);
            }
            assert_eq!(orientation(&tiff(little, 0x0112, 3, 9)), 1);
            assert_eq!(orientation(&tiff(little, 0x0112, 3, 0)), 1);
            assert_eq!(orientation(&tiff(little, 0x0112, 3, 256 + 6)), 1);
            assert_eq!(orientation(&tiff(little, 0x0112, 4, 6)), 1);
            assert_eq!(orientation(&tiff(little, 0x0113, 3, 6)), 1);
        }
    }

    #[test]
    fn survives_every_cut_and_wild_offset() {
        let whole = tiff(true, 0x0112, 3, 6);
        for n in 0..whole.len() {
            orientation(&whole[..n]);
        }
        for at in [u32::MAX, u32::MAX - 1, 0x7fff_ffff, 37] {
            let mut bad = whole.clone();
            bad[4..8].copy_from_slice(&at.to_le_bytes());
            assert_eq!(orientation(&bad), 1);
        }
    }
}
