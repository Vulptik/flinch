//! Assembling a complete JPEG from quantized components: trellis
//! passes, then the baseline and progressive candidates.

use crate::component::{Component, flatten_padding, round};
use crate::huffman::{BitWriter, HuffTable, build_huff_table, emit_dht};
use crate::math::{exp, ln, pow};
use crate::progressive::encode_progressive_scans;
use crate::quant::ZIGZAG;
use crate::symbols::{category, for_each_symbol, symbol_stats};
use crate::trellis::{estimate_bits, trellis_ac};

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_document(
    mut comps: Vec<Component>,
    order: &[(usize, usize)],
    qts: &[[u16; 64]],
    width: u16,
    height: u16,
    app_markers: &[u8],
    lambda: f32,
    chroma_lambda_scale: f32,
    freq_gamma: f32,
    progressive: bool,
    deadzone: (f32, f32),
    aq_lite: (f32, f32, f32, f32),
    jfif: bool,
    threads: usize,
    stop: &(dyn Fn() -> bool + Sync),
) -> Option<Vec<u8>> {
    let blocks = comps.iter().map(|c| c.raw.len()).sum();
    let threads = crate::parallel::threads(threads, blocks);
    // Trellis distortion weights per quant table (zigzag order); gamma 0
    // leaves every weight at exactly 1.0, i.e. plain step units.
    let freq_wts: Vec<[f32; 64]> = qts
        .iter()
        .map(|qt| {
            let mut wv = [1f32; 64];
            if freq_gamma != 0.0 {
                let gm = exp(qt.iter().skip(1).map(|&q| ln(q as f32)).sum::<f32>() / 63.0);
                for k in 1..64 {
                    wv[k] = pow(qt[ZIGZAG[k]] as f32 / gm, freq_gamma);
                }
            }
            wv
        })
        .collect();
    // Pass 1: symbol statistics from plain rounding.
    let n_tables = comps.iter().map(|c| c.table_class).max().unwrap_or(0) * 2 + 2;
    let mut freqs = vec![[0u32; 256]; n_tables];
    for c in &comps {
        for (sum, n) in freqs[c.table_class * 2 + 1].iter_mut().zip(&c.ac_freq) {
            *sum += n;
        }
    }
    // The DC values in coding order. They are read here, before the trellis
    // for the AC values reuses the memory they are in.
    let mut dcs: Vec<Vec<f32>> = comps
        .iter()
        .map(|c| Vec::with_capacity(c.raw.len()))
        .collect();
    for &(ci, bi) in order {
        let c = &comps[ci];
        let dc = c.raw.dc(bi);
        let prev = dcs[ci].last().map_or(0, |v| round(*v) as i32);
        freqs[c.table_class * 2][category(round(dc) as i32 - prev) as usize] += 1;
        dcs[ci].push(dc);
    }

    // Trellis pass: re-decide every AC coefficient against rate estimates
    // derived from pass 1, then redo the statistics for the final tables.
    let ac_bits: Vec<[f32; 256]> = (0..n_tables / 2)
        .map(|tc| estimate_bits(&freqs[tc * 2 + 1]))
        .collect();
    // Visual-masking multipliers per luma block: activity = pixel-domain
    // AC energy; noise hides in texture, so busy blocks get a larger
    // lambda (one-sided — flat blocks keep the base).
    let (dz_alpha, dz_cap) = deadzone;
    let mults: Vec<Vec<f32>> = comps
        .iter()
        .map(|c| {
            if dz_alpha <= 0.0 || c.table_class != 0 {
                return Vec::new();
            }
            let qt = &qts[c.qt_id as usize];
            let mut logs = vec![0f32; c.raw.len()];
            let mut sum = 0f64;
            for (bi, raw) in c.raw.iter().enumerate() {
                let a = crate::component::ac_activity(&raw, qt);
                logs[bi] = ln(a + 1.0);
                sum += logs[bi] as f64;
            }
            let mbar = (sum / logs.len() as f64) as f32;
            logs.iter()
                .map(|&m| exp(dz_alpha * (m - mbar)).clamp(1.0, dz_cap))
                .collect()
        })
        .collect();
    // AQ-lite risk map: flat blocks bordering strong-edge blocks (and the
    // edge blocks themselves) get a reduced lambda.
    let (aq_flat, aq_strong, aq_gain, aq_boost) = aq_lite;
    let aq_mults: Vec<Vec<f32>> = comps
        .iter()
        .map(|c| {
            if aq_gain >= 1.0 || c.table_class != 0 {
                return Vec::new();
            }
            let qt = &qts[c.qt_id as usize];
            let n = c.raw.len();
            let bh = n / c.bw;
            let mut var = vec![0f32; n];
            for (bi, raw) in c.raw.iter().enumerate() {
                let a = crate::component::ac_activity(&raw, qt);
                var[bi] = a / 64.0;
            }
            let mut m = vec![aq_boost; n];
            for by in 0..bh {
                for bx in 0..c.bw {
                    let bi = by * c.bw + bx;
                    let me_flat = var[bi] < aq_flat;
                    let me_strong = var[bi] > aq_strong;
                    if !me_flat && !me_strong {
                        continue;
                    }
                    let mut hit = false;
                    for dy in -1i32..=1 {
                        for dx in -1i32..=1 {
                            if dy == 0 && dx == 0 {
                                continue;
                            }
                            let (ny, nx) = (by as i32 + dy, bx as i32 + dx);
                            if ny < 0 || nx < 0 || ny >= bh as i32 || nx >= c.bw as i32 {
                                continue;
                            }
                            let nv = var[(ny as usize) * c.bw + nx as usize];
                            if (me_flat && nv > aq_strong) || (me_strong && nv < aq_flat) {
                                hit = true;
                            }
                        }
                    }
                    if hit {
                        m[bi] = aq_gain;
                    }
                }
            }
            m
        })
        .collect();

    for (ci, c) in comps.iter_mut().enumerate() {
        let bits = &ac_bits[c.table_class];
        let wt = &freq_wts[c.qt_id as usize];
        let lam = lambda
            * if c.table_class == 1 {
                chroma_lambda_scale
            } else {
                1.0
            };
        let m = &mults[ci];
        let aqm = &aq_mults[ci];
        c.blocks = std::mem::take(&mut c.raw).quantize(threads, |bi, raw| {
            let mut lb = if m.is_empty() { lam } else { lam * m[bi] };
            if !aqm.is_empty() {
                lb *= aqm[bi];
            }
            let mut blk = [0; 64];
            trellis_ac(raw, &mut blk, bits, lb, wt);
            blk
        });
    }
    if stop() {
        return None;
    }

    // DC trellis: the DC coefficients form per-component DPCM chains, so
    // the rate of block i depends on block i-1's choice — a Viterbi pass
    // over candidates {round-1, round, round+1} per block. Rate uses the
    // pass-1 DC statistics; distortion stays in quantization-step units,
    // consistent with the AC trellis.
    {
        let dc_bits: Vec<[f32; 256]> = (0..n_tables / 2)
            .map(|tc| estimate_bits(&freqs[tc * 2]))
            .collect();
        // Chains are per component and independent: solve them in parallel,
        // then write the chosen DC values back.
        let components: Vec<usize> = (0..comps.len()).collect();
        let chosen = crate::parallel::map(threads, &components, |&ci| {
            let lam = lambda
                * if comps[ci].table_class == 1 {
                    chroma_lambda_scale
                } else {
                    1.0
                };
            let bits = &dc_bits[comps[ci].table_class];
            let chain: Vec<usize> = order
                .iter()
                .filter(|&&(c, _)| c == ci)
                .map(|&(_, bi)| bi)
                .collect();
            let rate = |prev: i32, cur: i32| -> f32 {
                let sct = category(cur - prev);
                bits[sct as usize] + sct as f32
            };
            let t0 = &dcs[ci];
            let r0: Vec<i32> = t0.iter().map(|t| t.round() as i32).collect();
            // MCU padding blocks are invisible; their distortion is free.
            let vis: Vec<bool> = chain
                .iter()
                .map(|&bi| bi % comps[ci].bw < comps[ci].aw && bi / comps[ci].bw < comps[ci].ah)
                .collect();
            let cand = |j: usize, k: usize| -> i32 { (r0[j] + k as i32 - 1).clamp(-1023, 1023) };
            let mut back: Vec<[u8; 3]> = vec![[0; 3]; chain.len()];
            let mut cost = [0f32; 3];
            for k in 0..3 {
                let v = cand(0, k);
                let d = t0[0] - v as f32;
                cost[k] = if vis[0] { d * d } else { 0.0 } + lam * rate(0, v);
            }
            for j in 1..chain.len() {
                let mut next = [f32::INFINITY; 3];
                for k in 0..3 {
                    let v = cand(j, k);
                    let d = t0[j] - v as f32;
                    let d2 = if vis[j] { d * d } else { 0.0 };
                    for pk in 0..3 {
                        let c = cost[pk] + d2 + lam * rate(cand(j - 1, pk), v);
                        if c < next[k] {
                            next[k] = c;
                            back[j][k] = pk as u8;
                        }
                    }
                }
                cost = next;
            }
            let mut k = (0..3).min_by(|&a, &b| cost[a].total_cmp(&cost[b])).unwrap();
            let mut dc = vec![0i16; chain.len()];
            for j in (0..chain.len()).rev() {
                dc[j] = cand(j, k) as i16;
                if j > 0 {
                    k = back[j][k] as usize;
                }
            }
            (chain, dc)
        });
        for (ci, (chain, dc)) in chosen.into_iter().enumerate() {
            for (bi, v) in chain.into_iter().zip(dc) {
                comps[ci].blocks[bi][0] = v;
            }
        }
    }

    drop(dcs);

    flatten_padding(&mut comps, order);

    // Headers common to both modes, up to (not including) the SOF marker.
    let mut head = Vec::new();
    head.extend_from_slice(&[0xFF, 0xD8]); // SOI
    // APP0 / JFIF (defined for 1 and 3 components only; four-component
    // files carry an Adobe APP14 in `app_markers` instead, or nothing).
    if jfif {
        head.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x10]);
        head.extend_from_slice(b"JFIF\0");
        head.extend_from_slice(&[0x01, 0x01, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00, 0x00]);
    }
    // Optional APP1 (EXIF) / APP2 (ICC) segments, pre-rendered.
    head.extend_from_slice(app_markers);
    // DQT, each table once: chroma can have the same as luma.
    let first = |id: usize| qts.iter().position(|q| *q == qts[id]).unwrap_or(id);
    for (id, qt) in qts.iter().enumerate() {
        if first(id) != id {
            continue;
        }
        head.extend_from_slice(&[0xFF, 0xDB, 0x00, 0x43, id as u8]);
        for i in 0..64 {
            head.push(qt[ZIGZAG[i]] as u8);
        }
    }
    // SOF0 (baseline) / SOF2 (progressive); frame parameters are identical.
    let emit_sof = |out: &mut Vec<u8>, marker: u8| {
        let sof_len = 8 + 3 * comps.len() as u16;
        out.extend_from_slice(&[0xFF, marker]);
        out.extend_from_slice(&sof_len.to_be_bytes());
        out.push(8);
        out.extend_from_slice(&height.to_be_bytes());
        out.extend_from_slice(&width.to_be_bytes());
        out.push(comps.len() as u8);
        for (i, c) in comps.iter().enumerate() {
            out.push(i as u8 + 1);
            out.push((c.h << 4) | c.v);
            out.push(first(c.qt_id as usize) as u8);
        }
    };

    // Baseline candidate: one interleaved scan.
    // Baseline candidate: header and tables first, plus its exact entropy
    // bit count, so the scan data is only written when it can still win.
    let mut base_head = head.clone();
    emit_sof(&mut base_head, 0xC0);
    let (freqs, payload) = symbol_stats(&comps, order, n_tables, threads);
    let tables: Vec<HuffTable> = freqs.iter().map(build_huff_table).collect();
    for (id, t) in tables.iter().enumerate() {
        emit_dht(&mut base_head, (id & 1) as u8, (id / 2) as u8, t);
    }
    let sos_len = 6 + 2 * comps.len() as u16;
    base_head.extend_from_slice(&[0xFF, 0xDA]);
    base_head.extend_from_slice(&sos_len.to_be_bytes());
    base_head.push(comps.len() as u8);
    for (i, c) in comps.iter().enumerate() {
        base_head.push(i as u8 + 1);
        let dc = c.table_class as u8;
        let ac = c.table_class as u8;
        base_head.push((dc << 4) | ac);
    }
    base_head.extend_from_slice(&[0x00, 0x3F, 0x00]);
    let code_bits: u64 = freqs
        .iter()
        .zip(&tables)
        .map(|(f, t)| {
            f.iter()
                .zip(&t.codes)
                .map(|(&n, &(_, len))| n as u64 * len as u64)
                .sum::<u64>()
        })
        .sum();
    // Byte stuffing only adds bytes, so this never exceeds the real length.
    let baseline_min_len = base_head.len() + (code_bits + payload).div_ceil(8) as usize + 2;
    let render_baseline = |out: Vec<u8>| -> Vec<u8> {
        let mut writer = BitWriter::new(out);
        let bytes = (code_bits + payload).div_ceil(8) as usize;
        writer.out.reserve(bytes + bytes / 100 + 64);
        for_each_symbol(&comps, order, |tbl, sym, n, bits| {
            let (code, len) = tables[tbl].codes[sym as usize];
            writer.put(code, len);
            writer.put(bits, n);
        });
        writer.flush();
        let mut out = writer.out;
        out.extend_from_slice(&[0xFF, 0xD9]); // EOI
        out
    };
    if stop() {
        return None;
    }
    if !progressive {
        return Some(render_baseline(base_head));
    }

    // Progressive candidate: succeeds on photographic content, can lose on
    // very smooth gradients where refinement passes cost more than EOB
    // runs save. The DCT/trellis work is shared, so rendering both entropy
    // streams and keeping the smaller one is cheap scan optimization.
    let mut prog_head = head;
    emit_sof(&mut prog_head, 0xC2);
    let prog = encode_progressive_scans(&comps, order, &[1, 2, 3, 4], prog_head, threads, stop)?;
    if prog.len() <= baseline_min_len {
        return Some(prog);
    }
    let baseline = render_baseline(base_head);
    Some(if prog.len() <= baseline.len() {
        prog
    } else {
        baseline
    })
}
