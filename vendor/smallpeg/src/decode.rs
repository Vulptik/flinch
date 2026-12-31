//! Pixel decoding on top of the entropy decoder in `optimize`: inverse DCT,
//! upsampling and color conversion (clean-room from ITU T.81 and the JFIF
//! and Adobe conventions mainstream decoders follow).
//!
//! Upsampling of subsampled components is linear interpolation between
//! sample centers (weights 3/4 and 1/4 at 2x), the filter mainstream
//! decoders apply by default, so decoded images match mainstream decoders rather
//! than showing replication blockiness at chroma edges.

use crate::error::Error;
use crate::optimize::{FComp, Limits, Parsed, in_range, parse_scans};
use crate::quant::ZIGZAG;

/// A decoded grayscale or RGB JPEG; see [`decode_jpeg`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedImage {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// 1 (grayscale) or 3 (RGB).
    pub channels: u8,
    /// `width * height * channels` bytes, interleaved, top row first.
    pub pixels: Vec<u8>,
}

/// Decode a grayscale or color JPEG to 8-bit gray or RGB pixels.
///
/// Three-component files are converted from YCbCr to RGB unless they say
/// they hold RGB directly, decided the conventional way: a JFIF
/// segment means YCbCr; otherwise an Adobe APP14 with transform 0 means
/// RGB; otherwise component ids `'R'`, `'G'`, `'B'` mean RGB; anything else
/// is YCbCr. Only segments before the first scan count. No color management: an embedded ICC profile is not applied.
///
/// Returns an [`Error`] for four-component files (see
/// [`decode_cmyk`](crate::decode_cmyk)), for anything that is not a
/// baseline or progressive Huffman-coded 8-bit JPEG, and for malformed
/// input. Like [`optimize_jpeg`](crate::optimize_jpeg), it takes untrusted
/// input and never panics. Uses the default [`Limits`] (100 megapixels,
/// 128 scans); [`decode_jpeg_with`] takes others.
pub fn decode_jpeg(jpeg: &[u8]) -> Result<DecodedImage, Error> {
    decode_jpeg_with(jpeg, &Limits::default())
}

/// [`decode_jpeg`] with caller-chosen [`Limits`]; [`Error::TooLarge`]
/// when the input exceeds them.
pub fn decode_jpeg_with(jpeg: &[u8], limits: &Limits) -> Result<DecodedImage, Error> {
    let (p, pixels) = decode_rows(
        jpeg,
        limits,
        |n| n == 1 || n == 3,
        |p, rows, out| match rows {
            [y] => out.copy_from_slice(y),
            [a, b, c] => {
                let out = out.as_chunks_mut::<3>().0;
                if is_rgb(p) {
                    for (px, ((&r, &g), &b)) in out.iter_mut().zip(a.iter().zip(*b).zip(*c)) {
                        *px = [r, g, b];
                    }
                } else {
                    ycc_row(a, b, c, out);
                }
            }
            _ => {}
        },
    )?;
    Ok(DecodedImage {
        width: p.width as u32,
        height: p.height as u32,
        channels: p.comps.len() as u8,
        pixels,
    })
}

/// Whether three components are RGB as they are; see [`decode_jpeg`].
fn is_rgb(p: &Parsed) -> bool {
    !p.jfif
        && match p.adobe {
            Some(t) => t == 0,
            None => p.ids == *b"RGB",
        }
}

/// Sample rows kept from above the MCU row being decoded. The output rows
/// still to be made reach at most `v + 1 <= 5` rows back.
const KEEP: usize = 8;

/// Decode a file to interleaved bytes, one per component and pixel.
///
/// All scans go through the frame together, one MCU row after the other,
/// so besides the output only the rows being worked on are in memory, for
/// progressive files too. `accept` is asked about the number of
/// components; `write` turns one row of each into a row of output.
pub(crate) fn decode_rows(
    jpeg: &[u8],
    limits: &Limits,
    accept: impl FnOnce(usize) -> bool,
    mut write: impl FnMut(&Parsed, &[&[u8]], &mut [u8]),
) -> Result<(Parsed, Vec<u8>), Error> {
    let (mut p, mut scans) = parse_scans(jpeg, limits)?;
    let n = p.comps.len();
    if !accept(n) {
        return Err(Error::Unsupported);
    }
    let (w, h) = (p.width as usize, p.height as usize);
    let vmax = p.comps.iter().map(|c| c.v).max().unwrap_or(1);
    let basis = idct_basis();
    let mut planes: Vec<Plane> = p.comps.iter().map(Plane::new).collect();
    let mut ups: Vec<Upsampler> = (0..n).map(|i| Upsampler::new(&p, i)).collect();
    let mut pixels = vec![0u8; w * h * n];
    let mut out = pixels.chunks_exact_mut(w * n).enumerate();
    let mut done = 0;
    for my in 0..p.mcu_h {
        for c in &mut p.comps {
            c.blocks.fill([0; 64]);
        }
        for s in &mut scans {
            s.mcu_row(&mut p.comps, my, 0, p.mcu_w)
                .ok_or(Error::Damaged)?;
        }
        for (c, plane) in p.comps.iter().zip(&mut planes) {
            if !in_range(&c.blocks) {
                return Err(Error::Damaged);
            }
            let table = p.qts[c.tq as usize].as_ref().ok_or(Error::Damaged)?;
            plane.next(c, my, table, &basis);
        }
        // The last `vmax` output rows wait: they can also need samples of
        // the next MCU row.
        let ready = if my + 1 == p.mcu_h {
            h
        } else {
            (my + 1) * 8 * vmax - vmax
        };
        for (y, o) in out.by_ref().take(ready - done) {
            let mut rows: [&[u8]; 4] = [&[]; 4];
            for ((row, up), plane) in rows.iter_mut().zip(&mut ups).zip(&planes) {
                *row = up.row(plane, y);
            }
            write(&p, &rows[..n], o);
        }
        done = ready;
    }
    for s in &scans {
        s.end().ok_or(Error::Damaged)?;
    }
    Ok((p, pixels))
}

/// YCbCr (JFIF, full range) to RGB for one row:
/// R = Y + 1.402 Cr', G = Y - 0.344136 Cb' - 0.714136 Cr',
/// B = Y + 1.772 Cb' (Cb' = Cb - 128), in fixed point with 16 fractional
/// bits, rounded half up, clamped.
pub(crate) fn ycc_row(y: &[u8], cb: &[u8], cr: &[u8], out: &mut [[u8; 3]]) {
    let n = out.len();
    let (y, y_rest) = y[..n].as_chunks::<16>();
    let (cb, cb_rest) = cb[..n].as_chunks::<16>();
    let (cr, cr_rest) = cr[..n].as_chunks::<16>();
    let (out, out_rest) = out.as_chunks_mut::<16>();
    for (((o, y), cb), cr) in out.iter_mut().zip(y).zip(cb).zip(cr) {
        *o = ycc16(y, cb, cr);
    }
    let pad = |rest: &[u8]| {
        let mut a = [0; 16];
        a[..rest.len()].copy_from_slice(rest);
        a
    };
    let last = ycc16(&pad(y_rest), &pad(cb_rest), &pad(cr_rest));
    out_rest.copy_from_slice(&last[..n % 16]);
}

/// 16 pixels of [`ycc_row`]. The whole part of each factor is added apart
/// (1.402 = 1 + 0.402, 1.772 = 2 - 0.228, -0.714136 = -1 + 0.285864), so
/// that the rest fits 16 bits and compiles to short vector products.
#[inline(always)]
fn ycc16(y: &[u8; 16], cb: &[u8; 16], cr: &[u8; 16]) -> [[u8; 3]; 16] {
    const R_CR: i16 = 26345; // 0.402
    const G_CB: i16 = -22554; // -0.344136
    const G_CR: i16 = 18734; // 0.285864
    const B_CB: i16 = -14942; // -0.228
    let mul = |a: i16, b: i16| a as i32 * b as i32;
    let round = |v: i32| ((v + (1 << 15)) >> 16) as i16;
    let byte = |v: i16| v.clamp(0, 255) as u8;
    let (mut r, mut g, mut b) = ([0; 16], [0; 16], [0; 16]);
    for i in 0..16 {
        let (y, cb, cr) = (y[i] as i16, cb[i] as i16 - 128, cr[i] as i16 - 128);
        r[i] = byte(y + cr + round(mul(R_CR, cr)));
        g[i] = byte(y - cr + round(mul(G_CB, cb) + mul(G_CR, cr)));
        b[i] = byte(y + 2 * cb + round(mul(B_CB, cb)));
    }
    let mut out = [[0; 3]; 16];
    for i in 0..16 {
        out[i] = [r[i], g[i], b[i]];
    }
    out
}

/// The part of a component's samples that is in memory: `KEEP` rows and
/// below them one MCU row, on the padded block grid.
pub(crate) struct Plane {
    data: Vec<u8>,
    stride: usize,
    /// The component's row the MCU row starts with.
    first: usize,
}

impl Plane {
    fn new(c: &FComp) -> Self {
        let stride = c.bw * 8;
        Plane {
            data: vec![0; stride * (KEEP + c.v * 8)],
            stride,
            first: 0,
        }
    }

    /// Row `i` of the component.
    fn row(&self, i: usize) -> &[u8] {
        &self.data[(i + KEEP - self.first) * self.stride..][..self.stride]
    }

    /// Go on to MCU row `my`, whose coefficients are in `c`: move the last
    /// rows up and inverse-DCT the blocks below them.
    fn next(&mut self, c: &FComp, my: usize, qt: &[u16; 64], basis: &[[f32; 8]; 8]) {
        let stride = self.stride;
        let kept = KEEP * stride;
        let end = self.data.len();
        self.data.copy_within(end - kept.., 0);
        self.first = my * c.v * 8;
        let data = &mut self.data[kept..];
        for (bi, blk) in c.blocks.iter().enumerate() {
            let (bx, by) = (bi % c.bw, bi / c.bw);
            let at = by * 8 * stride + bx * 8;
            if blk[1..].iter().fold(0, |any, &v| any | v) == 0 {
                // DC only (most blocks of flat content): a constant block,
                // DC basis C(0)^2 / 4 = 1/8.
                let v = to_u8(blk[0] as f32 * qt[0] as f32 / 8.0);
                for y in 0..8 {
                    data[at + y * stride..][..8].fill(v);
                }
                continue;
            }
            // The first 16 in zigzag order are in six rows and columns, and
            // most blocks have no more. (More such cases gain a few percent
            // and grow the npm module by 5 KB each.)
            let px = if blk[16..].iter().fold(0, |any, &v| any | v) == 0 {
                idct8x8::<16, 6>(blk, qt, basis)
            } else {
                idct8x8::<64, 8>(blk, qt, basis)
            };
            for (y, px) in px.iter().enumerate() {
                let row = &mut data[at + y * stride..][..8];
                for (d, &v) in row.iter_mut().zip(px) {
                    *d = to_u8(v);
                }
            }
        }
    }
}

/// A sample from its level-shifted value: `(v + 128).round()`, clamped. By
/// hand, as `round` is a call for each value on some targets.
#[inline(always)]
fn to_u8(v: f32) -> u8 {
    let v = (v + 128.0).clamp(0.0, 255.0);
    let whole = v as i32;
    (whole + (v - whole as f32 >= 0.5) as i32) as u8
}

/// Produces one component's samples at full image resolution, one output
/// row at a time. Subsampled components are interpolated linearly between
/// sample centers; samples beyond the component's real extent (block
/// padding) are never read.
pub(crate) struct Upsampler {
    w: usize,
    /// Real sample extent of the component (T.81 A.1.1).
    cw: usize,
    ch: usize,
    mode: Mode,
    /// Output row (unused in `Mode::Full`).
    buf: Vec<u8>,
    /// Column sums (`Mode::Int`) carry a factor of 4.
    cs: Vec<u16>,
    rowf: Vec<f32>,
}

enum Mode {
    /// Full resolution: rows are read from the plane as they are.
    Full,
    /// 1x or 2x per axis (4:2:0, 4:2:2, 4:4:0): 3/4 + 1/4 weights in
    /// integers.
    Int { fx: usize, fy: usize },
    /// Any other ratio: per-axis taps (lower, upper, weight of upper).
    Taps {
        tx: Vec<(usize, usize, f32)>,
        ty: Vec<(usize, usize, f32)>,
    },
}

impl Upsampler {
    pub(crate) fn new(p: &Parsed, ci: usize) -> Self {
        let (w, h) = (p.width as usize, p.height as usize);
        let c = &p.comps[ci];
        let hmax = p.comps.iter().map(|c| c.h).max().unwrap_or(1);
        let vmax = p.comps.iter().map(|c| c.v).max().unwrap_or(1);
        let cw = (w * c.h).div_ceil(hmax);
        let ch = (h * c.v).div_ceil(vmax);
        let (fx, fy) = (hmax / c.h, vmax / c.v);
        let mode = if c.h == hmax && c.v == vmax {
            Mode::Full
        } else if hmax % c.h == 0 && vmax % c.v == 0 && fx <= 2 && fy <= 2 {
            Mode::Int { fx, fy }
        } else {
            let taps = |n: usize, num: usize, den: usize, len: usize| {
                (0..n)
                    .map(|x| {
                        let s = (x as f32 + 0.5) * num as f32 / den as f32 - 0.5;
                        let s = s.clamp(0.0, (len - 1) as f32);
                        let i0 = s.floor() as usize;
                        (i0, (i0 + 1).min(len - 1), s - i0 as f32)
                    })
                    .collect()
            };
            Mode::Taps {
                tx: taps(w, c.h, hmax, cw),
                ty: taps(h, c.v, vmax, ch),
            }
        };
        Upsampler {
            w,
            cw,
            ch,
            mode,
            buf: vec![0u8; w],
            cs: vec![0u16; cw],
            rowf: vec![0f32; cw],
        }
    }

    /// Output row `y`, `width` samples, from the rows `plane` holds.
    fn row<'b>(&'b mut self, plane: &'b Plane, y: usize) -> &'b [u8] {
        let (w, cw, ch) = (self.w, self.cw, self.ch);
        match &self.mode {
            Mode::Full => return &plane.row(y)[..w],
            &Mode::Int { fx, fy } => {
                let near = &plane.row(y / fy)[..cw];
                if fy == 2 {
                    let i = y / 2;
                    let nb = if y.is_multiple_of(2) {
                        i.saturating_sub(1)
                    } else {
                        (i + 1).min(ch - 1)
                    };
                    let far = &plane.row(nb)[..cw];
                    for ((s, &a), &b) in self.cs.iter_mut().zip(near).zip(far) {
                        *s = 3 * a as u16 + b as u16;
                    }
                } else {
                    for (s, &a) in self.cs.iter_mut().zip(near) {
                        *s = 4 * a as u16;
                    }
                }
                let cs = &self.cs;
                if fx == 2 {
                    // Output pair 2j, 2j+1 leans toward sample j-1 / j+1.
                    // Edges replicate; the interior runs over windows with
                    // no index arithmetic or bounds checks.
                    let pair = |l: u16, c: u16, r: u16| {
                        let c3 = 3 * c as u32 + 8;
                        [((c3 + l as u32) >> 4) as u8, ((c3 + r as u32) >> 4) as u8]
                    };
                    let mut tmp = [0u8; 2];
                    let (body, _) = self.buf.as_chunks_mut::<2>();
                    if cw == 1 {
                        // Width 1 or 2: one sample covers everything.
                        tmp = pair(cs[0], cs[0], cs[0]);
                        if let Some(b) = body.first_mut() {
                            *b = tmp;
                        }
                    } else {
                        body[0] = pair(cs[0], cs[0], cs[1]);
                        for (o, win) in body[1..].iter_mut().zip(cs.windows(3)) {
                            *o = pair(win[0], win[1], win[2]);
                        }
                        let last = pair(cs[cw - 2], cs[cw - 1], cs[cw - 1]);
                        if cw - 1 < body.len() {
                            body[cw - 1] = last;
                        } else {
                            tmp = last;
                        }
                    }
                    // Odd width: the final column is the first of a pair
                    // that has no room in `body`.
                    if w % 2 == 1 {
                        self.buf[w - 1] = tmp[0];
                    }
                } else {
                    for (d, &s) in self.buf.iter_mut().zip(cs) {
                        *d = ((s as u32 + 2) >> 2) as u8;
                    }
                }
            }
            Mode::Taps { tx, ty } => {
                let (y0, y1, f) = ty[y];
                let (r0, r1) = (&plane.row(y0)[..cw], &plane.row(y1)[..cw]);
                for ((v, &a), &b) in self.rowf.iter_mut().zip(r0).zip(r1) {
                    *v = a as f32 + (b as f32 - a as f32) * f;
                }
                let row = &self.rowf;
                for (d, &(x0, x1, f)) in self.buf.iter_mut().zip(tx) {
                    *d = (row[x0] + (row[x1] - row[x0]) * f)
                        .round()
                        .clamp(0.0, 255.0) as u8;
                }
            }
        }
        &self.buf
    }
}

/// `basis[u][x] = C(u) / 2 * cos((2x + 1) u pi / 16)`, the 1-D inverse DCT.
fn idct_basis() -> [[f32; 8]; 8] {
    let mut b = [[0f32; 8]; 8];
    for (u, row) in b.iter_mut().enumerate() {
        for (x, v) in row.iter_mut().enumerate() {
            let cu = if u == 0 {
                std::f64::consts::FRAC_1_SQRT_2
            } else {
                1.0
            };
            let a = (2 * x + 1) as f64 * u as f64 * std::f64::consts::PI / 16.0;
            *v = (cu / 2.0 * crate::math::cos(a)) as f32;
        }
    }
    b
}

/// Separable 8x8 inverse DCT of a block (in zigzag order) with its table,
/// for one whose coefficients from `N` on are zero; the others are in the
/// first `L` rows and columns.
///
/// Decoded pixels depend on the order of these additions: frequencies
/// upward, rows first. Leaving out zeros does not change a sum.
#[inline]
fn idct8x8<const N: usize, const L: usize>(
    blk: &[i16; 64],
    qt: &[u16; 64],
    basis: &[[f32; 8]; 8],
) -> [[f32; 8]; 8] {
    let mut scaled = [0f32; 64];
    for k in 0..N {
        scaled[k] = blk[k] as f32 * qt[k] as f32;
    }
    let mut f = [[0f32; 8]; 8];
    for k in 0..N {
        f[ZIGZAG[k] / 8 % 8][ZIGZAG[k] % 8] = scaled[k];
    }
    let add = |sum: &mut [f32; 8], by: f32, row: &[f32; 8]| {
        for (s, &v) in sum.iter_mut().zip(row) {
            *s += by * v;
        }
    };
    let mut tmp = [[0f32; 8]; 8];
    for (row, t) in f[..L].iter().zip(&mut tmp) {
        for u in 0..L {
            add(t, row[u], &basis[u]);
        }
    }
    let mut out = [[0f32; 8]; 8];
    for (y, o) in out.iter_mut().enumerate() {
        for v in 0..L {
            add(o, basis[v][y], &tmp[v]);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dct::{dequant_scale, fdct8x8};
    use crate::optimize::parse_and_decode;
    use crate::{Encoder, Sampling};

    fn test_rgb(w: u32, h: u32) -> Vec<u8> {
        let mut v = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                v.push((x * 255 / w) as u8);
                v.push(if (x / 5 + y / 7) % 2 == 0 { 40 } else { 210 });
                v.push(((x * y) % 256) as u8);
            }
        }
        v
    }

    fn diff(a: &[u8], b: &[u8]) -> (u8, f64) {
        let (mut m, mut s) = (0u8, 0f64);
        for (&x, &y) in a.iter().zip(b) {
            m = m.max(x.abs_diff(y));
            s += x.abs_diff(y) as f64;
        }
        (m, s / a.len() as f64)
    }

    /// The inverse DCT as a sum over every coefficient, added up in the
    /// order that decoded pixels have always depended on.
    fn plain_idct(f: &[f32; 64]) -> [f32; 64] {
        let basis = idct_basis();
        let mut tmp = [0f32; 64];
        let mut out = [0f32; 64];
        for i in 0..64 {
            tmp[i] = (0..8).fold(0.0, |s, u| s + basis[u][i % 8] * f[i / 8 * 8 + u]);
        }
        for i in 0..64 {
            out[i] = (0..8).fold(0.0, |s, v| s + basis[v][i / 8] * tmp[v * 8 + i % 8]);
        }
        out
    }

    #[test]
    fn idct_gives_exactly_the_plain_sums() {
        let mut seed = 1u32;
        let mut next = |n: u32| {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            (seed >> 8) % n
        };
        for i in 0..4000 {
            // Up to each length in zigzag order, with zeros among them.
            let len = i % 64 + 1;
            let mut blk = [0i16; 64];
            for c in &mut blk[..len] {
                if next(3) > 0 {
                    *c = next(2047) as i16 - 1023;
                }
            }
            let most = if i % 5 == 0 { 65535 } else { 255 };
            let qt: [u16; 64] = std::array::from_fn(|_| next(most) as u16 + 1);
            let mut f = [0f32; 64];
            for k in 0..64 {
                f[ZIGZAG[k]] = blk[k] as f32 * qt[k] as f32;
            }
            let want = plain_idct(&f);
            let basis = idct_basis();
            let mut got = vec![idct8x8::<64, 8>(&blk, &qt, &basis)];
            if len <= 16 {
                got.push(idct8x8::<16, 6>(&blk, &qt, &basis));
            }
            for g in got {
                assert_eq!(g.as_flattened(), want, "len {len}");
            }
            for v in want {
                assert_eq!(to_u8(v), (v + 128.0).round().clamp(0.0, 255.0) as u8, "{v}");
            }
        }
        // Around every half, where rounding turns.
        for half in -260..=260 {
            let v = half as f32 / 2.0;
            for v in [v.next_down(), v, v.next_up()] {
                assert_eq!(to_u8(v), (v + 128.0).round().clamp(0.0, 255.0) as u8, "{v}");
            }
        }
    }

    #[test]
    fn ycc_row_follows_its_formula() {
        let ramp: Vec<u8> = (0..=255).collect();
        for y in [0u8, 1, 77, 128, 254, 255] {
            for cb in 0..=255u8 {
                // Lengths that leave a rest of the 16 pixels at a time.
                let n = 256 - cb as usize % 17;
                let mut out = vec![[0; 3]; n];
                ycc_row(&vec![y; n], &vec![cb; n], &ramp[..n], &mut out);
                for (cr, px) in out.iter().enumerate() {
                    let (b, r) = (cb as i32 - 128, cr as i32 - 128);
                    let add = |v: i32| (y as i32 + ((v + (1 << 15)) >> 16)).clamp(0, 255) as u8;
                    let want = [91881 * r, -22554 * b - 46802 * r, 116130 * b].map(add);
                    assert_eq!(*px, want, "{y} {cb} {cr}");
                }
            }
        }
    }

    #[test]
    fn idct_inverts_the_forward_dct() {
        let mut px = [0f32; 64];
        for (i, v) in px.iter_mut().enumerate() {
            *v = ((i * 37) % 200) as f32 - 100.0;
        }
        let orig = px;
        fdct8x8(&mut px);
        // fdct8x8 leaves AAN scaling in; dequant_scale of an all-ones table
        // holds exactly those factors.
        let s = dequant_scale(&[1u16; 64]);
        let mut f = [0f32; 64];
        for i in 0..64 {
            f[i] = px[i] * s[i];
        }
        let back = plain_idct(&f);
        for i in 0..64 {
            assert!(
                (back[i] - orig[i]).abs() < 1e-2,
                "{i}: {} vs {}",
                back[i],
                orig[i]
            );
        }
    }

    #[test]
    fn matches_an_independent_decoder() {
        // Our own output and a third-party encoder's, gray and RGB, both
        // samplings, baseline and progressive.
        for &(w, h) in &[(64u32, 48u32), (61, 45), (17, 130)] {
            let rgb = test_rgb(w, h);
            let gray: Vec<u8> = rgb.chunks(3).map(|p| p[1]).collect();
            let mut files: Vec<(String, Vec<u8>)> = Vec::new();
            for s in [Sampling::S444, Sampling::S420] {
                for prog in [false, true] {
                    let e = || Encoder::new(85).sampling(s).progressive(prog);
                    files.push((format!("rgb {s:?} {prog}"), e().encode_rgb(&rgb, w, h)));
                    files.push((format!("gray {prog}"), e().encode_gray(&gray, w, h)));
                }
            }
            let mut je = Vec::new();
            jpeg_encoder::Encoder::new(&mut je, 85)
                .encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
                .unwrap();
            files.push(("jpeg-encoder".into(), je));
            for (what, j) in files {
                let ours = decode_jpeg(&j).expect("decodes");
                let theirs = image::load_from_memory(&j).unwrap();
                let theirs = if ours.channels == 1 {
                    theirs.to_luma8().into_raw()
                } else {
                    theirs.to_rgb8().into_raw()
                };
                assert_eq!((ours.width, ours.height), (w, h));
                let (m, mean) = diff(&ours.pixels, &theirs);
                assert!(
                    m <= 6 && mean < 0.6,
                    "{what} {w}x{h}: max {m} mean {mean:.3}"
                );
            }
        }
    }

    /// Decoded from planes that hold the whole component, not a few rows.
    fn from_whole_planes(jpeg: &[u8]) -> Option<Vec<u8>> {
        let p = parse_and_decode(jpeg, &Limits::default()).ok()?;
        let (w, h) = (p.width as usize, p.height as usize);
        let mut planes = Vec::new();
        for c in &p.comps {
            let mut plane = Plane::new(c);
            plane.data = vec![0; plane.stride * (KEEP + c.blocks.len() / c.bw * 8)];
            plane.next(c, 0, p.qts[c.tq as usize].as_ref()?, &idct_basis());
            planes.push(plane);
        }
        let mut ups: Vec<Upsampler> = (0..3).map(|i| Upsampler::new(&p, i)).collect();
        let mut px = vec![0; w * h * 3];
        for (y, o) in px.chunks_exact_mut(w * 3).enumerate() {
            let [a, b, c] = &mut ups[..] else { panic!() };
            let (a, b, c) = (
                a.row(&planes[0], y),
                b.row(&planes[1], y),
                c.row(&planes[2], y),
            );
            ycc_row(a, b, c, o.as_chunks_mut::<3>().0);
        }
        Some(px)
    }

    #[test]
    fn rows_at_a_time_give_what_whole_planes_do() {
        let check = |jpeg: &[u8], what: &str| {
            let got = decode_jpeg(jpeg).map(|i| i.pixels);
            assert!(
                got.as_ref().ok() == from_whole_planes(jpeg).as_ref(),
                "{what}"
            );
            got.is_ok()
        };
        for sampling in [Sampling::S420, Sampling::S444] {
            for progressive in [false, true] {
                for h in [1, 7, 8, 9, 15, 16, 17, 31, 32, 33, 50] {
                    let e = crate::Encoder::new(90)
                        .sampling(sampling)
                        .progressive(progressive);
                    let jpeg = e.encode_rgb(&test_rgb(35, h), 35, h);
                    let what = format!("{sampling:?} {progressive} {h}");
                    assert!(check(&jpeg, &what), "{what}");
                }
            }
        }
        // Every pair of vertical factors: a larger file with other factors
        // and a smaller frame written into its header. It decodes to
        // nonsense, but to the same nonsense. (Low contrast, so that the DC
        // predictions, now of other components, stay in range.)
        let soft: Vec<u8> = test_rgb(400, 400).iter().map(|v| 120 + v / 16).collect();
        let src = crate::Encoder::new(30)
            .quant_preset(crate::QuantPreset::AnnexK)
            .sampling(Sampling::S444)
            .progressive(false)
            .encode_rgb(&soft, 400, 400);
        let sof = src.windows(2).position(|b| b == [0xFF, 0xC0]).unwrap();
        for (v0, v1) in (1..=4).flat_map(|a| (1..=4).map(move |b| (a, b))) {
            for h in [1u8, 24, 25, 63, 70] {
                let mut j = src.clone();
                (j[sof + 5], j[sof + 6]) = (0, h);
                (j[sof + 7], j[sof + 8]) = (0, 30);
                j[sof + 11] = 0x20 | v0;
                j[sof + 14] = 0x10 | v1;
                j[sof + 17] = 0x30 | v0;
                let what = format!("{v0} {v1} {h}");
                assert!(check(&j, &what), "{what}");
            }
        }
    }

    #[test]
    fn color_is_settled_at_the_first_scan() {
        const ADOBE_RGB: &[u8] = b"\xFF\xEE\0\x0EAdobe\0\x64\0\0\0\0\0";
        const ADOBE_YCC: &[u8] = b"\xFF\xEE\0\x0EAdobe\0\x64\0\0\0\0\x01";
        const JFIF: &[u8] = b"\xFF\xE0\0\x10JFIF\0\x01\x01\0\0\x01\0\x01\0\0";
        const SHORT_JFIF: &[u8] = b"\xFF\xE0\0\x09JFIF\0\x01\x01";
        for prog in [false, true] {
            let j = Encoder::new(85)
                .progressive(prog)
                .encode_rgb(&test_rgb(160, 120), 160, 120);
            let app0 = j.windows(5).position(|w| w == b"JFIF\0").unwrap() - 4;
            let plain = [&j[..app0], &j[app0 + 18..]].concat();
            // `first` after SOI, `late` right before EOI.
            let file = |first: &[&[u8]], late: &[u8]| {
                let end = plain.len() - 2;
                [
                    &plain[..2],
                    &first.concat(),
                    &plain[2..end],
                    late,
                    &plain[end..],
                ]
                .concat()
            };
            let px = |j: &[u8]| decode_jpeg(j).unwrap().pixels;
            let ycc = px(&j);
            let rgb = px(&file(&[ADOBE_RGB], b""));
            assert_ne!(ycc, rgb);
            for (first, late, want) in [
                (&[][..], ADOBE_RGB, &ycc),
                (&[ADOBE_YCC], ADOBE_RGB, &ycc),
                (&[ADOBE_RGB], ADOBE_YCC, &rgb),
                (&[ADOBE_RGB], JFIF, &rgb),
                (&[ADOBE_RGB, JFIF], b"", &ycc),
                (&[SHORT_JFIF, ADOBE_RGB], b"", &rgb),
                (&[ADOBE_YCC, ADOBE_RGB], b"", &rgb),
            ] {
                let f = file(first, late);
                assert!(px(&f) == *want, "{first:x?} then {late:x?}");
                // The lossless functions keep it that way.
                for g in [
                    crate::optimize_jpeg(&f),
                    crate::optimize_jpeg_baseline(&f),
                    crate::strip_metadata(&f),
                ] {
                    assert!(px(&g.unwrap()) == *want, "{first:x?} then {late:x?}");
                }
            }
        }
    }

    #[test]
    fn rejects_cmyk_and_garbage_without_panicking() {
        let cmyk = vec![50u8; 16 * 16 * 4];
        let j = Encoder::new(80).encode_cmyk(&cmyk, 16, 16, None);
        assert!(decode_jpeg(&j).is_err());
        assert!(decode_jpeg(b"").is_err());
        let rgb = test_rgb(40, 30);
        let j = Encoder::new(75).progressive(true).encode_rgb(&rgb, 40, 30);
        for n in 0..j.len() {
            let _ = decode_jpeg(&j[..n]);
        }
        let mut seed = 99u64;
        for _ in 0..1000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let i = (seed >> 33) as usize % j.len();
            let mut m = j.clone();
            m[i] ^= (seed >> 17) as u8 | 1;
            let _ = decode_jpeg(&m);
        }
    }
}
