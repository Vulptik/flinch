//! The color profile in the codestream.

use super::bits::Bits;
use super::entropy::{FINE, FINE_TOKENS, Tokens, write_histograms_of};

/// Whether a profile says what the colors of an image with `channels`
/// channels are, in a way decoders can use. For a JPEG they ignore one
/// they cannot use, but some refuse a whole JPEG XL file over it.
///
/// So: a header of a known version with the right size and signature, from
/// the color space of the image to XYZ or Lab; tags that lie inside the
/// profile; and what the kind of profile converts colors with: a curve for
/// grayscale; lookup tables both ways (one for an input device), which
/// come first where there are any; or primaries and curves.
pub(super) fn describes(icc: &[u8], channels: usize) -> bool {
    let u32_at = |p: usize| -> Option<usize> {
        let b = icc.get(p..p.checked_add(4)?)?;
        Some(u32::from_be_bytes(b.try_into().ok()?) as usize)
    };
    let space: &[u8] = if channels == 1 { b"GRAY" } else { b"RGB " };
    // The tag table: a count, then signature, offset and size of each.
    let Some(table) = u32_at(128)
        .and_then(|n| n.checked_mul(12)?.checked_add(132))
        .and_then(|end| icc.get(132..end))
    else {
        return false;
    };
    let (class, pcs) = (&icc[12..16], &icc[20..24]);
    if u32_at(0) != Some(icc.len())
        || !matches!(icc[8], 2 | 4)
        || &icc[16..20] != space
        || !matches!(pcs, b"XYZ " | b"Lab ")
        || &icc[36..40] != b"acsp"
    {
        return false;
    }
    let mut tags = Vec::new();
    for t in table.as_chunks::<12>().0 {
        let [at, size] =
            [4, 8].map(|p| u32::from_be_bytes([t[p], t[p + 1], t[p + 2], t[p + 3]]) as usize);
        match at.checked_add(size).and_then(|end| icc.get(at..end)) {
            Some(data) => tags.push((&t[..4], data)),
            None => return false,
        }
    }
    let tag = |name: &[u8]| tags.iter().find(|(n, _)| *n == name).map(|&(_, d)| d);
    let has = |name: &[u8], valid: fn(&[u8]) -> bool| tag(name).is_some_and(valid);
    if channels == 1 {
        return matches!(class, b"mntr" | b"scnr" | b"prtr") && has(b"kTRC", is_curve);
    }
    let one_way = class == b"scnr";
    if tag(b"A2B0").is_some() && (one_way || tag(b"B2A0").is_some()) {
        return matches!(class, b"mntr" | b"scnr" | b"prtr" | b"spac")
            && has(b"A2B0", is_table)
            && (one_way || has(b"B2A0", is_table));
    }
    matches!(class, b"mntr" | b"scnr")
        && pcs == b"XYZ "
        && [b"rXYZ", b"gXYZ", b"bXYZ"]
            .iter()
            .all(|n| has(*n, |d| d.len() >= 20 && d.starts_with(b"XYZ ")))
        && [b"rTRC", b"gTRC", b"bTRC"]
            .iter()
            .all(|n| has(*n, is_curve))
}

/// A lookup table tag from three channels to three, with all of its values
/// (of the older two types, which say how many there are).
fn is_table(d: &[u8]) -> bool {
    if d.len() < 32 || d[8..10] != [3, 3] {
        return false;
    }
    let grid = (d[10] as usize).pow(3) * 3;
    match &d[..4] {
        b"mft1" => d.len() >= 48 + 256 * 3 + grid + 256 * 3,
        b"mft2" => d.get(48..52).is_some_and(|n| {
            let [input, output] = [0, 2].map(|p| u16::from_be_bytes([n[p], n[p + 1]]) as usize);
            d.len() >= 52 + 2 * (input * 3 + grid + output * 3)
        }),
        b"mAB " | b"mBA " => true,
        _ => false,
    }
}

/// A tone curve tag, sampled or parametric, with all of its values.
fn is_curve(d: &[u8]) -> bool {
    if d.len() < 12 {
        return false;
    }
    let values = u32::from_be_bytes([d[8], d[9], d[10], d[11]]) as usize;
    match &d[..4] {
        b"curv" => values <= (d.len() - 12) / 2,
        b"para" => [1, 3, 4, 5, 7]
            .get(values >> 16)
            .is_some_and(|n| d.len() >= 12 + 4 * n),
        _ => false,
    }
}

/// The smallest profile that [`describes`] an image, padded to `len`.
#[cfg(test)]
pub(super) fn test_profile(space: &[u8; 4], len: usize) -> Vec<u8> {
    let names: &[&[u8; 4]] = if space == b"GRAY" {
        &[b"kTRC"]
    } else {
        &[b"rXYZ", b"gXYZ", b"bXYZ", b"rTRC", b"gTRC", b"bTRC"]
    };
    let mut icc = vec![0u8; 128];
    icc[..4].copy_from_slice(&(len as u32).to_be_bytes());
    icc[8] = 2;
    icc[12..16].copy_from_slice(b"mntr");
    icc[16..20].copy_from_slice(space);
    icc[20..24].copy_from_slice(b"XYZ ");
    icc[36..40].copy_from_slice(b"acsp");
    icc.extend((names.len() as u32).to_be_bytes());
    let data = 132 + 12 * names.len() as u32;
    for n in names {
        let (at, size) = if n.ends_with(b"XYZ") {
            (0, 20u32)
        } else {
            (20, 12)
        };
        icc.extend(*n);
        icc.extend((data + at).to_be_bytes());
        icc.extend(size.to_be_bytes());
    }
    icc.extend(b"XYZ \0\0\0\0\0\0\x80\0\0\0\x80\0\0\0\x80\0");
    icc.extend(b"curv\0\0\0\0\0\0\0\0");
    assert!(icc.len() <= len);
    icc.resize(len, 0);
    icc
}

/// The ICC profile as JPEG XL codes it: a byte stream, entropy coded with
/// contexts from the previous two bytes. Sampled tone curves, most of the
/// common sRGB profile, are predicted where that makes it smaller.
pub(super) fn write_icc(w: &mut Bits, icc: &[u8]) {
    let plain = coded(&stream(icc, &[]));
    let curves = curves(icc);
    if !curves.is_empty() {
        let predicted = stream(icc, &curves);
        // libjxl refuses a stream 64 KB longer than its profile.
        let fits = predicted.len() <= icc.len() + (1 << 16);
        let predicted = coded(&predicted);
        if fits && predicted.len() < plain.len() {
            return w.append(&predicted);
        }
    }
    w.append(&plain);
}

/// Where the values of the sampled curves lie in a profile that
/// [`describes`] an image: start and length in bytes, in order, apart.
fn curves(icc: &[u8]) -> Vec<(usize, usize)> {
    let u32_at = |p: usize| -> Option<usize> {
        let b = icc.get(p..p.checked_add(4)?)?;
        Some(u32::from_be_bytes(b.try_into().ok()?) as usize)
    };
    let mut found: Vec<(usize, usize)> = (0..u32_at(128).unwrap_or(0))
        .map_while(|t| u32_at(132 + 12 * t + 4))
        .filter(|&at| at >= 128 && icc.get(at..at + 4) == Some(b"curv"))
        .filter_map(|at| Some((at + 12, u32_at(at + 8)?.checked_mul(2)?)))
        // Fewer values do not pay for the command.
        .filter(|&(at, n)| n >= 32 && n <= icc.len() - at)
        .collect();
    found.sort_unstable();
    let mut end = 0;
    found.retain(|&(at, n)| {
        let apart = at >= end;
        if apart {
            end = at + n;
        }
        apart
    });
    found
}

/// The byte stream for a profile: its size, commands to rebuild it, and
/// their data. The header is relative to the expected one, the values of
/// `curves` to a straight line through the two before, the rest copied.
fn stream(icc: &[u8], curves: &[(usize, usize)]) -> Vec<u8> {
    fn varint(out: &mut Vec<u8>, mut v: usize) {
        while v >= 128 {
            out.push((v as u8 & 127) | 128);
            v >>= 7;
        }
        out.push(v as u8);
    }
    let size = icc.len();
    let head = &icc[..size.min(128)];
    let mut commands = Vec::new();
    let mut data: Vec<u8> = (head.iter().enumerate())
        .map(|(i, &b)| b.wrapping_sub(icc_header_prediction(i, size as u32, head)))
        .collect();
    if size > 128 {
        varint(&mut commands, 0); // no tag list
    }
    let mut from = 128;
    for &(at, n) in curves.iter().chain(&[(size, 0)]) {
        if at > from {
            commands.push(1); // copy
            varint(&mut commands, at - from);
            data.extend_from_slice(&icc[from..at]);
        }
        if n > 0 {
            commands.push(4); // predict
            commands.push(1 | 1 << 2); // 16-bit values, from two before
            varint(&mut commands, n);
            let value = |p: usize| u16::from_be_bytes([icc[p], icc[p + 1]]);
            let diff = |p: usize| {
                let line = value(p - 2).wrapping_mul(2).wrapping_sub(value(p - 4));
                // Byte by byte: nothing is borrowed from the high one.
                let (v, line) = (value(p).to_be_bytes(), line.to_be_bytes());
                [v[0].wrapping_sub(line[0]), v[1].wrapping_sub(line[1])]
            };
            // All the high bytes, then all the low ones.
            for k in 0..2 {
                data.extend((at..at + n).step_by(2).map(|p| diff(p)[k]));
            }
        }
        from = at + n;
    }
    let mut stream = Vec::with_capacity(size + 32);
    varint(&mut stream, size);
    varint(&mut stream, commands.len());
    stream.extend(commands);
    stream.extend(data);
    stream
}

/// A profile's byte stream, entropy coded.
fn coded(stream: &[u8]) -> Bits {
    let class = |b: u8| -> (u32, u32) {
        let p1 = match b {
            b'a'..=b'z' | b'A'..=b'Z' => 0,
            b'0'..=b'9' | b'.' | b',' => 1,
            0..=1 => 2 + b as u32,
            2..=15 => 4,
            241..=254 => 5,
            255 => 6,
            _ => 7,
        };
        let p2 = match b {
            b'a'..=b'z' | b'A'..=b'Z' => 0,
            b'0'..=b'9' | b'.' | b',' => 1,
            0..=15 => 2,
            241..=255 => 3,
            _ => 4,
        };
        (p1, p2)
    };
    let mut tokens = Tokens::with_capacity(stream.len());
    for (i, &b) in stream.iter().enumerate() {
        let ctx = if i <= 128 {
            0
        } else {
            1 + class(stream[i - 1]).0 + 8 * class(stream[i - 2]).1
        };
        tokens.push((ctx, b as u32));
    }
    let mut w = Bits::default();
    w.u64(stream.len() as u64);
    let mut hists = vec![vec![0u32; FINE_TOKENS]; 41];
    for &(c, v) in &tokens {
        hists[c as usize][FINE.of(v).0] += 1;
    }
    if stream.len() >= 1 << 16 {
        // libjxl refuses a profile that takes less than 1/256 of its bytes
        // up to any multiple of 64 KB, so no symbol may cost next to
        // nothing: another one takes a share of a code that has just one.
        for h in &mut hists {
            let total: u32 = h.iter().sum();
            let top = (0..h.len()).max_by_key(|&i| h[i]).unwrap_or(0);
            if total > 0 && h[top] > total - total / 32 {
                h[if top == 0 { 1 } else { 0 }] += total / 32 + 1;
            }
        }
    }
    let code = write_histograms_of(&mut w, hists);
    code.put_all(&mut w, tokens.iter().copied());
    w
}

/// The value JPEG XL predicts for byte `i` of an ICC header.
fn icc_header_prediction(i: usize, size: u32, h: &[u8]) -> u8 {
    match i {
        0..=3 => size.to_be_bytes()[i],
        8 => 4,
        12..=23 => b"mntrRGB XYZ "[i - 12],
        36..=39 => b"acsp"[i - 36],
        41 | 42 if h[40] == b'A' => b'P',
        43 if h[40] == b'A' => b'L',
        41 if h[40] == b'M' => b'S',
        42 if h[40] == b'M' => b'F',
        43 if h[40] == b'M' => b'T',
        42 if h[40] == b'S' && h[41] == b'G' => b'I',
        43 if h[40] == b'S' && h[41] == b'G' => b' ',
        42 if h[40] == b'S' && h[41] == b'U' => b'N',
        43 if h[40] == b'S' && h[41] == b'U' => b'W',
        70 => 246,
        71 => 214,
        73 => 1,
        78 => 211,
        79 => 45,
        80..=83 => h[4 + i - 80],
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rebuilds a profile from its byte stream, as a decoder does.
    fn rebuild(stream: &[u8]) -> Vec<u8> {
        fn varint(s: &mut &[u8]) -> usize {
            let (mut v, mut shift) = (0, 0);
            loop {
                let b = s[0] as usize;
                *s = &s[1..];
                v |= (b & 127) << shift;
                shift += 7;
                if b < 128 {
                    return v;
                }
            }
        }
        let mut s = stream;
        let size = varint(&mut s);
        let n = varint(&mut s);
        let (mut commands, mut data) = s.split_at(n);
        let mut out: Vec<u8> = Vec::new();
        for i in 0..size.min(128) {
            let guess = icc_header_prediction(i, size as u32, &[&out[..], &[0; 128]].concat());
            out.push(data[i].wrapping_add(guess));
        }
        data = &data[size.min(128)..];
        if size > 128 {
            assert_eq!(varint(&mut commands), 0);
        }
        while !commands.is_empty() {
            let command = varint(&mut commands);
            if command == 4 {
                assert_eq!(varint(&mut commands), 5);
            }
            let n = varint(&mut commands);
            let (part, rest) = data.split_at(n);
            data = rest;
            if command == 1 {
                out.extend(part);
                continue;
            }
            assert_eq!(command, 4);
            for i in 0..n / 2 {
                let at = |back: usize| {
                    let p = out.len() - back;
                    u16::from_be_bytes([out[p], out[p + 1]])
                };
                let line = at(2).wrapping_mul(2).wrapping_sub(at(4)).to_be_bytes();
                out.push(part[i].wrapping_add(line[0]));
                out.push(part[n / 2 + i].wrapping_add(line[1]));
            }
        }
        assert!(data.is_empty() && out.len() == size);
        out
    }

    #[test]
    fn sampled_curves_are_predicted() {
        // The test profile with its curves replaced by one of 1024 values,
        // smooth or noise, for all three; or by three.
        let profile = |value: fn(u32) -> u16, at: [u32; 3]| {
            let mut p = test_profile(b"RGB ", 300);
            for (t, at) in at.iter().enumerate() {
                let e = 132 + 12 * (3 + t);
                p[e + 4..e + 8].copy_from_slice(&at.to_be_bytes());
                p[e + 8..e + 12].copy_from_slice(&(12 + 2048u32).to_be_bytes());
            }
            for _ in 0..3 {
                p.extend(b"curv\0\0\0\0\0\0\x04\0");
                p.extend((0..1024).flat_map(|i| value(i).to_be_bytes()));
            }
            let len = p.len() as u32;
            p[..4].copy_from_slice(&len.to_be_bytes());
            p
        };
        let smooth = |i: u32| (i * i / 16) as u16;
        let noise = |i: u32| (i.wrapping_mul(2654435761) >> 9) as u16;
        for (value, at, found) in [
            (smooth as fn(u32) -> u16, [300; 3], 1),
            (smooth, [300, 2360, 4420], 3),
            (noise, [300, 2360, 4420], 3),
        ] {
            let icc = profile(value, at);
            assert!(describes(&icc, 3));
            let curves = curves(&icc);
            assert_eq!(curves.len(), found);
            for c in [&curves[..], &[]] {
                assert_eq!(rebuild(&stream(&icc, c)), icc);
            }
            let mut w = Bits::default();
            write_icc(&mut w, &icc);
            let plain = coded(&stream(&icc, &[])).len();
            assert!(w.len() <= plain);
            if value(1) == smooth(1) {
                // With one curve found, the other two are copied.
                assert!(w.len() * 10 < plain * if found == 3 { 5 } else { 9 });
            }
        }
        // The first says it goes on into the second.
        let mut overlapping = profile(smooth, [300, 2360, 4420]);
        overlapping[308..312].copy_from_slice(&1100u32.to_be_bytes());
        assert_eq!(curves(&overlapping), [(312, 2200), (4432, 2048)]);
        let made = stream(&overlapping, &curves(&overlapping));
        assert_eq!(rebuild(&made), overlapping);
        for len in [0, 5, 128, 129, 300] {
            let icc = vec![7; len];
            assert_eq!(rebuild(&stream(&icc, &curves(&icc))), icc);
        }
    }

    #[test]
    fn large_profiles_stay_within_what_decoders_accept() {
        // libjxl refuses a profile that takes less than 1/256 of its bytes,
        // or whose stream is 64 KB longer than it.
        let mut line = test_profile(b"RGB ", 300);
        for t in 0..3 {
            let e = 132 + 12 * (3 + t);
            line[e + 4..e + 8].copy_from_slice(&300u32.to_be_bytes());
            line[e + 8..e + 12].copy_from_slice(&(12 + 131070u32).to_be_bytes());
        }
        line.extend(b"curv\0\0\0\0\0\0\xFF\xFF");
        line.extend((0..65535u16).flat_map(|i| i.to_be_bytes()));
        let len = line.len() as u32;
        line[..4].copy_from_slice(&len.to_be_bytes());
        assert_eq!(curves(&line).len(), 1);
        for icc in [line, test_profile(b"RGB ", 600_000)] {
            assert!(describes(&icc, 3));
            let mut w = Bits::default();
            write_icc(&mut w, &icc);
            assert!(w.len() / 8 > icc.len() / 256, "{} bits", w.len());
            assert!(w.len() / 8 < icc.len() / 64, "{} bits", w.len());
        }
    }

    #[test]
    fn a_profile_has_to_describe_the_image() {
        for (space, channels) in [(b"RGB ", 3), (b"GRAY", 1)] {
            let good = test_profile(space, 300);
            assert!(describes(&good, channels));
            assert!(!describes(&good, 4 - channels), "for the other kind");
            let tags = good[131] as usize;
            let change = |at: usize, v: u8| {
                let mut p = good.clone();
                p[at] = v;
                describes(&p, channels)
            };
            assert!(!change(3, 0), "size");
            assert!(!change(36, 0), "signature");
            assert!(!change(8, 5), "version");
            assert!(change(8, 4));
            assert!(!change(12, b'x'), "class");
            assert!(!change(16, b'x'), "color space");
            assert!(!change(20, b'x'), "connection space");
            assert!(!change(128, 0xFF), "tag count past the end");
            assert!(!change(131, tags as u8 - 1), "a tag missing");
            for t in 0..tags {
                let entry = 132 + 12 * t;
                assert!(!change(entry, b'x'), "a tag missing");
                assert!(!change(entry + 6, 0xFF), "offset past the end");
                assert!(!change(entry + 11, 11), "cut short");
            }
            let data = 132 + 12 * tags;
            assert!(!change(data + 20, 0), "curve of another type");
            assert!(!change(data + 20 + 10, 0xFF), "more values than there are");
            for n in 0..good.len() {
                assert!(!describes(&good[..n], channels));
            }
        }
        // Primaries and curves do not make a printer profile, and connect
        // to XYZ only; for grayscale both are fine.
        for (space, channels) in [(b"RGB ", 3), (b"GRAY", 1)] {
            for (at, name) in [(12, b"prtr"), (20, b"Lab ")] {
                let mut p = test_profile(space, 300);
                p[at..at + 4].copy_from_slice(name);
                assert_eq!(describes(&p, channels), channels == 1);
            }
        }
    }

    #[test]
    fn a_lookup_table_has_to_be_whole_and_go_both_ways() {
        let mut table = b"mft2\0\0\0\0\x03\x03\x02\0".to_vec();
        table.resize(48, 0);
        table.extend([0, 2, 0, 2]);
        table.resize(52 + 2 * (2 * 3 + 8 * 3 + 2 * 3), 0);
        // The test profile, with tags of it replaced by `names`.
        let profile = |class: &[u8; 4], names: &[&[u8; 4]], table: &[u8]| {
            let mut p = test_profile(b"RGB ", 300);
            p[12..16].copy_from_slice(class);
            for (t, name) in names.iter().enumerate() {
                let e = 132 + 12 * t;
                p[e..e + 4].copy_from_slice(*name);
                p[e + 4..e + 8].copy_from_slice(&300u32.to_be_bytes());
                p[e + 8..e + 12].copy_from_slice(&(table.len() as u32).to_be_bytes());
            }
            p.extend(table);
            let len = p.len() as u32;
            p[..4].copy_from_slice(&len.to_be_bytes());
            p
        };
        let ok =
            |class, names: &[&[u8; 4]], table: &[u8]| describes(&profile(class, names, table), 3);
        for class in [b"mntr", b"prtr", b"spac"] {
            assert!(ok(class, &[b"A2B0", b"B2A0"], &table));
            assert!(!ok(class, &[b"A2B0"], &table));
        }
        // One way only, beside primaries and curves: those are used.
        let mut p = test_profile(b"RGB ", 312);
        p.splice(204..204, [&b"A2B0"[..], &[0, 0, 1, 0, 0, 0, 0, 4]].concat());
        p.truncate(312);
        p[131] = 7;
        for t in 0..6 {
            p[132 + 12 * t + 7] += 12; // the table of tags grew
        }
        assert!(describes(&p, 3));
        assert!(ok(b"scnr", &[b"A2B0"], &table));
        // A tag that is not needed still has to lie inside the profile.
        let mut p = profile(b"scnr", &[b"A2B0"], &table);
        p[132 + 12 + 4] = 0xFF;
        assert!(!describes(&p, 3));
        // The other way has to be a table too.
        let mut p = profile(b"mntr", &[b"A2B0", b"B2A0"], &table);
        p[132 + 12 + 4..132 + 12 + 8].copy_from_slice(&132u32.to_be_bytes());
        assert!(!describes(&p, 3));
        assert!(!ok(b"link", &[b"A2B0", b"B2A0"], &table));
        assert!(!ok(b"scnr", &[b"A2B0"], &table[..table.len() - 1]));
        table[..4].copy_from_slice(b"mft1");
        assert!(!ok(b"scnr", &[b"A2B0"], &table));
        table.resize(48 + 768 + 24 + 768, 0);
        assert!(ok(b"scnr", &[b"A2B0"], &table));
        table[8] = 4;
        assert!(!ok(b"scnr", &[b"A2B0"], &table), "from four channels");
    }
}
