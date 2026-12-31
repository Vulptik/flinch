//! Symbol streams of baseline and progressive scans, dense and sparse,
//! and the statistics the progressive scan search is built on.

use crate::component::Component;
use std::ops::Range;

/// Bit category of a coefficient value (0..=11 for baseline).
#[inline]
pub(crate) fn category(v: i32) -> u8 {
    (32 - v.unsigned_abs().leading_zeros()) as u8
}

/// Amplitude bits: negatives are stored as value-1 in `size` low bits.
#[inline]
fn amplitude(v: i32, size: u8) -> u16 {
    if v < 0 {
        ((v - 1) & ((1i32 << size) - 1)) as u16
    } else {
        v as u16
    }
}

/// Bit k set when coefficient k is nonzero. Built in groups of eight so
/// the compiler can turn each group into one vector compare.
#[inline]
fn nonzero_mask(blk: &[i16; 64]) -> u64 {
    let mut nz = 0u64;
    for (g, chunk) in blk.as_chunks::<8>().0.iter().enumerate() {
        let mut m = 0u8;
        for (j, &v) in chunk.iter().enumerate() {
            m |= ((v != 0) as u8) << j;
        }
        nz |= (m as u64) << (8 * g);
    }
    nz
}

/// Walk every entropy symbol of the scan. `f(table_id, symbol, nbits, bits)`
/// where table_id = table_class * 2 + (0 for DC, 1 for AC).
pub(crate) fn for_each_symbol(
    comps: &[Component],
    order: &[(usize, usize)],
    f: impl FnMut(usize, u8, u8, u16),
) {
    for_each_symbol_from(comps, order, vec![0i32; comps.len()], f);
}

/// Symbol counts per table and the total amplitude bits of
/// `for_each_symbol`, counted over chunks of `order` in parallel. Each chunk
/// starts from the DC predictors left by the blocks before it, so the sums
/// are the same however `order` is split.
pub(crate) fn symbol_stats(
    comps: &[Component],
    order: &[(usize, usize)],
    n_tables: usize,
    threads: usize,
) -> (Vec<[u32; 256]>, u64) {
    let ranges = threads.clamp(1, order.len().max(1));
    if ranges == 1 {
        // One pass, with no walk ahead for the predictors.
        let mut freqs = vec![[0u32; 256]; n_tables];
        let mut payload = 0u64;
        for_each_symbol(comps, order, |tbl, sym, n, _| {
            freqs[tbl][sym as usize] += 1;
            payload += n as u64;
        });
        return (freqs, payload);
    }
    let len = order.len().div_ceil(ranges).max(1);
    let mut starts = Vec::with_capacity(ranges);
    let mut prev_dc = vec![0i32; comps.len()];
    for (i, chunk) in order.chunks(len).enumerate() {
        starts.push((i * len, chunk.len(), prev_dc.clone()));
        for &(ci, bi) in chunk {
            prev_dc[ci] = comps[ci].blocks[bi][0] as i32;
        }
    }
    let parts = crate::parallel::map(threads, &starts, |(start, count, prev)| {
        let mut freqs = vec![[0u32; 256]; n_tables];
        let mut payload = 0u64;
        for_each_symbol_from(
            comps,
            &order[*start..][..*count],
            prev.clone(),
            |tbl, sym, n, _| {
                freqs[tbl][sym as usize] += 1;
                payload += n as u64;
            },
        );
        (freqs, payload)
    });
    let mut freqs = vec![[0u32; 256]; n_tables];
    let mut payload = 0u64;
    for (f, p) in parts {
        for (dst, src) in freqs.iter_mut().zip(&f) {
            for (d, s) in dst.iter_mut().zip(src) {
                *d += s;
            }
        }
        payload += p;
    }
    (freqs, payload)
}

/// `for_each_symbol` over part of the interleave order, starting from the
/// given per-component DC predictors.
fn for_each_symbol_from(
    comps: &[Component],
    order: &[(usize, usize)],
    mut prev_dc: Vec<i32>,
    mut f: impl FnMut(usize, u8, u8, u16),
) {
    for &(ci, bi) in order {
        let c = &comps[ci];
        let blk = &c.blocks[bi];
        let dc_tbl = c.table_class * 2;
        let ac_tbl = c.table_class * 2 + 1;

        let dc = blk[0] as i32;
        let diff = dc - prev_dc[ci];
        prev_dc[ci] = dc;
        let s = category(diff);
        f(dc_tbl, s, s, amplitude(diff, s));

        for_each_ac_symbol(blk, |sym, n, bits| f(ac_tbl, sym, n, bits));
    }
}

/// The AC symbols of one block of a baseline scan: `f(symbol, nbits, bits)`.
#[inline]
pub(crate) fn for_each_ac_symbol(blk: &[i16; 64], mut f: impl FnMut(u8, u8, u16)) {
    // Visit nonzero AC positions only: a bitmask built branch-free,
    // then walked with trailing_zeros (most blocks are sparse).
    let mut nz = nonzero_mask(blk) & !1;
    let mut next = 1u32; // first position not yet coded
    while nz != 0 {
        let k = nz.trailing_zeros();
        nz &= nz - 1;
        let mut run = (k - next) as u8;
        while run > 15 {
            f(0xF0, 0, 0); // ZRL
            run -= 16;
        }
        let v = blk[k as usize] as i32;
        let s = category(v);
        f((run << 4) | s, s, amplitude(v, s));
        next = k + 1;
    }
    if next < 64 {
        f(0x00, 0, 0); // EOB
    }
}

/// DC symbols of a progressive first scan with successive-approximation
/// point transform `al` (arithmetic shift, per T.81). `f(table_class,
/// symbol, nbits, bits)`.
pub(crate) fn for_each_dc_symbol(
    comps: &[Component],
    order: &[(usize, usize)],
    al: u8,
    mut f: impl FnMut(usize, u8, u8, u16),
) {
    let mut prev_dc = vec![0i32; comps.len()];
    for &(ci, bi) in order {
        let c = &comps[ci];
        let dc = (c.blocks[bi][0] as i32) >> al;
        let diff = dc - prev_dc[ci];
        prev_dc[ci] = dc;
        let s = category(diff);
        f(c.table_class, s, s, amplitude(diff, s));
    }
}

/// AC symbols of one spectral band, first scan (Ah = 0) with point
/// transform `al`: coefficients enter as sign * (|v| >> al). Blocks whose
/// band is entirely zero accumulate into EOB runs: one EOBn symbol prices
/// a whole run of empty blocks, which is where progressive beats baseline
/// on smooth content.
#[allow(dead_code)] // reference implementation; the sparse walker must match it
fn for_each_ac_band_symbol(
    c: &Component,
    ss: usize,
    se: usize,
    al: u8,
    mut f: impl FnMut(u8, u8, u16),
) {
    let mut eobrun: u32 = 0;
    macro_rules! flush_eobrun {
        () => {
            if eobrun > 0 {
                let r = 31 - eobrun.leading_zeros();
                f((r << 4) as u8, r as u8, (eobrun & ((1 << r) - 1)) as u16);
                #[allow(unused_assignments)]
                {
                    eobrun = 0;
                }
            }
        };
    }
    for by in 0..c.ah {
        for bx in 0..c.aw {
            let blk = &c.blocks[by * c.bw + bx];
            let mut run = 0u32;
            let mut first = true;
            for k in ss..=se {
                let raw = blk[k] as i32;
                let mag = (raw.unsigned_abs() >> al) as i32;
                if mag == 0 {
                    run += 1;
                    continue;
                }
                let v = if raw < 0 { -mag } else { mag };
                if first {
                    flush_eobrun!();
                    first = false;
                }
                while run > 15 {
                    f(0xF0, 0, 0); // ZRL
                    run -= 16;
                }
                let s = category(v);
                f(((run as u8) << 4) | s, s, amplitude(v, s));
                run = 0;
            }
            if run > 0 {
                eobrun += 1;
                if eobrun == 32767 {
                    flush_eobrun!();
                }
            }
        }
    }
    flush_eobrun!();
}

/// AC refinement scan (Ah = al + 1, Al = al), T.81 G.1.2.3: coefficients
/// already significant at Ah get one correction bit; coefficients whose
/// bit `al` is their first nonzero bit are "newly significant" and coded
/// as (run, 1) symbols. Correction bits ride the entropy stream appended
/// to whichever symbol's span crosses their position — that ordering is
/// exactly what the decoder replays, so ZRLs must be emitted the moment a
/// zero-history run hits 16, not deferred.
///
/// `f(Some(sym), nbits, bits)` is a Huffman symbol with its immediate
/// payload; `f(None, 1, bit)` is an appended raw correction bit.
#[allow(dead_code)] // reference implementation; the sparse walker must match it
fn for_each_ac_refine_symbol(
    c: &Component,
    ss: usize,
    se: usize,
    al: u8,
    mut f: impl FnMut(Option<u8>, u8, u16),
) {
    let hi = al + 1;
    let mut eobrun: u32 = 0;
    let mut eob_bits: Vec<u16> = Vec::new();
    macro_rules! flush_eobrun {
        () => {
            if eobrun > 0 {
                let r = 31 - eobrun.leading_zeros();
                f(
                    Some((r << 4) as u8),
                    r as u8,
                    (eobrun & ((1 << r) - 1)) as u16,
                );
                for &b in &eob_bits {
                    f(None, 1, b);
                }
                eob_bits.clear();
                #[allow(unused_assignments)]
                {
                    eobrun = 0;
                }
            }
        };
    }
    for by in 0..c.ah {
        for bx in 0..c.aw {
            let blk = &c.blocks[by * c.bw + bx];
            // Last position that becomes significant in this scan; only
            // spans before it may emit ZRL (a trailing ZRL would desync
            // the decoder's EOB handling).
            let mut last_sig: Option<usize> = None;
            for k in ss..=se {
                let a = (blk[k] as i32).unsigned_abs();
                if (a >> hi) == 0 && (a >> al) != 0 {
                    last_sig = Some(k);
                }
            }
            let tail_from = match last_sig {
                None => ss,
                Some(ls) => {
                    flush_eobrun!();
                    let mut run = 0u32;
                    let mut corr: Vec<u16> = Vec::new();
                    for k in ss..=ls {
                        let raw = blk[k] as i32;
                        let a = raw.unsigned_abs();
                        if (a >> hi) != 0 {
                            corr.push(((a >> al) & 1) as u16);
                        } else if (a >> al) == 0 {
                            run += 1;
                            if run == 16 {
                                f(Some(0xF0), 0, 0);
                                for &b in &corr {
                                    f(None, 1, b);
                                }
                                corr.clear();
                                run = 0;
                            }
                        } else {
                            f(Some(((run as u8) << 4) | 1), 1, if raw > 0 { 1 } else { 0 });
                            for &b in &corr {
                                f(None, 1, b);
                            }
                            corr.clear();
                            run = 0;
                        }
                    }
                    if ls == se {
                        continue; // fully coded, no EOB contribution
                    }
                    ls + 1
                }
            };
            // Remaining positions join the EOB run; their correction bits
            // are buffered and follow the EOBn symbol.
            for k in tail_from..=se {
                let a = (blk[k] as i32).unsigned_abs();
                if (a >> hi) != 0 {
                    eob_bits.push(((a >> al) & 1) as u16);
                }
            }
            eobrun += 1;
            if eobrun == 32767 {
                flush_eobrun!();
            }
        }
    }
    flush_eobrun!();
}

/// CSR sparse view of a component's AC coefficients in scan (by,bx) order:
/// offsets[i]..offsets[i+1] indexes (zigzag position, value) pairs.
pub(crate) struct SparseAc {
    offsets: Vec<u32>,
    entries: Vec<(u8, i16)>,
}

/// Same result as `sparse_ac`, built over bands of block rows in parallel.
/// The bands take their masks first, so the result is allocated once and
/// each band writes its own part of it: no per-band copies alive next to
/// the merged list.
pub(crate) fn sparse_ac_par(c: &Component, threads: usize) -> SparseAc {
    let bands = threads.clamp(1, c.ah.max(1));
    if bands == 1 {
        return sparse_ac(c);
    }
    let rows = c.ah.div_ceil(bands);
    let starts: Vec<usize> = (0..c.ah).step_by(rows).collect();
    let masks = crate::parallel::map(threads, &starts, |&first| {
        ac_masks(c, first..(first + rows).min(c.ah))
    });
    let counts: Vec<usize> = masks.iter().map(|m| ac_count(m)).collect();
    let mut entries = vec![(0u8, 0i16); counts.iter().sum()];
    let mut offsets = vec![0u32; c.aw * c.ah + 1];
    let mut parts = Vec::with_capacity(starts.len());
    let (mut rest, mut base) = (entries.as_mut_slice(), 0u32);
    let ends = offsets[1..].chunks_mut(rows * c.aw);
    for (((&first, m), &n), ends) in starts.iter().zip(&masks).zip(&counts).zip(ends) {
        let (part, tail) = rest.split_at_mut(n);
        parts.push((first, m, part, ends, base));
        (rest, base) = (tail, base + n as u32);
    }
    crate::parallel::for_each(parts.into_iter(), |(first, m, part, ends, base)| {
        let (mut at, mut slot) = (0, 0);
        for_each_ac_entry(c, first, m, |e| match e {
            Some(e) => {
                part[at] = e;
                at += 1;
            }
            None => {
                ends[slot] = base + at as u32;
                slot += 1;
            }
        });
    });
    SparseAc { offsets, entries }
}

/// `nonzero_mask` without the DC bit, for each block in rows `rows`, in
/// order. Built before the entries so that those can be allocated at
/// exactly their size: at q100 on noise they hold nearly every coefficient,
/// and growing them by doubling would leave up to twice that allocated at
/// the encoder's peak. The second pass then reads only the masks and the
/// nonzero values.
fn ac_masks(c: &Component, rows: std::ops::Range<usize>) -> Vec<u64> {
    rows.flat_map(|by| {
        c.blocks[by * c.bw..][..c.aw]
            .iter()
            .map(|blk| nonzero_mask(blk) & !1)
    })
    .collect()
}

fn ac_count(masks: &[u64]) -> usize {
    masks.iter().map(|m| m.count_ones() as usize).sum()
}

/// Calls `f(Some((k, value)))` for each nonzero AC coefficient of the
/// blocks `masks` describes (block rows from `first` on), in order, and
/// `f(None)` after each block.
#[inline]
fn for_each_ac_entry(
    c: &Component,
    first: usize,
    masks: &[u64],
    mut f: impl FnMut(Option<(u8, i16)>),
) {
    for (i, &m) in masks.iter().enumerate() {
        if m != 0 {
            let blk = &c.blocks[(first + i / c.aw) * c.bw + i % c.aw];
            let mut m = m;
            while m != 0 {
                let k = m.trailing_zeros() as usize;
                f(Some((k as u8, blk[k])));
                m &= m - 1;
            }
        }
        f(None);
    }
}

pub(crate) fn sparse_ac(c: &Component) -> SparseAc {
    let masks = ac_masks(c, 0..c.ah);
    let mut offsets = Vec::with_capacity(c.aw * c.ah + 1);
    let mut entries = Vec::with_capacity(ac_count(&masks));
    offsets.push(0u32);
    for_each_ac_entry(c, 0, &masks, |e| match e {
        Some(e) => entries.push(e),
        None => offsets.push(entries.len() as u32),
    });
    SparseAc { offsets, entries }
}

/// Sparse equivalent of `for_each_ac_band_symbol`: same symbol stream,
/// but touches only nonzero coefficients.
pub(crate) fn for_each_ac_band_symbol_sparse(
    s: &SparseAc,
    ss: usize,
    se: usize,
    al: u8,
    mut f: impl FnMut(u8, u8, u16),
) {
    let mut eobrun: u32 = 0;
    macro_rules! flush_eobrun {
        () => {
            if eobrun > 0 {
                let r = 31 - eobrun.leading_zeros();
                f((r << 4) as u8, r as u8, (eobrun & ((1 << r) - 1)) as u16);
                #[allow(unused_assignments)]
                {
                    eobrun = 0;
                }
            }
        };
    }
    for w in s.offsets.windows(2) {
        let ents = &s.entries[w[0] as usize..w[1] as usize];
        let mut last = ss - 1; // position of last emitted nonzero
        let mut first = true;
        for &(kp, v) in ents {
            let k = kp as usize;
            if k < ss || k > se {
                continue;
            }
            let mag = ((v as i32).unsigned_abs() >> al) as i32;
            if mag == 0 {
                continue;
            }
            let vv = if v < 0 { -mag } else { mag };
            if first {
                flush_eobrun!();
                first = false;
            }
            let mut run = (k - last - 1) as u32;
            while run > 15 {
                f(0xF0, 0, 0); // ZRL
                run -= 16;
            }
            let sz = category(vv);
            f(((run as u8) << 4) | sz, sz, amplitude(vv, sz));
            last = k;
        }
        if last < se {
            eobrun += 1;
            if eobrun == 32767 {
                flush_eobrun!();
            }
        }
    }
    flush_eobrun!();
}

/// Sparse equivalent of `for_each_ac_refine_symbol`: the same bit stream,
/// except that consecutive correction bits come packed, up to 16 per
/// `f(None, count, bits)` call (MSB first), instead of one per call.
pub(crate) fn for_each_ac_refine_symbol_sparse(
    s: &SparseAc,
    ss: usize,
    se: usize,
    al: u8,
    mut f: impl FnMut(Option<u8>, u8, u16),
) {
    let band = band_mask(ss, se);
    let mut eobrun: u32 = 0;
    // Correction bits of the blocks in the pending EOB run, packed MSB
    // first into chunks of up to 16 bits: (bits, count).
    let mut eob_bits: Vec<(u16, u8)> = Vec::new();
    macro_rules! flush_eobrun {
        () => {
            if eobrun > 0 {
                let r = 31 - eobrun.leading_zeros();
                f(
                    Some((r << 4) as u8),
                    r as u8,
                    (eobrun & ((1 << r) - 1)) as u16,
                );
                for &(b, n) in &eob_bits {
                    f(None, n, b);
                }
                eob_bits.clear();
                #[allow(unused_assignments)]
                {
                    eobrun = 0;
                }
            }
        };
    }
    for w in s.offsets.windows(2) {
        let b = refine_block(&s.entries[w[0] as usize..w[1] as usize], band, al);
        let mut lo = ss; // next position whose correction bit is unsent
        if b.new != 0 {
            flush_eobrun!();
            let zero = band & !(b.old | b.new);
            let mut m = b.new;
            while m != 0 {
                let k = m.trailing_zeros() as usize;
                m &= m - 1;
                // Each 16th zero since the last symbol is a ZRL, followed
                // by the correction bits of the old coefficients before it.
                let mut zm = zero & below(k) & !below(lo);
                let mut z = zm.count_ones();
                while z >= 16 {
                    for _ in 0..15 {
                        zm &= zm - 1;
                    }
                    let p = zm.trailing_zeros() as usize;
                    zm &= zm - 1;
                    z -= 16;
                    f(Some(0xF0), 0, 0);
                    corr_bits(b.old & below(p) & !below(lo), b.bits, |c, n| f(None, n, c));
                    lo = p + 1;
                }
                f(Some(((z as u8) << 4) | 1), 1, ((b.bits >> k) & 1) as u16);
                corr_bits(b.old & below(k) & !below(lo), b.bits, |c, n| f(None, n, c));
                lo = k + 1;
            }
            if lo > se {
                continue; // ends at se: fully coded, no EOB
            }
        }
        // The rest of the block joins the EOB run; its correction bits
        // follow the EOBn symbol.
        corr_bits(b.old & !below(lo), b.bits, |c, n| eob_bits.push((c, n)));
        eobrun += 1;
        if eobrun == 32767 {
            flush_eobrun!();
        }
    }
    flush_eobrun!();
}

/// The bits of `bits` at the positions in `mask`, lowest position first,
/// packed MSB first into chunks of up to 16: `put(chunk, count)`.
#[inline]
fn corr_bits(mut mask: u64, bits: u64, mut put: impl FnMut(u16, u8)) {
    let (mut acc, mut n) = (0u16, 0u8);
    while mask != 0 {
        let k = mask.trailing_zeros();
        mask &= mask - 1;
        acc = (acc << 1) | ((bits >> k) & 1) as u16;
        n += 1;
        if n == 16 {
            put(acc, 16);
            (acc, n) = (0, 0);
        }
    }
    if n > 0 {
        put(acc, n);
    }
}

/// One block of a refinement scan as bit masks over zigzag positions
/// ss..=se: `old` coefficients were significant in earlier scans (each
/// sends one correction bit), `new` ones become significant in this scan
/// (each sends a (run, 1) symbol and a sign bit). `bits` holds the
/// correction bit of an old position and the sign (1 = positive) of a new
/// one. Every other position in the band is a zero at this level.
#[derive(Clone, Copy)]
struct RefineBlock {
    old: u64,
    new: u64,
    bits: u64,
}

#[inline]
fn refine_block(ents: &[(u8, i16)], band: u64, al: u8) -> RefineBlock {
    // Branch-free: whether a coefficient is old, new or a zero at this
    // level is close to random, so branches on it mispredict.
    let hi = al + 1;
    let (mut old, mut sig, mut corr, mut pos) = (0u64, 0u64, 0u64, 0u64);
    for &(k, v) in ents {
        let a = (v as i32).unsigned_abs();
        old |= (((a >> hi) != 0) as u64) << k;
        sig |= (((a >> al) != 0) as u64) << k;
        corr |= (((a >> al) & 1) as u64) << k;
        pos |= ((v > 0) as u64) << k;
    }
    let old = old & band;
    let new = sig & band & !old;
    RefineBlock {
        old,
        new,
        bits: (corr & old) | (pos & new),
    }
}

/// Mask of zigzag positions lo..=hi (lo <= hi <= 63).
#[inline]
fn band_mask(lo: usize, hi: usize) -> u64 {
    (!0u64 >> (63 - hi)) & (!0u64 << lo)
}

/// Mask of positions below `k` (k <= 63).
#[inline]
fn below(k: usize) -> u64 {
    (1u64 << k) - 1
}

/// Symbol frequencies and payload bit count of one refinement scan:
/// exactly what counting every call of `for_each_ac_refine_symbol_sparse`
/// gives, without producing the stream. Every correction bit is sent
/// exactly once whatever the symbols around it, so they are only counted,
/// and the zero run before a newly significant coefficient is a popcount.
pub(crate) fn ac_refine_stats(s: &SparseAc, ss: usize, se: usize, al: u8) -> ([u32; 256], u64) {
    let band = band_mask(ss, se);
    let mut freq = [0u32; 256];
    let mut payload = 0u64;
    let mut eobrun: u32 = 0;
    let flush = |eobrun: &mut u32, freq: &mut [u32; 256], payload: &mut u64| {
        if *eobrun > 0 {
            let r = 31 - eobrun.leading_zeros();
            freq[(r << 4) as usize] += 1;
            *payload += r as u64;
            *eobrun = 0;
        }
    };
    for w in s.offsets.windows(2) {
        let b = refine_block(&s.entries[w[0] as usize..w[1] as usize], band, al);
        payload += (b.old | b.new).count_ones() as u64;
        if b.new != 0 {
            flush(&mut eobrun, &mut freq, &mut payload);
            let zero = band & !(b.old | b.new);
            let mut lo = ss;
            let mut m = b.new;
            while m != 0 {
                let k = m.trailing_zeros() as usize;
                m &= m - 1;
                let z = (zero & below(k) & !below(lo)).count_ones();
                freq[0xF0] += z / 16;
                freq[(((z % 16) << 4) | 1) as usize] += 1;
                lo = k + 1;
            }
            if lo > se {
                continue; // ends at se: fully coded, no EOB
            }
        }
        eobrun += 1;
        if eobrun == 32767 {
            flush(&mut eobrun, &mut freq, &mut payload);
        }
    }
    flush(&mut eobrun, &mut freq, &mut payload);
    (freq, payload)
}

/// Symbol frequencies and payload bit count of one scan.
pub(crate) type ScanStats = ([u32; 256], u64);

/// For each point transform of `als` (up to 2), the `ScanStats` of the whole
/// band (1..=63), then of (1..=sp) and (sp + 1..=63) for each `sp` of
/// `splits` (ascending). Exactly what counting every call of
/// `for_each_ac_band_symbol_sparse` gives.
///
/// All of these bands code almost the same symbols: only the first one after
/// a split has another run, and the ends of block differ. So the symbols are
/// counted once, by the part between splits they are in, and corrected.
pub(crate) fn split_stats<const N: usize>(
    s: &SparseAc,
    splits: [usize; N],
    als: Range<usize>,
) -> Vec<Vec<ScanStats>> {
    debug_assert!(splits.is_sorted() && splits.iter().all(|sp| (1..63).contains(sp)));
    /// What a band has besides the symbols of its parts. The frequencies
    /// wrap below zero; the sum with the parts does not.
    struct Band {
        fix: [u32; 256],
        payload: u64,
        eobrun: u32,
    }
    impl Band {
        #[inline]
        fn flush(&mut self) {
            if self.eobrun > 0 {
                let r = 31 - self.eobrun.leading_zeros();
                let n = &mut self.fix[(r << 4) as usize];
                *n = n.wrapping_add(1);
                self.payload += r as u64;
                self.eobrun = 0;
            }
        }
        /// `n` blocks with nothing in the band.
        #[inline]
        fn empty(&mut self, mut n: u32) {
            while self.eobrun + n >= 32767 {
                n -= 32767 - self.eobrun;
                self.eobrun = 32767;
                self.flush();
            }
            self.eobrun += n;
        }
        /// The end of a block with `m` set in the band, which ends at `se`.
        #[inline]
        fn end(&mut self, m: u64, se: usize) {
            if m != 0 {
                self.flush();
            }
            if (m >> se) & 1 == 0 {
                self.empty(1);
            }
        }
    }
    // The part each position is in: how many splits come before it.
    let part: [u8; 64] = std::array::from_fn(|k| splits.iter().filter(|&&sp| k > sp).count() as u8);
    let mut counts: Vec<_> = als
        .map(|al| {
            let bands: Vec<Band> = (0..1 + 2 * N)
                .map(|_| Band {
                    fix: [0; 256],
                    payload: 0,
                    eobrun: 0,
                })
                .collect();
            (al, vec![[0u32; 256]; N + 1], bands)
        })
        .collect();
    // Bit category of each nonzero coefficient of the current block; only
    // read at positions the block sets, so stale entries do no harm.
    let mut cat = [0u8; 64];
    // Empty blocks not yet added to the bands, which all have them.
    let mut empty = 0u32;
    for w in s.offsets.windows(2) {
        if w[0] == w[1] {
            empty += 1;
            continue;
        }
        if empty > 0 {
            for band in counts.iter_mut().flat_map(|c| &mut c.2) {
                band.empty(empty);
            }
            empty = 0;
        }
        // sig[al]: positions still nonzero after the point transform al,
        // i.e. whose category exceeds al. Built without branches.
        let mut sig = [0u64; 3];
        for &(k, v) in &s.entries[w[0] as usize..w[1] as usize] {
            // SparseAc holds nonzero values only (sparse_ac, sparse_ac_par):
            // sig[0] sets every entry, so a zero would be counted as a symbol.
            debug_assert!(v != 0, "SparseAc entry with a zero value");
            let c = category(v as i32);
            cat[k as usize] = c;
            sig[0] |= 1u64 << k;
            sig[1] |= ((c > 1) as u64) << k;
            sig[2] |= ((c > 2) as u64) << k;
        }
        for (al, parts, bands) in &mut counts {
            let (al, all) = (*al, sig[*al]);
            bands[0].end(all, 63);
            for (&sp, [low, band]) in splits.iter().zip(bands[1..].as_chunks_mut::<2>().0) {
                let lo = all & below(sp + 1);
                let hi = all & !lo;
                low.end(lo, sp);
                band.end(hi, 63);
                if hi != 0 {
                    // Counted below with the run from the last one before
                    // the split (or from 1); here it starts at the split.
                    let k = hi.trailing_zeros() as usize;
                    let before = 63 - (lo | 1).leading_zeros() as usize;
                    let (was, is) = (k - 1 - before, k - 1 - sp);
                    let sz = (cat[k] - al as u8) as usize;
                    let mut add =
                        |sym: usize, n: u32| band.fix[sym] = band.fix[sym].wrapping_add(n);
                    add(0xF0, ((is / 16) as u32).wrapping_sub((was / 16) as u32));
                    add(((was % 16) << 4) | sz, 1u32.wrapping_neg());
                    add(((is % 16) << 4) | sz, 1);
                }
            }
            let mut m = all;
            let mut next = 1; // first position of the current run
            while m != 0 {
                let k = m.trailing_zeros() as usize;
                m &= m - 1;
                let run = k - next;
                let freq = &mut parts[part[k] as usize];
                freq[0xF0] += (run / 16) as u32; // ZRLs
                freq[((run % 16) << 4) | (cat[k] - al as u8) as usize] += 1;
                next = k + 1;
            }
        }
    }
    counts
        .into_iter()
        .map(|(_, parts, bands)| {
            let whole = |(b, mut band): (usize, Band)| {
                band.empty(empty);
                band.flush();
                let of_band = match b {
                    0 => &parts[..],
                    _ if b % 2 == 1 => &parts[..b / 2 + 1],
                    _ => &parts[b / 2..],
                };
                let (mut freq, mut payload) = (band.fix, band.payload);
                for part in of_band {
                    for (sym, (f, &n)) in freq.iter_mut().zip(part).enumerate() {
                        *f = f.wrapping_add(n);
                        payload += (sym & 15) as u64 * n as u64;
                    }
                }
                (freq, payload)
            };
            bands.into_iter().enumerate().map(whole).collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sparse walkers must emit exactly the dense walkers' symbol
    /// streams. Adversarial coefficient soup: empty blocks in long runs
    /// (EOBRUN cap territory), 16+ zero gaps (ZRL boundaries), small
    /// magnitudes that vanish under the point transform, history-significant
    /// vs newly-significant mixes, and a padded block grid (bw > aw).
    #[test]
    fn sparse_walkers_match_dense() {
        let (aw, ah, bw) = (210usize, 160usize, 213usize);
        let mut seed = 0x5eed_cafe_u64;
        let mut rnd = move || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as u32
        };
        let mut blocks = vec![[0i16; 64]; bw * ah];
        for by in 0..ah {
            for bx in 0..aw {
                let blk = &mut blocks[by * bw + bx];
                match rnd() % 10 {
                    0..=4 => {} // empty (long EOB runs)
                    5 | 6 => {
                        // sparse small values, wide gaps
                        for _ in 0..(1 + rnd() % 3) {
                            let k = 1 + (rnd() % 63) as usize;
                            blk[k] = [1, -1, 2, -2, 3, -3][(rnd() % 6) as usize];
                        }
                    }
                    7 | 8 => {
                        for _ in 0..(4 + rnd() % 12) {
                            let k = 1 + (rnd() % 63) as usize;
                            blk[k] = (rnd() % 4000) as i16 - 2000;
                        }
                    }
                    _ => {
                        // tail-heavy: nonzero at se and beyond ZRL gaps
                        blk[63] = 5;
                        blk[1 + (rnd() % 20) as usize] = -7;
                    }
                }
                // DC is not an AC entry, whatever its value
                blk[0] = (rnd() % 3) as i16 - 1;
            }
            // padding columns hold junk; they must be ignored
            for blk in &mut blocks[by * bw + aw..(by + 1) * bw] {
                blk.fill(9);
            }
        }
        let c = Component {
            blocks,
            raw: Default::default(),
            ac_freq: [0; 256],
            table_class: 0,
            bw,
            aw,
            ah,
            h: 1,
            v: 1,
            qt_id: 0,
        };
        let s = sparse_ac(&c);
        // Allocated at exactly the right size (no doubling slack at the
        // encoder's peak), and the parallel build agrees.
        assert_eq!(s.entries.capacity(), s.entries.len());
        for threads in [2, 3, 7] {
            let p = sparse_ac_par(&c, threads);
            assert_eq!((&p.offsets, &p.entries), (&s.offsets, &s.entries));
            assert_eq!(p.entries.capacity(), p.entries.len());
        }
        for &(ss, se) in &[(1usize, 63usize), (1, 5), (6, 63), (1, 2), (3, 63)] {
            for al in 0u8..=2 {
                let mut dense = Vec::new();
                for_each_ac_band_symbol(&c, ss, se, al, |a, b, cc| dense.push((a, b, cc)));
                let mut sp = Vec::new();
                for_each_ac_band_symbol_sparse(&s, ss, se, al, |a, b, cc| sp.push((a, b, cc)));
                assert_eq!(dense, sp, "band ss={ss} se={se} al={al}");
            }
            for al in 0u8..=1 {
                let mut dense = Vec::new();
                for_each_ac_refine_symbol(&c, ss, se, al, |a, b, cc| dense.push((a, b, cc)));
                // Packed correction bits are unpacked to one per entry.
                let mut sp = Vec::new();
                for_each_ac_refine_symbol_sparse(&s, ss, se, al, |a, b, cc| match a {
                    Some(_) => sp.push((a, b, cc)),
                    None => sp.extend((0..b).rev().map(|i| (None, 1, (cc >> i) & 1))),
                });
                assert_eq!(dense, sp, "refine ss={ss} se={se} al={al}");
                let mut freq = [0u32; 256];
                let mut payload = 0u64;
                for &(sym, n, _) in &dense {
                    if let Some(sym) = sym {
                        freq[sym as usize] += 1;
                    }
                    payload += n as u64;
                }
                let stats = ac_refine_stats(&s, ss, se, al);
                assert_eq!(
                    stats,
                    (freq, payload),
                    "refine stats ss={ss} se={se} al={al}"
                );
            }
        }
        // Bands counted together must equal a pass for each.
        fn check<const N: usize>(s: &SparseAc, splits: [usize; N]) {
            let mut bands = vec![(1, 63)];
            bands.extend(splits.iter().flat_map(|&sp| [(1, sp), (sp + 1, 63)]));
            let mut stats = split_stats(s, splits, 0..3);
            assert_eq!(split_stats(s, splits, 1..3), stats[1..]);
            for (al, stats) in stats.drain(..).enumerate() {
                assert_eq!(stats.len(), bands.len());
                for (&(ss, se), stats) in bands.iter().zip(stats) {
                    let mut freq = [0u32; 256];
                    let mut payload = 0u64;
                    for_each_ac_band_symbol_sparse(s, ss, se, al as u8, |sym, n, _| {
                        freq[sym as usize] += 1;
                        payload += n as u64;
                    });
                    assert_eq!(stats, (freq, payload), "{splits:?} ss={ss} se={se} al={al}");
                }
            }
        }
        check(&s, []);
        check(&s, [2, 5, 8]);
        check(&s, [1, 17, 40, 62]);
        // Runs of empty blocks around the longest one that can be coded, at
        // the start, between two blocks and at the end.
        for n in [0, 1, 32766, 32767, 32768, 65534, 65535, 100_000] {
            let mut offsets = vec![0; n + 1];
            offsets.extend(vec![2; n + 1]);
            offsets.extend(vec![3; n + 1]);
            let entries = vec![(3, -5), (63, 1), (9, 2)];
            check(&SparseAc { offsets, entries }, [2, 5, 8]);
        }
    }
}
