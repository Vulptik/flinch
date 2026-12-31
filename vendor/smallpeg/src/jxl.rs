//! JPEG to JPEG XL recompression, behind the `jxl` feature. The functions
//! are as stable as the rest of the crate; the bytes they write may change
//! in any release, as the encoder's may.
//!
//! The JPEG's quantized DCT coefficients are stored as they are in a
//! JPEG XL VarDCT frame (8x8 DCT blocks, the JPEG's own quantization
//! tables, YCbCr and the JPEG's chroma subsampling; a grayscale image is
//! luma with empty chroma), so the image decodes
//! to what the JPEG holds, with no generation loss. Only the entropy
//! coding changes. Reconstruction data (`recon`) lets a decoder write the
//! JPEG file itself back.
//!
//! Written from the JPEG XL format (ISO/IEC 18181-1).

use crate::error::Error;
use crate::optimize::{Limits, Parsed, parse_and_decode};
use crate::parallel;
use std::sync::atomic::{AtomicUsize, Ordering};

mod bits;
mod entropy;
mod frame;
mod icc;
mod modular;
mod recon;

use frame::Frame;

/// Recompress a baseline or progressive JPEG, YCbCr or grayscale, as
/// JPEG XL without changing its coefficients. An [`Error`] for files this
/// cannot carry over (CMYK, RGB-coded JPEGs, sampling factors other than
/// 1 and 2, a zero in a quantization table).
///
/// The file also holds what a JPEG XL decoder needs to write the
/// original JPEG back, byte for byte, when the format can describe it:
/// [`JxlOutput::reconstruction`] says whether it does, and
/// [`JxlOptions::reconstruction`] what that costs and when it is left
/// out. The color profile, Exif and XMP carry over either way
/// ([`strip_metadata`](crate::strip_metadata) first removes them), except
/// a profile that is damaged, for another kind of image or of a kind some
/// decoders cannot use: they would refuse the file for it, where they
/// ignore it in a JPEG. A profile after the first scan, where viewers
/// seldom look, is left out too. Only the reconstruction data has those.
///
/// ```
/// # let rgb = [128u8; 16 * 16 * 3];
/// # let jpeg = smallpeg::Encoder::new(80).encode_rgb(&rgb, 16, 16);
/// if let Ok(jxl) = smallpeg::jpeg_to_jxl(&jpeg) {
///     // jxl.data is the file to keep.
///     if jxl.reconstruction {
///         // A decoder can rebuild the JPEG from it, so the JPEG can go.
///     }
/// #   assert!(jxl.reconstruction && !jxl.data.is_empty());
/// }
/// ```
///
/// A JPEG under about 3 KB can come out larger, as that data then takes
/// more than is saved.
///
/// With the `parallel` feature it uses several threads
/// ([`JxlOptions::threads`]), except to read the JPEG; the output is the
/// same. It takes about 4 to 12 bytes of memory per pixel besides the
/// JPEG, more for full chroma, fine quantization and noisy images: a
/// 24-megapixel photo needs about 100 to 300 MB, and each thread adds
/// about 4 MB. [`JxlOptions::limits`] bounds the frame it
/// accepts. What the file holds besides the image (comments, application
/// segments, data after the end) is held once more for the
/// reconstruction data, and a result in a container (with that data,
/// Exif, XMP, or past level 5's limits) is held twice for a moment at
/// the end.
///
/// Needs the `jxl` feature. The bytes of the file may change in any
/// release, as better ways to code it are found; the image does not.
pub fn jpeg_to_jxl(data: &[u8]) -> Result<JxlOutput, Error> {
    jpeg_to_jxl_with(data, &JxlOptions::default())
}

/// What [`jpeg_to_jxl`] returns.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct JxlOutput {
    /// The JPEG XL file.
    pub data: Vec<u8>,
    /// Whether the file holds what a decoder needs to write the original
    /// JPEG back byte for byte. False when
    /// [`JxlOptions::reconstruction`] is off, and when the format cannot
    /// describe the JPEG: the image is carried over all the same, but
    /// then the JPEG file itself cannot be had back from it.
    pub reconstruction: bool,
}

/// Options for [`jpeg_to_jxl_with`].
///
/// ```
/// // Leave out what rebuilds the JPEG file, for the smallest output:
/// let options = smallpeg::JxlOptions::default().reconstruction(false);
/// # assert!(!options.reconstruction);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct JxlOptions {
    /// Limits on the JPEG that is read.
    pub limits: Limits,
    /// Include what a decoder needs to write the original JPEG file back
    /// byte for byte. Default true. Without it the image is the same, but
    /// the file it came from is gone for good, and so is a color profile
    /// that [`jpeg_to_jxl`] does not use.
    ///
    /// For most files it is a few hundred bytes. It also holds, as they
    /// are, the parts of the file that are neither image nor color
    /// profile, Exif or XMP: other APP segments, comments, and data after
    /// the end of the image, so a file with a large trailer grows by
    /// about that much.
    ///
    /// It is left out when the format cannot describe the file: one that
    /// changes its restart interval between scans, for example, or has
    /// more than about 4 MB after the end of the image. The image is
    /// carried over all the same, and [`JxlOutput::reconstruction`] is
    /// false. Output with it is a JPEG XL container holding a `jbrd` box.
    pub reconstruction: bool,
    /// Number of worker threads used with the `parallel` feature, as in
    /// [`Encoder::threads`](crate::Encoder::threads): 0, the default, is
    /// the available cores up to 8, and 1 starts none. Small images use
    /// fewer. The output is the same for any count.
    pub threads: usize,
}

impl Default for JxlOptions {
    fn default() -> Self {
        JxlOptions {
            limits: Limits::default(),
            reconstruction: true,
            threads: 0,
        }
    }
}

impl JxlOptions {
    /// Set [`limits`](JxlOptions::limits).
    pub fn limits(mut self, limits: Limits) -> Self {
        self.limits = limits;
        self
    }

    /// Set [`reconstruction`](JxlOptions::reconstruction).
    pub fn reconstruction(mut self, on: bool) -> Self {
        self.reconstruction = on;
        self
    }

    /// Set [`threads`](JxlOptions::threads).
    pub fn threads(mut self, n: usize) -> Self {
        self.threads = n;
        self
    }
}

/// [`jpeg_to_jxl`] with options.
pub fn jpeg_to_jxl_with(data: &[u8], options: &JxlOptions) -> Result<JxlOutput, Error> {
    let p = parse_and_decode(data, &options.limits)?;
    let mut f = Frame::new(&p, (1, 1))?;
    let meta = Meta::read(data, &p);
    let threads = parallel::threads(options.threads, f.blocks());
    let rebuild = || recon::data(data, &p, &meta);
    let hv = frame::gray_sampling(data, &p);
    let (jbrd, codestream) = if !options.reconstruction {
        (None, f.encode(&meta, &AtomicUsize::new(threads)))
    } else if p.comps.len() == 1 && hv != (1, 1) {
        // A grayscale JPEG whose frame header has other sampling factors
        // than 1x1 needs them in the frame for a decoder to write them
        // back, so whether it can is settled first.
        let mut jbrd = rebuild();
        if jbrd.is_some() {
            match Frame::new(&p, hv) {
                Ok(with) => f = with,
                Err(_) => jbrd = None,
            }
        }
        (jbrd, f.encode(&meta, &AtomicUsize::new(threads)))
    } else {
        // Side by side; the frame gets the other thread when it is done.
        let free = AtomicUsize::new(threads.saturating_sub(1).max(1));
        parallel::join(
            threads,
            || {
                let jbrd = rebuild();
                free.store(threads, Ordering::Relaxed);
                jbrd
            },
            || f.encode(&meta, &free),
        )
    };
    let level = codestream_level(
        p.width.into(),
        p.height.into(),
        meta.icc.as_ref().map_or(0, Vec::len),
    );
    Ok(JxlOutput {
        reconstruction: jbrd.is_some(),
        data: if level == 5 && meta.exif.is_none() && meta.xmp.is_none() && jbrd.is_none() {
            codestream
        } else {
            container(&codestream, &meta, jbrd.as_deref(), level).ok_or(Error::TooLarge)?
        },
    })
}

/// The codestream level the output needs: 5 (assumed when a file does not
/// say), or 10 above level 5's limits that a JPEG can reach, more than
/// 2^28 pixels or an ICC profile over 4 MiB. (Level 5 also caps each side
/// at 2^18, past what a JPEG frame can describe.) A level 10 codestream
/// goes in a container with a `jxll` box saying so.
fn codestream_level(width: u64, height: u64, icc_len: usize) -> u8 {
    if width * height > 1 << 28 || icc_len > 1 << 22 {
        10
    } else {
        5
    }
}

/// What carries over from the JPEG besides the image: the color profile
/// and orientation (in the codestream), Exif and XMP (in boxes). The
/// reconstruction data counts on finding them there as they are.
struct Meta {
    icc: Option<Vec<u8>>,
    orientation: u8,
    exif: Option<Vec<u8>>,
    xmp: Option<Vec<u8>>,
}

impl Meta {
    fn read(data: &[u8], p: &Parsed) -> Meta {
        // (sequence number, count, data)
        let mut icc_parts: Vec<(u8, u8, &[u8])> = Vec::new();
        let orientation = crate::optimize::jpeg_info(data).map_or(1, |i| i.orientation);
        // The Exif segment the orientation was read from when there are
        // several, so the two agree; otherwise the first.
        let mut exif: Option<Vec<u8>> = None;
        let mut exif_agrees = false;
        let mut xmp = None;
        for r in &p.meta {
            let marker = data[r.start + 1];
            let payload = &data[(r.start + 4).min(r.end)..r.end];
            if marker == 0xE2 {
                // Most viewers of the JPEG have settled its colors by the
                // first scan, as `jpeg_icc_profile` does.
                if r.start < p.scan_at {
                    icc_parts.extend(crate::meta::icc_part(payload));
                }
            } else if marker == 0xE1 && payload.starts_with(b"Exif\0\0") && payload.len() > 6 {
                // (An Exif box with nothing in it is not readable.)
                let agrees = crate::meta::exif_orientation(payload) == Some(orientation);
                if exif.is_none() || (agrees && !exif_agrees) {
                    exif = Some(payload[6..].to_vec());
                    exif_agrees = agrees;
                }
            } else if marker == 0xE1
                && payload.starts_with(b"http://ns.adobe.com/xap/1.0/\0")
                && xmp.is_none()
            {
                xmp = Some(payload[29..].to_vec());
            }
        }
        // Only a whole profile, and one that describes the image. Many
        // viewers of the JPEG ignore anything else, and so does the output
        // (sRGB); the reconstruction data still has it.
        let icc =
            crate::meta::join_icc(&icc_parts).filter(|icc| icc::describes(icc, p.comps.len()));
        Meta {
            icc,
            orientation,
            exif,
            xmp,
        }
    }
}

/// The codestream in the JPEG XL container, with its level when that is
/// not 5, the reconstruction data and Exif and XMP boxes.
/// The file as boxes. `None` if one would not fit the 32 bits of a box's
/// length, which the limits on the frame and on the segments rule out.
fn container(codestream: &[u8], meta: &Meta, jbrd: Option<&[u8]>, level: u8) -> Option<Vec<u8>> {
    // At its size: growing a file this large would hold it twice.
    let boxed = |part: Option<usize>, head: usize| part.map_or(0, |n| 8 + head + n);
    let size = 12
        + 20
        + if level == 5 { 0 } else { 9 }
        + boxed(jbrd.map(<[u8]>::len), 0)
        + boxed(meta.exif.as_ref().map(Vec::len), 4)
        + boxed(meta.xmp.as_ref().map(Vec::len), 0)
        + 8
        + codestream.len();
    if size > u32::MAX as usize {
        return None;
    }
    let mut out = Vec::with_capacity(size);
    let mut push_box = |kind: &[u8; 4], parts: &[&[u8]]| {
        let len: usize = 8 + parts.iter().map(|p| p.len()).sum::<usize>();
        out.extend_from_slice(&(len as u32).to_be_bytes());
        out.extend_from_slice(kind);
        for p in parts {
            out.extend_from_slice(p);
        }
    };
    push_box(b"JXL ", &[&[0x0D, 0x0A, 0x87, 0x0A]]);
    push_box(b"ftyp", &[b"jxl ", &[0, 0, 0, 0], b"jxl "]);
    if level != 5 {
        push_box(b"jxll", &[&[level]]);
    }
    if let Some(j) = jbrd {
        push_box(b"jbrd", &[j]);
    }
    if let Some(e) = &meta.exif {
        push_box(b"Exif", &[&[0, 0, 0, 0], e]); // offset of the TIFF header: 0
    }
    if let Some(x) = &meta.xmp {
        push_box(b"xml ", &[x]);
    }
    push_box(b"jxlc", &[codestream]);
    debug_assert_eq!(out.len(), size);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::bits::Bits;
    use super::entropy::write_ans_histogram;
    use super::*;

    /// The files do not change by accident: how tokens are held, ordered
    /// and coded shows in every byte. A deliberate change to the output
    /// updates these (and is checked with a decoder).
    #[test]
    fn output_is_as_it_was() {
        fn fnv(d: &[u8]) -> u64 {
            (d.iter()).fold(0xcbf29ce484222325, |h, &b| {
                (h ^ b as u64).wrapping_mul(0x100000001b3)
            })
        }
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/site/samples/");
        for (name, with, without) in [
            (
                "beach.thumb.jpg",
                0x6c0ad321384224d1u64,
                0x4ca552a2192ed493u64,
            ),
            ("lagoon.jpg", 0xc689cdbb6c4cbb66, 0xce8372d49948f70f),
            // One whose blocks split into several contexts by their DC.
            ("autumn-leaves.jpg", 0x40e56801115ae1a5, 0xb55ff1a3e33a80a9),
        ] {
            // The samples are not in the published crate, which has no
            // such directory; where it is, they have to be in it.
            if !std::path::Path::new(dir).is_dir() {
                return;
            }
            let jpeg = std::fs::read(format!("{dir}{name}")).expect(name);
            let got = [true, false].map(|on| {
                let options = JxlOptions::default().reconstruction(on);
                let out = jpeg_to_jxl_with(&jpeg, &options).unwrap();
                assert_eq!(out.reconstruction, on, "{name}");
                fnv(&out.data)
            });
            assert_eq!(got, [with, without], "{name}: {got:#018x?}");
        }
    }

    /// Color, grayscale, and grayscale whose frame header has sampling
    /// factors, which goes its own way; with and without reconstruction.
    #[test]
    fn output_is_identical_for_every_thread_count() {
        let (w, h) = (1031u32, 701u32);
        let mut s = 0x2545_f491u32;
        let mut noise = || {
            s ^= s << 13;
            s ^= s >> 17;
            s ^= s << 5;
            (s >> 28) as u8
        };
        let rgb: Vec<u8> = (0..w * h * 3)
            .map(|i| (i % w / 6 + i / w / 20) as u8 / 2 + noise())
            .collect();
        let gray = &rgb[..(w * h) as usize];
        let e = || crate::Encoder::new(85);
        let plain = e().encode_gray(gray, w, h);
        let mut sampled = plain.clone();
        let sof = (sampled.windows(2)).position(|b| b == [0xFF, 0xC0] || b == [0xFF, 0xC2]);
        sampled[sof.unwrap() + 11] = 0x22;
        let color = [crate::Sampling::S420, crate::Sampling::S444]
            .map(|s| e().sampling(s).encode_rgb(&rgb, w, h));
        for (i, jpeg) in color.iter().chain([&plain, &sampled]).enumerate() {
            for rec in [true, false] {
                let options = JxlOptions::default().reconstruction(rec);
                let of = |t| jpeg_to_jxl_with(jpeg, &options.threads(t)).unwrap();
                let one = of(1);
                assert_eq!(one.reconstruction, rec, "{i}");
                for t in [2, 3, 8, 0, usize::MAX] {
                    assert!(one == of(t), "{i} {rec} differs at {t} threads");
                }
            }
        }
    }

    /// The file's boxes, (kind, body), checking that they tile it; `what`
    /// names the case in a failure.
    fn boxes<'a>(d: &'a [u8], what: &str) -> Vec<(&'a [u8], &'a [u8])> {
        let mut boxes = Vec::new();
        let mut at = 0;
        while at < d.len() {
            let len = u32::from_be_bytes(d[at..at + 4].try_into().unwrap()) as usize;
            assert!(len >= 8 && at + len <= d.len(), "{what}");
            boxes.push((&d[at + 4..at + 8], &d[at + 8..at + len]));
            at += len;
        }
        boxes
    }

    #[test]
    fn level_10_past_level_5_limits() {
        assert_eq!(codestream_level(16384, 16384, 0), 5); // 2^28 pixels
        assert_eq!(codestream_level(16384, 16385, 0), 10);
        assert_eq!(codestream_level(65535, 4096, 0), 5);
        assert_eq!(codestream_level(65535, 4097, 0), 10);
        assert_eq!(codestream_level(65535, 65535, 0), 10);
        assert_eq!(codestream_level(1, 1, 1 << 22), 5); // 4 MiB profile
        assert_eq!(codestream_level(1, 1, (1 << 22) + 1), 10);
    }

    /// More than 2^28 pixels for real: 16400x16400 gray (2.5 GB, a few
    /// seconds in release). Run with `cargo test --release --features jxl
    /// -- --ignored`; libjxl's `djxl` reads the result back to the JPEG.
    #[test]
    #[ignore]
    fn over_2_28_pixels_is_level_10() {
        let n = 16400u32;
        let gray: Vec<u8> = (0..n as usize * n as usize)
            .map(|i| ((i % n as usize) / 64 % 200) as u8 + 20)
            .collect();
        let jpeg = crate::Encoder::new(80).encode_gray(&gray, n, n);
        drop(gray);
        let limits = Limits {
            max_pixels: 1 << 30,
            ..Limits::default()
        };
        let out = jpeg_to_jxl_with(&jpeg, &JxlOptions::default().limits(limits)).unwrap();
        let kinds: Vec<&[u8]> = boxes(&out.data, "16400").iter().map(|b| b.0).collect();
        assert_eq!(kinds, [&b"JXL "[..], b"ftyp", b"jxll", b"jbrd", b"jxlc"]);
    }

    /// A profile over 4 MiB takes the output to level 10: a container with
    /// a `jxll` box right after `ftyp`, even with nothing else to box, and
    /// before the others when there are (here reconstruction and Exif).
    #[test]
    fn large_profile_is_level_10() {
        let rgb: Vec<u8> = (0..16 * 16 * 3).map(|i| (i * 7 % 251) as u8).collect();
        for len in [1usize << 22, (1 << 22) + 1] {
            let icc = icc::test_profile(b"RGB ", len);
            let tiff = b"II*\0\x08\0\0\0\0\0\0\0\0\0";
            for (rec, exif) in [(false, false), (true, false), (true, true)] {
                let mut e = crate::Encoder::new(85).icc_profile(&icc);
                if exif {
                    e = e.exif(tiff);
                }
                let jpeg = e.encode_rgb(&rgb, 16, 16);
                let options = JxlOptions::default().reconstruction(rec);
                let out = jpeg_to_jxl_with(&jpeg, &options).unwrap();
                assert_eq!(out.reconstruction, rec);
                let what = format!("{len} {rec} {exif}");
                let level_10 = len > 1 << 22;
                if !level_10 && !rec {
                    assert_eq!(out.data[..2], [0xFF, 0x0A], "{what}: a bare codestream");
                    continue;
                }
                let boxes = boxes(&out.data, &what);
                let kinds: Vec<&[u8]> = boxes.iter().map(|b| b.0).collect();
                let mut want: Vec<&[u8]> = vec![b"JXL ", b"ftyp"];
                want.extend(level_10.then_some(&b"jxll"[..]));
                want.extend(rec.then_some(&b"jbrd"[..]));
                want.extend(exif.then_some(&b"Exif"[..]));
                want.push(b"jxlc");
                assert_eq!(kinds, want, "{what}");
                if level_10 {
                    assert_eq!(boxes[2].1, [10], "{what}");
                }
            }
        }
    }

    /// Every way the boxes combine: the file is its boxes end to end, in
    /// order, each with what it should hold. (In a debug build `container`
    /// also checks the size it reserved.)
    #[test]
    fn container_boxes() {
        let tiff = b"II*\0\x08\0\0\0\0\0\0\0\0\0".to_vec();
        let packet = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>".to_vec();
        let rgb: Vec<u8> = (0..48 * 40 * 3).map(|i| (i * 5 % 253) as u8).collect();
        for (exif, xmp, rec) in (0..8).map(|i| (i & 1 != 0, i & 2 != 0, i & 4 != 0)) {
            let mut e = crate::Encoder::new(85);
            if exif {
                e = e.exif(&tiff);
            }
            let mut jpeg = e.encode_rgb(&rgb, 48, 40);
            if xmp {
                let mut seg = vec![0xFF, 0xE1, 0, (2 + 29 + packet.len()) as u8];
                seg.extend_from_slice(b"http://ns.adobe.com/xap/1.0/\0");
                seg.extend_from_slice(&packet);
                jpeg.splice(2..2, seg);
            }
            let options = JxlOptions::default().reconstruction(rec);
            let out = jpeg_to_jxl_with(&jpeg, &options).unwrap();
            assert_eq!(out.reconstruction, rec);
            let d = &out.data;
            if !(exif || xmp || rec) {
                assert_eq!(d[..2], [0xFF, 0x0A], "a bare codestream");
                continue;
            }
            let boxes = boxes(d, &format!("{exif} {xmp} {rec}"));
            let kinds: Vec<&[u8]> = boxes.iter().map(|b| b.0).collect();
            let mut want: Vec<&[u8]> = vec![b"JXL ", b"ftyp"];
            want.extend(rec.then_some(&b"jbrd"[..]));
            want.extend(exif.then_some(&b"Exif"[..]));
            want.extend(xmp.then_some(&b"xml "[..]));
            want.push(b"jxlc");
            assert_eq!(kinds, want, "{exif} {xmp} {rec}");
            for (kind, body) in boxes {
                match kind {
                    b"Exif" => assert_eq!(body, [&[0u8; 4][..], &tiff].concat()),
                    b"xml " => assert_eq!(body, packet),
                    b"jxlc" => assert_eq!(body[..2], [0xFF, 0x0A]),
                    _ => {}
                }
            }
        }
    }

    fn check_ans(h: &[u32]) {
        let mut w = Bits::default();
        let f = write_ans_histogram(&mut w, h, 8);
        assert_eq!(f.iter().map(|&v| v as u32).sum::<u32>(), 4096);
        for (i, &c) in h.iter().enumerate() {
            assert_eq!(c > 0, f[i] > 0, "symbol {i}");
        }
    }

    #[test]
    fn ans_histograms_that_nearly_fill_or_overfill_the_table() {
        // One symbol with nearly all the mass rounds up to 4096.
        let mut h = vec![0u32; 40];
        h[0] = 283282;
        h[17] = 3;
        h[39] = 1;
        check_ans(&h);
        // Many rare symbols each rounded up to 1.
        let h: Vec<u32> = (0..128).map(|i| if i < 64 { 1000 } else { 1 }).collect();
        check_ans(&h);
        let h: Vec<u32> = (0..255).map(|i| if i == 0 { 1 << 30 } else { 1 }).collect();
        check_ans(&h);
    }

    #[test]
    fn keeps_only_a_profile_for_the_image() {
        for space in [b"GRAY", b"RGB "] {
            let icc = icc::test_profile(space, 300);
            let e = crate::Encoder::new(80).icc_profile(&icc);
            let gray = e.encode_gray(&[100; 16 * 16], 16, 16);
            let color = e.encode_rgb(&[100; 16 * 16 * 3], 16, 16);
            for (jpeg, kept) in [(gray, space == b"GRAY"), (color, space == b"RGB ")] {
                let p = parse_and_decode(&jpeg, &Limits::default()).unwrap();
                assert_eq!(Meta::read(&jpeg, &p).icc, kept.then(|| icc.clone()));
                let out = jpeg_to_jxl(&jpeg).unwrap();
                assert!(out.reconstruction, "the JPEG has it either way");
            }
        }
    }

    #[test]
    fn a_profile_after_the_first_scan_is_not_used() {
        let icc = icc::test_profile(b"RGB ", 300);
        let enc = || crate::Encoder::new(80).progressive(true);
        let plain = enc().encode_rgb(&[90; 48 * 32 * 3], 48, 32);
        let tagged = enc()
            .icc_profile(&icc)
            .encode_rgb(&[90; 48 * 32 * 3], 48, 32);
        let image = JxlOptions::default().reconstruction(false);
        let of = |j: &[u8]| jpeg_to_jxl_with(j, &image).unwrap().data;
        assert_ne!(of(&plain), of(&tagged));
        let mut app2 = b"ICC_PROFILE\0\x01\x01".to_vec();
        app2.extend_from_slice(&icc);
        for (file, want) in [(&plain, of(&plain)), (&tagged, of(&tagged))] {
            let mut late = file[..file.len() - 2].to_vec();
            late.extend_from_slice(&[0xFF, 0xE2]);
            late.extend_from_slice(&(app2.len() as u16 + 2).to_be_bytes());
            late.extend_from_slice(&app2);
            late.extend_from_slice(&[0xFF, 0xD9]);
            assert_eq!(of(&late), want);
            assert!(jpeg_to_jxl(&late).unwrap().reconstruction);
        }
    }

    #[test]
    fn an_empty_exif_segment_gets_no_box() {
        let rgb = [128u8; 16 * 16 * 3];
        let mut jpeg = crate::Encoder::new(80).encode_rgb(&rgb, 16, 16);
        jpeg.splice(2..2, *b"\xFF\xE1\0\x08Exif\0\0");
        let out = jpeg_to_jxl(&jpeg).unwrap();
        assert!(out.reconstruction);
        assert!(boxes(&out.data, "").iter().all(|b| b.0 != b"Exif"));
    }

    #[test]
    fn a_zero_quantizer_is_refused() {
        let rgb: Vec<u8> = (0..32 * 32 * 3).map(|i| (i * 7 % 251) as u8).collect();
        let mut jpeg = crate::Encoder::new(80).encode_rgb(&rgb, 32, 32);
        assert!(jpeg_to_jxl(&jpeg).is_ok());
        let dqt = jpeg.windows(2).position(|w| w == [0xFF, 0xDB]).unwrap();
        jpeg[dqt + 5 + 63] = 0;
        assert_eq!(jpeg_to_jxl(&jpeg), Err(Error::Unsupported));
    }

    /// Components may have any ids, which say nothing about the image
    /// except for "RGB" without a JFIF segment.
    #[test]
    fn component_ids_do_not_matter() {
        // `jpeg` with other ids in its frame and scan headers.
        fn with_ids(jpeg: &[u8], ids: [u8; 3], jfif: bool) -> Vec<u8> {
            let mut j = jpeg.to_vec();
            let mut at = 2;
            while at < j.len() - 2 {
                let (marker, len) = (j[at + 1], u16::from_be_bytes([j[at + 2], j[at + 3]]));
                let (first, step) = match marker {
                    0xC0 | 0xC2 => (at + 10, 3),
                    0xDA => (at + 5, 2),
                    _ => (0, 0),
                };
                if step > 0 {
                    for i in 0..j[first - 1] as usize {
                        let id = &mut j[first + step * i];
                        *id = ids[*id as usize - 1];
                    }
                }
                at += 2 + len as usize;
                // Over the scan's data to the next marker.
                while j[at] != 0xFF || j[at + 1] == 0 {
                    at += 1;
                }
            }
            if !jfif {
                j.drain(2..20);
            }
            j
        }
        let rgb: Vec<u8> = (0..40 * 24 * 3).map(|i| (i * 7 % 256) as u8).collect();
        for progressive in [false, true] {
            let enc = crate::Encoder::new(85).progressive(progressive);
            let jpeg = enc.encode_rgb(&rgb, 40, 24);
            assert_eq!(&jpeg[6..11], b"JFIF\0");
            for ids in [[0, 1, 2], [1, 34, 35], [10, 20, 30], *b"YCc", *b"RGB"] {
                for jfif in [true, false] {
                    let other = with_ids(&jpeg, ids, jfif);
                    let out = jpeg_to_jxl(&other);
                    if ids == *b"RGB" && !jfif {
                        assert!(out.is_err(), "RGB-coded");
                        continue;
                    }
                    let out = out.unwrap_or_else(|_| panic!("{ids:?} {jfif}"));
                    assert!(out.reconstruction, "{ids:?} {jfif}");
                }
            }
        }
    }

    #[test]
    fn exif_comes_from_the_segment_the_orientation_does() {
        // TIFF with one IFD: no entries, or the orientation alone.
        let empty = b"II*\0\x08\0\0\0\0\0\0\0\0\0".to_vec();
        let mut six = b"II*\0\x08\0\0\0\x01\0".to_vec();
        six.extend_from_slice(&[0x12, 0x01, 3, 0, 1, 0, 0, 0, 6, 0, 0, 0, 0, 0, 0, 0]);
        let rgb = [128u8; 16 * 16 * 3];
        let mut jpeg = crate::Encoder::new(80).exif(&six).encode_rgb(&rgb, 16, 16);
        // An Exif segment without an orientation, ahead of the real one.
        let at = jpeg.windows(2).position(|w| w == [0xFF, 0xE1]).unwrap();
        let mut seg = vec![0xFF, 0xE1, 0, (2 + 6 + empty.len()) as u8];
        seg.extend_from_slice(b"Exif\0\0");
        seg.extend_from_slice(&empty);
        jpeg.splice(at..at, seg);
        let p = parse_and_decode(&jpeg, &Limits::default()).unwrap();
        let meta = Meta::read(&jpeg, &p);
        assert_eq!(meta.orientation, 6);
        assert_eq!(meta.exif.as_deref(), Some(&six[..]));
    }
}
