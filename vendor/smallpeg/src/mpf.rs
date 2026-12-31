//! What follows the end of a JPEG's main image, and the index that points
//! at it. Phones append further data to a photo: an HDR gain map or a
//! second image, listed in an MPF index (APP2, CIPA DC-007), or a video.
//! Re-coding the main image changes its length, so the index has to follow.
//!
//! The index is read from untrusted files: every access is checked, and an
//! index that does not make sense is left as it is.

use core::ops::Range;

/// Length of the marker, segment length and `MPF\0` before the index's
/// TIFF header. Offsets in the index count from that header.
const TIFF_AT: usize = 8;

/// Whether a segment, marker included, is an MPF index.
pub(crate) fn is_index(seg: &[u8]) -> bool {
    seg.starts_with(&[0xFF, 0xE2]) && seg[4..].starts_with(b"MPF\0")
}

/// Append to `out`, a re-coded `data`, what followed the end-of-image
/// marker in `data` (from `end` on), and correct the MPF indexes in `out`
/// for the main image's new length. `meta` lists the APPn/COM segments of
/// `data`; those before `scan_at` must be in `out` in the same order.
pub(crate) fn append_tail(
    data: &[u8],
    meta: &[Range<usize>],
    scan_at: usize,
    end: usize,
    out: &mut Vec<u8>,
) {
    let new_end = out.len();
    let old = meta
        .iter()
        .filter(|r| r.start < scan_at && is_index(&data[(*r).clone()]));
    let new: Vec<Range<usize>> = header_segments(out)
        .into_iter()
        .filter(|r| is_index(&out[r.clone()]))
        .collect();
    for (o, n) in old.zip(new) {
        let ends = (end, new_end);
        let tiffs = (o.start + TIFF_AT, n.start + TIFF_AT);
        // None: not a usable index, copied as it was.
        let _ = shift_index(&mut out[n.start + TIFF_AT..n.end], ends, tiffs);
    }
    out.extend_from_slice(&data[end..]);
}

/// The segments of our own output between SOI and the first scan.
fn header_segments(d: &[u8]) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut pos = 2;
    while pos + 4 <= d.len() && d[pos + 1] != 0xDA {
        let next = pos + 2 + u16::from_be_bytes([d[pos + 2], d[pos + 3]]) as usize;
        if next > d.len() {
            break;
        }
        found.push(pos..next);
        pos = next;
    }
    found
}

/// Correct the entries of one index (`tiff`, from its TIFF header on).
/// `ends` are the main image's old and new length, `tiffs` the old and new
/// position of `tiff` in the file.
fn shift_index(tiff: &mut [u8], ends: (usize, usize), tiffs: (usize, usize)) -> Option<()> {
    let le = match tiff.get(..4)? {
        b"II*\0" => true,
        b"MM\0*" => false,
        _ => return None,
    };
    let u32_at = |t: &[u8], p: usize| -> Option<u32> {
        let b = t.get(p..p.checked_add(4)?)?.try_into().ok()?;
        Some(if le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    };
    let u16_at = |t: &[u8], p: usize| -> Option<u16> {
        let b = t.get(p..p.checked_add(2)?)?.try_into().ok()?;
        Some(if le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    };
    let ifd = u32_at(tiff, 4)? as usize;
    let fields = u16_at(tiff, ifd)? as usize;
    // MPEntry: 16 bytes per image: attributes, size, offset, dependents.
    let entry = (0..fields).find_map(|i| {
        let e = ifd.checked_add(2 + 12 * i)?;
        (u16_at(tiff, e)? == 0xB002).then_some(e)
    })?;
    let len = u32_at(tiff, entry + 4)? as usize;
    let at = u32_at(tiff, entry + 8)? as usize;
    if len == 0 || !len.is_multiple_of(16) || at.checked_add(len)? > tiff.len() {
        return None;
    }
    let moved = |v: u32, by: i64| u32::try_from(v as i64 + by).ok();
    let grown = ends.1 as i64 - ends.0 as i64;
    for e in (at..at + len).step_by(16) {
        let (size, offset) = (u32_at(tiff, e + 4)?, u32_at(tiff, e + 8)?);
        let (p, v) = if offset == 0 {
            // The main image, which comes first; later, an unused entry.
            // By the difference: some writers count padding after it too.
            if e != at {
                continue;
            }
            (e + 4, moved(size, grown))
        } else if offset as u64 + tiffs.0 as u64 >= ends.0 as u64 {
            let by = grown - (tiffs.1 as i64 - tiffs.0 as i64);
            (e + 8, moved(offset, by))
        } else {
            continue; // inside the main image: not known where it went
        };
        // An entry that makes no sense stays, without stopping the others.
        let Some(v) = v else { continue };
        let b = if le { v.to_le_bytes() } else { v.to_be_bytes() };
        tiff[p..p + 4].copy_from_slice(&b);
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use crate::{Encoder, jpeg_info, optimize_jpeg, optimize_jpeg_baseline, upright_jpeg};

    fn u32s(le: bool, v: u32) -> [u8; 4] {
        if le { v.to_le_bytes() } else { v.to_be_bytes() }
    }

    /// An APP2 MPF segment for two images, `sizes` and the second's offset.
    fn mpf(le: bool, sizes: [u32; 2], offset: u32) -> Vec<u8> {
        let u16s = |v: u16| if le { v.to_le_bytes() } else { v.to_be_bytes() };
        let mut t = if le {
            b"II*\0".to_vec()
        } else {
            b"MM\0*".to_vec()
        };
        t.extend(u32s(le, 8));
        t.extend(u16s(2));
        for (tag, count, value) in [(0xB001u16, 1, 2), (0xB002, 32, 38)] {
            t.extend(u16s(tag));
            t.extend(u16s(if tag == 0xB001 { 4 } else { 7 }));
            t.extend(u32s(le, count));
            t.extend(u32s(le, value));
        }
        t.extend(u32s(le, 0));
        for (size, off) in [(sizes[0], 0), (sizes[1], offset)] {
            t.extend(u32s(le, 0));
            t.extend(u32s(le, size));
            t.extend(u32s(le, off));
            t.extend(u32s(le, 0));
        }
        let mut s = vec![0xFF, 0xE2];
        s.extend((t.len() as u16 + 6).to_be_bytes());
        s.extend(b"MPF\0");
        s.extend(t);
        s
    }

    fn photo(seed: u32) -> Vec<u8> {
        let rgb: Vec<u8> = (0..64 * 48 * 3u32)
            .map(|i| (i.wrapping_mul(seed) >> 7) as u8 ^ (i / 90) as u8)
            .collect();
        Encoder::new(80).progressive(false).encode_rgb(&rgb, 64, 48)
    }

    /// Main image with an index at `at`, second image, then a trailer.
    fn two_images(le: bool, at: usize, second: &[u8]) -> Vec<u8> {
        let mut main = photo(2654435761);
        // Fill bytes before EOI, which re-coding drops: the length changes.
        let eoi = main.len() - 2;
        main.splice(eoi..eoi, [0xFF; 100]);
        let seg_len = mpf(le, [0, 0], 0).len();
        let total = main.len() + seg_len;
        let seg = mpf(
            le,
            [total as u32, second.len() as u32],
            (total - (at + 8)) as u32,
        );
        let mut j = main[..at].to_vec();
        j.extend(&seg);
        j.extend(&main[at..]);
        j.extend(second);
        j.extend(b"trailer");
        j
    }

    /// The images the index in `j` points at.
    fn indexed(le: bool, j: &[u8]) -> [&[u8]; 2] {
        let tiff = j.windows(4).position(|w| w == b"MPF\0").unwrap() + 4;
        let get = |p: usize| {
            let b = j[tiff + 38 + p..][..4].try_into().unwrap();
            (if le {
                u32::from_le_bytes(b)
            } else {
                u32::from_be_bytes(b)
            }) as usize
        };
        [&j[..get(4)], &j[tiff + get(24)..][..get(20)]]
    }

    #[test]
    fn data_after_the_image_is_kept_and_found() {
        let second = photo(40503);
        for le in [false, true] {
            // Before the frame header (among the DQT segments), and after.
            let sof = photo(2654435761)
                .windows(2)
                .position(|w| w == [0xFF, 0xC0])
                .unwrap();
            for at in [2, sof, sof + 19] {
                let j = two_images(le, at, &second);
                assert_eq!(indexed(le, &j)[1], second);
                for f in [optimize_jpeg, optimize_jpeg_baseline, upright_jpeg] {
                    let o = f(&j).unwrap();
                    assert_ne!(o.len(), j.len());
                    assert!(o.ends_with(b"trailer"));
                    let [main, found] = indexed(le, &o);
                    assert_eq!(found, second, "le={le} at={at}");
                    assert!(main.ends_with(&[0xFF, 0xD9]));
                    assert_eq!(jpeg_info(main), jpeg_info(&j));
                }
            }
        }
    }

    #[test]
    fn turning_drops_the_index_with_what_it_points_at() {
        for le in [false, true] {
            let j = two_images(le, 2, &photo(40503));
            // The orientation comes after the index, ahead of the rest.
            let tiff = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
            let mut b = j[..2].to_vec();
            b.extend([0xFF, 0xE1, 0, 2 + 6 + tiff.len() as u8]);
            b.extend(b"Exif\0\0");
            b.extend(tiff);
            b.extend(&j[2..]);
            let up = upright_jpeg(&b).unwrap();
            assert!(!up.windows(4).any(|w| w == b"MPF\0"));
            assert!(up.ends_with(&[0xFF, 0xD9]) && !up.ends_with(b"trailer"));
            let (was, is) = (jpeg_info(&b).unwrap(), jpeg_info(&up).unwrap());
            assert_eq!((was.orientation, is.orientation), (6, 1));
            assert!(is.width != was.width);
        }
    }

    #[test]
    fn an_index_after_the_scan_does_not_take_the_place_of_another() {
        // One more index, after the scan data, where nobody reads it: it is
        // copied as it is, and the one in the header is still corrected.
        let second = photo(40503);
        let j = two_images(false, 2, &second);
        let late = mpf(false, [5, 6], 7);
        let eoi = indexed(false, &j)[0].len() - 2;
        let mut b = j[..eoi].to_vec();
        b.extend(&late);
        b.extend(&j[eoi..]);
        // The header's index has to count the added segment.
        let grown = late.len() as u32;
        for p in [2 + 8 + 38 + 4, 2 + 8 + 38 + 24] {
            let v = u32::from_be_bytes(b[p..p + 4].try_into().unwrap()) + grown;
            b[p..p + 4].copy_from_slice(&v.to_be_bytes());
        }
        assert_eq!(indexed(false, &b)[1], second);
        let o = optimize_jpeg(&b).unwrap();
        let [main, found] = indexed(false, &o);
        assert_eq!(found, second);
        assert!(main.ends_with(&[&late[..], &[0xFF, 0xD9]].concat()));
    }

    #[test]
    fn a_broken_index_is_copied_unchanged() {
        let j = two_images(false, 2, b"second");
        let len = mpf(false, [0, 0], 0).len();
        for p in 6..len {
            for v in [0, 1, 0x7F, 0xFF] {
                let mut b = j.clone();
                b[2 + p] = v;
                let o = optimize_jpeg(&b).unwrap();
                assert!(o.ends_with(b"secondtrailer"));
            }
        }
        // An entry list outside the segment: nothing is changed.
        let mut b = j.clone();
        let at = 2 + 8 + 10 + 12 + 8;
        b[at..at + 4].copy_from_slice(&[0xFF; 4]);
        let o = optimize_jpeg(&b).unwrap();
        assert_eq!(o[2..2 + len], b[2..2 + len]);
    }

    /// Entries as (size, offset) pairs, through one index moved from byte
    /// 100 to 90 in a file whose main image shrank from 1000 to 700 bytes.
    fn shifted(entries: &[(u32, u32)]) -> Vec<(u32, u32)> {
        let mut t = b"MM\0*\0\0\0\x08\0\x01\xB0\x02\0\x07".to_vec();
        t.extend((entries.len() as u32 * 16).to_be_bytes());
        t.extend([0, 0, 0, 26, 0, 0, 0, 0]);
        for &(size, offset) in entries {
            for v in [0, size, offset, 0] {
                t.extend(v.to_be_bytes());
            }
        }
        super::shift_index(&mut t, (1000, 700), (100, 90)).unwrap();
        let get = |p: usize| u32::from_be_bytes(t[p..p + 4].try_into().unwrap());
        (0..entries.len())
            .map(|i| (get(26 + 16 * i + 4), get(26 + 16 * i + 8)))
            .collect()
    }

    #[test]
    fn each_entry_is_corrected_by_itself() {
        // The main image, with padding counted; one right after it, one
        // later; one inside the main image; an unused one.
        assert_eq!(
            shifted(&[(1010, 0), (50, 900), (60, 950), (70, 899), (800, 0)]),
            [(710, 0), (50, 610), (60, 660), (70, 899), (800, 0)]
        );
        assert_eq!(shifted(&[(1000, 0)]), [(700, 0)]);
        // A main image size that cannot be right does not stop the rest.
        assert_eq!(shifted(&[(0, 0), (50, 900)]), [(0, 0), (50, 610)]);
        let max = u32::MAX;
        assert_eq!(shifted(&[(max, 0), (max, max)])[1], (max, max - 290));
    }
}
