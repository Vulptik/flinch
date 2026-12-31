//! Dependency-free Lanczos3 resampling — the other half of "make this image
//! small": for photographic content, downsampling decides more of the final
//! size/quality trade than the encoder does.
//!
//! Separable two-pass resampling (horizontal, then vertical) with
//! precomputed normalized weights per destination index. Intermediates stay
//! f32 so rounding and clamping happen exactly once, at the end. Only the
//! source rows under the vertical filter are kept filtered, not the image.

use crate::math::{root, sin};
use std::sync::OnceLock;

const LOBES: f32 = 3.0;

fn lanczos3(x: f32) -> f32 {
    let ax = x.abs();
    if ax < 1e-6 {
        return 1.0;
    }
    if ax >= LOBES {
        return 0.0;
    }
    let p = std::f32::consts::PI * x;
    LOBES * sin(p) * sin(p / LOBES) / (p * p)
}

struct Contrib {
    start: usize,
    weights: Vec<f32>,
}

/// Weights mapping a source axis of length `src` onto `dst` samples.
/// Pixel-center convention; when downscaling the kernel widens by the
/// scale factor so it keeps covering the same source area.
fn contributions(src: usize, dst: usize) -> Vec<Contrib> {
    let ratio = src as f32 / dst as f32;
    let scale = ratio.max(1.0);
    let support = LOBES * scale;
    (0..dst)
        .map(|d| {
            let center = (d as f32 + 0.5) * ratio - 0.5;
            let lo = ((center - support).ceil() as i64).clamp(0, src as i64 - 1) as usize;
            let hi = ((center + support).floor() as i64).clamp(0, src as i64 - 1) as usize;
            let mut weights: Vec<f32> = (lo..=hi)
                .map(|i| lanczos3((i as f32 - center) / scale))
                .collect();
            let sum: f32 = weights.iter().sum();
            weights.iter_mut().for_each(|w| *w /= sum);
            Contrib { start: lo, weights }
        })
        .collect()
}

/// sRGB transfer function, 8-bit code to linear light in 0..=1.
fn srgb_to_linear(v: u8) -> f32 {
    let c = v as f32 / 255.0;
    if c <= 0.04045 {
        c / 12.92
    } else {
        // To the power of 2.4, as x^2 times the fifth root of x^2.
        let x = ((c + 0.055) / 1.055) as f64;
        (x * x * root::<5>(x * x)) as f32
    }
}

/// Inverse of [`srgb_to_linear`], rounded and clamped to an 8-bit code.
fn linear_to_srgb(l: f32) -> u8 {
    let l = l.clamp(0.0, 1.0);
    let c = if l <= 0.003_130_8 {
        l * 12.92
    } else {
        // To the power of 1 / 2.4, as the cube root of x^(5/4).
        let x = l as f64;
        1.055 * root::<3>(x * x.sqrt().sqrt()) as f32 - 0.055
    };
    (c * 255.0).round() as u8
}

/// [`linear_to_srgb`] by table, for one call per output sample: `powf` took
/// up to a third of a linear-light resize. Same result for every value, as
/// the function never decreases.
struct ToSrgb {
    /// Code at the start of each 1/4096 step.
    first: [u8; 4097],
    /// Least value that gives each code; the last is out of reach.
    least: [f32; 257],
}

impl ToSrgb {
    fn get() -> &'static ToSrgb {
        static TABLE: OnceLock<ToSrgb> = OnceLock::new();
        TABLE.get_or_init(|| {
            let first = std::array::from_fn(|i| linear_to_srgb(i as f32 / 4096.0));
            let mut least = [f32::INFINITY; 257];
            least[0] = 0.0;
            for (code, l) in least[..256].iter_mut().enumerate().skip(1) {
                // Bisect over the bit patterns, which sort like the values.
                let (mut below, mut at) = (0f32.to_bits(), 1f32.to_bits());
                while at - below > 1 {
                    let mid = below + (at - below) / 2;
                    if linear_to_srgb(f32::from_bits(mid)) as usize >= code {
                        at = mid;
                    } else {
                        below = mid;
                    }
                }
                *l = f32::from_bits(at);
            }
            ToSrgb { first, least }
        })
    }

    #[inline]
    fn code(&self, l: f32) -> u8 {
        let l = l.clamp(0.0, 1.0);
        let mut code = self.first[(l * 4096.0) as usize] as usize;
        while l >= self.least[code + 1] {
            code += 1;
        }
        code as u8
    }
}

// The three below stay functions of their own: WebAssembly engines swap in
// optimized code between calls, so with everything in one function the
// first resize, often the only one, ran several times slower.

/// Filter one source row across.
#[inline(never)]
fn across<const N: usize>(row: &[u8], out: &mut [f32], cx: &[Contrib], lut: &[f32; 256]) {
    let row = row.as_chunks::<N>().0;
    for (o, c) in out.as_chunks_mut::<N>().0.iter_mut().zip(cx) {
        let mut acc = [0f32; N];
        for (px, &w) in row[c.start..].iter().zip(&c.weights) {
            for (a, &v) in acc.iter_mut().zip(px) {
                *a += w * lut[v as usize];
            }
        }
        *o = acc;
    }
}

/// [`across`] for RGBA, with color times alpha in the first three.
#[inline(never)]
fn across_rgba(row: &[u8], out: &mut [f32], cx: &[Contrib]) {
    let row = row.as_chunks::<4>().0;
    for (o, c) in out.as_chunks_mut::<4>().0.iter_mut().zip(cx) {
        let mut acc = [0f32; 4];
        for (&[r, g, b, a], &w) in row[c.start..].iter().zip(&c.weights) {
            let wa = w * a as f32;
            acc[0] += wa * r as f32;
            acc[1] += wa * g as f32;
            acc[2] += wa * b as f32;
            acc[3] += wa;
        }
        *o = acc;
    }
}

/// Add `w` times a filtered row to the output row being made.
#[inline(never)]
fn add_row(acc: &mut [f32], row: &[f32], w: f32) {
    for (a, &v) in acc.iter_mut().zip(row) {
        *a += w * v;
    }
}

/// Round a finished row to 8 bits.
#[inline(never)]
fn to_codes(acc: &[f32], out: &mut [u8], srgb: Option<&ToSrgb>) {
    match srgb {
        Some(t) => {
            for (o, &a) in out.iter_mut().zip(acc) {
                *o = t.code(a);
            }
        }
        None => {
            for (o, &a) in out.iter_mut().zip(acc) {
                *o = a.round().clamp(0.0, 255.0) as u8;
            }
        }
    }
}

/// [`to_codes`] for the rows of [`across_rgba`]. Color is divided by alpha
/// before either is clamped: next to an edge the filter takes both past
/// their range by the same factor.
#[inline(never)]
fn to_rgba(acc: &[f32], out: &mut [u8]) {
    let acc = acc.as_chunks::<4>().0;
    for (o, &[r, g, b, a]) in out.as_chunks_mut::<4>().0.iter_mut().zip(acc) {
        let alpha = a.round().clamp(0.0, 255.0) as u8;
        // Nothing shows where alpha is 0; a canvas has 0 there too.
        *o = match alpha {
            0 => [0; 4],
            _ => {
                let [r, g, b] = [r, g, b].map(|c| (c / a).round().clamp(0.0, 255.0) as u8);
                [r, g, b, alpha]
            }
        };
    }
}

fn resize_plane<const N: usize>(
    src: &[u8],
    sw: usize,
    sh: usize,
    dw: usize,
    dh: usize,
    linear: bool,
) -> Vec<u8> {
    // The filter would give the same bytes back (the tests check it), and
    // `fit_within` returns the size of an image that already fits.
    if (sw, sh) == (dw, dh) {
        return src.to_vec();
    }
    // Sample value per 8-bit code: the code itself, or linear light.
    let mut lut = [0f32; 256];
    for (v, l) in lut.iter_mut().enumerate() {
        *l = if linear {
            srgb_to_linear(v as u8)
        } else {
            v as f32
        };
    }
    filter_plane::<N>(src, (sw, sh), (dw, dh), &lut, linear.then(ToSrgb::get))
}

fn filter_plane<const N: usize>(
    src: &[u8],
    from: (usize, usize),
    to: (usize, usize),
    lut: &[f32; 256],
    srgb: Option<&ToSrgb>,
) -> Vec<u8> {
    filter::<N>(
        src,
        from,
        to,
        |row, out, cx| across::<N>(row, out, cx, lut),
        |acc, out| to_codes(acc, out, srgb),
    )
}

fn filter<const N: usize>(
    src: &[u8],
    (sw, sh): (usize, usize),
    (dw, dh): (usize, usize),
    across: impl Fn(&[u8], &mut [f32], &[Contrib]),
    finish: impl Fn(&[f32], &mut [u8]),
) -> Vec<u8> {
    // On 32-bit targets the length can wrap around, to a result cut short.
    let n = dw.checked_mul(N).expect("resized image too large");
    let len = n.checked_mul(dh).expect("resized image too large");
    let cx = contributions(sw, dw);
    let cy = contributions(sh, dh);
    // Source row y, filtered across, is in row y % kept. The rows an
    // output row reads never start before those of the one above it.
    let kept = cy.iter().map(|c| c.weights.len()).max().unwrap_or(1);
    let mut rows = vec![0f32; n * kept];
    let mut next = 0;
    let mut acc = vec![0f32; n];
    let mut out = vec![0u8; len];
    for (c, o) in cy.iter().zip(out.chunks_exact_mut(n)) {
        next = next.max(c.start);
        while next < c.start + c.weights.len() {
            let row = &src[next * sw * N..][..sw * N];
            across(row, &mut rows[next % kept * n..][..n], &cx);
            next += 1;
        }
        acc.fill(0.0);
        for (k, &w) in c.weights.iter().enumerate() {
            add_row(&mut acc, &rows[(c.start + k) % kept * n..][..n], w);
        }
        finish(&acc, o);
    }
    out
}

/// Resize interleaved 8-bit RGB pixels with a Lanczos3 filter.
///
/// Besides the result, memory holds the source rows under the filter,
/// about `6 * max(sh / dh, 1)` rows of `dw` pixels, 4 bytes a sample, and
/// the filter's weights, some 60 bytes or more for each output column and
/// row. Time grows with `max(sw, dw) * max(sh, dh)`; bound the sizes when
/// they come from untrusted input.
///
/// # Panics
///
/// Panics if `src.len()` is not exactly `sw * sh * 3`, or if any of the four
/// dimensions is 0.
pub fn resize_rgb(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    assert_eq!(src.len() as u64, crate::samples(sw, sh, 3));
    assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
    resize_plane::<3>(
        src,
        sw as usize,
        sh as usize,
        dw as usize,
        dh as usize,
        false,
    )
}

/// Resize interleaved 8-bit sRGB pixels with a Lanczos3 filter applied in
/// linear light: samples are decoded with the sRGB transfer function,
/// filtered, and encoded back.
///
/// [`resize_rgb`] filters the stored code values, which is what most
/// software does but averages brightness incorrectly: fine light-and-dark
/// detail (text, hair, foliage, star fields) comes out darker than the
/// original looks from a distance. Filtering in linear light keeps the
/// brightness right. It takes up to a fifth more time (measured
/// halving 12 megapixels), and ringing next to hard edges lands on
/// the dark side, where it is easier to see — for screenshots and line art
/// [`resize_rgb`] can be the better pick.
///
/// Assumes sRGB-encoded input (true of most JPEGs; an embedded ICC profile
/// with a different transfer curve is not consulted).
///
/// Besides the result, memory holds the source rows under the filter,
/// about `6 * max(sh / dh, 1)` rows of `dw` pixels, 4 bytes a sample, and
/// the filter's weights, some 60 bytes or more for each output column and
/// row. Time grows with `max(sw, dw) * max(sh, dh)`; bound the sizes when
/// they come from untrusted input.
///
/// # Panics
///
/// Panics if `src.len()` is not exactly `sw * sh * 3`, or if any of the four
/// dimensions is 0.
pub fn resize_rgb_linear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    assert_eq!(src.len() as u64, crate::samples(sw, sh, 3));
    assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
    resize_plane::<3>(
        src,
        sw as usize,
        sh as usize,
        dw as usize,
        dh as usize,
        true,
    )
}

/// Resize 8-bit grayscale pixels with a Lanczos3 filter in linear light,
/// treating the values as sRGB-encoded; see [`resize_rgb_linear`].
///
/// Besides the result, memory holds the source rows under the filter,
/// about `6 * max(sh / dh, 1)` rows of `dw` pixels, 4 bytes a sample, and
/// the filter's weights, some 60 bytes or more for each output column and
/// row. Time grows with `max(sw, dw) * max(sh, dh)`; bound the sizes when
/// they come from untrusted input.
///
/// # Panics
///
/// Panics if `src.len()` is not exactly `sw * sh`, or if any of the four
/// dimensions is 0.
pub fn resize_gray_linear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    assert_eq!(src.len() as u64, crate::samples(sw, sh, 1));
    assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
    resize_plane::<1>(
        src,
        sw as usize,
        sh as usize,
        dw as usize,
        dh as usize,
        true,
    )
}

/// Resize 8-bit grayscale pixels with a Lanczos3 filter.
///
/// Besides the result, memory holds the source rows under the filter,
/// about `6 * max(sh / dh, 1)` rows of `dw` pixels, 4 bytes a sample, and
/// the filter's weights, some 60 bytes or more for each output column and
/// row. Time grows with `max(sw, dw) * max(sh, dh)`; bound the sizes when
/// they come from untrusted input.
///
/// # Panics
///
/// Panics if `src.len()` is not exactly `sw * sh`, or if any of the four
/// dimensions is 0.
pub fn resize_gray(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    assert_eq!(src.len() as u64, crate::samples(sw, sh, 1));
    assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
    resize_plane::<1>(
        src,
        sw as usize,
        sh as usize,
        dw as usize,
        dh as usize,
        false,
    )
}

/// Resize interleaved 8-bit four-channel pixels (CMYK, or any other
/// four-channel layout) with a Lanczos3 filter. Every channel is filtered
/// independently and linearly, so the channel values need no
/// interpretation: inverted ("Adobe") CMYK stays inverted.
///
/// Besides the result, memory holds the source rows under the filter,
/// about `6 * max(sh / dh, 1)` rows of `dw` pixels, 4 bytes a sample, and
/// the filter's weights, some 60 bytes or more for each output column and
/// row. Time grows with `max(sw, dw) * max(sh, dh)`; bound the sizes when
/// they come from untrusted input.
///
/// # Panics
///
/// Panics if `src.len()` is not exactly `sw * sh * 4`, or if any of the four
/// dimensions is 0.
pub fn resize_cmyk(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    assert_eq!(src.len() as u64, crate::samples(sw, sh, 4));
    assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
    resize_plane::<4>(
        src,
        sw as usize,
        sh as usize,
        dw as usize,
        dh as usize,
        false,
    )
}

/// Resize RGBA pixels, color weighted by alpha, for the npm package.
#[doc(hidden)]
pub fn resize_rgba(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    // Without transparency the channels can be filtered as they are, and an
    // unchanged size gives back the same bytes.
    if (sw, sh) == (dw, dh) || src.as_chunks::<4>().0.iter().all(|p| p[3] == 255) {
        return resize_cmyk(src, sw, sh, dw, dh);
    }
    assert_eq!(src.len() as u64, crate::samples(sw, sh, 4));
    assert!(sw > 0 && sh > 0 && dw > 0 && dh > 0);
    filter::<4>(
        src,
        (sw as usize, sh as usize),
        (dw as usize, dh as usize),
        across_rgba,
        to_rgba,
    )
}

/// The largest size that fits inside `max_width` x `max_height` while
/// keeping the aspect ratio of `width` x `height`, for passing to the
/// resize functions. Never enlarges: an image that already fits comes back
/// unchanged. Each side is at least 1.
///
/// # Panics
///
/// Panics if any argument is 0.
pub fn fit_within(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    assert!(width > 0 && height > 0 && max_width > 0 && max_height > 0);
    if width <= max_width && height <= max_height {
        return (width, height);
    }
    let (w, h, mw, mh) = (
        width as u64,
        height as u64,
        max_width as u64,
        max_height as u64,
    );
    // Width is the binding side when w/h >= mw/mh.
    if w * mh >= h * mw {
        let nh = ((h * mw + w / 2) / w).clamp(1, mh);
        (max_width, nh as u32)
    } else {
        let nw = ((w * mh + h / 2) / h).clamp(1, mw);
        (nw as u32, max_height)
    }
}

/// A rectangle inside an image, in pixels; see [`crop`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropRect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width of the rectangle.
    pub width: u32,
    /// Height of the rectangle.
    pub height: u32,
}

/// Copy the rectangle `rect` out of interleaved 8-bit pixels with any
/// channel count. The result is `rect.width * rect.height * channels`
/// bytes.
///
/// Returns `None` if the rectangle is empty or does not lie entirely
/// inside the image.
///
/// # Panics
///
/// Panics if `pixels.len()` is not exactly `width * height * channels`,
/// or if `channels` is 0.
pub fn crop(
    pixels: &[u8],
    width: u32,
    height: u32,
    channels: usize,
    rect: CropRect,
) -> Option<Vec<u8>> {
    assert!(channels > 0);
    let w = width as usize;
    assert_eq!(pixels.len() as u64, crate::samples(width, height, channels));
    if rect.width == 0
        || rect.height == 0
        || rect.x.checked_add(rect.width)? > width
        || rect.y.checked_add(rect.height)? > height
    {
        return None;
    }
    let (x, y, cw, ch) = (
        rect.x as usize,
        rect.y as usize,
        rect.width as usize,
        rect.height as usize,
    );
    let mut out = Vec::with_capacity(cw * ch * channels);
    for row in y..y + ch {
        let start = (row * w + x) * channels;
        out.extend_from_slice(&pixels[start..start + cw * channels]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn srgb_function_matches_the_library() {
        // Within one step of f32 at 1.
        for v in 11..=255 {
            let c = v as f32 / 255.0;
            let want = (((c + 0.055) / 1.055) as f64).powf(2.4);
            assert!((srgb_to_linear(v) as f64 - want).abs() < 6.1e-8, "{v}");
        }
        assert_eq!(srgb_to_linear(255), 1.0);
        assert_eq!((linear_to_srgb(0.0), linear_to_srgb(1.0)), (0, 255));
    }

    #[test]
    fn weights_are_the_same_on_every_system() {
        // A checksum of the weights' and tables' bits, so that a change
        // that depends on the system shows up on the others.
        let mut sum = 0u32;
        let mut add = |v: u32| sum = sum.rotate_left(5).wrapping_mul(0x9E37_79B1) ^ v;
        for (src, dst) in [(4032, 1600), (3024, 1200), (977, 311), (100, 333)] {
            for c in contributions(src, dst) {
                c.weights.iter().for_each(|w| add(w.to_bits()));
            }
        }
        (0..=255).for_each(|v| add(srgb_to_linear(v).to_bits()));
        ToSrgb::get().least[..256]
            .iter()
            .for_each(|l| add(l.to_bits()));
        assert_eq!(sum, 4_277_173_563);
    }

    fn r(x: u32, y: u32, width: u32, height: u32) -> CropRect {
        CropRect {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn crop_copies_the_rectangle() {
        let (w, h) = (7u32, 5u32);
        let src: Vec<u8> = (0..w * h * 3).map(|i| i as u8).collect();
        let out = crop(&src, w, h, 3, r(2, 1, 4, 3)).unwrap();
        assert_eq!(out.len(), 4 * 3 * 3);
        for cy in 0..3u32 {
            for cx in 0..4u32 {
                let s = (((cy + 1) * w + cx + 2) * 3) as usize;
                let d = ((cy * 4 + cx) * 3) as usize;
                assert_eq!(out[d..d + 3], src[s..s + 3]);
            }
        }
        assert_eq!(crop(&src, w, h, 3, r(0, 0, w, h)).unwrap(), src);
    }

    #[test]
    #[should_panic(expected = "left == right")]
    fn crop_checks_a_length_past_usize() {
        // 2^64 samples, which is 0 in 64 bits.
        crop(&[], 1 << 31, 1 << 31, 4, r(0, 0, 1, 1));
    }

    #[test]
    fn crop_rejects_bad_rectangles() {
        let src = vec![0u8; 6 * 4];
        assert!(crop(&src, 6, 4, 1, r(0, 0, 0, 2)).is_none());
        assert!(crop(&src, 6, 4, 1, r(0, 0, 2, 0)).is_none());
        assert!(crop(&src, 6, 4, 1, r(5, 0, 2, 1)).is_none());
        assert!(crop(&src, 6, 4, 1, r(0, 3, 1, 2)).is_none());
        assert!(crop(&src, 6, 4, 1, r(u32::MAX, 0, 2, 1)).is_none());
        assert!(crop(&src, 6, 4, 1, r(5, 3, 1, 1)).is_some());
    }

    #[test]
    fn fit_within_keeps_aspect_and_never_enlarges() {
        assert_eq!(fit_within(4000, 3000, 1600, 1600), (1600, 1200));
        assert_eq!(fit_within(3000, 4000, 1600, 1600), (1200, 1600));
        assert_eq!(fit_within(4000, 3000, 1000, 100), (133, 100));
        assert_eq!(fit_within(800, 600, 1600, 1600), (800, 600));
        assert_eq!(fit_within(10000, 1, 100, 100), (100, 1));
        assert_eq!(fit_within(1, 10000, 100, 100), (1, 100));
        assert_eq!(fit_within(u32::MAX, u32::MAX, u32::MAX - 1, 7), (7, 7));
    }

    #[test]
    fn srgb_round_trip_is_exact() {
        for v in 0..=255u8 {
            assert_eq!(linear_to_srgb(srgb_to_linear(v)), v);
        }
    }

    #[test]
    fn srgb_table_matches_the_function() {
        let t = ToSrgb::get();
        let check = |bits: u32| {
            let l = f32::from_bits(bits);
            assert_eq!(t.code(l), linear_to_srgb(l), "{l:e}");
        };
        // Around each change of code, and spread over 0..=1. (All of 0..=1
        // was checked once, with a step of 1.)
        for l in &t.least[1..256] {
            (l.to_bits() - 200..l.to_bits() + 200).for_each(check);
        }
        (0..=1f32.to_bits()).step_by(1009).for_each(check);
        for l in [-0.5, -0.0, 1.0, 1.5] {
            assert_eq!(t.code(l), linear_to_srgb(l));
        }
    }

    #[test]
    fn rows_are_reused_without_mixing() {
        // Against the two passes over the whole image, for sizes where the
        // rows kept wrap around in different ways.
        let (sw, sh) = (29usize, 41usize);
        let src: Vec<u8> = (0..sw * sh * 3)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        let lut: [f32; 256] = std::array::from_fn(|v| v as f32);
        for (dw, dh) in [
            (29, 1),
            (7, 2),
            (13, 40),
            (30, 41),
            (5, 42),
            (17, 97),
            (1, 20),
        ] {
            let (cx, cy) = (contributions(sw, dw), contributions(sh, dh));
            let mut whole = vec![0f32; dw * sh * 3];
            for (row, o) in src.chunks(sw * 3).zip(whole.chunks_mut(dw * 3)) {
                across::<3>(row, o, &cx, &lut);
            }
            let mut want = Vec::new();
            for c in &cy {
                let mut acc = vec![0f32; dw * 3];
                for (row, &w) in whole.chunks(dw * 3).skip(c.start).zip(&c.weights) {
                    add_row(&mut acc, row, w);
                }
                want.extend(acc.iter().map(|a| a.round().clamp(0.0, 255.0) as u8));
            }
            let got = resize_rgb(&src, sw as u32, sh as u32, dw as u32, dh as u32);
            assert_eq!(got, want, "{dw}x{dh}");
        }
    }

    #[test]
    fn rgba_keeps_color_next_to_transparency() {
        // One color, more or less transparent: only alpha is filtered, and
        // its channel comes out as if it were a gray image. The square's
        // edges take the filter past the range of alpha.
        let (w, h) = (60u32, 50u32);
        for color in [[100, 150, 60], [0, 255, 1]] {
            let mut src = Vec::new();
            let mut alphas = Vec::new();
            for i in 0..w * h {
                let (x, y) = (i % w, i / w);
                let a = match ((15..40).contains(&x) && (9..31).contains(&y), y > 40) {
                    (true, _) => 255,
                    (_, true) => (x % 7) as u8,
                    _ => 0,
                };
                let [r, g, b] = if a == 0 { [0; 3] } else { color };
                src.extend([r, g, b, a]);
                alphas.push(a);
            }
            for (dw, dh) in [(15, 13), (30, 25), (31, 90), (120, 100), (60, 7)] {
                let out = resize_rgba(&src, w, h, dw, dh);
                let alphas = resize_gray(&alphas, w, h, dw, dh);
                for (p, a) in out.as_chunks::<4>().0.iter().zip(alphas) {
                    let [r, g, b] = if a == 0 { [0; 3] } else { color };
                    assert_eq!(*p, [r, g, b, a], "{dw}x{dh}");
                }
            }
            assert_eq!(resize_rgba(&src, w, h, w, h), src);
        }
    }

    #[test]
    fn linear_identity_is_exact() {
        let (w, h) = (37u32, 23u32);
        let src: Vec<u8> = (0..w * h * 3).map(|i| (i * 31 % 256) as u8).collect();
        assert_eq!(resize_rgb_linear(&src, w, h, w, h), src);
        // The shortcut for equal sizes gives what the filter would.
        let lut = std::array::from_fn(|v| srgb_to_linear(v as u8));
        let size = (w as usize, h as usize);
        let filtered = filter_plane::<3>(&src, size, size, &lut, Some(ToSrgb::get()));
        assert_eq!(filtered, src);
    }

    #[test]
    fn linear_keeps_checkerboard_brightness() {
        // A black/white pixel checkerboard reflects half the light of white.
        // Averaging code values gives 128; half the light is sRGB 188.
        let (w, h) = (64u32, 64u32);
        let src: Vec<u8> = (0..w * h)
            .map(|i| if (i % w + i / w) % 2 == 0 { 255 } else { 0 })
            .collect();
        let center = |v: Vec<u8>| v[8 * 16 + 8];
        let plain = center(resize_gray(&src, w, h, 16, 16));
        let linear = center(resize_gray_linear(&src, w, h, 16, 16));
        assert!((126..=130).contains(&plain), "plain {plain}");
        assert!((186..=190).contains(&linear), "linear {linear}");
    }

    #[test]
    fn identity_is_exact() {
        // At 1:1 the kernel hits integer offsets where lanczos3 is 0 except
        // at the center, so the image must come back byte-identical.
        let (w, h) = (37u32, 23u32);
        let src: Vec<u8> = (0..w * h * 3).map(|i| (i * 31 % 256) as u8).collect();
        assert_eq!(resize_rgb(&src, w, h, w, h), src);
        // The shortcut for equal sizes gives what the filter would.
        let lut = std::array::from_fn(|v| v as f32);
        let size = (w as usize, h as usize);
        assert_eq!(filter_plane::<3>(&src, size, size, &lut, None), src);
    }

    #[test]
    fn flat_stays_flat() {
        let src = vec![137u8; 64 * 48];
        let out = resize_gray(&src, 64, 48, 17, 11);
        assert!(out.iter().all(|&v| v == 137), "normalization must hold");
    }

    #[test]
    fn matches_image_crate_lanczos3() {
        let (w, h) = (200u32, 130u32);
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.push(((x * 255 / w) ^ (y * 3)) as u8);
                rgb.push(((x as f32 / 7.0).sin() * 90.0 + 128.0) as u8);
                rgb.push(((x + y) * 255 / (w + h)) as u8);
            }
        }
        let (dw, dh) = (77u32, 53u32);
        let ours = resize_rgb(&rgb, w, h, dw, dh);

        let img = image::RgbImage::from_raw(w, h, rgb).unwrap();
        let theirs = image::DynamicImage::ImageRgb8(img)
            .resize_exact(dw, dh, image::imageops::FilterType::Lanczos3)
            .to_rgb8();

        let mut max_d = 0i32;
        let mut sum_d = 0f64;
        for (&a, &b) in ours.iter().zip(theirs.as_raw()) {
            let d = (a as i32 - b as i32).abs();
            max_d = max_d.max(d);
            sum_d += d as f64;
        }
        let mean_d = sum_d / ours.len() as f64;
        assert!(
            mean_d < 1.0 && max_d <= 4,
            "diverges from image crate: mean {mean_d:.3}, max {max_d}"
        );
    }
}
