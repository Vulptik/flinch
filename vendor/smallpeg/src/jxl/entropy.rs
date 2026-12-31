//! Entropy coding: clustering contexts, prefix and ANS codes.

use super::bits::{Bits, ceil_log2};
use crate::math::log2;

/// How values split into an entropy-coded token and raw bits: the format's
/// hybrid integer configuration, with no token bits from the bottom.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) struct Split {
    /// Values below two to this are tokens themselves.
    exponent: u32,
    /// Bits after the leading one that go into the token.
    msb: u32,
}

impl Split {
    const fn new(exponent: u32, msb: u32) -> Split {
        Split { exponent, msb }
    }

    /// The token, and how many raw bits follow it and which.
    pub(super) fn of(self, v: u32) -> (usize, u32, u32) {
        if v < 1 << self.exponent {
            return (v as usize, 0, 0);
        }
        let n = 31 - v.leading_zeros();
        let nb = n - self.msb;
        let row = (n - self.exponent) << self.msb;
        // (Without its leading one.)
        let msb = (v >> nb) - (1 << self.msb);
        (
            ((1 << self.exponent) + row + msb) as usize,
            nb,
            v & ((1 << nb) - 1),
        )
    }

    /// The least value with this token.
    fn least(self, t: usize) -> u32 {
        let t = t as u32;
        if t < 1 << self.exponent {
            return t;
        }
        let t = t - (1 << self.exponent);
        let (row, msb) = (t >> self.msb, t & ((1 << self.msb) - 1));
        (1 << self.msb | msb) << (self.exponent + row - self.msb)
    }
}

/// The split estimates are made with.
pub(super) const PLAIN: Split = Split::new(4, 2);
/// The split tokens are counted by. Every one of `SPLITS` puts all values
/// with the same token here into one token of its own.
pub(super) const FINE: Split = Split::new(7, 4);
/// Tokens `FINE` gives values up to 65,535.
pub(super) const FINE_TOKENS: usize = 272;
/// What each code chooses from.
const SPLITS: [Split; 5] = [
    Split::new(3, 1),
    PLAIN,
    Split::new(5, 3),
    Split::new(6, 4),
    FINE,
];

/// The counts of `FINE` tokens as those of `split`, up to the last that
/// occurs, and the raw bits that go with them.
pub(super) fn regroup(fine: &[u32], split: Split) -> (Vec<u32>, u64) {
    let fine = &fine[..used_len(fine)];
    let mut h = Vec::with_capacity(fine.len());
    let mut raw = 0;
    let mut at = 0;
    while at < fine.len() {
        // The `FINE` tokens of one token are neighbors, up to the one its
        // greatest value has.
        let (_, nb, _) = split.of(FINE.least(at));
        let end = FINE.of(FINE.least(at) + ((1 << nb) - 1)).0 + 1;
        let c = fine[at..end.min(fine.len())].iter().sum::<u32>();
        h.push(c);
        raw += nb as u64 * c as u64;
        at = end;
    }
    (h, raw)
}

/// The length of `h` without the zeros at its end.
pub(super) fn used_len(h: &[u32]) -> usize {
    let mut len = h.len();
    // Eight at a time while there are many.
    while len >= 8 && h[len - 8..len].iter().fold(0, |a, &c| a | c) == 0 {
        len -= 8;
    }
    h[..len].iter().rposition(|&c| c > 0).map_or(0, |i| i + 1)
}

/// The split that codes these `FINE` tokens in the fewest bits, by
/// estimate, and their counts under it, up to the last that occurs.
fn best_split(fine: &[u32]) -> (Split, Vec<u32>) {
    let mut best = (f64::INFINITY, PLAIN, vec![0]);
    for split in SPLITS {
        let (h, raw) = regroup(fine, split);
        // An ANS alphabet has at most 256 symbols.
        if h.is_empty() || h.len() > 256 {
            continue;
        }
        let total = h.iter().sum::<u32>() as f64;
        // Describing the code takes about 6 bits for a symbol that occurs
        // and 2 for one that does not.
        let describe = raw as f64 + 2.0 * h.len() as f64;
        let bits = h.iter().filter(|&&c| c > 0).fold(describe, |bits, &c| {
            bits + c as f64 * log2(total / c as f64) + 4.0
        });
        if bits < best.0 {
            best = (bits, split, h);
        }
    }
    (best.1, best.2)
}

/// Symbols to code: (context, value).
pub(super) type Tokens = Vec<(u32, u32)>;

/// Entropy codes for a set of contexts, and the map from context to code.
pub(super) struct Code {
    ctx_map: Vec<u8>,
    /// How each code's values split.
    splits: Vec<Split>,
    codes: Codes,
}

enum Codes {
    Prefix {
        lens: Vec<Vec<u8>>,
        codes: Vec<Vec<u16>>,
    },
    /// By `code << 8 | symbol`, the normalized frequency and the sum of
    /// those before it in the code (4096 in all); and by `code << 12`
    /// plus that sum plus an offset below the frequency, the state slot
    /// the decoder maps back to them.
    Ans {
        freq: Vec<(u16, u16)>,
        slots: Vec<u16>,
    },
}

impl Code {
    /// Writes one stream of symbols (one decoder reader's worth).
    /// Codes `tokens`, (context, value) each, in order.
    pub(super) fn put_all<I>(&self, w: &mut Bits, tokens: I)
    where
        I: DoubleEndedIterator<Item = (u32, u32)>,
    {
        match &self.codes {
            Codes::Prefix { lens, codes } => {
                for (c, v) in tokens {
                    let cl = self.ctx_map[c as usize] as usize;
                    let (t, nb, bits) = self.splits[cl].of(v);
                    w.put(lens[cl][t] as u32, codes[cl][t] as u64);
                    w.put(nb, bits as u64);
                }
            }
            Codes::Ans { freq, slots } => {
                // ANS codes backwards; the decoder then reads the final
                // state first and each symbol's refill before its raw bits.
                let mut state: u32 = 0x13_0000;
                let mut out: Vec<(u64, u32)> = Vec::with_capacity(tokens.size_hint().0);
                for (c, v) in tokens.rev() {
                    let cl = self.ctx_map[c as usize] as usize;
                    let (t, nb, bits) = self.splits[cl].of(v);
                    let (f, before) = freq[cl << 8 | t];
                    let (f, mut bits, mut nb) = (f as u32, bits as u64, nb);
                    // The refill goes ahead of the raw bits.
                    if (state >> 20) >= f {
                        bits = bits << 16 | (state & 0xFFFF) as u64;
                        nb += 16;
                        state >>= 16;
                    }
                    state = ((state / f) << 12)
                        + slots[(cl << 12) + before as usize + (state % f) as usize] as u32;
                    out.push((bits, nb));
                }
                w.put(32, state as u64);
                let bits: usize = out.iter().map(|x| x.1 as usize).sum();
                w.out.reserve(bits / 8 + 8);
                // A refill and the raw bits of a value (a coefficient or a
                // difference of two, under 2^18) stay within 32 bits.
                w.put_many(out.iter().rev().copied());
            }
        }
    }
}

/// `n log2 n`, from the table `small` where it reaches.
fn n_log_n(n: u32, small: &[f64]) -> f64 {
    match small.get(n as usize) {
        Some(&v) => v,
        None => n as f64 * log2(n as f64),
    }
}

/// What the cost of a histogram is made of, so that the cost of another
/// one added to it takes a look at that one's symbols only.
struct Sums {
    total: u32,
    /// Symbols that occur.
    used: u32,
    /// Each symbol's count and its `n log2 n`, for the whole alphabet.
    each: Vec<(u32, f64)>,
    /// Those `n log2 n` added up.
    sum: f64,
    /// Estimated bits to code the histogram's symbols and describe it.
    cost: f64,
}

impl Sums {
    fn new(h: &[u32], alphabet: usize, small: &[f64]) -> Sums {
        let mut each = vec![(0, 0.0); alphabet];
        for (e, &c) in each.iter_mut().zip(h) {
            *e = (c, n_log_n(c, small));
        }
        let total = h.iter().sum();
        let used = h.iter().filter(|&&c| c > 0).count() as u32;
        let sum = each.iter().map(|e| e.1).sum();
        let cost = Sums::cost(total, used, sum, small);
        Sums {
            total,
            used,
            each,
            sum,
            cost,
        }
    }

    /// An ideal code for the symbols, `total log2 total - sum`, and its
    /// description.
    fn cost(total: u32, used: u32, sum: f64, small: &[f64]) -> f64 {
        n_log_n(total, small) - sum + 4.0 * used as f64 + 16.0
    }
}

/// Adds the counts of `h` to `to`.
fn add(to: &mut Vec<u32>, h: &[u32]) {
    to.resize(to.len().max(h.len()), 0);
    for (t, &c) in to.iter_mut().zip(h) {
        *t += c;
    }
}

/// Groups contexts with similar statistics: returns the cluster of each
/// context and how many clusters there are.
fn cluster(hists: &[Vec<u32>]) -> (Vec<u8>, usize) {
    const MAX_CLUSTERS: usize = 128;
    let used: Vec<usize> = (0..hists.len())
        .filter(|&i| hists[i].iter().any(|&c| c > 0))
        .collect();
    let mut map = vec![0u8; hists.len()];
    if used.is_empty() {
        return (map, 1);
    }
    // Seeds, farthest first: each next seed is the histogram that would
    // cost the most to merge into the nearest seed so far.
    let count: u64 = hists.iter().flatten().map(|&c| c as u64).sum();
    // A table for the counts that come up most, longer where there is more
    // to count.
    let most = (count / 64).clamp(1 << 12, 1 << 14).min(count);
    let small: Vec<f64> = (0..=most as u32)
        .map(|n| n as f64 * log2(n.max(1) as f64))
        .collect();
    let alphabet = hists.iter().map(Vec::len).max().unwrap_or(0);
    let sums = |h: &[u32]| Sums::new(h, alphabet, &small);
    // Each context's total and cost.
    let own: Vec<(u32, f64)> = hists
        .iter()
        .map(|h| {
            let total = h.iter().sum();
            let used = h.iter().filter(|&&c| c > 0).count() as u32;
            let sum = h.iter().map(|&c| n_log_n(c, &small)).sum();
            (total, Sums::cost(total, used, sum, &small))
        })
        .collect();
    // The symbols each context uses, with their counts.
    let sparse: Vec<Vec<(u16, u32)>> = hists
        .iter()
        .map(|h| {
            (0..)
                .zip(h)
                .filter(|x| *x.1 > 0)
                .map(|(i, &c)| (i, c))
                .collect()
        })
        .collect();
    // What merging context i into the histogram c costs over keeping both.
    let merge_cost = |i: usize, cs: &Sums| {
        let (mut sum, mut used) = (cs.sum, cs.used);
        for &(s, n) in &sparse[i] {
            // (A symbol the histogram does not have adds its own.)
            let (m, had) = cs.each[s as usize];
            sum += n_log_n(m + n, &small) - had;
            used += (m == 0) as u32;
        }
        Sums::cost(own[i].0 + cs.total, used, sum, &small) - cs.cost - own[i].1
    };
    let mut seeds: Vec<usize> = vec![
        *used
            .iter()
            .max_by_key(|&&i| hists[i].iter().map(|&c| c as u64).sum::<u64>())
            .unwrap(),
    ];
    // What merging each context into its nearest seed costs, and which one
    // that is (the first of equals).
    let first = sums(&hists[seeds[0]]);
    let mut dist: Vec<f64> = used.iter().map(|&i| merge_cost(i, &first)).collect();
    let mut nearest = vec![0usize; used.len()];
    while seeds.len() < MAX_CLUSTERS.min(used.len()) {
        let (k, &d) = dist
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
            .unwrap();
        // Merging costs about nothing: a new code would not pay for itself.
        if d < 64.0 {
            break;
        }
        let s = used[k];
        let seed = sums(&hists[s]);
        for (j, &i) in used.iter().enumerate() {
            let d = merge_cost(i, &seed);
            if d < dist[j] {
                (dist[j], nearest[j]) = (d, seeds.len());
            }
        }
        seeds.push(s);
    }
    // The histograms of the contexts nearest to each seed, then those of
    // the contexts cheapest to merge into each of these.
    let sum_of = |nearest: &[usize]| {
        let mut sums: Vec<Vec<u32>> = vec![Vec::new(); seeds.len()];
        for (&i, &to) in used.iter().zip(nearest) {
            add(&mut sums[to], &hists[i]);
        }
        sums
    };
    let centers: Vec<Sums> = sum_of(&nearest).iter().map(|c| sums(c)).collect();
    for (&i, to) in used.iter().zip(&mut nearest) {
        let mut least = f64::INFINITY;
        for (a, c) in centers.iter().enumerate() {
            let m = merge_cost(i, c);
            if m < least {
                (*to, least) = (a, m);
            }
        }
        map[i] = *to as u8;
    }
    // Renumber the clusters that are not empty.
    let mut renum = vec![u8::MAX; seeds.len()];
    let mut count = 0;
    for &i in &used {
        let c = &mut renum[map[i] as usize];
        if *c == u8::MAX {
            *c = count as u8;
            count += 1;
        }
    }
    let mut prev = 0u8;
    for i in 0..hists.len() {
        if hists[i].iter().any(|&c| c > 0) {
            map[i] = renum[map[i] as usize];
            prev = map[i];
        } else {
            // Unused contexts copy their neighbor, which codes cheaply.
            map[i] = prev;
        }
    }
    (map, count)
}

/// Huffman code lengths for `freq`, at most `limit` bits.
fn huffman_lengths(freq: &[u32], limit: u8) -> Vec<u8> {
    let mut f: Vec<u64> = freq.iter().map(|&c| c as u64).collect();
    loop {
        let lens = huffman_unlimited(&f);
        if lens.iter().all(|&l| l <= limit) {
            return lens;
        }
        // Flatten the distribution and try again.
        for c in f.iter_mut().filter(|c| **c > 0) {
            *c = (*c >> 1).max(1) + 1;
        }
    }
}

fn huffman_unlimited(f: &[u64]) -> Vec<u8> {
    let mut lens = vec![0u8; f.len()];
    // Nodes: (weight, children or leaf symbol).
    // (weight, children, leaf symbol)
    type HuffNode = (u64, Option<(usize, usize)>, usize);
    let mut nodes: Vec<HuffNode> = Vec::new();
    let mut heap = std::collections::BinaryHeap::new();
    for (s, &w) in f.iter().enumerate() {
        if w > 0 {
            heap.push(std::cmp::Reverse((w, nodes.len())));
            nodes.push((w, None, s));
        }
    }
    if nodes.len() == 1 {
        lens[nodes[0].2] = 1;
        return lens;
    }
    while heap.len() > 1 {
        let std::cmp::Reverse((wa, a)) = heap.pop().unwrap();
        let std::cmp::Reverse((wb, b)) = heap.pop().unwrap();
        heap.push(std::cmp::Reverse((wa + wb, nodes.len())));
        nodes.push((wa + wb, Some((a, b)), 0));
    }
    let mut stack = vec![(nodes.len() - 1, 0u8)];
    while let Some((i, d)) = stack.pop() {
        match nodes[i].1 {
            Some((a, b)) => {
                stack.push((a, d + 1));
                stack.push((b, d + 1));
            }
            None => lens[nodes[i].2] = d.max(1),
        }
    }
    lens
}

/// Canonical codes for `lens`, bit-reversed for writing low bit first.
fn canonical(lens: &[u8]) -> Vec<u16> {
    let mut count = [0u16; 17];
    for &l in lens {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 17];
    let mut code = 0u16;
    for l in 1..17 {
        code = (code + count[l - 1]) << 1;
        next[l] = code;
    }
    lens.iter()
        .map(|&l| {
            if l == 0 {
                return 0;
            }
            let c = next[l as usize];
            next[l as usize] += 1;
            c.reverse_bits() >> (16 - l)
        })
        .collect()
}

/// Writes one prefix code. `lens` covers the whole alphabet; returns the
/// lengths actually in effect (a lone symbol takes no bits).
fn write_prefix_code(w: &mut Bits, lens: &[u8]) -> Vec<u8> {
    let alphabet = lens.len();
    if alphabet == 1 {
        return vec![0];
    }
    let used: Vec<usize> = (0..alphabet).filter(|&i| lens[i] > 0).collect();
    if used.len() == 1 {
        w.put(2, 1); // simple code
        w.put(2, 0); // one symbol
        w.put(ceil_log2(alphabet), used[0] as u64);
        return vec![0; alphabet];
    }
    w.put(2, 0); // no skipped code length codes
    let mut cl_freq = [0u32; 18];
    for &l in lens {
        cl_freq[l as usize] += 1;
    }
    let mut cl_lens = huffman_lengths(&cl_freq, 5);
    let distinct = cl_lens.iter().filter(|&&l| l > 0).count();
    if distinct == 1 {
        // A single code length value is coded with no bits.
        for l in cl_lens.iter_mut().filter(|l| **l > 0) {
            *l = 1;
        }
    }
    const ORDER: [usize; 18] = [1, 2, 3, 4, 0, 5, 17, 6, 16, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    // The static code for code length code lengths 0..=5: (bits, value).
    const STATIC: [(u32, u64); 6] = [(2, 0), (4, 7), (3, 3), (2, 2), (2, 1), (4, 15)];
    let mut space = 32i32;
    for &s in &ORDER {
        let l = cl_lens[s] as usize;
        let (nb, v) = STATIC[l];
        w.put(nb, v);
        if l > 0 {
            space -= 32 >> l;
        }
        if distinct > 1 && space == 0 {
            break;
        }
    }
    let cl_codes = canonical(&cl_lens);
    for &l in lens {
        let cl = if distinct == 1 {
            0
        } else {
            cl_lens[l as usize]
        };
        w.put(cl as u32, cl_codes[l as usize] as u64);
    }
    lens.to_vec()
}

fn write_varint16(w: &mut Bits, v: u32) {
    if v == 0 {
        w.bit(false);
    } else {
        let n = 31 - v.leading_zeros();
        w.bit(true);
        w.put(4, n as u64);
        w.put(n, (v - (1 << n)) as u64);
    }
}

/// Writes a context map for `map` (more than one context).
pub(super) fn write_context_map(w: &mut Bits, map: &[u8]) {
    let n = *map.iter().max().unwrap() as usize + 1;
    let mut best: Option<Bits> = None;
    if n <= 8 {
        let mut s = Bits::default();
        s.bit(true);
        let bits = ceil_log2(n);
        s.put(2, bits as u64);
        for &m in map {
            s.put(bits, m as u64);
        }
        best = Some(s);
    }
    for mtf in [false, true] {
        let mut s = Bits::default();
        s.bit(false);
        s.bit(mtf);
        let vals: Vec<u32> = if mtf {
            let mut order: Vec<u8> = (0..=255).collect();
            map.iter()
                .map(|&m| {
                    let i = order.iter().position(|&o| o == m).unwrap();
                    order.remove(i);
                    order.insert(0, m);
                    i as u32
                })
                .collect()
        } else {
            map.iter().map(|&m| m as u32).collect()
        };
        let tokens: Tokens = vals.iter().map(|&v| (0, v)).collect();
        let code = write_histograms(&mut s, 1, tokens.iter().copied());
        code.put_all(&mut s, tokens.iter().copied());
        if best.as_ref().is_none_or(|b| s.len() < b.len()) {
            best = Some(s);
        }
    }
    w.append(&best.unwrap());
}

/// Clusters the contexts of `tokens`, writes the histograms (context map,
/// integer configurations and codes, prefix or ANS, whichever is smaller)
/// and returns the codes.
pub(super) fn write_histograms(
    w: &mut Bits,
    num_ctx: usize,
    tokens: impl Iterator<Item = (u32, u32)>,
) -> Code {
    let mut hists: Vec<Vec<u32>> = vec![Vec::new(); num_ctx];
    for (c, v) in tokens {
        let t = FINE.of(v).0;
        let h = &mut hists[c as usize];
        if h.len() <= t {
            h.resize(t + 1, 0);
        }
        h[t] += 1;
    }
    write_histograms_of(w, hists)
}

/// [`write_histograms`] for `FINE` tokens already counted, by context.
pub(super) fn write_histograms_of(w: &mut Bits, hists: Vec<Vec<u32>>) -> Code {
    let num_ctx = hists.len();
    let (ctx_map, count) = if num_ctx == 1 {
        (vec![0], 1)
    } else {
        let plain: Vec<Vec<u32>> = hists.iter().map(|h| regroup(h, PLAIN).0).collect();
        cluster(&plain)
    };
    w.bit(false); // no LZ77
    if num_ctx > 1 {
        write_context_map(w, &ctx_map);
    }
    let mut sums: Vec<Vec<u32>> = vec![Vec::new(); count];
    for (h, &c) in hists.iter().zip(&ctx_map) {
        add(&mut sums[c as usize], h);
    }
    let (splits, clusters): (Vec<Split>, Vec<Vec<u32>>) =
        sums.iter().map(|h| best_split(h)).unzip();

    let (pw, prefix, pbits) = prefix_codes(&clusters, &splits);
    let max_alpha = clusters.iter().map(|h| h.len()).max().unwrap();
    // The direct tokens of a split have to fit, used or not.
    let direct = splits.iter().map(|s| s.exponent).max().unwrap();
    let log_alpha = ceil_log2(max_alpha).max(5).max(direct);
    if log_alpha <= 8 {
        let (aw, ans, abits) = ans_codes(&clusters, &splits, log_alpha);
        if aw.len() as f64 + abits + 32.0 < pw.len() as f64 + pbits {
            w.append(&aw);
            return Code {
                ctx_map,
                splits,
                codes: ans,
            };
        }
    }
    w.append(&pw);
    Code {
        ctx_map,
        splits,
        codes: prefix,
    }
}

/// Writes a split for codes of up to two to the `log_alpha` symbols.
fn write_split(w: &mut Bits, s: Split, log_alpha: u32) {
    w.put(ceil_log2(log_alpha as usize + 1), s.exponent as u64);
    // With as many direct tokens as symbols, no value needs more.
    if s.exponent != log_alpha {
        w.put(ceil_log2(s.exponent as usize + 1), s.msb as u64);
        w.put(ceil_log2((s.exponent - s.msb) as usize + 1), 0); // low bits
    }
}

/// Prefix codes for `clusters`: the written description, the codes and
/// the bits the symbols will take (raw bits excluded).
fn prefix_codes(clusters: &[Vec<u32>], splits: &[Split]) -> (Bits, Codes, f64) {
    let mut w = Bits::default();
    w.bit(true); // prefix codes
    for &s in splits {
        write_split(&mut w, s, 15);
    }
    for h in clusters {
        write_varint16(&mut w, h.len() as u32 - 1);
    }
    let mut lens = Vec::new();
    let mut codes = Vec::new();
    let mut bits = 0.0;
    for h in clusters {
        let l = huffman_lengths(h, 15);
        let eff = write_prefix_code(&mut w, &l);
        bits += h
            .iter()
            .zip(&eff)
            .map(|(&c, &l)| c as f64 * l as f64)
            .sum::<f64>();
        codes.push(if eff.iter().all(|&x| x == 0) {
            vec![0; eff.len()]
        } else {
            canonical(&eff)
        });
        lens.push(eff);
    }
    (w, Codes::Prefix { lens, codes }, bits)
}

/// ANS codes for `clusters`, as [`prefix_codes`].
fn ans_codes(clusters: &[Vec<u32>], splits: &[Split], log_alpha: u32) -> (Bits, Codes, f64) {
    let mut w = Bits::default();
    w.bit(false); // ANS
    w.put(2, (log_alpha - 5) as u64);
    for &s in splits {
        write_split(&mut w, s, log_alpha);
    }
    let mut freq = vec![(0u16, 0u16); clusters.len() << 8];
    let mut slots = Vec::new();
    let mut bits = 0.0;
    for (cl, h) in clusters.iter().enumerate() {
        let f = write_ans_histogram(&mut w, h, log_alpha);
        bits += h
            .iter()
            .zip(&f)
            .filter(|(c, _)| **c > 0)
            .map(|(&c, &f)| c as f64 * log2(4096.0 / f as f64))
            .sum::<f64>();
        let mut before = 0;
        for (t, &f) in f.iter().enumerate() {
            freq[cl << 8 | t] = (f, before);
            before += f;
        }
        slots.extend(ans_slots(&f, log_alpha).into_iter().flatten());
    }
    (w, Codes::Ans { freq, slots }, bits)
}

fn write_u8(w: &mut Bits, v: u32) {
    if v == 0 {
        w.bit(false);
    } else {
        let n = 31 - v.leading_zeros();
        w.bit(true);
        w.put(3, n as u64);
        w.put(n, (v - (1 << n)) as u64);
    }
}

/// Writes the ANS distribution for counts `h` and returns the normalized
/// frequencies the decoder will use (the full table of `1 << log_alpha`).
pub(super) fn write_ans_histogram(w: &mut Bits, h: &[u32], log_alpha: u32) -> Vec<u16> {
    let table = 1usize << log_alpha;
    let mut f = vec![0u16; table];
    let used: Vec<usize> = (0..h.len()).filter(|&i| h[i] > 0).collect();
    if used.len() <= 1 {
        let s = used.first().copied().unwrap_or(0);
        w.bit(true);
        w.bit(false);
        write_u8(w, s as u32);
        f[s] = 4096;
        return f;
    }
    let total: u64 = h.iter().map(|&c| c as u64).sum();
    if used.len() == 2 {
        let (a, b) = (used[0], used[1]);
        let p = ((h[a] as u64 * 4096 + total / 2) / total).clamp(1, 4095) as u16;
        w.bit(true);
        w.bit(true);
        write_u8(w, a as u32);
        write_u8(w, b as u32);
        w.put(12, p as u64);
        f[a] = p;
        f[b] = 4096 - p;
        return f;
    }
    // The general form: each frequency's bit length, then its leading
    // bits at a precision set by `shift`. Pick the cheapest shift.
    let mut best: Option<(f64, Bits, Vec<u16>)> = None;
    for shift in 0..=13u32 {
        let Some((freqs, codes, omit)) = normalize_ans(h, shift) else {
            continue;
        };
        let mut b = Bits::default();
        b.bit(false);
        b.bit(false);
        let len = match shift {
            0 => 0,
            1..=2 => 1,
            3..=6 => 2,
            _ => 3,
        };
        for _ in 0..len {
            b.bit(true);
        }
        if len < 3 {
            b.bit(false);
        }
        b.put(len, (shift + 1 - (1 << len)) as u64);
        write_u8(&mut b, h.len() as u32 - 3);
        for &c in &codes {
            let (nb, v) = LOGCOUNT_CODE[c as usize];
            b.put(nb, v);
        }
        for i in 0..h.len() {
            if codes[i] > 1 && i != omit {
                let zeros = codes[i] as u32 - 1;
                let bc = ans_precision(shift, zeros);
                b.put(
                    bc,
                    ((freqs[i] as u32 - (1 << zeros)) >> (zeros - bc)) as u64,
                );
            }
        }
        let data: f64 = (0..h.len())
            .filter(|&i| h[i] > 0)
            .map(|i| h[i] as f64 * log2(4096.0 / freqs[i] as f64))
            .sum();
        let cost = b.len() as f64 + data;
        if best.as_ref().is_none_or(|(c, _, _)| cost < *c) {
            best = Some((cost, b, freqs));
        }
    }
    let (_, b, freqs) = best.expect("shift 13 always fits");
    w.append(&b);
    f[..freqs.len()].copy_from_slice(&freqs);
    f
}

/// Static prefix code for the bit lengths of ANS frequencies (and 13, a
/// repeat marker, unused here): (bits, value).
const LOGCOUNT_CODE: [(u32, u64); 14] = [
    (5, 17),
    (4, 11),
    (4, 15),
    (4, 3),
    (4, 9),
    (4, 7),
    (3, 4),
    (3, 2),
    (3, 5),
    (3, 6),
    (3, 0),
    (6, 33),
    (7, 1),
    (7, 65),
];

/// Bits stored below the leading one of a frequency `2^zeros..`.
fn ans_precision(shift: u32, zeros: u32) -> u32 {
    (shift as i32 - ((12 - zeros as i32) >> 1)).clamp(0, zeros as i32) as u32
}

/// Frequencies for `h` that the general form can carry at `shift`, with
/// their length codes and the symbol that takes the remainder.
fn normalize_ans(h: &[u32], shift: u32) -> Option<(Vec<u16>, Vec<u8>, usize)> {
    let total: u64 = h.iter().map(|&c| c as u64).sum();
    let mut f: Vec<u32> = h
        .iter()
        .map(|&c| {
            if c == 0 {
                0
            } else {
                ((c as u64 * 4096 + total / 2) / total).max(1) as u32
            }
        })
        .collect();
    for v in f.iter_mut().filter(|v| **v > 1) {
        let zeros = 31 - v.leading_zeros();
        let drop = zeros - ans_precision(shift, zeros);
        *v = ((*v + (1 << drop >> 1)) >> drop) << drop;
    }
    // The step a frequency of `v` can move by at this shift.
    let step = |v: u32| {
        let zeros = 31 - v.leading_zeros();
        1u32 << (zeros - ans_precision(shift, zeros))
    };
    // A symbol with nearly all the mass may round up to the whole table,
    // which the length codes cannot carry.
    for v in f.iter_mut().filter(|v| **v >= 4096) {
        *v = 4096 - step(2048);
    }
    let code = |v: u32| {
        if v == 0 {
            0
        } else {
            (32 - v.leading_zeros()) as u8
        }
    };
    loop {
        let codes: Vec<u8> = f.iter().map(|&v| code(v)).collect();
        let max = *codes.iter().max().unwrap();
        let omit = codes.iter().position(|&c| c == max).unwrap();
        let rest: u32 = f
            .iter()
            .enumerate()
            .filter(|&(i, _)| i != omit)
            .map(|(_, &v)| v)
            .sum();
        if rest < 4096 {
            f[omit] = 4096 - rest;
            return Some((f.iter().map(|&v| v as u16).collect(), codes, omit));
        }
        // Many rare symbols rounded up to 1 overfill the table: take from
        // the largest of the others, by a step that stays representable.
        let i = (0..f.len())
            .filter(|&i| i != omit && f[i] > 1)
            .max_by_key(|&i| f[i])?;
        f[i] -= step(f[i]);
    }
}

/// For each symbol and offset below its frequency, the 12-bit state slot
/// that the decoder's alias table maps to it.
fn ans_slots(f: &[u16], log_alpha: u32) -> Vec<Vec<u16>> {
    let table = f.len();
    let log_bucket = 12 - log_alpha;
    let bucket = 1u32 << log_bucket;
    // (symbol, offset) for every slot, as the decoder derives it.
    let mut map = vec![(0usize, 0u32); 4096];
    if let Some(s) = f.iter().position(|&v| v == 4096) {
        for (idx, m) in map.iter_mut().enumerate() {
            *m = (s, idx as u32);
        }
    } else {
        let alphabet = f.iter().rposition(|&v| v > 0).map_or(0, |i| i + 1);
        let mut cutoff: Vec<u32> = f.iter().map(|&v| v as u32).collect();
        let mut alias_sym: Vec<usize> = (0..table)
            .map(|i| if i < alphabet { i } else { 0 })
            .collect();
        let mut alias_off = vec![0u32; table];
        let mut under: Vec<usize> = Vec::new();
        let mut over: Vec<usize> = Vec::new();
        for i in 0..table {
            if cutoff[i] < bucket {
                under.push(i);
            } else if cutoff[i] > bucket {
                over.push(i);
            }
        }
        while let (Some(&o), Some(&u)) = (over.last(), under.last()) {
            over.pop();
            under.pop();
            let by = bucket - cutoff[u];
            cutoff[o] -= by;
            alias_sym[u] = o;
            alias_off[u] = cutoff[o];
            if cutoff[o] < bucket {
                under.push(o);
            } else if cutoff[o] > bucket {
                over.push(o);
            }
        }
        for idx in 0..4096u32 {
            let i = (idx >> log_bucket) as usize;
            let pos = idx & (bucket - 1);
            map[idx as usize] = if cutoff[i] == bucket || pos >= cutoff[i] {
                if cutoff[i] == bucket {
                    (i, pos)
                } else {
                    let off = (alias_off[i] as u16).wrapping_sub(cutoff[i] as u16) as u32;
                    (alias_sym[i], off + pos)
                }
            } else {
                (i, pos)
            };
        }
    }
    let mut slots: Vec<Vec<u16>> = f.iter().map(|&v| vec![u16::MAX; v as usize]).collect();
    for (idx, &(s, off)) in map.iter().enumerate() {
        slots[s][off as usize] = idx as u16;
    }
    debug_assert!(slots.iter().all(|v| v.iter().all(|&x| x != u16::MAX)));
    slots
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tokens counted by `FINE` can be counted again by any other split,
    /// and a decoder gets each value back.
    #[test]
    fn fine_tokens_refine_every_split() {
        let mut last = usize::MAX;
        for v in 0..1u32 << 18 {
            let (fine, ..) = FINE.of(v);
            assert_eq!(fine < FINE_TOKENS, v < 1 << 16, "{v}");
            if fine != last {
                assert_eq!(FINE.least(fine), v);
                last = fine;
            }
            for split in SPLITS {
                let (t, nb, bits) = split.of(v);
                assert_eq!(split.least(t) + bits, v, "{split:?}");
                let least = split.of(FINE.least(fine));
                assert_eq!((t, nb), (least.0, least.1), "{split:?} {v}");
            }
        }
    }
}
