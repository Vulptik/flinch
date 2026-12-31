//! JPEG metadata: the EXIF orientation tag, stripping metadata segments
//! (clean-room from the EXIF 2.3 / TIFF 6.0 layout and ITU T.81 markers),
//! and applying an orientation to decoded pixels.

use crate::error::{Error, check_start};
use crate::optimize::next_marker;

/// The EXIF Orientation tag (0x0112) from an APP1 payload
/// (`Exif\0\0` + TIFF stream), if present and in 1..=8.
pub(crate) fn exif_orientation(app1: &[u8]) -> Option<u8> {
    exif_orientation_at(app1).map(|(o, _, _)| o)
}

/// The TIFF stream of an EXIF APP1 payload.
struct Tiff<'a> {
    t: &'a [u8],
    le: bool,
}

impl<'a> Tiff<'a> {
    fn new(app1: &'a [u8]) -> Option<Tiff<'a>> {
        let t = app1.strip_prefix(b"Exif\0\0")?;
        let le = match t.get(..4)? {
            [b'I', b'I', 42, 0] => true,
            [b'M', b'M', 0, 42] => false,
            _ => return None,
        };
        Some(Tiff { t, le })
    }

    fn u16_at(&self, p: usize) -> Option<u16> {
        let b = self.t.get(p..p.checked_add(2)?)?.try_into().ok()?;
        Some(if self.le {
            u16::from_le_bytes(b)
        } else {
            u16::from_be_bytes(b)
        })
    }

    fn u32_at(&self, p: usize) -> Option<u32> {
        let b = self.t.get(p..p.checked_add(4)?)?.try_into().ok()?;
        Some(if self.le {
            u32::from_le_bytes(b)
        } else {
            u32::from_be_bytes(b)
        })
    }

    /// Where IFD0 starts and how many entries it has: the count, then 12
    /// bytes each (tag, type, count, value), then the next IFD's offset.
    fn ifd0(&self) -> Option<(usize, usize)> {
        let ifd = self.u32_at(4)? as usize;
        Some((ifd, self.u16_at(ifd)? as usize))
    }
}

/// [`exif_orientation`] with where its value sits: the offset of the
/// two-byte SHORT in `app1`, and whether the TIFF stream is little-endian.
pub(crate) fn exif_orientation_at(app1: &[u8]) -> Option<(u8, usize, bool)> {
    let t = Tiff::new(app1)?;
    let (ifd, n) = t.ifd0()?;
    for i in 0..n {
        let e = ifd.checked_add(2 + 12 * i)?;
        if t.u16_at(e)? == 0x0112 {
            // SHORT, count 1: the value sits in the first two value bytes.
            if t.u16_at(e + 2)? != 3 || t.u32_at(e + 4)? != 1 {
                return None;
            }
            let v = t.u16_at(e + 8)?;
            return (1..=8).contains(&v).then_some((v as u8, 6 + e + 8, t.le));
        }
    }
    None
}

/// Unlink the thumbnail from an EXIF APP1 payload: it is described by the
/// IFD after IFD0, so IFD0 becomes the last one. The bytes stay, unused,
/// as other offsets in the segment may count on their places. A link that
/// leads to no IFD is left alone: some files have none, and a value there.
pub(crate) fn unlink_exif_thumbnail(app1: &mut [u8]) {
    let next = Tiff::new(app1).and_then(|t| {
        let (ifd, n) = t.ifd0()?;
        let next = ifd.checked_add(2 + 12 * n)?;
        let link = t.u32_at(next)? as usize;
        let entries = t.u16_at(link)? as usize;
        let last = link.checked_add(2 + 12 * entries)?.checked_sub(2)?;
        (link >= 8 && entries > 0 && t.u16_at(last).is_some()).then_some(6 + next)
    });
    if let Some(at) = next {
        app1[at..at + 4].fill(0);
    }
}

/// An APP2 payload's part of an ICC profile: its number, the number of
/// parts, and its bytes. `None` for other segments and for empty parts.
pub(crate) fn icc_part(app2: &[u8]) -> Option<(u8, u8, &[u8])> {
    match app2.strip_prefix(b"ICC_PROFILE\0")? {
        [seq, count, part @ ..] if !part.is_empty() => Some((*seq, *count, part)),
        _ => None,
    }
}

/// The profile its parts make up, in any order. Only a whole one: parts
/// numbered 1 to n, each once, all saying n. Many decoders ignore anything
/// else, though some are more forgiving.
pub(crate) fn join_icc(parts: &[(u8, u8, &[u8])]) -> Option<Vec<u8>> {
    let n = u8::try_from(parts.len()).ok().filter(|&n| n > 0)?;
    // n parts, and each of 1 to n among them: so each is there once.
    // (Looked up rather than sorted: there are few, and sorting is a lot
    // of code for the WebAssembly build.)
    let mut icc = Vec::with_capacity(parts.iter().map(|p| p.2.len()).sum());
    for want in 1..=n {
        let part = parts.iter().find(|p| (p.0, p.1) == (want, n))?;
        icc.extend_from_slice(part.2);
    }
    Some(icc)
}

/// Read a JPEG's embedded ICC color profile, without decoding anything.
///
/// The decoders return pixels in the file's own color space and leave the
/// profile aside. Hand it to [`Encoder::icc_profile`](crate::Encoder::icc_profile)
/// when those pixels are encoded again, or the colors of a Display P3
/// photo (an iPhone's, for example) shift:
///
/// ```
/// # let photo = smallpeg::Encoder::new(80)
/// #     .icc_profile(b"a profile")
/// #     .encode_rgb(&[90; 16 * 16 * 3], 16, 16);
/// # fn half(photo: &[u8]) -> Result<Vec<u8>, smallpeg::Error> {
/// let img = smallpeg::decode_jpeg(photo)?;
/// let (w, h) = (img.width / 2, img.height / 2);
/// # assert_eq!(img.channels, 3);
/// let small = smallpeg::resize_rgb_linear(&img.pixels, img.width, img.height, w, h);
///
/// let mut enc = smallpeg::Encoder::new(80);
/// if let Some(icc) = smallpeg::jpeg_icc_profile(photo) {
///     enc = enc.icc_profile(&icc);
/// }
/// let jpeg = enc.encode_rgb(&small, w, h);
/// # assert_eq!(smallpeg::jpeg_icc_profile(&jpeg).unwrap(), b"a profile");
/// # Ok(jpeg)
/// # }
/// # half(&photo).unwrap();
/// ```
///
/// It fits the pixels as they were decoded, not after a conversion to
/// another color space or to gray; that of a four-component file describes
/// CMYK. The bytes are returned as the file has them; whether they are a
/// valid profile is not checked. A profile split over several segments is put
/// together. `None` when there is no profile before the first scan, when
/// parts of it are missing or repeated, and for input that is not a
/// well-formed marker sequence up to there. Takes untrusted input and
/// never panics; the result is never larger than the input.
pub fn jpeg_icc_profile(jpeg: &[u8]) -> Option<Vec<u8>> {
    if !jpeg.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let mut parts = Vec::new();
    let mut pos = 2usize;
    loop {
        let (marker, after) = next_marker(jpeg, pos)?;
        match marker {
            0xDA => return join_icc(&parts),
            0xD8 | 0xD9 => return None,
            0x01 | 0xD0..=0xD7 => {
                pos = after;
                continue;
            }
            _ => {}
        }
        let len = u16::from_be_bytes([*jpeg.get(after)?, *jpeg.get(after + 1)?]) as usize;
        let payload = jpeg.get(after + 2..after + len)?;
        if marker == 0xE2 {
            parts.extend(icc_part(payload));
            if parts.len() > 255 {
                return None; // more than can be numbered
            }
        }
        pos = after + len;
    }
}

/// A minimal big-endian TIFF stream holding only an Orientation tag.
fn orientation_tiff(o: u8) -> [u8; 26] {
    [
        b'M', b'M', 0, 42, 0, 0, 0, 8, // header, IFD0 at 8
        0, 1, // one entry
        0x01, 0x12, 0, 3, 0, 0, 0, 1, 0, o, 0, 0, // Orientation, SHORT, 1
        0, 0, 0, 0, // no next IFD
    ]
}

/// End of the entropy-coded data starting at `p`: the next marker that is
/// not a stuffed byte, a restart marker or fill.
fn entropy_end(d: &[u8], mut p: usize) -> usize {
    while p + 1 < d.len() {
        if d[p] == 0xFF {
            match d[p + 1] {
                0x00 | 0xD0..=0xD7 => p += 2,
                0xFF => p += 1,
                _ => return p,
            }
        } else {
            p += 1;
        }
    }
    d.len()
}

/// Write one marker segment.
fn segment(out: &mut Vec<u8>, marker: u8, payload: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&(payload.len() as u16 + 2).to_be_bytes());
    out.extend_from_slice(payload);
}

/// Remove metadata from a JPEG without touching the image data.
///
/// Dropped: EXIF (GPS position, camera, dates, thumbnails), XMP, IPTC and
/// every other APPn segment, comments, and anything after the end-of-image
/// marker (such as the extra images some phones append). Kept: what
/// decoders use to reproduce the pixels and colors — the JFIF header
/// (without its thumbnail), an ICC profile, the Adobe APP14 color-transform segment, and all tables
/// and scans byte-for-byte. If the EXIF data carried an orientation other
/// than 1, a minimal EXIF segment with only that tag (26 bytes) takes its
/// place, so photos keep displaying upright. (An orientation that only the
/// XMP has, which some viewers use, is lost with it.)
///
/// Lossless and cheap (no decoding): the result decodes to exactly the
/// same pixels. Composes with the optimizer:
///
/// ```
/// # let rgb = vec![128u8; 16 * 16 * 3];
/// # let src = smallpeg::Encoder::new(80).encode_rgb(&rgb, 16, 16);
/// let clean = smallpeg::strip_metadata(&src).expect("a JPEG");
/// let small = smallpeg::optimize_jpeg(&clean);
/// # assert!(small.is_ok());
/// ```
///
/// Returns an [`Error`] for input that is not a well-formed marker sequence
/// from SOI to EOI. Takes untrusted input and never panics.
pub fn strip_metadata(jpeg: &[u8]) -> Result<Vec<u8>, Error> {
    check_start(jpeg)?;
    let mut out = Vec::with_capacity(jpeg.len());
    out.extend_from_slice(&[0xFF, 0xD8]);
    let mut orientation_done = false;
    let mut pos = 2usize;
    loop {
        let (marker, after) = next_marker(jpeg, pos).ok_or(Error::Damaged)?;
        match marker {
            0xD9 => {
                out.extend_from_slice(&[0xFF, 0xD9]);
                return Ok(out);
            }
            0xD8 => return Err(Error::Damaged),
            0x01 | 0xD0..=0xD7 => {
                out.extend_from_slice(&jpeg[after - 2..after]);
                pos = after;
                continue;
            }
            _ => {}
        }
        if after + 2 > jpeg.len() {
            return Err(Error::Damaged);
        }
        let seg_len = u16::from_be_bytes([jpeg[after], jpeg[after + 1]]) as usize;
        if seg_len < 2 || after + seg_len > jpeg.len() {
            return Err(Error::Damaged);
        }
        let payload = &jpeg[after + 2..after + seg_len];
        let seg = &jpeg[after - 2..after + seg_len];
        pos = after + seg_len;
        let keep = match marker {
            0xE0 if payload.starts_with(b"JFIF\0") => {
                // Its 14 bytes of fields, without the thumbnail (or
                // anything else) that may follow them.
                let mut jfif = payload[..payload.len().min(14)].to_vec();
                if let Some(size) = jfif.get_mut(12..14) {
                    size.fill(0);
                }
                segment(&mut out, marker, &jfif);
                false
            }
            0xE0 => false,
            0xE1 => {
                // The first EXIF orientation is rewritten in place.
                if !orientation_done && let Some(o) = exif_orientation(payload) {
                    orientation_done = true;
                    if o != 1 {
                        let mut exif = b"Exif\0\0".to_vec();
                        exif.extend_from_slice(&orientation_tiff(o));
                        segment(&mut out, marker, &exif);
                    }
                }
                false
            }
            0xE2 => payload.starts_with(b"ICC_PROFILE\0"),
            0xEE if payload.starts_with(b"Adobe") => {
                segment(&mut out, marker, &payload[..payload.len().min(12)]);
                false
            }
            0xEE => false,
            0xE3..=0xEF | 0xFE => false,
            _ => true,
        };
        if keep {
            out.extend_from_slice(seg);
        }
        if marker == 0xDA {
            let end = entropy_end(jpeg, pos);
            out.extend_from_slice(&jpeg[pos..end]);
            pos = end;
        }
    }
}

/// Apply an EXIF orientation (1..=8, as returned in
/// [`JpegInfo::orientation`](crate::JpegInfo::orientation)) to decoded
/// pixels, so they are stored the way the image is meant to be viewed.
/// Returns the new pixels with the new width and height (swapped for
/// orientations 5–8, the 90° turns).
///
/// Decoders return pixels as stored; phone cameras store the sensor's
/// landscape frame and record the turn in EXIF. Apply this before
/// re-encoding pixels without that EXIF, or the result shows sideways.
/// (Do not apply it to images placed in a PDF: PDF viewers ignore EXIF
/// and draw the stored pixels.) Values outside 1..=8 are treated as 1.
///
/// Works for any interleaved 8-bit layout: `channels` is 1 for gray, 3
/// for RGB, 4 for CMYK.
///
/// # Panics
///
/// Panics if `pixels.len()` is not exactly `width * height * channels`,
/// or if `channels` is 0.
pub fn apply_orientation(
    pixels: &[u8],
    width: u32,
    height: u32,
    channels: usize,
    orientation: u8,
) -> (Vec<u8>, u32, u32) {
    assert!(channels > 0);
    let (w, h) = (width as usize, height as usize);
    assert_eq!(pixels.len() as u64, crate::samples(width, height, channels));
    let o = if (1..=8).contains(&orientation) {
        orientation
    } else {
        1
    };
    let (ow, oh) = if o >= 5 { (h, w) } else { (w, h) };
    if o == 1 || pixels.is_empty() {
        return (pixels.to_vec(), ow as u32, oh as u32);
    }
    // Source pixel of output (x, y); linear in x and y, so it reduces to a
    // start index and two signed steps.
    let (wi, hi) = (w as isize, h as isize);
    let src = |x: isize, y: isize| -> isize {
        let (sx, sy) = match o {
            2 => (wi - 1 - x, y),
            3 => (wi - 1 - x, hi - 1 - y),
            4 => (x, hi - 1 - y),
            5 => (y, x),
            6 => (y, hi - 1 - x),
            7 => (wi - 1 - y, hi - 1 - x),
            _ => (wi - 1 - y, x), // 8
        };
        sy * wi + sx
    };
    let start = src(0, 0);
    let (sx, sy) = (src(1, 0) - start, src(0, 1) - start);
    let mut out = vec![0u8; pixels.len()];
    let steps = (start, sx, sy);
    // With a constant number of channels a pixel is copied in one go.
    match channels {
        1 => pick(&mut out, pixels, ow, 1, steps),
        3 => pick(&mut out, pixels, ow, 3, steps),
        4 => pick(&mut out, pixels, ow, 4, steps),
        c => pick(&mut out, pixels, ow, c, steps),
    }
    (out, ow as u32, oh as u32)
}

/// Fill `out`, rows of `ow` pixels of `c` bytes: pixel (x, y) is pixel
/// `start + sx * x + sy * y` of `src`. Goes by small tiles, because a
/// quarter turn reads down the columns of `src`, where every pixel is on
/// a cache line of its own.
#[inline(always)]
fn pick(out: &mut [u8], src: &[u8], ow: usize, c: usize, (start, sx, sy): (isize, isize, isize)) {
    const TILE: usize = 32;
    for (b, band) in out.chunks_mut((ow * c).saturating_mul(TILE)).enumerate() {
        for x0 in (0..ow).step_by(TILE) {
            let x1 = (x0 + TILE).min(ow);
            for (y, row) in band.chunks_exact_mut(ow * c).enumerate() {
                let mut s = start + sy * (b * TILE + y) as isize + sx * x0 as isize;
                for px in row[x0 * c..x1 * c].chunks_exact_mut(c) {
                    let i = s as usize * c;
                    px.copy_from_slice(&src[i..i + c]);
                    s += sx;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Encoder, decode_jpeg, jpeg_info, optimize_jpeg};

    /// Little-endian TIFF: Make "abc" then Orientation `o`.
    fn tiff_le(o: u16) -> Vec<u8> {
        let mut t = b"II*\0\x08\0\0\0".to_vec();
        t.extend_from_slice(&2u16.to_le_bytes());
        t.extend_from_slice(&[0x0F, 0x01, 2, 0, 4, 0, 0, 0, b'a', b'b', b'c', 0]);
        t.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0]);
        t.extend_from_slice(&o.to_le_bytes());
        t.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
        t
    }

    fn app1(tiff: &[u8]) -> Vec<u8> {
        let mut p = b"Exif\0\0".to_vec();
        p.extend_from_slice(tiff);
        p
    }

    fn segments(j: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pos = 2;
        while j[pos + 1] != 0xDA {
            let m = j[pos + 1];
            let len = ((j[pos + 2] as usize) << 8) | j[pos + 3] as usize;
            out.push((m, j[pos + 4..pos + 2 + len].to_vec()));
            pos += 2 + len;
        }
        out
    }

    fn insert_before_dqt(j: &[u8], marker: u8, payload: &[u8]) -> Vec<u8> {
        let at = j.windows(2).position(|w| w == [0xFF, 0xDB]).unwrap();
        let mut o = j[..at].to_vec();
        o.extend_from_slice(&[0xFF, marker]);
        o.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        o.extend_from_slice(payload);
        o.extend_from_slice(&j[at..]);
        o
    }

    fn test_rgb(w: u32, h: u32) -> Vec<u8> {
        (0..w * h * 3).map(|i| (i * 37 % 251) as u8).collect()
    }

    #[test]
    fn strip_drops_what_follows_the_jfif_and_adobe_fields() {
        let plain = Encoder::new(80).encode_rgb(&[90; 16 * 16 * 3], 16, 16);
        let at = plain.windows(5).position(|w| w == b"JFIF\0").unwrap();
        let mut j = plain[..at - 4].to_vec();
        let mut jfif = plain[at..at + 12].to_vec();
        jfif.extend_from_slice(&[2, 1]); // a thumbnail of 2 x 1 pixels
        jfif.extend_from_slice(b"SECRET");
        segment(&mut j, 0xE0, &jfif);
        segment(&mut j, 0xEE, b"Adobe\0\x64\0\0\0\0\x01SECRET");
        j.extend_from_slice(&plain[at + 14..]);
        assert_eq!(decode_jpeg(&j), decode_jpeg(&plain));

        let s = strip_metadata(&j).unwrap();
        assert!(!s.windows(6).any(|w| w == b"SECRET"));
        let mut want = plain[..at + 14].to_vec();
        segment(&mut want, 0xEE, b"Adobe\0\x64\0\0\0\0\x01");
        want.extend_from_slice(&plain[at + 14..]);
        assert_eq!(s, want);
    }

    #[test]
    fn orientation_parses_both_byte_orders() {
        for o in 1..=8u16 {
            assert_eq!(exif_orientation(&app1(&tiff_le(o))), Some(o as u8));
            let be = orientation_tiff(o as u8);
            assert_eq!(exif_orientation(&app1(&be)), Some(o as u8));
            // Agrees with an independent reader.
            let theirs = image::metadata::Orientation::from_exif_chunk(&be).unwrap();
            assert_eq!(theirs.to_exif(), o as u8);
        }
        assert_eq!(exif_orientation(&app1(&tiff_le(0))), None);
        assert_eq!(exif_orientation(&app1(&tiff_le(9))), None);
        assert_eq!(exif_orientation(b"Exif\0\0MM\0*"), None);
        // Truncated anywhere: None, never a panic.
        let full = app1(&tiff_le(6));
        for n in 0..full.len() {
            let _ = exif_orientation(&full[..n]);
        }
    }

    #[test]
    fn jpeg_info_reports_orientation() {
        let rgb = test_rgb(24, 16);
        let j = Encoder::new(80).exif(&tiff_le(6)).encode_rgb(&rgb, 24, 16);
        assert_eq!(jpeg_info(&j).unwrap().orientation, 6);
        let plain = Encoder::new(80).encode_rgb(&rgb, 24, 16);
        assert_eq!(jpeg_info(&plain).unwrap().orientation, 1);
    }

    #[test]
    fn apply_orientation_matches_image_crate() {
        let (w, h) = (5u32, 3u32);
        let rgb = test_rgb(w, h);
        for o in 1..=8u8 {
            let (ours, ow, oh) = apply_orientation(&rgb, w, h, 3, o);
            let mut img = image::DynamicImage::ImageRgb8(
                image::RgbImage::from_raw(w, h, rgb.clone()).unwrap(),
            );
            img.apply_orientation(image::metadata::Orientation::from_exif(o).unwrap());
            assert_eq!((ow, oh), (img.width(), img.height()), "o={o}");
            assert_eq!(ours, img.to_rgb8().into_raw(), "o={o}");
        }
        // Inverse pairs: 6 then 8 is identity; 5 and 7 undo themselves.
        let (a, aw, ah) = apply_orientation(&rgb, w, h, 3, 6);
        assert_eq!(apply_orientation(&a, aw, ah, 3, 8).0, rgb);
        for o in [2u8, 3, 4, 5, 7] {
            let (a, aw, ah) = apply_orientation(&rgb, w, h, 3, o);
            assert_eq!(apply_orientation(&a, aw, ah, 3, o).0, rgb, "o={o}");
        }
        // Single row / column and four channels.
        let line: Vec<u8> = (0..4 * 7).map(|i| i as u8).collect();
        let (t, tw, th) = apply_orientation(&line, 7, 1, 4, 6);
        assert_eq!((tw, th), (1, 7));
        assert_eq!(apply_orientation(&t, tw, th, 4, 8).0, line);
        assert_eq!(apply_orientation(&rgb, w, h, 3, 0).0, rgb);
    }

    /// Sizes around the tiles the pixels are moved in, by the definition
    /// of each orientation.
    #[test]
    #[should_panic(expected = "left == right")]
    fn apply_orientation_checks_a_length_past_usize() {
        // 2^64 samples, which is 0 in 64 bits.
        apply_orientation(&[], 1 << 31, 1 << 31, 4, 6);
    }

    #[test]
    fn apply_orientation_moves_every_pixel() {
        for (w, h) in [(1, 70), (31, 33), (32, 64), (65, 32), (100, 1)] {
            for c in 1..=5 {
                let src: Vec<u8> = (0..w * h * c).map(|i| (i % 251) as u8).collect();
                for o in 1..=8u8 {
                    let (out, ow, oh) = apply_orientation(&src, w as u32, h as u32, c, o);
                    let (ow, oh) = (ow as usize, oh as usize);
                    assert_eq!((ow, oh), if o >= 5 { (h, w) } else { (w, h) });
                    for (i, px) in out.chunks_exact(c).enumerate() {
                        let (x, y) = (i % ow, i / ow);
                        let (sx, sy) = match o {
                            1 => (x, y),
                            2 => (w - 1 - x, y),
                            3 => (w - 1 - x, h - 1 - y),
                            4 => (x, h - 1 - y),
                            5 => (y, x),
                            6 => (y, h - 1 - x),
                            7 => (w - 1 - y, h - 1 - x),
                            _ => (w - 1 - y, x),
                        };
                        let s = (sy * w + sx) * c;
                        assert_eq!(px, &src[s..s + c], "{w}x{h} c={c} o={o} at {x},{y}");
                    }
                }
            }
        }
    }

    #[test]
    fn strip_keeps_pixels_color_and_orientation_only() {
        let (w, h) = (40u32, 30u32);
        let rgb = test_rgb(w, h);
        let icc: Vec<u8> = (0..300u32).map(|i| i as u8).collect();
        let j = Encoder::new(80)
            .exif(&tiff_le(6))
            .icc_profile(&icc)
            .encode_rgb(&rgb, w, h);
        let j = insert_before_dqt(&j, 0xFE, b"a comment");
        let j = insert_before_dqt(&j, 0xE1, b"http://ns.adobe.com/xap/1.0/\0<x/>");
        let j = insert_before_dqt(&j, 0xED, b"Photoshop 3.0\0iptc");
        let mut j = insert_before_dqt(&j, 0xEE, b"Adobe\0\x64\0\0\0\0\x01");
        j.extend_from_slice(b"\xFF\xD8appended second image\xFF\xD9");

        let s = strip_metadata(&j).unwrap();
        let segs = segments(&s);
        let kinds: Vec<u8> = segs.iter().map(|(m, _)| *m).collect();
        assert!(!kinds.contains(&0xFE) && !kinds.contains(&0xED));
        let app1: Vec<&Vec<u8>> = segs
            .iter()
            .filter(|(m, _)| *m == 0xE1)
            .map(|(_, p)| p)
            .collect();
        assert_eq!(app1.len(), 1, "only the minimal orientation EXIF");
        assert_eq!(app1[0].len(), 6 + 26);
        assert!(
            segs.iter()
                .any(|(m, p)| *m == 0xE2 && p.starts_with(b"ICC_PROFILE\0"))
        );
        assert!(
            segs.iter()
                .any(|(m, p)| *m == 0xEE && p.starts_with(b"Adobe"))
        );
        assert!(
            segs.iter()
                .any(|(m, p)| *m == 0xE0 && p.starts_with(b"JFIF\0"))
        );
        assert!(s.ends_with(&[0xFF, 0xD9]) && !s.windows(8).any(|w| w == b"appended"));
        assert_eq!(jpeg_info(&s).unwrap().orientation, 6);
        assert_eq!(decode_jpeg(&s).unwrap(), decode_jpeg(&j).unwrap());
        assert!(optimize_jpeg(&s).is_ok());

        // Orientation 1 (or none): no EXIF at all afterwards.
        let k = Encoder::new(80).exif(&tiff_le(1)).encode_rgb(&rgb, w, h);
        let s = strip_metadata(&k).unwrap();
        assert!(!segments(&s).iter().any(|(m, _)| *m == 0xE1));

        // Progressive (several scans) and restart markers survive intact.
        let p = Encoder::new(80)
            .progressive(true)
            .encode_rgb(&test_rgb(160, 120), 160, 120);
        let s = strip_metadata(&p).unwrap();
        assert_eq!(decode_jpeg(&s).unwrap(), decode_jpeg(&p).unwrap());
    }

    #[test]
    fn icc_profile_reads_back() {
        let rgb = test_rgb(24, 16);
        let plain = Encoder::new(80).encode_rgb(&rgb, 24, 16);
        assert_eq!(jpeg_icc_profile(&plain), None);
        // One part, a part filled exactly, and three.
        for n in [1u32, 548, 65519, 65520, 150_000] {
            let icc: Vec<u8> = (0..n).map(|i| (i * 7 % 251) as u8).collect();
            for prog in [false, true] {
                let j = Encoder::new(80)
                    .progressive(prog)
                    .exif(&tiff_le(6))
                    .icc_profile(&icc)
                    .encode_rgb(&rgb, 24, 16);
                assert!(jpeg_icc_profile(&j).as_ref() == Some(&icc), "{n}");
                for out in [optimize_jpeg(&j), strip_metadata(&j)] {
                    assert!(
                        jpeg_icc_profile(&out.unwrap()).as_ref() == Some(&icc),
                        "{n}"
                    );
                }
            }
        }
    }

    #[test]
    fn icc_profile_takes_whole_profiles_only() {
        let plain = Encoder::new(80).encode_rgb(&test_rgb(24, 16), 24, 16);
        let part = |seq: u8, count: u8, data: &[u8]| {
            let mut p = b"ICC_PROFILE\0".to_vec();
            p.extend_from_slice(&[seq, count]);
            p.extend_from_slice(data);
            p
        };
        // Written in the order given.
        let read = |parts: &[Vec<u8>]| {
            let j = parts
                .iter()
                .fold(plain.clone(), |j, p| insert_before_dqt(&j, 0xE2, p));
            jpeg_icc_profile(&j)
        };
        let (a, b) = (part(1, 2, b"one "), part(2, 2, b"two"));
        assert_eq!(read(&[a.clone(), b.clone()]).unwrap(), b"one two");
        assert_eq!(read(&[b.clone(), a.clone()]).unwrap(), b"one two");
        // Other APP2 segments do not get in the way.
        let mpf = b"MPF\0MM\0*".to_vec();
        assert_eq!(read(&[a.clone(), mpf, b.clone()]).unwrap(), b"one two");
        for bad in [
            vec![a.clone()],
            vec![b.clone()],
            vec![a.clone(), a.clone()],
            vec![a.clone(), b.clone(), b.clone()],
            vec![a.clone(), part(2, 3, b"two")],
            vec![part(0, 1, b"zero")],
            vec![part(1, 0, b"none")],
            vec![part(1, 1, b"")],
            vec![b"ICC_PROFILE\0".to_vec()],
        ] {
            assert_eq!(read(&bad), None, "{bad:?}");
        }
        // As many parts as can be numbered, last first, and one more.
        // (The 7 keeps count and data from reading as the DQT marker that
        // `insert_before_dqt` looks for.)
        let mut many: Vec<_> = (1..=255).rev().map(|i| part(i, 255, &[7, i])).collect();
        let want: Vec<u8> = (1..=255).flat_map(|i| [7, i]).collect();
        assert_eq!(read(&many).unwrap(), want);
        many.push(part(255, 255, b"x"));
        assert_eq!(read(&many), None);
        // Fill bytes before a segment.
        let j = insert_before_dqt(&plain, 0xE2, &part(1, 1, b"icc"));
        let at = j.windows(2).position(|w| w == [0xFF, 0xE2]).unwrap();
        let filled = [&j[..at], &[0xFF; 3], &j[at..]].concat();
        assert_eq!(jpeg_icc_profile(&filled).unwrap(), b"icc");
        // A CMYK file's.
        let cmyk =
            Encoder::new(80)
                .icc_profile(b"cmyk")
                .encode_cmyk(&[90; 16 * 16 * 4], 16, 16, None);
        assert_eq!(jpeg_icc_profile(&cmyk).unwrap(), b"cmyk");
        // After the first scan it does not count.
        let mut late = plain[..plain.len() - 2].to_vec();
        segment(&mut late, 0xE2, &part(1, 1, b"late"));
        late.extend_from_slice(&[0xFF, 0xD9]);
        assert_eq!(jpeg_icc_profile(&late), None);

        // Cut off or damaged anywhere: never a panic.
        let j = insert_before_dqt(&insert_before_dqt(&plain, 0xE2, &a), 0xE2, &b);
        for n in 0..j.len() {
            let _ = jpeg_icc_profile(&j[..n]);
            for v in [0, 1, 0xFF] {
                let mut m = j.clone();
                m[n] = v;
                let _ = jpeg_icc_profile(&m);
            }
        }
    }

    #[test]
    fn strip_hostile_input_never_panics() {
        let rgb = test_rgb(24, 16);
        let j = Encoder::new(80)
            .exif(&tiff_le(3))
            .progressive(true)
            .encode_rgb(&rgb, 24, 16);
        for n in 0..j.len() {
            let _ = strip_metadata(&j[..n]);
        }
        let mut seed = 99u64;
        for _ in 0..3000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let i = (seed >> 33) as usize % j.len();
            let mut m = j.clone();
            m[i] ^= (seed >> 17) as u8 | 1;
            let _ = strip_metadata(&m);
            let _ = jpeg_info(&m);
        }
        assert!(strip_metadata(b"").is_err());
        assert!(strip_metadata(b"\xff\xd8\xff\xd9").is_ok());
    }
}
