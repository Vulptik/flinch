//! Per-component coefficient storage and the MCU interleave order.

use crate::COEF_MAX;
use crate::dct::fdct8x8;
use crate::quant::ZIGZAG;
use crate::symbols::for_each_ac_symbol;

pub(crate) struct Component {
    /// Quantized coefficients per block, already in zigzag order.
    pub(crate) blocks: Vec<[i16; 64]>,
    /// The coefficients before rounding, until the trellis turns them into
    /// `blocks`.
    pub(crate) raw: RawBlocks,
    /// AC symbols of `raw`, plainly rounded: what the trellis estimates the
    /// cost of symbols from.
    pub(crate) ac_freq: [u32; 256],
    /// 0 = luma tables, 1 = chroma tables.
    pub(crate) table_class: usize,
    /// Width of the (MCU-padded) block grid `blocks` is stored in.
    pub(crate) bw: usize,
    /// Actual block count covering the component's samples. In 4:2:0 the
    /// luma grid is padded to whole MCUs; non-interleaved (progressive AC)
    /// scans must cover exactly these blocks and skip the padding.
    pub(crate) aw: usize,
    pub(crate) ah: usize,
    pub(crate) h: u8,
    pub(crate) v: u8,
    pub(crate) qt_id: u8,
}

impl Component {
    pub(crate) fn with_grid(
        bw: usize,
        aw: usize,
        ah: usize,
        h: u8,
        v: u8,
        qt_id: u8,
        nblocks: usize,
    ) -> Component {
        Component {
            blocks: Vec::new(),
            raw: RawBlocks {
                low: Vec::with_capacity(nblocks),
                high: Vec::with_capacity(nblocks),
            },
            ac_freq: [0; 256],
            table_class: if qt_id == 0 { 0 } else { 1 },
            bw,
            aw,
            ah,
            h,
            v,
            qt_id,
        }
    }

    /// DCT one level-shifted 8x8 block and append it.
    pub(crate) fn push_block(&mut self, px: &mut [f32; 64], recip: &[f32; 64]) {
        let (mut low, mut high) = ([0; 64], [0; 64]);
        dct_block(px, recip, (&mut low, &mut high), &mut self.ac_freq);
        self.raw.low.push(low);
        self.raw.high.push(high);
    }
}

/// Coefficients before rounding (DCT value / quant step) in zigzag order, so
/// that the trellis can price alternative roundings. The first 32 of a block
/// are in `low`, the others in `high`, each `f32` as two halves: that way
/// the final coefficients, which take half the room, can go into the memory
/// of `low` (`quantize`). To have both at once would be the encoder's peak.
#[derive(Default)]
pub(crate) struct RawBlocks {
    pub(crate) low: Vec<[i16; 64]>,
    pub(crate) high: Vec<[i16; 64]>,
}

/// The `low` and `high` of some blocks.
pub(crate) type Halves<'a> = (&'a mut [[i16; 64]], &'a mut [[i16; 64]]);

impl RawBlocks {
    /// How many blocks there are.
    pub(crate) fn len(&self) -> usize {
        self.low.len()
    }

    /// Chunks of `n` blocks.
    pub(crate) fn chunks_mut(&mut self, n: usize) -> impl Iterator<Item = Halves<'_>> {
        self.low.chunks_mut(n).zip(self.high.chunks_mut(n))
    }

    /// The coefficients of each block.
    pub(crate) fn iter(&self) -> impl Iterator<Item = [f32; 64]> {
        self.low.iter().zip(&self.high).map(|(l, h)| unpack(l, h))
    }

    /// The DC value of block `i`.
    #[inline]
    pub(crate) fn dc(&self, i: usize) -> f32 {
        join([self.low[i][0], self.low[i][1]])
    }

    /// The final blocks: `f(index, coefficients)`, on up to `threads`
    /// threads.
    pub(crate) fn quantize(
        self,
        threads: usize,
        f: impl Fn(usize, &[f32; 64]) -> [i16; 64] + Sync,
    ) -> Vec<[i16; 64]> {
        let RawBlocks { mut low, high } = self;
        // Blocks are independent, so chunks of them on separate threads give
        // the same in any interleaving.
        let chunk = low.len().div_ceil(threads).max(1);
        let chunks = low.chunks_mut(chunk).zip(high.chunks(chunk)).enumerate();
        crate::parallel::for_each(chunks, |(t, (low, high))| {
            for (i, (low, high)) in low.iter_mut().zip(high).enumerate() {
                *low = f(t * chunk + i, &unpack(low, high));
            }
        });
        low
    }
}

#[inline]
fn join([a, b]: [i16; 2]) -> f32 {
    f32::from_bits(a as u16 as u32 | (b as u16 as u32) << 16)
}

// One plain loop for each half, which the compiler turns into vector moves.
#[inline]
fn unpack(low: &[i16; 64], high: &[i16; 64]) -> [f32; 64] {
    let mut t = [0f32; 64];
    let (first, last) = t.split_at_mut(32);
    for (t, half) in [(first, low), (last, high)] {
        for (t, &v) in t.iter_mut().zip(half.as_chunks().0) {
            *t = join(v);
        }
    }
    t
}

#[inline]
fn pack(t: &[f32; 64], (low, high): (&mut [i16; 64], &mut [i16; 64])) {
    let (first, last) = t.split_at(32);
    for (t, half) in [(first, low), (last, high)] {
        for (d, v) in half.as_chunks_mut().0.iter_mut().zip(t) {
            let bits = v.to_bits();
            *d = [bits as i16, (bits >> 16) as i16];
        }
    }
}

/// `f32::round`, inline: on WebAssembly the standard one is a function call.
#[inline(always)]
pub(crate) fn round(v: f32) -> f32 {
    (v + (0.5 - 0.25 * f32::EPSILON).copysign(v)).trunc()
}

/// Sum of squares of the AC values in pixel units.
#[inline(never)]
pub(crate) fn ac_activity(raw: &[f32; 64], qt: &[u16; 64]) -> f32 {
    let mut a = 0f32;
    for k in 1..64 {
        let e = raw[k] * qt[ZIGZAG[k]] as f32;
        a += e * e;
    }
    a
}

/// DCT one level-shifted 8x8 block into `out` (see `RawBlocks`), and count
/// the AC symbols it has when plainly rounded.
pub(crate) fn dct_block(
    px: &mut [f32; 64],
    recip: &[f32; 64],
    out: (&mut [i16; 64], &mut [i16; 64]),
    ac_freq: &mut [u32; 256],
) {
    fdct8x8(px);
    let mut t = [0f32; 64];
    let mut zz = [0i16; 64];
    for i in 0..64 {
        // Baseline 8-bit JPEG codes AC magnitudes up to 1023 (size 10)
        // and DC values in [-1024, 1023]. 8-bit samples stay inside
        // that by construction; this guards anything that could push
        // past it (samples beyond the clip points, rounding at step 1),
        // since strict decoders reject the whole file otherwise.
        t[i] = (px[ZIGZAG[i]] * recip[ZIGZAG[i]]).clamp(-COEF_MAX, COEF_MAX);
        zz[i] = round(t[i]) as i16;
    }
    for_each_ac_symbol(&zz, |sym, _, _| ac_freq[sym as usize] += 1);
    pack(&t, out);
}

/// Block emission order for an interleaved scan: per MCU, each component's
/// sampling region left-to-right, top-to-bottom.
pub(crate) fn interleave_order(
    comps: &[Component],
    mcu_w: usize,
    mcu_h: usize,
) -> Vec<(usize, usize)> {
    let per_mcu: usize = comps.iter().map(|c| c.h as usize * c.v as usize).sum();
    let mut order = Vec::with_capacity(mcu_w * mcu_h * per_mcu);
    for my in 0..mcu_h {
        for mx in 0..mcu_w {
            for (ci, c) in comps.iter().enumerate() {
                let bw = mcu_w * c.h as usize;
                for dy in 0..c.v as usize {
                    for dx in 0..c.h as usize {
                        let bx = mx * c.h as usize + dx;
                        let by = my * c.v as usize + dy;
                        order.push((ci, by * bw + bx));
                    }
                }
            }
        }
    }
    order
}

/// Make the blocks that only fill up the last MCUs as cheap as they get: no
/// AC, and the DC of the block coded before. No decoder shows them.
/// Components with fewer samples than others are left as they are, as a
/// decoder may look past their edge when it scales them up.
pub(crate) fn flatten_padding(comps: &mut [Component], order: &[(usize, usize)]) {
    let h = comps.iter().map(|c| c.h).max();
    let v = comps.iter().map(|c| c.v).max();
    for (ci, c) in comps.iter_mut().enumerate() {
        let padded = c.aw < c.bw || c.ah * c.bw < c.blocks.len();
        if !padded || (Some(c.h), Some(c.v)) != (h, v) {
            continue;
        }
        let mut dc = 0;
        for &(_, bi) in order.iter().filter(|o| o.0 == ci) {
            if bi % c.bw >= c.aw || bi / c.bw >= c.ah {
                c.blocks[bi] = [0; 64];
                c.blocks[bi][0] = dc;
            }
            dc = c.blocks[bi][0];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantize_keeps_every_block_in_place() {
        for n in [0usize, 1, 2, 5, 16, 33] {
            let of = |i: usize| std::array::from_fn(|k| (i * 64 + k) as f32 * -0.37);
            for threads in [1, 2, 3, 7, 40] {
                let mut raw = RawBlocks {
                    low: vec![[0; 64]; n],
                    high: vec![[0; 64]; n],
                };
                for (i, out) in raw.low.iter_mut().zip(&mut raw.high).enumerate() {
                    pack(&of(i), out);
                }
                assert!((0..n).all(|i| raw.dc(i) == of(i)[0]));
                assert!(raw.iter().enumerate().all(|(i, t)| t == of(i)));
                let blocks = raw.quantize(threads, |i, t| {
                    assert_eq!(*t, of(i));
                    t.map(|v| v as i16)
                });
                let want: Vec<[i16; 64]> = (0..n).map(|i| of(i).map(|v| v as i16)).collect();
                assert_eq!(blocks, want, "{n} blocks, {threads} threads");
            }
        }
    }

    #[test]
    fn round_is_the_standard_one() {
        // Every float near a half or a whole number, and a sample of all.
        let near = (-4100..4100).flat_map(|i| {
            let bits = (i as f32 / 2.0).to_bits();
            (-3..=3).map(move |d| bits.wrapping_add_signed(d))
        });
        for bits in near.chain((0..=u32::MAX).step_by(4099)) {
            let v = f32::from_bits(bits);
            if !v.is_nan() {
                assert_eq!(super::round(v).to_bits(), v.round().to_bits(), "{v:e}");
            }
        }
    }
}
