//! Progressive scan script search and scan emission.

use crate::component::Component;
use crate::huffman::{BitWriter, HuffTable, build_huff_table, emit_dht};
use crate::symbols::{
    ScanStats, SparseAc, ac_refine_stats, for_each_ac_band_symbol_sparse,
    for_each_ac_refine_symbol_sparse, for_each_dc_symbol, sparse_ac_par, split_stats,
};

/// Each Huffman-coded scan carries the symbol statistics the scan search
/// already measured, so emission is a single pass.
enum ScanSpec {
    /// Interleaved DC scan, Ah = 0, point transform `al`.
    DcFirst { al: u8, freqs: Vec<[u32; 256]> },
    /// Interleaved DC refinement: one raw bit per block, no Huffman data.
    DcRefine { al: u8 },
    /// Single-component AC band, Ah = 0, point transform `al`.
    AcFirst {
        ci: usize,
        ss: usize,
        se: usize,
        al: u8,
        freq: [u32; 256],
    },
    /// Single-component AC refinement, Ah = al + 1.
    AcRefine {
        ci: usize,
        ss: usize,
        se: usize,
        al: u8,
        freq: [u32; 256],
    },
}

/// Progressive scan sequence with spectral selection AND successive
/// approximation (the common simple progression): coefficients are
/// sent coarse-first, then refined one bit plane at a time. The wins over
/// baseline come from EOB runs pricing empty blocks across the image, the
/// coarse first scans concentrating symbol statistics, and every scan
/// getting its own freshly optimized Huffman table (DHT redefinition
/// between scans is legal and effectively free).
///
/// `ids` are the component ids of the frame header, in frame order.
pub(crate) fn encode_progressive_scans(
    comps: &[Component],
    order: &[(usize, usize)],
    ids: &[u8],
    mut out: Vec<u8>,
    threads: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<u8>> {
    use ScanSpec::*;
    let blocks = comps.iter().map(|c| c.blocks.len()).sum();
    let threads = crate::parallel::threads(threads, blocks);

    // Sparse (CSR) views of the AC coefficients: the scan search and the
    // AC scan emission only ever touch nonzero coefficients, which is what
    // makes the progressive stage cheap (byte-identical to the dense path).
    let sparse: Vec<SparseAc> = comps.iter().map(|c| sparse_ac_par(c, threads)).collect();
    if stop() {
        return None;
    }

    // ---- Scan-script optimization: measure the exact coded size of every
    // candidate (statistics pass + optimal table), pick the cheapest. This
    // is what lets progressive win on smooth content too — no fixed script
    // fits every image.

    // Exact bit cost of one Huffman-coded scan given its symbol stats.
    let table_bits = |freq: &[u32; 256], payload: u64| -> u64 {
        let t = build_huff_table(freq);
        let sym_bits: u64 = freq
            .iter()
            .enumerate()
            .map(|(s, &f)| f as u64 * t.codes[s].1 as u64)
            .sum();
        // DHT (19 + values) and SOS (~12) bytes of header per scan.
        sym_bits + payload + (19 + t.values.len() as u64 + 12) * 8
    };

    // DC: choose the point transform by measured cost. A refinement level
    // costs exactly one raw bit per block plus a scan header.
    let n_dc = comps.iter().map(|c| c.table_class).max().unwrap_or(0) + 1;
    let dc_cost = |al: u8| -> (u64, Vec<[u32; 256]>) {
        let mut freqs = vec![[0u32; 256]; n_dc];
        let mut payload = 0u64;
        for_each_dc_symbol(comps, order, al, |tbl, sym, n, _| {
            freqs[tbl][sym as usize] += 1;
            payload += n as u64;
        });
        let mut bits: u64 = freqs.iter().map(|f| table_bits(f, 0)).sum();
        bits += payload;
        bits += al as u64 * (order.len() as u64 + 12 * 8); // refinement scans
        (bits, freqs)
    };
    // AC per component: band split {no, yes} x point transform {0, 1, 2}.
    // Refinement cost per level is independent of the chain's top, so it
    // is measured once per level.
    let ac_refine_cost = |ci: usize, al: u8| -> (u64, [u32; 256]) {
        let (freq, payload) = ac_refine_stats(&sparse[ci], 1, 63, al);
        (table_bits(&freq, payload), freq)
    };

    // All the costs below are independent, so they run as parallel tasks
    // (luma first, as it is the largest). One walk over a component's
    // coefficients can price every point transform; with workers to share
    // them the first is on its own, as it has the most symbols.
    let groups: &[(usize, usize)] = if threads > 1 {
        &[(0, 1), (1, 3)]
    } else {
        &[(0, 3)]
    };
    const SPLITS: [usize; 3] = [2, 5, 8];
    enum Task {
        Bands(usize, (usize, usize)),
        Refine(usize, u8),
        Dc(u8),
    }
    #[allow(clippy::large_enum_variant)] // a few dozen short-lived values
    enum Cost {
        Bands(Vec<Vec<ScanStats>>),
        Refine((u64, [u32; 256])),
        Dc((u64, Vec<[u32; 256]>)),
    }
    let mut tasks = Vec::new();
    for ci in 0..comps.len() {
        tasks.extend(groups.iter().map(|&als| Task::Bands(ci, als)));
        tasks.extend([Task::Refine(ci, 0), Task::Refine(ci, 1)]);
    }
    tasks.extend([Task::Dc(0), Task::Dc(1)]);
    let mut costs = crate::parallel::map(threads, &tasks, |task| match *task {
        Task::Bands(ci, (lo, hi)) => Cost::Bands(split_stats(&sparse[ci], SPLITS, lo..hi)),
        Task::Refine(ci, al) => Cost::Refine(ac_refine_cost(ci, al)),
        Task::Dc(al) => Cost::Dc(dc_cost(al)),
    })
    .into_iter();
    let mut band_stats = Vec::with_capacity(comps.len());
    let mut refine_costs = Vec::with_capacity(comps.len());
    for _ in 0..comps.len() {
        let mut stats = Vec::with_capacity(3);
        for _ in groups {
            match costs.next() {
                Some(Cost::Bands(s)) => stats.extend(s),
                _ => unreachable!("tasks are listed per component"),
            }
        }
        let mut refine = || match costs.next() {
            Some(Cost::Refine(r)) => r,
            _ => unreachable!("tasks are listed per component"),
        };
        let (r0, r1) = (refine(), refine());
        band_stats.push(stats);
        refine_costs.push((r0, r1));
    }
    let mut dc = || match costs.next() {
        Some(Cost::Dc(d)) => d,
        _ => unreachable!("DC tasks are listed last"),
    };
    let (dc0, dc1) = (dc(), dc());
    let (dc_al, dc_freqs) = if dc1.0 < dc0.0 {
        (1u8, dc1.1)
    } else {
        (0, dc0.1)
    };

    // Coded size of each chosen scan (headers estimated), alongside
    // `scans`, to size the output once: grown by doubling, it would hold up
    // to twice the file at the encoder's peak.
    let dc_refine_bits = order.len() as u64 + 12 * 8;
    let mut scan_bits = vec![dc0.0.min(dc1.0) - dc_al as u64 * dc_refine_bits];
    let mut scans: Vec<ScanSpec> = vec![DcFirst {
        al: dc_al,
        freqs: dc_freqs,
    }];
    let mut refine_freqs: Vec<[[u32; 256]; 2]> = Vec::with_capacity(comps.len());
    let mut refine_bits: Vec<[u64; 2]> = Vec::with_capacity(comps.len());
    let mut chain_al = vec![0u8; comps.len()];
    for ci in 0..comps.len() {
        let (r0, r1) = refine_costs[ci];
        let refine: [u64; 2] = [r0.0, r1.0];
        refine_freqs.push([r0.1, r1.1]);
        refine_bits.push(refine);
        // Candidates: no split, or split the band at sp (low 1..=sp, high
        // sp+1..=63). Where the split lands matters a lot: smooth content
        // wants a tiny dense low band (1..=2) so the high band is almost
        // all EOB runs.
        let mut best = (u64::MAX, 0..0, 0u8);
        // By point transform; each has the whole band, then the low and the
        // high one for each split.
        let stats = &band_stats[ci];
        for al in 0u8..=2 {
            let tail: u64 = (0..al).map(|l| refine[l as usize]).sum();
            let candidates = (0..SPLITS.len()).map(|i| 1 + 2 * i..3 + 2 * i);
            for bands in std::iter::once(0..1).chain(candidates) {
                let scans = &stats[al as usize][bands.clone()];
                let cost = scans.iter().map(|(f, pl)| table_bits(f, *pl)).sum::<u64>() + tail;
                if cost < best.0 {
                    best = (cost, bands, al);
                }
            }
        }
        let (_, bands, al) = best;
        chain_al[ci] = al;
        for b in bands {
            let (freq, pl) = stats[al as usize][b];
            let (ss, se) = match b {
                0 => (1, 63),
                _ if b % 2 == 1 => (1, SPLITS[b / 2]),
                _ => (SPLITS[b / 2 - 1] + 1, 63),
            };
            scan_bits.push(table_bits(&freq, pl));
            scans.push(AcFirst {
                ci,
                ss,
                se,
                al,
                freq,
            });
        }
    }
    // Refinement rounds, coarse planes first; DC refinement rides along.
    let max_al = chain_al.iter().copied().max().unwrap_or(0).max(dc_al);
    for level in (0..max_al).rev() {
        if level < dc_al {
            scans.push(DcRefine { al: level });
            scan_bits.push(dc_refine_bits);
        }
        for ci in 0..comps.len() {
            if level < chain_al[ci] {
                scan_bits.push(refine_bits[ci][level as usize]);
                scans.push(AcRefine {
                    ci,
                    ss: 1,
                    se: 63,
                    al: level,
                    freq: refine_freqs[ci][level as usize],
                });
            }
        }
    }

    let sos_interleaved = |out: &mut Vec<u8>, ah: u8, al: u8| {
        let sos_len = 6 + 2 * comps.len() as u16;
        out.extend_from_slice(&[0xFF, 0xDA]);
        out.extend_from_slice(&sos_len.to_be_bytes());
        out.push(comps.len() as u8);
        for (&id, c) in ids.iter().zip(comps) {
            out.push(id);
            out.push((c.table_class as u8) << 4);
        }
        out.extend_from_slice(&[0x00, 0x00, (ah << 4) | al]);
    };

    if stop() {
        return None;
    }
    // Every scan is a self-contained segment (DHT, SOS, byte-aligned entropy
    // data), so with workers they are written independently and then
    // concatenated; without, each is appended to the output directly.
    let write_scan = |spec: &ScanSpec, mut out: Vec<u8>| {
        match *spec {
            DcFirst { al, ref freqs } => {
                let tables: Vec<HuffTable> = freqs.iter().map(build_huff_table).collect();
                for (dest, t) in tables.iter().enumerate() {
                    emit_dht(&mut out, 0, dest as u8, t);
                }
                sos_interleaved(&mut out, 0, al);
                let mut writer = BitWriter::new(out);
                for_each_dc_symbol(comps, order, al, |tbl, sym, n, bits| {
                    let (code, len) = tables[tbl].codes[sym as usize];
                    writer.put(code, len);
                    writer.put(bits, n);
                });
                writer.flush();
                out = writer.out;
            }
            DcRefine { al } => {
                sos_interleaved(&mut out, al + 1, al);
                let mut writer = BitWriter::new(out);
                for &(ci, bi) in order {
                    let bit = ((comps[ci].blocks[bi][0] as i32) >> al) & 1;
                    writer.put(bit as u16, 1);
                }
                writer.flush();
                out = writer.out;
            }
            AcFirst {
                ci,
                ss,
                se,
                al,
                ref freq,
            } => {
                let t = build_huff_table(freq);
                emit_dht(&mut out, 1, 0, &t);
                out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, ids[ci], 0x00]);
                out.extend_from_slice(&[ss as u8, se as u8, al]);
                let mut writer = BitWriter::new(out);
                for_each_ac_band_symbol_sparse(&sparse[ci], ss, se, al, |sym, n, bits| {
                    let (code, len) = t.codes[sym as usize];
                    writer.put(code, len);
                    writer.put(bits, n);
                });
                writer.flush();
                out = writer.out;
            }
            AcRefine {
                ci,
                ss,
                se,
                al,
                ref freq,
            } => {
                let t = build_huff_table(freq);
                emit_dht(&mut out, 1, 0, &t);
                out.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x08, 1, ids[ci], 0x00]);
                out.extend_from_slice(&[ss as u8, se as u8, ((al + 1) << 4) | al]);
                let mut writer = BitWriter::new(out);
                for_each_ac_refine_symbol_sparse(&sparse[ci], ss, se, al, |sym, n, bits| {
                    if let Some(sym) = sym {
                        let (code, len) = t.codes[sym as usize];
                        writer.put(code, len);
                    }
                    writer.put(bits, n);
                });
                writer.flush();
                out = writer.out;
            }
        }
        out
    };
    debug_assert_eq!(scans.len(), scan_bits.len());
    // Byte stuffing adds about one byte in 256 on noise-like data. (Not
    // `* 101 / 100`: that overflows a 32-bit usize for files over 42 MB.)
    let room = |bits: u64| {
        let bytes = (bits / 8) as usize;
        bytes + bytes / 100 + 64
    };
    if threads > 1 {
        let jobs: Vec<_> = scans.iter().zip(&scan_bits).collect();
        let segments = crate::parallel::map(threads, &jobs, |&(spec, &bits)| {
            write_scan(spec, Vec::with_capacity(room(bits)))
        });
        out.reserve(segments.iter().map(Vec::len).sum::<usize>() + 2);
        for segment in segments {
            out.extend_from_slice(&segment);
        }
    } else {
        out.reserve(room(scan_bits.iter().sum()) + 2);
        for spec in &scans {
            out = write_scan(spec, out);
        }
    }

    out.extend_from_slice(&[0xFF, 0xD9]); // EOI
    Some(out)
}
