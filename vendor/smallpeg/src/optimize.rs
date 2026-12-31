//! Lossless re-optimization of existing JPEG files (clean-room from ITU
//! T.81): the entropy layer of a baseline or progressive JPEG is decoded
//! back to its quantized DCT
//! coefficients, and those exact coefficients are re-encoded through this
//! crate's optimized-Huffman baseline and scan-optimized progressive
//! emitters, keeping whichever is smaller. Decoded pixels are bit-identical
//! because everything the decoder derives pixels from is preserved:
//! the coefficients of every block with visible pixels, sampling factors
//! and component ids exactly, and the APPn/COM/DQT segments byte-for-byte.
//! (Blocks that only fill up the last MCUs are replaced by cheaper ones.) DQT and the APPn/COM segments
//! that came before the frame header are re-emitted after SOI; later
//! APPn/COM segments keep their side of the frame header and of the first
//! scan (see [`Placed`]), since readers treat those differently.
//!
//! This is an entropy decoder only (Huffman coding and the scan structure);
//! there is no IDCT, upsampling or color conversion here. The pixel
//! decoders (`decode_jpeg`, `decode_cmyk`, in `decode` and `cmyk`) build on
//! this parser. It parses hostile input, so every read is bounds-checked
//! and every failure returns an [`Error`].

use crate::ceil_div;
use crate::component::{Component, flatten_padding, interleave_order};
use crate::error::{Error, check_start};
use crate::huffman::{BitWriter, HuffTable, build_huff_table, emit_dht};
use crate::mpf::append_tail;
use crate::progressive::encode_progressive_scans;
use crate::symbols::{for_each_symbol, symbol_stats};
use std::cell::OnceCell;
use std::rc::Rc;

/// Cap on total allocated coefficient blocks (~1 GiB of coefficients),
/// so a forged SOF header cannot demand an absurd allocation.
const MAX_TOTAL_BLOCKS: usize = 1 << 23;

/// Losslessly re-optimize a JPEG: same pixels, usually fewer bytes.
///
/// Metadata is kept, and so is anything after the end of the image, such
/// as the HDR gain map or video some phones append (an MPF index of such
/// images is corrected for the new length). To drop both, pass the result
/// to [`strip_metadata`](crate::strip_metadata).
///
/// Returns the re-encoded file, or an [`Error`] for anything that cannot be
/// safely round-tripped: arithmetic-coded or hierarchical files, 12-bit
/// precision, files whose restart cadence contradicts their DRI header
/// (some encoders emit these in progressive mode; standard decoders flag
/// them as corrupt data and resynchronize), progressive files that stop
/// before the last scans (decoders may smooth those), files with more
/// than 10 blocks per MCU over all components, files without a
/// quantization table for one of the components, or malformed input. The
/// result is not guaranteed to be smaller than the input — callers should
/// keep whichever is smaller.
pub fn optimize_jpeg(data: &[u8]) -> Result<Vec<u8>, Error> {
    optimize_jpeg_with(data, &Limits::default())
}

/// [`optimize_jpeg`] with caller-chosen [`Limits`];
/// [`Error::TooLarge`] when the input exceeds them.
pub fn optimize_jpeg_with(data: &[u8], limits: &Limits) -> Result<Vec<u8>, Error> {
    Ok(reencode(data, parse_to_recode(data, limits)?, true))
}

/// Like [`optimize_jpeg`], but the output is always a baseline sequential
/// JPEG (single interleaved scan, optimized Huffman tables) — for targets
/// that cannot take progressive files, such as PDF embedding. A
/// progressive input is converted to baseline; that too is lossless, since
/// the quantized coefficients are preserved exactly.
///
/// One exception: baseline has no 16-bit quantization tables, which some
/// encoders write at very low quality. A file with one comes out the same
/// but marked extended sequential (SOF1), as it has to be; common decoders
/// read that too.
///
/// Stable API, like `Encoder::progressive`.
pub fn optimize_jpeg_baseline(data: &[u8]) -> Result<Vec<u8>, Error> {
    optimize_jpeg_baseline_with(data, &Limits::default())
}

/// [`optimize_jpeg_baseline`] with caller-chosen [`Limits`];
/// [`Error::TooLarge`] when the input exceeds them.
pub fn optimize_jpeg_baseline_with(data: &[u8], limits: &Limits) -> Result<Vec<u8>, Error> {
    Ok(reencode(data, parse_to_recode(data, limits)?, false))
}

/// Resource limits for the functions that take untrusted JPEG bytes
/// ([`decode_jpeg_with`](crate::decode_jpeg_with),
/// [`decode_cmyk_with`](crate::decode_cmyk_with), [`optimize_jpeg_with`],
/// [`optimize_jpeg_baseline_with`],
/// [`upright_jpeg_with`](crate::upright_jpeg_with)). Input beyond a limit is refused with
/// [`Error::TooLarge`] before anything is allocated for it.
///
/// Memory is decided by the frame header, not the file size: a file of a few hundred
/// bytes can declare a frame of hundreds of millions of pixels, and
/// decoding it to pixels costs little more than the output: 3 bytes per
/// pixel for color and 4 for CMYK, 0.3 GB and 0.4 GB for a 100-megapixel
/// frame. (On top come the few rows being
/// worked on, and up to about 28 KB per scan, which counts only with
/// `max_scans` raised far.) Re-coding ([`optimize_jpeg_with`],
/// [`upright_jpeg_with`](crate::upright_jpeg_with)) also depends on the
/// content and can take more: about 22 bytes per pixel for color and 29
/// for CMYK, result included, measured on noise at quality 100 without
/// chroma subsampling, and up to the size of the result more with the
/// `parallel` feature. The defaults bound the pixel count; callers that
/// know their budget should set `max_pixels` to it (and can check
/// [`jpeg_info`] first).
///
/// ```
/// let limits = smallpeg::Limits::default();
/// assert_eq!((limits.max_pixels, limits.max_scans), (100_000_000, 128));
/// // Opt out of the pixel limit (the built-in block cap still applies):
/// let big = smallpeg::Limits::default().max_pixels(u64::MAX);
/// # assert_eq!(big.max_pixels, u64::MAX);
/// ```
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Maximum `width * height` of the frame. Default 100,000,000. Above
    /// any setting, a built-in cap of 2^23 coefficient blocks (1 GiB of
    /// coefficients, about 537 million pixels of one component) applies.
    pub max_pixels: u64,
    /// Maximum number of scans. Each scan visits every block of its
    /// components however few bytes it has, so this bounds the work a
    /// small file can ask for. Progressive scans must also follow the
    /// successive-approximation order, which codes each coefficient in at
    /// most 14 scans, so decoding a frame costs at most a few times what
    /// its pixel count suggests (as memory does, time follows the frame
    /// size; `max_pixels` bounds both). Decoding to pixels also keeps up to
    /// about 28 KB for each scan until it is done, so a limit in the
    /// thousands lets a file of many small scans take many times its own
    /// size. Default 128; real files use about 10 at most.
    pub max_scans: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_pixels: 100_000_000,
            max_scans: 128,
        }
    }
}

impl Limits {
    /// Set [`max_pixels`](Limits::max_pixels).
    pub fn max_pixels(mut self, n: u64) -> Self {
        self.max_pixels = n;
        self
    }

    /// Set [`max_scans`](Limits::max_scans).
    pub fn max_scans(mut self, n: u32) -> Self {
        self.max_scans = n;
        self
    }
}

/// Frame-header facts of a JPEG, read without decoding; see [`jpeg_info`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct JpegInfo {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Number of components: 1 (gray), 3 (YCbCr or RGB) or 4 (CMYK/YCCK).
    pub components: u8,
    /// Progressive (SOF2) rather than baseline/extended sequential.
    pub progressive: bool,
    /// EXIF orientation, 1..=8 (1 when there is no valid EXIF tag): how
    /// the stored pixels must be turned for display, e.g. 6 for a phone
    /// photo taken upright. The decoders return pixels as stored; see
    /// [`apply_orientation`](crate::apply_orientation).
    pub orientation: u8,
}

/// Read a JPEG's frame header without decoding anything: walks the
/// marker segments up to the SOF, and on to the first scan if the EXIF
/// orientation has not come by then.
///
/// Meant as a cheap probe before [`decode_jpeg`](crate::decode_jpeg),
/// [`decode_cmyk`](crate::decode_cmyk) or [`optimize_jpeg`] on untrusted
/// input, e.g. to check the dimensions against a size budget. Returns an
/// [`Error`] when no frame header this crate can decode (8-bit baseline,
/// extended sequential or progressive Huffman) comes before the first
/// scan, or when that header is malformed. `Ok` does not promise that
/// the rest of the file decodes.
pub fn jpeg_info(data: &[u8]) -> Result<JpegInfo, Error> {
    check_start(data)?;
    let mut pos = 2usize;
    let mut orientation = None;
    let frame = loop {
        let (marker, after) = next_marker(data, pos).ok_or(Error::Damaged)?;
        match marker {
            0x01 | 0xD0..=0xD7 => {
                pos = after;
                continue;
            }
            // SOI, EOI, or a scan before any frame.
            0xD8..=0xDA => return Err(Error::Damaged),
            // Another frame type, 0xF7 that of JPEG-LS.
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF | 0xF7 => {
                return Err(Error::Unsupported);
            }
            _ => {}
        }
        if after + 2 > data.len() {
            return Err(Error::Damaged);
        }
        let seg_len = u16::from_be_bytes([data[after], data[after + 1]]) as usize;
        if seg_len < 2 || after + seg_len > data.len() {
            return Err(Error::Damaged);
        }
        if (0xC0..=0xC2).contains(&marker) {
            let f = parse_sof(&data[after + 2..after + seg_len])?;
            pos = after + seg_len;
            break JpegInfo {
                width: f.width as u32,
                height: f.height as u32,
                components: f.comps.len() as u8,
                progressive: marker == 0xC2,
                orientation: 1,
            };
        }
        if marker == 0xE1 && orientation.is_none() {
            orientation = crate::meta::exif_orientation(&data[after + 2..after + seg_len]);
        }
        pos = after + seg_len;
    };
    Ok(JpegInfo {
        orientation: orientation
            .or_else(|| orientation_before_scan(data, pos))
            .unwrap_or(1),
        ..frame
    })
}

/// The first EXIF orientation from `pos`, just after the frame header, to
/// the first scan: viewers apply it as they do an earlier one. The frame is
/// known by then, so damage or the end of the data only ends the search.
fn orientation_before_scan(data: &[u8], mut pos: usize) -> Option<u8> {
    loop {
        let (marker, after) = next_marker(data, pos)?;
        match marker {
            0x01 | 0xD0..=0xD7 => {
                pos = after;
                continue;
            }
            0xD8..=0xDA => return None,
            _ => {}
        }
        let len = u16::from_be_bytes(data.get(after..after + 2)?.try_into().ok()?) as usize;
        let payload = data.get(after + 2..after + len)?;
        if marker == 0xE1
            && let Some(o) = crate::meta::exif_orientation(payload)
        {
            return Some(o);
        }
        pos = after + len;
    }
}

/// A validated SOF payload.
struct Sof {
    width: u16,
    height: u16,
    /// (id, h, v, tq) per component, in frame order.
    comps: Vec<(u8, usize, usize, u8)>,
}

fn parse_sof(payload: &[u8]) -> Result<Sof, Error> {
    if payload.len() < 6 {
        return Err(Error::Damaged);
    }
    let precision = payload[0];
    let height = u16::from_be_bytes([payload[1], payload[2]]);
    let width = u16::from_be_bytes([payload[3], payload[4]]);
    let n = payload[5] as usize;
    // A height of 0 is allowed: a DNL marker after the first scan gives it.
    if precision != 8 || height == 0 || n > 4 {
        return Err(Error::Unsupported);
    }
    if width == 0 || n == 0 || payload.len() != 6 + 3 * n {
        return Err(Error::Damaged);
    }
    let mut comps = Vec::with_capacity(n);
    for i in 0..n {
        let id = payload[6 + 3 * i];
        let hv = payload[7 + 3 * i];
        let (h, v) = ((hv >> 4) as usize, (hv & 0x0F) as usize);
        let tq = payload[8 + 3 * i];
        if !(1..=4).contains(&h) || !(1..=4).contains(&v) || tq > 3 {
            return Err(Error::Damaged);
        }
        comps.push((id, h, v, tq));
    }
    Ok(Sof {
        width,
        height,
        comps,
    })
}

// ---------------------------------------------------------------- parsing

pub(crate) struct FComp {
    pub(crate) h: usize,
    pub(crate) v: usize,
    pub(crate) tq: u8,
    /// Padded block grid (interleaved-MCU coverage), row stride `bw`.
    pub(crate) bw: usize,
    /// Actual data-unit grid (non-interleaved coverage).
    pub(crate) aw: usize,
    pub(crate) ah: usize,
    pub(crate) blocks: Vec<[i16; 64]>,
}

pub(crate) struct Parsed {
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) comps: Vec<FComp>,
    /// Byte ranges of APPn/COM segments, in original order (marker included).
    pub(crate) meta: Vec<core::ops::Range<usize>>,
    /// Byte ranges of DQT segments (marker included).
    pub(crate) dqt: Vec<core::ops::Range<usize>>,
    /// Offset of the SOF marker.
    pub(crate) frame_at: usize,
    /// Offset of the first SOS marker.
    pub(crate) scan_at: usize,
    /// Offset just past EOI.
    pub(crate) end: usize,
    /// Every coefficient was coded to its last bit. A progressive file may
    /// leave some out, and decoders may then smooth what they show.
    pub(crate) complete: bool,
    /// MCU columns and rows.
    pub(crate) mcu_w: usize,
    pub(crate) mcu_h: usize,
    /// Quantization tables by destination, in zigzag order as stored
    /// (`None` where no DQT defined one). Re-encoding copies
    /// the DQT bytes verbatim.
    pub(crate) qts: [Option<[u16; 64]>; 4],
    /// Transform byte of the last Adobe APP14 segment before the first
    /// scan, if there is one. Mainstream decoders settle how the
    /// components are coded there; a later segment changes nothing.
    pub(crate) adobe: Option<u8>,
    /// A JFIF APP0 segment with all its 14 bytes of fields comes before
    /// the first scan.
    pub(crate) jfif: bool,
    /// Frame component ids, in frame order.
    pub(crate) ids: Vec<u8>,
}

/// Bits resolved by a single table lookup in `BitReader::huff`; longer
/// codes fall back to the canonical-code walk.
const LOOKAHEAD: u32 = 9;

/// The same for an AC code together with the value bits after it.
const AC_LOOKAHEAD: u32 = 10;

#[derive(Clone)]
struct DecHuff {
    values: Vec<u8>,
    mincode: [i32; 17],
    maxcode: [i32; 17],
    valptr: [i32; 17],
    /// Indexed by the next LOOKAHEAD bits: `(length << 8) | value` for
    /// codes up to LOOKAHEAD bits long, 0 when the code is longer.
    lut: Box<[u16; 1 << LOOKAHEAD]>,
    /// For AC tables, indexed by the next AC_LOOKAHEAD bits: `(value << 16)
    /// | (run << 8) | bits` where they hold a code and its value, else 0.
    /// Made when first used: a file can define any number of tables.
    ac_lut: OnceCell<Box<[i32; 1 << AC_LOOKAHEAD]>>,
}

impl DecHuff {
    fn build(counts: &[u8], values: &[u8]) -> Option<DecHuff> {
        let mut mincode = [0i32; 17];
        let mut maxcode = [-1i32; 17];
        let mut valptr = [0i32; 17];
        let mut code = 0i32;
        let mut k = 0i32;
        for l in 1..=16 {
            let n = counts[l - 1] as i32;
            if n > 0 {
                valptr[l] = k;
                mincode[l] = code;
                code += n;
                maxcode[l] = code - 1;
                k += n;
                // Canonical codes of length l must fit in l bits.
                if code > (1 << l) {
                    return None;
                }
            }
            code <<= 1;
        }
        if k as usize != values.len() {
            return None;
        }
        let mut lut = Box::new([0u16; 1 << LOOKAHEAD]);
        for l in 1..=LOOKAHEAD as usize {
            for code in mincode[l]..=maxcode[l] {
                let v = values[(valptr[l] + code - mincode[l]) as usize];
                let shift = LOOKAHEAD as usize - l;
                let first = (code as usize) << shift;
                lut[first..first + (1 << shift)].fill(((l as u16) << 8) | v as u16);
            }
        }
        Some(DecHuff {
            values: values.to_vec(),
            mincode,
            maxcode,
            valptr,
            lut,
            ac_lut: OnceCell::new(),
        })
    }

    #[inline(never)]
    fn make_ac_lut(&self) -> Box<[i32; 1 << AC_LOOKAHEAD]> {
        let mut ac_lut = Box::new([0i32; 1 << AC_LOOKAHEAD]);
        for (i, out) in ac_lut.iter_mut().enumerate() {
            let e = self.lut[i >> (AC_LOOKAHEAD - LOOKAHEAD)] as u32;
            let (len, run, s) = (e >> 8, e >> 4 & 15, e & 15);
            let bits = len + s;
            if len > 0 && (1..=10).contains(&s) && bits <= AC_LOOKAHEAD {
                let v = (i as u32 >> (AC_LOOKAHEAD - bits)) & ((1 << s) - 1);
                *out = extend(v, s) << 16 | (run << 8 | bits) as i32;
            }
        }
        ac_lut
    }
}

#[derive(Clone, Copy)]
struct BitReader<'a> {
    d: &'a [u8],
    pos: usize,
    buf: u64,
    cnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(d: &'a [u8], pos: usize) -> BitReader<'a> {
        BitReader {
            d,
            pos,
            buf: 0,
            cnt: 0,
        }
    }

    /// Take in whole bytes until more than 56 bits wait, or the data ends.
    ///
    /// When this is called decides which damaged files are refused: a
    /// restart needs `pos` to have reached its marker.
    #[inline(always)]
    fn fill(&mut self) {
        if self.cnt <= 56
            && let Some(next) = self.d.get(self.pos..self.pos + 8)
        {
            let next = u64::from_be_bytes(next.try_into().unwrap());
            // Whether a byte is 0xFF: its complement is the zero byte.
            let ones = u64::MAX / 0xFF;
            if (!next).wrapping_sub(ones) & next & (ones << 7) == 0 {
                let n = (64 - self.cnt) / 8 * 8;
                // (Twice, as n may be 64.)
                self.buf = self.buf << (n - 1) << 1 | next >> (64 - n);
                self.cnt += n;
                self.pos += n as usize / 8;
                return;
            }
        }
        self.fill_bytes();
    }

    /// [`Self::fill`] as a call, for where it is seldom needed.
    #[inline(never)]
    fn fill_apart(&mut self) {
        self.fill();
    }

    /// [`Self::fill`] with an eye on stuffing, markers and the end.
    #[inline(never)]
    fn fill_bytes(&mut self) {
        while self.cnt <= 56 && self.pos < self.d.len() {
            let b = self.d[self.pos];
            if b == 0xFF {
                if self.pos + 1 < self.d.len() && self.d[self.pos + 1] == 0x00 {
                    self.pos += 2; // stuffed 0xFF data byte
                } else {
                    return; // a real marker: entropy data ends here
                }
            } else {
                self.pos += 1;
            }
            self.buf = (self.buf << 8) | b as u64;
            self.cnt += 8;
        }
    }

    fn bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if self.cnt < n {
            self.fill_apart();
            if self.cnt < n {
                return None;
            }
        }
        self.cnt -= n;
        Some(((self.buf >> self.cnt) & ((1u64 << n) - 1)) as u32)
    }

    fn bit(&mut self) -> Option<u32> {
        self.bits(1)
    }

    /// An AC code with its value, where `ac_lut` has them: (run, value).
    /// Otherwise nothing is consumed, and `huff` comes next.
    #[inline(always)]
    fn ac(&mut self, t: &DecHuff) -> Option<(usize, i16)> {
        if self.cnt < 16 {
            self.fill();
        }
        if self.cnt < AC_LOOKAHEAD {
            return None;
        }
        let next = (self.buf >> (self.cnt - AC_LOOKAHEAD)) as usize;
        let e = t.ac_lut.get_or_init(|| t.make_ac_lut())[next & ((1 << AC_LOOKAHEAD) - 1)];
        if e == 0 {
            return None;
        }
        self.cnt -= e as u32 & 0xFF;
        Some((e as usize >> 8 & 15, (e >> 16) as i16))
    }

    #[inline(always)]
    fn huff(&mut self, t: &DecHuff) -> Option<u8> {
        if self.cnt < 16 {
            self.fill();
        }
        if self.cnt >= LOOKAHEAD {
            let e = t.lut[((self.buf >> (self.cnt - LOOKAHEAD)) as usize) & ((1 << LOOKAHEAD) - 1)];
            if e != 0 {
                self.cnt -= (e >> 8) as u32;
                return Some(e as u8);
            }
        }
        self.huff_long(t)
    }

    /// [`Self::huff`] for a code `lut` does not have.
    #[inline(never)]
    fn huff_long(&mut self, t: &DecHuff) -> Option<u8> {
        let avail = self.cnt.min(16);
        if avail == 0 {
            return None;
        }
        // Left-justified peek of the next `avail` bits.
        let peek = (((self.buf >> (self.cnt - avail)) as u32) << (16 - avail)) & 0xFFFF;
        for l in 1..=avail {
            let code = (peek >> (16 - l)) as i32;
            if code <= t.maxcode[l as usize] {
                let idx = (t.valptr[l as usize] + code - t.mincode[l as usize]) as usize;
                let v = *t.values.get(idx)?;
                self.cnt -= l;
                return Some(v);
            }
        }
        None
    }

    /// Byte-align (discarding pad bits) and consume the expected RSTn.
    fn restart(&mut self, n: u8) -> Option<()> {
        self.buf = 0;
        self.cnt = 0;
        // Optional 0xFF fill bytes are legal before any marker.
        while self.pos + 1 < self.d.len()
            && self.d[self.pos] == 0xFF
            && self.d[self.pos + 1] == 0xFF
        {
            self.pos += 1;
        }
        if self.pos + 1 < self.d.len()
            && self.d[self.pos] == 0xFF
            && self.d[self.pos + 1] == 0xD0 + n
        {
            self.pos += 2;
            Some(())
        } else {
            None
        }
    }
}

/// `extend` from T.81 F.2.2.1: map `t` received magnitude bits to a value.
fn extend(v: u32, t: u32) -> i32 {
    if (v as i32) < (1 << (t - 1)) {
        v as i32 - (1 << t) + 1
    } else {
        v as i32
    }
}

/// Find the next marker at or after `pos`, skipping fill bytes and any
/// stray non-marker bytes (T.81 allows fill; decoders tolerate junk).
pub(crate) fn next_marker(d: &[u8], mut pos: usize) -> Option<(u8, usize)> {
    while pos + 1 < d.len() {
        if d[pos] == 0xFF {
            let b = d[pos + 1];
            if b == 0x00 || b == 0xFF {
                pos += if b == 0x00 { 2 } else { 1 };
                continue;
            }
            return Some((b, pos + 2));
        }
        pos += 1;
    }
    None
}

struct ScanComp {
    ci: usize,
    dc: usize, // DC table dest
    ac: usize, // AC table dest
}

/// Parse a JPEG and entropy-decode every scan into quantized coefficients.
pub(crate) fn parse_and_decode(data: &[u8], limits: &Limits) -> Result<Parsed, Error> {
    parse(data, limits, None)
}

/// Parse a JPEG for the pixel decoder, leaving its scans to be decoded:
/// each is ready to go through the frame, and the components' `blocks`
/// have room for one MCU row. What [`parse_and_decode`] checks in the
/// coefficients is left to the caller: [`Scan::mcu_row`], [`Scan::end`]
/// and [`in_range`].
pub(crate) fn parse_scans<'a>(
    data: &'a [u8],
    limits: &Limits,
) -> Result<(Parsed, Vec<Scan<'a>>), Error> {
    let mut scans = Vec::new();
    let p = parse(data, limits, Some(&mut scans))?;
    Ok((p, scans))
}

/// The two above: with `later`, scans go there instead of being decoded.
fn parse<'a>(
    data: &'a [u8],
    limits: &Limits,
    mut later: Option<&mut Vec<Scan<'a>>>,
) -> Result<Parsed, Error> {
    check_start(data)?;
    let mut pos = 2usize;
    let mut meta: Vec<core::ops::Range<usize>> = Vec::new();
    let mut dqt: Vec<core::ops::Range<usize>> = Vec::new();
    let mut dc_tables: Tables = [None, None, None, None];
    let mut ac_tables: Tables = [None, None, None, None];
    let mut frame: Option<(bool, u16, u16)> = None; // (progressive, w, h)
    let mut frame_at = 0usize;
    let mut scan_at = 0usize;
    let mut comps: Vec<FComp> = Vec::new();
    let mut comp_ids: Vec<u8> = Vec::new();
    let (mut mcu_w, mut mcu_h) = (0usize, 0usize);
    let mut restart_interval = 0usize;
    let mut seen_scan = false;
    let mut scans = 0u32;
    // Progressive state per component and coefficient: the Al of the last
    // scan that coded it, or -1 before its first scan.
    let mut approx: Vec<[i8; 64]> = Vec::new();
    let mut qts: [Option<[u16; 64]>; 4] = [None; 4];
    let mut adobe: Option<u8> = None;
    let mut jfif = false;

    let end = loop {
        let (marker, after) = next_marker(data, pos).ok_or(Error::Damaged)?;
        // Markers without a length field.
        match marker {
            0xD9 => break after, // EOI
            0xD8 => return Err(Error::Damaged),
            0x01 | 0xD0..=0xD7 => {
                pos = after;
                continue;
            }
            _ => {}
        }
        // Everything else carries a big-endian length that includes itself.
        if after + 2 > data.len() {
            return Err(Error::Damaged);
        }
        let seg_len = u16::from_be_bytes([data[after], data[after + 1]]) as usize;
        if seg_len < 2 || after + seg_len > data.len() {
            return Err(Error::Damaged);
        }
        let payload = &data[after + 2..after + seg_len];
        let seg_range = after - 2..after + seg_len;
        pos = after + seg_len;

        match marker {
            0xE0..=0xEF | 0xFE => {
                // APPn / COM. Adobe APP14: "Adobe", version (2), flags0
                // (2), flags1 (2), transform (1).
                if !seen_scan {
                    if marker == 0xEE && payload.len() >= 12 && payload.starts_with(b"Adobe") {
                        adobe = Some(payload[11]);
                    }
                    if marker == 0xE0 && payload.len() >= 14 && payload.starts_with(b"JFIF\0") {
                        jfif = true;
                    }
                }
                meta.push(seg_range);
            }
            0xDB => {
                // DQT: validate structure, then pass the bytes through.
                if seen_scan {
                    return Err(Error::Unsupported); // table change after a scan
                }
                let mut p = 0usize;
                while p < payload.len() {
                    let pq = payload[p] >> 4;
                    let n = match pq {
                        0 => 65,
                        1 => 129,
                        _ => return Err(Error::Damaged),
                    };
                    if p + n > payload.len() {
                        return Err(Error::Damaged);
                    }
                    let tq = (payload[p] & 0x0F) as usize;
                    if tq < 4 {
                        let mut t = [0u16; 64];
                        for (k, v) in t.iter_mut().enumerate() {
                            *v = if pq == 0 {
                                payload[p + 1 + k] as u16
                            } else {
                                u16::from_be_bytes([payload[p + 1 + 2 * k], payload[p + 2 + 2 * k]])
                            };
                        }
                        qts[tq] = Some(t);
                    }
                    p += n;
                }
                dqt.push(seg_range);
            }
            0xC4 => {
                // DHT: one or more tables.
                let mut p = 0usize;
                while p < payload.len() {
                    if p + 17 > payload.len() {
                        return Err(Error::Damaged);
                    }
                    let tc = payload[p] >> 4;
                    let th = (payload[p] & 0x0F) as usize;
                    if tc > 1 || th > 3 {
                        return Err(Error::Damaged);
                    }
                    let counts = &payload[p + 1..p + 17];
                    let total: usize = counts.iter().map(|&c| c as usize).sum();
                    if total > 256 || p + 17 + total > payload.len() {
                        return Err(Error::Damaged);
                    }
                    let t = DecHuff::build(counts, &payload[p + 17..p + 17 + total])
                        .ok_or(Error::Damaged)?;
                    if tc == 0 {
                        dc_tables[th] = Some(t.into());
                    } else {
                        ac_tables[th] = Some(t.into());
                    }
                    p += 17 + total;
                }
            }
            0xDD => {
                if payload.len() != 2 {
                    return Err(Error::Damaged);
                }
                restart_interval = u16::from_be_bytes([payload[0], payload[1]]) as usize;
            }
            0xC0..=0xC2 => {
                if frame.is_some() {
                    return Err(Error::Damaged);
                }
                let sof = parse_sof(payload)?;
                let (width, height, n) = (sof.width, sof.height, sof.comps.len());
                if width as u64 * height as u64 > limits.max_pixels {
                    return Err(Error::TooLarge);
                }
                let mut hmax = 1usize;
                let mut vmax = 1usize;
                let mut raw: Vec<(usize, usize, u8)> = Vec::new();
                let mut ids: Vec<u8> = Vec::new();
                for &(id, mut h, mut v, tq) in &sof.comps {
                    // Component ids sometimes encode the color space (e.g.
                    // 'R','G','B' signals RGB to mainstream decoders), and
                    // some decoders tell even 0, 1, 2 from 1, 2, 3 there, so
                    // they are written back as they are.
                    ids.push(id);
                    // A single-component frame is always coded
                    // non-interleaved, where sampling factors carry no
                    // information — normalize them so the grid is unpadded.
                    if n == 1 {
                        h = 1;
                        v = 1;
                    }
                    hmax = hmax.max(h);
                    vmax = vmax.max(v);
                    raw.push((h, v, tq));
                }
                // Scans name their components by id.
                if (1..n).any(|i| ids[..i].contains(&ids[i])) {
                    return Err(Error::Damaged);
                }
                comp_ids = ids;
                approx = vec![[-1; 64]; n];
                mcu_w = ceil_div(width as usize, 8 * hmax);
                mcu_h = ceil_div(height as usize, 8 * vmax);
                let mut total = 0usize;
                for &(h, v, tq) in &raw {
                    let cw = ceil_div(width as usize * h, hmax);
                    let ch = ceil_div(height as usize * v, vmax);
                    let (bw, bh) = (mcu_w * h, mcu_h * v);
                    total += bw * bh;
                    if total > MAX_TOTAL_BLOCKS {
                        return Err(Error::TooLarge);
                    }
                    comps.push(FComp {
                        h,
                        v,
                        tq,
                        bw,
                        aw: ceil_div(cw, 8),
                        ah: ceil_div(ch, 8),
                        blocks: vec![[0i16; 64]; bw * if later.is_some() { v } else { bh }],
                    });
                }
                frame = Some((marker == 0xC2, width, height));
                frame_at = seg_range.start;
            }
            0xDA => {
                let (progressive, _, _) = *frame.as_ref().ok_or(Error::Damaged)?;
                if !seen_scan {
                    scan_at = seg_range.start;
                }
                scans += 1;
                if scans > limits.max_scans {
                    return Err(Error::TooLarge);
                }
                // SOS header.
                if payload.is_empty() {
                    return Err(Error::Damaged);
                }
                let ns = payload[0] as usize;
                if ns == 0 || ns > 4 || payload.len() != 4 + 2 * ns {
                    return Err(Error::Damaged);
                }
                let mut sc: Vec<ScanComp> = Vec::new();
                for i in 0..ns {
                    let cs = payload[1 + 2 * i];
                    let ci = comp_ids
                        .iter()
                        .position(|&id| id == cs)
                        .ok_or(Error::Damaged)?;
                    if sc.iter().any(|s| s.ci == ci) {
                        return Err(Error::Damaged);
                    }
                    let tdta = payload[2 + 2 * i];
                    sc.push(ScanComp {
                        ci,
                        dc: (tdta >> 4) as usize,
                        ac: (tdta & 0x0F) as usize,
                    });
                    if sc[i].dc > 3 || sc[i].ac > 3 {
                        return Err(Error::Damaged);
                    }
                }
                let ss = payload[1 + 2 * ns] as usize;
                let se = payload[2 + 2 * ns] as usize;
                let ahal = payload[3 + 2 * ns];
                let (ah, al) = ((ahal >> 4) as u32, (ahal & 0x0F) as u32);
                // T.81 G.1.1.1.2: a coefficient's first scan comes once, and
                // each refinement lowers Al by one from where the last scan
                // left it. Enforcing it keeps every scan to new bits: a
                // repeated or unanchored refinement would visit every block
                // again while reading next to nothing, so a small file could
                // ask for minutes of work.
                if progressive && ss <= se && se < 64 {
                    for s in &sc {
                        let state = &mut approx[s.ci][ss..=se];
                        let want = if ah == 0 { -1 } else { ah as i8 };
                        if state.iter().any(|&a| a != want) {
                            return Err(Error::Damaged);
                        }
                        state.fill(al as i8);
                    }
                }
                let mut scan = Scan::new(
                    data,
                    pos,
                    comps.len(),
                    sc,
                    (ss, se, ah, al),
                    progressive,
                    restart_interval,
                    (&dc_tables, &ac_tables),
                )
                .ok_or(Error::Damaged)?;
                let end = match &mut later {
                    Some(scans) => {
                        scans.push(scan);
                        // The next marker after its data is found from
                        // here too: restarts are skipped above.
                        pos
                    }
                    None => {
                        for my in 0..mcu_h {
                            scan.mcu_row(&mut comps, my, my, mcu_w)
                                .ok_or(Error::Damaged)?;
                        }
                        scan.end().ok_or(Error::Damaged)?
                    }
                };
                seen_scan = true;
                pos = end;
            }
            // Arithmetic coding, hierarchical mode, other SOFs, DNL: out of
            // scope — refuse rather than risk a lossy round trip.
            0xC3 | 0xC5..=0xCF | 0xDC | 0xDE | 0xDF => return Err(Error::Unsupported),
            // Extensions, such as JPEG-LS.
            0xF0..=0xF8 => return Err(Error::Unsupported),
            // Reserved: no JPEG has these.
            _ => return Err(Error::Damaged),
        }
    };

    let (progressive, width, height) = frame.ok_or(Error::Damaged)?;
    if !seen_scan {
        return Err(Error::Damaged);
    }
    if !comps.iter().all(|c| in_range(&c.blocks)) {
        return Err(Error::Damaged);
    }
    let complete = !progressive || approx.iter().all(|a| a.iter().all(|&al| al == 0));
    Ok(Parsed {
        width,
        height,
        comps,
        meta,
        dqt,
        frame_at,
        scan_at,
        end,
        complete,
        mcu_w,
        mcu_h,
        qts,
        adobe,
        jfif,
        ids: comp_ids,
    })
}

// ---------------------------------------------------------- scan decoding

/// Huffman tables by destination, shared by the scans that use them.
type Tables = [Option<Rc<DecHuff>>; 4];

/// Whether every coefficient is in the T.81 8-bit-precision range, which
/// re-encoding as baseline requires (DC in [-1024, 1023] keeps every DPCM
/// diff in category <= 11). Valid files always satisfy this.
pub(crate) fn in_range(blocks: &[[i16; 64]]) -> bool {
    blocks.iter().all(|blk| {
        // Branch-free min/max over the AC part (vectorizes), DC apart.
        let (lo, hi) = blk[1..]
            .iter()
            .fold((0i16, 0i16), |(lo, hi), &v| (lo.min(v), hi.max(v)));
        blk[0] >= -1024 && blk[0] <= 1023 && lo >= -1023 && hi <= 1023
    })
}

/// What a scan codes. Sequential scans have all coefficients; progressive
/// ones the DC or a band of AC, for the first time or one bit more.
#[derive(Clone, Copy)]
enum Kind {
    Seq,
    DcFirst,
    DcRefine,
    AcFirst,
    AcRefine,
}

/// One scan on its way through the frame. Coefficients accumulate in the
/// components' `blocks` in zigzag order, exactly as the crate's emitters
/// expect them. A refinement scan needs what the scans before it left in
/// the same blocks, so for each MCU row the scans go in file order.
pub(crate) struct Scan<'a> {
    r: BitReader<'a>,
    sc: Vec<ScanComp>,
    kind: Kind,
    ss: usize,
    se: usize,
    al: u32,
    /// Restart interval, 0 for none.
    ri: usize,
    dc: Tables,
    ac: Tables,
    /// DC prediction by component.
    preds: Vec<i32>,
    eobrun: u32,
    /// Units since the last restart, and the number of the next one. One
    /// unit is an MCU (interleaved) or a single block (one component).
    units_done: usize,
    rst: u8,
    /// The current unit's blocks: (index in `sc`, index in `blocks`).
    unit: Vec<(usize, usize)>,
}

impl<'a> Scan<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        data: &'a [u8],
        pos: usize,
        n: usize,
        sc: Vec<ScanComp>,
        (ss, se, ah, al): (usize, usize, u32, u32),
        progressive: bool,
        ri: usize,
        (dc, ac): (&Tables, &Tables),
    ) -> Option<Self> {
        if al > 13 {
            return None;
        }
        let kind = if !progressive {
            if ss != 0 || se != 63 || ah != 0 || al != 0 {
                return None;
            }
            Kind::Seq
        } else if ss == 0 {
            if se != 0 || (ah != 0 && ah != al + 1) {
                return None;
            }
            if ah == 0 {
                Kind::DcFirst
            } else {
                Kind::DcRefine
            }
        } else {
            if sc.len() != 1 || ss > se || se > 63 || (ah != 0 && ah != al + 1) {
                return None;
            }
            if ah == 0 {
                Kind::AcFirst
            } else {
                Kind::AcRefine
            }
        };
        Some(Scan {
            r: BitReader::new(data, pos),
            sc,
            kind,
            ss,
            se,
            al,
            ri,
            dc: dc.clone(),
            ac: ac.clone(),
            preds: vec![0; n],
            eobrun: 0,
            units_done: 0,
            rst: 0,
            unit: Vec::new(),
        })
    }

    /// Decode the next MCU row, `my` of the frame, into row `at` of what
    /// the components' `blocks` hold: `my` itself when that is the whole
    /// frame.
    pub(crate) fn mcu_row(
        &mut self,
        comps: &mut [FComp],
        my: usize,
        at: usize,
        mcu_w: usize,
    ) -> Option<()> {
        let (rows, cols) = if self.sc.len() > 1 {
            (0..1, mcu_w)
        } else {
            let c = &comps[self.sc[0].ci];
            (0..c.v.min(c.ah.saturating_sub(my * c.v)), c.aw)
        };
        if let Kind::Seq = self.kind {
            return self.seq_row(comps, rows, cols, at);
        }
        let Scan {
            r,
            sc,
            ss,
            se,
            al,
            eobrun,
            unit,
            ..
        } = self;
        let (ss, se, al) = (*ss, *se, *al);
        for row in rows {
            for mx in 0..cols {
                if self.ri > 0 && self.units_done == self.ri {
                    r.restart(self.rst)?;
                    self.rst = (self.rst + 1) & 7;
                    self.preds.fill(0);
                    *eobrun = 0;
                    self.units_done = 0;
                }
                self.units_done += 1;
                unit.clear();
                if sc.len() > 1 {
                    for (si, s) in sc.iter().enumerate() {
                        let c = &comps[s.ci];
                        for dy in 0..c.v {
                            for dx in 0..c.h {
                                unit.push((si, (at * c.v + dy) * c.bw + (mx * c.h + dx)));
                            }
                        }
                    }
                } else {
                    let c = &comps[sc[0].ci];
                    unit.push((0, (at * c.v + row) * c.bw + mx));
                }
                for &(si, bi) in unit.iter() {
                    let s = &sc[si];
                    let blk = &mut comps[s.ci].blocks[bi];
                    let pred = &mut self.preds[s.ci];
                    match self.kind {
                        Kind::Seq => return None, // done above
                        Kind::DcFirst => {
                            let dc = self.dc[s.dc].as_deref()?;
                            let t = r.huff(dc)? as u32;
                            if t > 11 {
                                return None;
                            }
                            let diff = if t > 0 { extend(r.bits(t)?, t) } else { 0 };
                            *pred += diff;
                            let v = *pred << al;
                            if v < i16::MIN as i32 || v > i16::MAX as i32 {
                                return None;
                            }
                            blk[0] = v as i16;
                        }
                        Kind::DcRefine => {
                            if r.bit()? == 1 {
                                blk[0] |= (1i32 << al) as i16;
                            }
                        }
                        Kind::AcFirst => {
                            let ac = self.ac[s.ac].as_deref()?;
                            decode_block_ac_first(r, blk, ac, ss, se, al, eobrun)?;
                        }
                        Kind::AcRefine => {
                            let ac = self.ac[s.ac].as_deref()?;
                            decode_block_ac_refine(r, blk, ac, ss, se, al, eobrun)?;
                        }
                    }
                }
            }
        }
        Some(())
    }

    /// [`Self::mcu_row`] for a sequential scan: `rows` of units, `cols` in
    /// each. Apart from the others, so that each loop compiles well.
    #[inline(never)]
    fn seq_row(
        &mut self,
        comps: &mut [FComp],
        rows: core::ops::Range<usize>,
        cols: usize,
        at: usize,
    ) -> Option<()> {
        // Worked on as a copy, which can stay in registers.
        let mut r = self.r;
        // A unit's blocks: component, tables, index in `blocks` for the
        // first unit of a row, and the step to the next unit's.
        let mut unit: Vec<(usize, &DecHuff, &DecHuff, usize, usize)> = Vec::new();
        for row in rows {
            unit.clear();
            for s in &self.sc {
                let c = &comps[s.ci];
                let dc = self.dc[s.dc].as_deref()?;
                let ac = self.ac[s.ac].as_deref()?;
                if self.sc.len() > 1 {
                    for i in 0..c.v * c.h {
                        let first = (at * c.v + i / c.h) * c.bw + i % c.h;
                        unit.push((s.ci, dc, ac, first, c.h));
                    }
                } else {
                    unit.push((s.ci, dc, ac, (at * c.v + row) * c.bw, 1));
                }
            }
            for x in 0..cols {
                if self.ri > 0 && self.units_done == self.ri {
                    r.restart(self.rst)?;
                    self.rst = (self.rst + 1) & 7;
                    self.preds.fill(0);
                    self.units_done = 0;
                }
                self.units_done += 1;
                for &(ci, dc, ac, first, step) in &unit {
                    let blk = &mut comps[ci].blocks[first + x * step];
                    decode_block_seq(&mut r, blk, dc, ac, &mut self.preds[ci])?;
                }
            }
        }
        self.r = r;
        Some(())
    }

    /// After the last MCU row: where the scan's data ends, which is at the
    /// next marker or before it (any buffered leftover bits are padding).
    /// `None` if an EOB run promises more blocks than the scan has.
    pub(crate) fn end(&self) -> Option<usize> {
        (self.eobrun == 0).then_some(self.r.pos)
    }
}

#[inline(always)]
fn decode_block_seq(
    r: &mut BitReader,
    blk: &mut [i16; 64],
    dc: &DecHuff,
    ac: &DecHuff,
    pred: &mut i32,
) -> Option<()> {
    let t = r.huff(dc)? as u32;
    if t > 11 {
        return None;
    }
    let diff = if t > 0 { extend(r.bits(t)?, t) } else { 0 };
    *pred += diff;
    if *pred < i16::MIN as i32 || *pred > i16::MAX as i32 {
        return None;
    }
    blk[0] = *pred as i16;
    let mut k = 1usize;
    while k <= 63 {
        if let Some((run, v)) = r.ac(ac) {
            k += run;
            *blk.get_mut(k)? = v;
            k += 1;
            continue;
        }
        let rs = r.huff(ac)?;
        let (run, s) = ((rs >> 4) as usize, (rs & 0x0F) as u32);
        if s == 0 {
            if run == 15 {
                k += 16; // ZRL
                continue;
            }
            if run != 0 {
                return None; // only 0x00 (EOB) and 0xF0 (ZRL) have size 0
            }
            break; // EOB
        }
        k += run;
        if k > 63 || s > 10 {
            return None;
        }
        blk[k] = extend(r.bits(s)?, s) as i16;
        k += 1;
    }
    Some(())
}

fn decode_block_ac_first(
    r: &mut BitReader,
    blk: &mut [i16; 64],
    ac: &DecHuff,
    ss: usize,
    se: usize,
    al: u32,
    eobrun: &mut u32,
) -> Option<()> {
    if *eobrun > 0 {
        *eobrun -= 1;
        return Some(());
    }
    let mut k = ss;
    while k <= se {
        // (Values of 10 bits at most: under 5, `al` always fits.)
        if al < 5
            && let Some((run, v)) = r.ac(ac)
        {
            k += run;
            if k > se {
                return None;
            }
            blk[k] = v << al;
            k += 1;
            continue;
        }
        let rs = r.huff(ac)?;
        let (run, s) = ((rs >> 4) as usize, (rs & 0x0F) as u32);
        if s == 0 {
            if run == 15 {
                k += 16; // ZRL
                continue;
            }
            *eobrun = (1u32 << run) - 1 + if run > 0 { r.bits(run as u32)? } else { 0 };
            break;
        }
        k += run;
        if k > se || s > 10 || s + al > 14 {
            return None;
        }
        blk[k] = (extend(r.bits(s)?, s) << al) as i16;
        k += 1;
    }
    Some(())
}

/// T.81 G.1.2.3 successive-approximation AC refinement: previously nonzero
/// coefficients get one correction bit, newly significant coefficients
/// arrive as (run, 1) symbols whose run counts zero-history positions only.
fn decode_block_ac_refine(
    r: &mut BitReader,
    blk: &mut [i16; 64],
    ac: &DecHuff,
    ss: usize,
    se: usize,
    al: u32,
    eobrun: &mut u32,
) -> Option<()> {
    let p1 = 1i16 << al;
    let m1 = -p1;
    let mut k = ss;
    if *eobrun == 0 {
        while k <= se {
            let rs = r.huff(ac)?;
            let (mut run, s) = ((rs >> 4) as u32, (rs & 0x0F) as u32);
            let mut newval = 0i16;
            if s == 0 {
                if run < 15 {
                    // Unlike the first-scan convention, this count INCLUDES
                    // the current block: its remaining coefficients still
                    // receive correction bits below before the run starts.
                    *eobrun = (1u32 << run) + if run > 0 { r.bits(run)? } else { 0 };
                    break;
                }
                // run == 15: sixteen zero-history positions, no new value.
            } else {
                if s != 1 {
                    return None;
                }
                newval = if r.bit()? == 1 { p1 } else { m1 };
            }
            while k <= se {
                let c = blk[k];
                if c != 0 {
                    if r.bit()? == 1 && (c & p1) == 0 {
                        blk[k] = refine(c, p1)?;
                    }
                } else {
                    if run == 0 {
                        break;
                    }
                    run -= 1;
                }
                k += 1;
            }
            if newval != 0 {
                if k > se {
                    return None;
                }
                blk[k] = newval;
            }
            k += 1;
        }
    }
    if *eobrun > 0 {
        while k <= se {
            let c = blk[k];
            if c != 0 && r.bit()? == 1 && (c & p1) == 0 {
                blk[k] = refine(c, p1)?;
            }
            k += 1;
        }
        *eobrun -= 1;
    }
    Some(())
}

/// Apply a correction bit: move `c` one `p1` step away from zero. A file
/// whose successive-approximation scans are inconsistent (Al not stepping
/// down) can push a coefficient past i16; that is refused, not wrapped.
fn refine(c: i16, p1: i16) -> Option<i16> {
    if c > 0 {
        c.checked_add(p1)
    } else {
        c.checked_sub(p1)
    }
}

// -------------------------------------------------------------- re-encode

/// [`parse_and_decode`] for re-encoding: refuses also files whose
/// coefficients could be kept but whose image could not.
pub(crate) fn parse_to_recode(data: &[u8], limits: &Limits) -> Result<Parsed, Error> {
    let p = parse_and_decode(data, limits)?;
    // Our scans interleave all components, which T.81 B.2.3 allows for at
    // most 10 blocks per MCU. A file that codes each component in a scan
    // of its own may have more; interleaved, decoders would refuse it.
    let mcu_blocks: usize = p.comps.iter().map(|c| c.h * c.v).sum();
    if p.comps.len() > 1 && mcu_blocks > 10 {
        return Err(Error::Unsupported);
    }
    // Decoders look for a component's table when a scan codes it. A file
    // can lack the table of one that no scan does and still open; our
    // scans code every component, and the output would not.
    if p.comps.iter().any(|c| p.qts[c.tq as usize].is_none()) {
        return Err(Error::Damaged);
    }
    // Re-coded, the coefficients would all be declared final, and a
    // decoder that smooths unfinished files would show another image.
    if p.complete {
        Ok(p)
    } else {
        Err(Error::Damaged)
    }
}

fn reencode(data: &[u8], p: Parsed, allow_progressive: bool) -> Vec<u8> {
    let placed = Placed::new(data, &p, |_| true, |seg, out| out.extend_from_slice(seg));
    let (meta, scan_at, end) = (p.meta.clone(), p.scan_at, p.end);
    let mut out = encode_parsed(placed, p, allow_progressive);
    append_tail(data, &meta, scan_at, end, &mut out);
    out
}

/// The non-image segments of re-encoded output, by where they go.
///
/// Readers treat APPn/COM segments differently by position: some header
/// probes stop at the frame header, common decoders (and this crate's
/// `jpeg_info`) collect markers up to the first scan, and markers between
/// scans are rarely read. So each segment stays on its side of those two points.
pub(crate) struct Placed {
    /// SOI, the APPn/COM segments before the frame header, and every DQT.
    pub(crate) head: Vec<u8>,
    /// APPn/COM segments between the frame header and the first scan.
    pub(crate) after_frame: Vec<u8>,
    /// APPn/COM segments after the first scan; written before EOI.
    pub(crate) before_end: Vec<u8>,
    /// Whether a quantization table is stored in 16 bits per step.
    wide_steps: bool,
}

impl Placed {
    /// Copy `p`'s segments from `data`, letting `edit` change each APPn/COM
    /// segment (marker included) on the way, or leave it out by returning
    /// false; `dqt` writes each DQT segment.
    pub(crate) fn new(
        data: &[u8],
        p: &Parsed,
        mut edit: impl FnMut(&mut [u8]) -> bool,
        mut dqt: impl FnMut(&[u8], &mut Vec<u8>),
    ) -> Placed {
        let mut placed = Placed {
            head: Vec::with_capacity(1024),
            after_frame: Vec::new(),
            before_end: Vec::new(),
            wide_steps: false,
        };
        placed.head.extend_from_slice(&[0xFF, 0xD8]);
        for r in &p.meta {
            let out = if r.start < p.frame_at {
                &mut placed.head
            } else if r.start < p.scan_at {
                &mut placed.after_frame
            } else {
                &mut placed.before_end
            };
            let at = out.len();
            out.extend_from_slice(&data[r.clone()]);
            if !edit(&mut out[at..]) {
                out.truncate(at);
            }
        }
        for r in &p.dqt {
            let seg = &data[r.clone()];
            dqt(seg, &mut placed.head);
            let mut at = 4;
            while at < seg.len() {
                let wide = seg[at] >> 4 != 0;
                placed.wide_steps |= wide;
                at += if wide { 129 } else { 65 };
            }
        }
        placed
    }
}

/// Write `p`'s coefficients around `placed`'s segments: baseline, and
/// progressive when allowed, keeping the smaller.
pub(crate) fn encode_parsed(placed: Placed, p: Parsed, allow_progressive: bool) -> Vec<u8> {
    let Placed {
        head,
        after_frame,
        before_end,
        wide_steps,
    } = placed;
    // Wrap the decoded grids in the crate's Component so the existing
    // emitters (optimized-Huffman baseline, scan-optimized progressive)
    // work unchanged. Component 0 gets table class 0, the rest share
    // class 1 — the conventional assignment.
    let mut comps: Vec<Component> = p
        .comps
        .into_iter()
        .enumerate()
        .map(|(i, c)| Component {
            blocks: c.blocks,
            raw: Default::default(),
            ac_freq: [0; 256],
            table_class: usize::from(i != 0),
            bw: c.bw,
            aw: c.aw,
            ah: c.ah,
            h: c.h as u8,
            v: c.v as u8,
            qt_id: c.tq,
        })
        .collect();
    let order = interleave_order(&comps, p.mcu_w, p.mcu_h);
    flatten_padding(&mut comps, &order);
    let emit_sof = |out: &mut Vec<u8>, marker: u8| {
        let sof_len = 8 + 3 * comps.len() as u16;
        out.extend_from_slice(&[0xFF, marker]);
        out.extend_from_slice(&sof_len.to_be_bytes());
        out.push(8);
        out.extend_from_slice(&p.height.to_be_bytes());
        out.extend_from_slice(&p.width.to_be_bytes());
        out.push(comps.len() as u8);
        for (&id, c) in p.ids.iter().zip(&comps) {
            out.push(id);
            out.push((c.h << 4) | c.v);
            out.push(c.qt_id);
        }
    };

    // Baseline candidate: one interleaved scan, per-image Huffman tables.
    let n_tables = comps.iter().map(|c| c.table_class).max().unwrap_or(0) * 2 + 2;
    // Header, tables and the exact entropy bit count come first, so the
    // scan data is only written when baseline can still win.
    let mut base_head = head.clone();
    // Baseline (SOF0) allows 8-bit quantization tables only.
    emit_sof(&mut base_head, if wide_steps { 0xC1 } else { 0xC0 });
    base_head.extend_from_slice(&after_frame);
    let (freqs, payload) = symbol_stats(&comps, &order, n_tables, 1);
    let tables: Vec<HuffTable> = freqs.iter().map(build_huff_table).collect();
    for (id, t) in tables.iter().enumerate() {
        emit_dht(&mut base_head, (id & 1) as u8, (id / 2) as u8, t);
    }
    let sos_len = 6 + 2 * comps.len() as u16;
    base_head.extend_from_slice(&[0xFF, 0xDA]);
    base_head.extend_from_slice(&sos_len.to_be_bytes());
    base_head.push(comps.len() as u8);
    for (&id, c) in p.ids.iter().zip(&comps) {
        base_head.push(id);
        base_head.push(((c.table_class as u8) << 4) | c.table_class as u8);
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
    let baseline_min_len =
        base_head.len() + (code_bits + payload).div_ceil(8) as usize + before_end.len() + 2;
    let render_baseline = |out: Vec<u8>| -> Vec<u8> {
        let mut writer = BitWriter::new(out);
        for_each_symbol(&comps, &order, |tbl, sym, n, bits| {
            let (code, len) = tables[tbl].codes[sym as usize];
            writer.put(code, len);
            writer.put(bits, n);
        });
        writer.flush();
        let mut out = writer.out;
        out.extend_from_slice(&before_end);
        out.extend_from_slice(&[0xFF, 0xD9]);
        out
    };

    if !allow_progressive {
        return render_baseline(base_head);
    }
    // Progressive candidate with the measured scan script; keep the smaller.
    let mut prog_head = head;
    emit_sof(&mut prog_head, 0xC2);
    prog_head.extend_from_slice(&after_frame);
    let Some(mut prog) =
        encode_progressive_scans(&comps, &order, &p.ids, prog_head, 0, &|| false)
    else {
        unreachable!("a scan search that is never stopped always finishes")
    };
    let eoi = prog.len() - 2;
    prog.splice(eoi..eoi, before_end.iter().copied());
    if prog.len() <= baseline_min_len {
        return prog;
    }
    let baseline = render_baseline(base_head);
    if prog.len() <= baseline.len() {
        prog
    } else {
        baseline
    }
}

// ------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Encoder, Sampling};

    fn test_rgb(w: u32, h: u32) -> Vec<u8> {
        // Gradient + deterministic texture: exercises DC chains, EOB runs
        // and dense AC blocks at once.
        let mut seed = 0x9e3779b97f4a7c15u64;
        let mut rnd = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((seed >> 33) & 0xff) as i32
        };
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                let g = (x * 255 / w.max(1)) as i32;
                let b = (y * 255 / h.max(1)) as i32;
                let n = if (x / 16 + y / 16) % 2 == 0 {
                    rnd() % 64 - 32
                } else {
                    0
                };
                rgb.push((g + n).clamp(0, 255) as u8);
                rgb.push((b - n).clamp(0, 255) as u8);
                rgb.push(((g + b) / 2 + n / 2).clamp(0, 255) as u8);
            }
        }
        rgb
    }

    fn px(j: &[u8]) -> Vec<u8> {
        image::load_from_memory(j).unwrap().to_rgb8().into_raw()
    }

    /// Offsets of the markers `m` that start a segment.
    fn markers(j: &[u8], m: u8) -> Vec<usize> {
        (0..j.len() - 1)
            .filter(|&i| j[i..i + 2] == [0xFF, m])
            .collect()
    }

    #[test]
    fn component_ids_are_kept() {
        // Viewers may pick the color space by them.
        let ids_of = |j: &[u8]| -> (Vec<u8>, Vec<u8>) {
            let sof = [0xC0, 0xC2].iter().find_map(|&m| markers(j, m).pop());
            let sof = sof.unwrap();
            let n = j[sof + 9] as usize;
            let frame = (0..n).map(|i| j[sof + 10 + 3 * i]).collect();
            let scans = markers(j, 0xDA).into_iter();
            let scans = scans.flat_map(|s| (0..j[s + 4] as usize).map(move |i| s + 5 + 2 * i));
            (frame, scans.map(|at| j[at]).collect())
        };
        let rgb = test_rgb(64, 48);
        for progressive in [false, true] {
            let e = Encoder::new(80).progressive(progressive);
            let color = e.encode_rgb(&rgb, 64, 48);
            let gray = e.encode_gray(&rgb[..64 * 48], 64, 48);
            for (src, by) in [(&color, 0u8), (&color, 1), (&color, b'R'), (&gray, 7)] {
                // Renumber: the ids become by, by + 1, ...
                let mut j = src.clone();
                let sof = markers(&j, 0xC0).pop();
                let sof = sof.unwrap_or_else(|| markers(&j, 0xC2)[0]);
                for i in 0..j[sof + 9] as usize {
                    j[sof + 10 + 3 * i] = by + i as u8;
                }
                for s in markers(&j, 0xDA) {
                    for i in 0..j[s + 4] as usize {
                        j[s + 5 + 2 * i] = j[s + 5 + 2 * i] - 1 + by;
                    }
                }
                let (want, _) = ids_of(&j);
                assert_eq!(want[0], by);
                let mut turned = j.clone();
                let exif = b"\xFF\xE1\0\x22Exif\0\0II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0";
                turned.splice(2..2, exif.iter().copied());
                assert_eq!(crate::jpeg_info(&turned).unwrap().orientation, 6);
                for out in [
                    optimize_jpeg(&j).unwrap(),
                    optimize_jpeg_baseline(&j).unwrap(),
                    crate::upright_jpeg(&j).unwrap(),
                    crate::upright_jpeg(&turned).unwrap(),
                ] {
                    let (frame, scans) = ids_of(&out);
                    assert_eq!(frame, want);
                    assert!(scans.iter().all(|id| want.contains(id)));
                    assert!(want.iter().all(|id| scans.contains(id)));
                }
                assert_eq!(px(&optimize_jpeg(&j).unwrap()), px(&j));
            }
        }
    }

    #[test]
    fn padding_blocks_cost_little_and_change_nothing() {
        // One block row and column of luma is padding in 4:2:0. Fill it
        // with noise by calling a larger image smaller.
        let rgb = test_rgb(64, 48);
        let mut j = Encoder::new(90)
            .sampling(Sampling::S420)
            .progressive(false)
            .encode_rgb(&rgb, 64, 48);
        let sof = markers(&j, 0xC0)[0];
        j[sof + 5..sof + 9].copy_from_slice(&[0, 40, 0, 56]);
        let small = optimize_jpeg_baseline(&j).unwrap();
        // The Huffman tables were optimal already.
        assert!(small.len() + 50 < j.len());
        assert_eq!(px(&small), px(&j));
        assert_eq!(crate::decode_jpeg(&small), crate::decode_jpeg(&j));
        assert_eq!(px(&optimize_jpeg(&j).unwrap()), px(&j));
        assert_eq!(optimize_jpeg_baseline(&small).unwrap(), small);
    }

    #[test]
    fn refuses_what_does_not_fit_an_interleaved_scan() {
        // Three components, each in a scan of its own, all with the
        // scan of one gray image.
        let gray: Vec<u8> = (0..40 * 24).map(|i| (i * 7 % 251) as u8).collect();
        let g = Encoder::new(80)
            .progressive(false)
            .encode_gray(&gray, 40, 24);
        let (sof, sos) = (markers(&g, 0xC0)[0], markers(&g, 0xDA)[0]);
        let three = |sampling: [u8; 3]| {
            let mut j = g[..sof].to_vec();
            j.extend([0xFF, 0xC0, 0, 17, 8, 0, 24, 0, 40, 3]);
            for (i, s) in sampling.into_iter().enumerate() {
                j.extend([i as u8 + 1, s, 0]);
            }
            j.extend(&g[sof + 13..sos]);
            for id in 1..=3 {
                j.extend([0xFF, 0xDA, 0, 8, 1, id, 0, 0, 63, 0]);
                j.extend(&g[sos + 10..g.len() - 2]);
            }
            j.extend([0xFF, 0xD9]);
            j
        };
        // Equal factors mean 4:4:4 however large they are.
        let (one, two) = (three([0x11; 3]), three([0x22; 3]));
        let want = crate::decode_jpeg(&one).unwrap();
        assert_eq!(crate::decode_jpeg(&two).unwrap(), want);
        for f in [optimize_jpeg, optimize_jpeg_baseline, crate::upright_jpeg] {
            assert_eq!(crate::decode_jpeg(&f(&one).unwrap()).unwrap(), want);
            assert_eq!(f(&two), Err(Error::Unsupported));
        }
        // The limit itself: 4x2, 1x1 and 1x1 make 10 blocks. One MCU, each
        // component with the scan of a flat gray image of its size.
        let flat = |h: u32, v: u32| {
            let px = vec![90; (h * v * 64) as usize];
            let g = Encoder::new(80)
                .progressive(false)
                .encode_gray(&px, 8 * h, 8 * v);
            let (sof, sos) = (markers(&g, 0xC0)[0], markers(&g, 0xDA)[0]);
            (
                g[..sof].to_vec(),
                g[sof + 13..sos].to_vec(),
                g[sos + 10..g.len() - 2].to_vec(),
            )
        };
        for (last, fits) in [((1, 1), true), ((2, 1), false)] {
            let factors = [(4, 2), (1, 1), last];
            let mut j = flat(1, 1).0;
            j.extend([0xFF, 0xC0, 0, 17, 8, 0, 16, 0, 32, 3]);
            for (id, (h, v)) in (1..).zip(factors) {
                j.extend([id, (h * 16 + v) as u8, 0]);
            }
            for (id, (h, v)) in (1..).zip(factors) {
                let (_, dht, scan) = flat(h, v);
                j.extend(dht);
                j.extend([0xFF, 0xDA, 0, 8, 1, id, 0, 0, 63, 0]);
                j.extend(scan);
            }
            j.extend([0xFF, 0xD9]);
            assert!(crate::decode_jpeg(&j).is_ok());
            assert_eq!(optimize_jpeg(&j).is_ok(), fits);
        }
    }

    #[test]
    fn refuses_progressive_files_that_stop_early() {
        let rgb: Vec<u8> = (0..128 * 96 * 3)
            .map(|i| {
                let (x, y) = ((i / 3 % 128) as f32, (i / 384) as f32);
                (128.0 + 90.0 * (x * 0.13 + (i % 3) as f32).sin() * (y * 0.21).cos()) as u8
            })
            .collect();
        let j = Encoder::new(90).encode_rgb(&rgb, 128, 96);
        let scans = markers(&j, 0xDA);
        assert!(scans.len() > 3, "{}", scans.len());
        assert!(optimize_jpeg(&j).is_ok());
        // Cut after each scan: coefficients never coded.
        let mut files: Vec<_> = scans[1..].iter().map(|&at| j[..at].to_vec()).collect();
        // The last scan says (Ah 0, Al 1) that a refining one is to come:
        // coefficients short of their last bit.
        let mut coarse = j[..j.len() - 2].to_vec();
        let at = scans[scans.len() - 1] + 7 + 2 * coarse[scans[scans.len() - 1] + 4] as usize;
        assert!(coarse[at - 2] > 0 && coarse[at] == 0, "an AC scan");
        coarse[at] = 1;
        files.push(coarse);
        for mut cut in files {
            cut.extend([0xFF, 0xD9]);
            assert!(crate::decode_jpeg(&cut).is_ok(), "still read");
            for f in [optimize_jpeg, optimize_jpeg_baseline, crate::upright_jpeg] {
                assert_eq!(f(&cut), Err(Error::Damaged));
            }
        }
    }

    #[test]
    fn optimize_preserves_pixels_own_encoder() {
        for &(w, h) in &[(64u32, 64u32), (63, 61), (17, 130)] {
            let rgb = test_rgb(w, h);
            for &prog in &[false, true] {
                for &s in &[Sampling::S444, Sampling::S420] {
                    for &q in &[35u8, 85] {
                        let j = Encoder::new(q)
                            .sampling(s)
                            .progressive(prog)
                            .encode_rgb(&rgb, w, h);
                        let o = optimize_jpeg(&j).expect("own output must parse");
                        assert_eq!(px(&j), px(&o), "{w}x{h} prog={prog} q={q}");
                    }
                }
            }
        }
    }

    /// The crate's 4:2:0 output with its first scan, which codes all
    /// three components (the whole image if baseline won, the DC if
    /// progressive did), split in two: luma alone, then both chroma
    /// components interleaved. Interleaved scans take the frame's MCUs even
    /// when they hold only some of the components.
    fn subset_scans(w: u32, h: u32) -> (Vec<u8>, Vec<u8>) {
        use crate::huffman::{BitWriter, build_huff_table, emit_dht};
        use crate::symbols::category;
        let j = Encoder::new(85)
            .sampling(Sampling::S420)
            .encode_rgb(&test_rgb(w, h), w, h);
        let p = parse_and_decode(&j, &Limits::default()).unwrap();
        let len = |at: usize| u16::from_be_bytes([j[at + 2], j[at + 3]]) as usize;
        let mut sos = 2;
        while j[sos + 1] != 0xDA {
            sos += 2 + len(sos);
        }
        let hdr = sos + 2 + len(sos);
        let (ns, se, ahal) = (j[sos + 4], j[hdr - 2], j[hdr - 1]);
        assert!(ns == 3 && j[hdr - 3] == 0 && ahal >> 4 == 0 && (se == 0 || se == 63));
        let (al, ac) = (ahal & 15, se == 63);
        let mut end = hdr;
        while j[end] != 0xFF || j[end + 1] == 0 {
            end += 1;
        }

        // Each block's symbols: (table 0 DC / 1 AC, symbol, extra bits).
        let syms =
            |ci: usize, bi: usize, pred: &mut [i32; 3], f: &mut dyn FnMut(usize, u8, u16)| {
                let blk = &p.comps[ci].blocks[bi];
                let mut put = |t: usize, run: u8, v: i32| {
                    let n = category(v);
                    f(
                        t,
                        run << 4 | n,
                        (if v < 0 { v - 1 } else { v } & ((1 << n) - 1)) as u16,
                    );
                };
                let dc = (blk[0] >> al) as i32;
                put(0, 0, dc - pred[ci]);
                pred[ci] = dc;
                if ac {
                    let mut run = 0;
                    for &v in &blk[1..] {
                        if v == 0 {
                            run += 1;
                            continue;
                        }
                        for _ in 0..run / 16 {
                            put(1, 15, 0); // ZRL
                        }
                        put(1, run % 16, v as i32);
                        run = 0;
                    }
                    if run > 0 {
                        put(1, 0, 0); // EOB
                    }
                }
            };
        // The two scans' blocks in coding order: (component, block).
        let luma = &p.comps[0];
        let first: Vec<(usize, usize)> = (0..luma.aw * luma.ah)
            .map(|u| (0, u / luma.aw * luma.bw + u % luma.aw))
            .collect();
        let second: Vec<(usize, usize)> = (0..p.mcu_w * p.mcu_h)
            .flat_map(|u| [(1, u), (2, u)])
            .collect();
        let mut freq = [[0u32; 256]; 2];
        for blocks in [&first, &second] {
            let mut pred = [0; 3];
            for &(ci, bi) in blocks.iter() {
                syms(ci, bi, &mut pred, &mut |t, sym, _| {
                    freq[t][sym as usize] += 1
                });
            }
        }
        freq[1][0] += 1; // never empty, though the DC scans have no AC
        let t = freq.map(|f| build_huff_table(&f));
        let mut o = j[..sos].to_vec();
        emit_dht(&mut o, 0, 0, &t[0]);
        if ac {
            emit_dht(&mut o, 1, 0, &t[1]);
        }
        for (blocks, ids) in [(&first, &[0][..]), (&second, &[1, 2])] {
            o.extend([0xFF, 0xDA, 0, 6 + 2 * ids.len() as u8, ids.len() as u8]);
            for &i in ids {
                o.extend([p.ids[i], 0x00]);
            }
            o.extend([0, se, al]);
            let mut bw = BitWriter::new(o);
            let mut pred = [0; 3];
            for &(ci, bi) in blocks.iter() {
                syms(ci, bi, &mut pred, &mut |tb, sym, bits| {
                    let (code, n) = t[tb].codes[sym as usize];
                    bw.put(code, n);
                    bw.put(bits, sym & 15);
                });
            }
            bw.flush();
            o = bw.out;
        }
        o.extend_from_slice(&j[end..]);
        (j, o)
    }

    #[test]
    fn subset_interleaved_scans_decode() {
        let mut kinds = [false; 2];
        for &(w, h) in &[(64u32, 64u32), (63, 61), (17, 130), (300, 200)] {
            let (j, s) = subset_scans(w, h);
            kinds[crate::jpeg_info(&j).unwrap().progressive as usize] = true;
            assert_ne!(j, s);
            let px = |d: &[u8]| crate::decode_jpeg(d).unwrap().pixels;
            assert_eq!(px(&j), px(&s), "{w}x{h}");
            let o = optimize_jpeg(&s).unwrap();
            assert_eq!(px(&o), px(&s), "{w}x{h}");
            #[cfg(feature = "jxl")]
            assert!(crate::jpeg_to_jxl(&s).unwrap().reconstruction);
        }
        assert_eq!(
            kinds,
            [true, true],
            "both a baseline and a progressive case"
        );
    }

    /// `j` with a segment `marker` + `payload` inserted at byte `at`.
    fn insert(j: &[u8], at: usize, marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut o = j[..at].to_vec();
        o.extend_from_slice(&[0xFF, marker]);
        o.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        o.extend_from_slice(payload);
        o.extend_from_slice(&j[at..]);
        o
    }

    fn find(j: &[u8], pat: &[u8]) -> Option<usize> {
        j.windows(pat.len()).position(|w| w == pat)
    }

    /// A gray progressive file: a DC first scan, then the given AC scans
    /// (Ss=1, Se=63, Ah/Al byte), each one EOB run over every block.
    fn eob_run_file(ac_scans: &[u8]) -> Vec<u8> {
        fn seg(out: &mut Vec<u8>, m: u8, body: &[u8]) {
            out.extend_from_slice(&[0xFF, m]);
            out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
            out.extend_from_slice(body);
        }
        let mut f = vec![0xFF, 0xD8];
        let mut dqt = vec![0u8];
        dqt.extend([1u8; 64]);
        seg(&mut f, 0xDB, &dqt);
        seg(&mut f, 0xC2, &[8, 0, 64, 0, 64, 1, 1, 0x11, 0]);
        // One 1-bit code each: DC category 0, AC symbol 0x60 (EOB run of 64).
        let table = |class: u8, sym: u8| {
            let mut t = vec![class, 1];
            t.extend([0u8; 15]);
            t.push(sym);
            t
        };
        seg(&mut f, 0xC4, &table(0x00, 0));
        seg(&mut f, 0xC4, &table(0x10, 0x60));
        seg(&mut f, 0xDA, &[1, 1, 0x00, 0, 0, 0x00]);
        f.extend([0x00; 8]); // 64 blocks of DC category 0
        for &ahal in ac_scans {
            seg(&mut f, 0xDA, &[1, 1, 0x00, 1, 63, ahal]);
            f.push(0x01); // code 0, 6 extra bits 0 (a run of exactly 64), pad 1
        }
        f.extend([0xFF, 0xD9]);
        f
    }

    #[test]
    fn an_eob_run_must_end_with_the_scan() {
        let mut j = eob_run_file(&[0x00]);
        assert!(crate::decode_jpeg(&j).is_ok() && optimize_jpeg(&j).is_ok());
        // The same run with extra bits 000001: 65 blocks, in a scan of 64.
        let at = j.len() - 3;
        assert_eq!(j[at], 0x01);
        j[at] = 0x03;
        assert!(crate::decode_jpeg(&j).is_err() && optimize_jpeg(&j).is_err());
    }

    /// A 16-pixel-wide baseline grayscale file, DC quantizer 16. The codes
    /// are 0, 10 and 110 for DC categories 0, 3 and 11, and 0 for EOB.
    fn gray_file(height: u8, restart: u8, scan: &[u8]) -> Vec<u8> {
        let mut f = vec![0xFF, 0xD8, 0xFF, 0xDB, 0, 67, 0];
        f.extend([16; 64]);
        f.extend([0xFF, 0xC0, 0, 11, 8, 0, height, 0, 16, 1, 1, 0x11, 0]);
        f.extend([0xFF, 0xC4, 0, 22, 0x00, 1, 1, 1]);
        f.extend([0; 13]);
        f.extend([0, 3, 11]);
        f.extend([0xFF, 0xC4, 0, 20, 0x10, 1]);
        f.extend([0; 15]);
        f.push(0);
        f.extend([0xFF, 0xDD, 0, 4, 0, restart]);
        f.extend([0xFF, 0xDA, 0, 8, 1, 1, 0x00, 0, 63, 0]);
        f.extend(scan);
        f.extend([0xFF, 0xD9]);
        f
    }

    #[test]
    fn a_component_without_a_table_is_refused() {
        // Three components, and one scan that codes the first. Decoders
        // open it with that one's table alone.
        let gray = gray_file(8, 0, &[0x0F]);
        let sof = find(&gray, &[0xFF, 0xC0]).unwrap();
        let file = |tq: u8| {
            let mut j = gray[..sof].to_vec();
            j.extend([0xFF, 0xC0, 0, 17, 8, 0, 8, 0, 16, 3]);
            j.extend([1, 0x11, 0, 2, 0x11, tq, 3, 0x11, tq]);
            j.extend(&gray[sof + 13..]);
            j
        };
        for f in [optimize_jpeg, optimize_jpeg_baseline, crate::upright_jpeg] {
            assert!(f(&file(1)).is_err());
            // With a table for all of them, the result decodes the same.
            let (j, out) = (file(0), f(&file(0)).unwrap());
            let px = crate::decode_jpeg(&j).unwrap().pixels;
            assert_eq!(crate::decode_jpeg(&out).unwrap().pixels, px);
        }
    }

    #[test]
    fn restart_intervals_run_over_mcu_rows() {
        // 2 x 4 blocks, restarts after every third. The first block of an
        // interval has the DC difference 4, 5 and 6, the others 0.
        let scan = [0xA0, 0x3F, 0xFF, 0xD0, 0xA8, 0x3F, 0xFF, 0xD1, 0xB0];
        let j = gray_file(32, 3, &scan);
        let want = [136, 136, 136, 138, 138, 138, 140, 140];
        let px = crate::decode_jpeg(&j).unwrap().pixels;
        for (i, p) in px.iter().enumerate() {
            assert_eq!(*p, want[i / 128 * 2 + i % 16 / 8], "pixel {i}");
        }
        for out in [optimize_jpeg(&j), optimize_jpeg_baseline(&j)] {
            assert_eq!(crate::decode_jpeg(&out.unwrap()).unwrap().pixels, px);
        }
    }

    #[test]
    fn coefficients_out_of_range_are_refused() {
        // One DC difference of -1024, the least there is, and of 1024, one
        // too many.
        for (scan, fits) in [([0xCF, 0xFD], true), ([0xD0, 0x01], false)] {
            let mut j = gray_file(8, 0, &scan);
            let sof = j.windows(2).position(|b| b == [0xFF, 0xC0]).unwrap();
            j[sof + 8] = 8; // one block wide
            assert_eq!(crate::decode_jpeg(&j).is_ok(), fits);
            assert_eq!(optimize_jpeg(&j).is_ok(), fits);
        }
    }

    #[test]
    fn progressive_scans_must_follow_successive_approximation() {
        // First at Al=2, then refinements 2->1 and 1->0: accepted.
        assert!(optimize_jpeg(&eob_run_file(&[0x02, 0x21, 0x10])).is_ok());
        // A refinement with no first scan, a refinement that repeats, a
        // refinement skipping a step, and a second first scan: refused.
        // Each would revisit every block without new data.
        for scans in [
            &[0x10][..],
            &[0x01, 0x10, 0x10],
            &[0x02, 0x10],
            &[0x01, 0x01],
        ] {
            assert!(optimize_jpeg(&eob_run_file(scans)).is_err(), "{scans:02x?}");
            assert!(crate::decode_jpeg(&eob_run_file(scans)).is_err());
        }
    }

    #[test]
    fn late_metadata_keeps_its_place() {
        // An EXIF orientation of 6 after the frame header must not move
        // ahead of it, where other readers might see it, and a comment
        // after the first scan stays after the scans.
        let exif: Vec<u8> = [
            &b"Exif\0\0MM\0*\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06"[..],
            &[0; 6],
        ]
        .concat();
        let rgb = test_rgb(48, 32);
        for prog in [false, true] {
            let j = Encoder::new(80).progressive(prog).encode_rgb(&rgb, 48, 32);
            let sos = find(&j, &[0xFF, 0xDA]).unwrap();
            let j = insert(&j, sos, 0xE1, &exif);
            // The original first SOS is now at `first`; the next one, if
            // any, is a progressive file's second scan.
            let first = sos + 4 + exif.len();
            let second = find(&j[first + 2..], &[0xFF, 0xDA])
                .map(|p| p + first + 2)
                .unwrap_or(j.len() - 2);
            let j = insert(&j, second, 0xFE, b"late");
            assert_eq!(jpeg_info(&j).unwrap().orientation, 6);
            for out in [
                optimize_jpeg(&j).unwrap(),
                optimize_jpeg_baseline(&j).unwrap(),
            ] {
                assert_eq!(jpeg_info(&out).unwrap().orientation, 6, "prog={prog}");
                let sof = find(&out, &[0xFF, 0xC0])
                    .or(find(&out, &[0xFF, 0xC2]))
                    .unwrap();
                let app1 = find(&out, b"Exif\0\0").unwrap();
                let first_scan = find(&out, &[0xFF, 0xDA]).unwrap();
                assert!(sof < app1 && app1 < first_scan, "prog={prog}");
                let com = find(&out, b"late").unwrap();
                let last_scan = out.windows(2).rposition(|w| w == [0xFF, 0xDA]).unwrap();
                assert!(com > last_scan && com < out.len() - 2, "prog={prog}");
                assert_eq!(px(&out), px(&j));
            }
        }
    }

    #[test]
    fn optimize_preserves_pixels_gray() {
        let rgb = test_rgb(75, 34);
        let gray: Vec<u8> = rgb.chunks(3).map(|p| p[0]).collect();
        for &prog in &[false, true] {
            let j = Encoder::new(70)
                .progressive(prog)
                .encode_gray(&gray, 75, 34);
            let o = optimize_jpeg(&j).expect("gray output must parse");
            assert_eq!(px(&j), px(&o), "prog={prog}");
        }
    }

    #[test]
    fn optimize_third_party_encoder_input() {
        // jpeg-encoder writes standard tables, non-optimized Huffman —
        // exactly the "existing JPEG" case; expect real savings too.
        let (w, h) = (120u32, 90u32);
        let rgb = test_rgb(w, h);
        let mut buf = Vec::new();
        jpeg_encoder::Encoder::new(&mut buf, 85)
            .encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        let o = optimize_jpeg(&buf).expect("jpeg-encoder output must parse");
        assert_eq!(px(&buf), px(&o));
        assert!(o.len() < buf.len(), "{} -> {}", buf.len(), o.len());
    }

    #[test]
    fn metadata_passes_through() {
        let rgb = test_rgb(32, 32);
        let mut buf = Vec::new();
        jpeg_encoder::Encoder::new(&mut buf, 80)
            .encode(&rgb, 32, 32, jpeg_encoder::ColorType::Rgb)
            .unwrap();
        // jpeg-encoder writes a JFIF APP0; it must survive verbatim.
        let o = optimize_jpeg(&buf).unwrap();
        let app0 = b"JFIF\0";
        assert!(o.windows(5).any(|w| w == app0));
    }

    #[test]
    fn hostile_input_never_panics() {
        let rgb = test_rgb(48, 40);
        let j = Encoder::new(75).progressive(true).encode_rgb(&rgb, 48, 40);
        // Truncation at every length.
        for n in 0..j.len() {
            let _ = optimize_jpeg(&j[..n]);
        }
        // Deterministic byte corruption.
        let mut seed = 12345u64;
        for _ in 0..2000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let i = (seed >> 33) as usize % j.len();
            let b = (seed >> 17) as u8;
            let mut m = j.clone();
            m[i] ^= b | 1;
            let _ = optimize_jpeg(&m);
        }
    }

    /// First SOF marker byte of a JPEG (0xC0 baseline / 0xC2 progressive).
    fn sof_marker(j: &[u8]) -> u8 {
        let mut pos = 2;
        loop {
            assert_eq!(j[pos], 0xFF);
            let m = j[pos + 1];
            if (0xC0..=0xC2).contains(&m) {
                return m;
            }
            pos += 2 + ((j[pos + 2] as usize) << 8 | j[pos + 3] as usize);
        }
    }

    #[test]
    fn baseline_only_variant() {
        let rgb = test_rgb(90, 70);
        // Progressive input -> baseline output, pixels identical.
        let j = Encoder::new(80).progressive(true).encode_rgb(&rgb, 90, 70);
        let o = optimize_jpeg_baseline(&j).unwrap();
        assert_eq!(sof_marker(&o), 0xC0);
        assert_eq!(px(&j), px(&o));
        // The unrestricted variant may pick progressive; baseline-only
        // must never be larger than plain baseline re-encoding elsewhere.
        let full = optimize_jpeg(&j).unwrap();
        assert!(o.len() >= full.len());
    }

    #[test]
    fn tables_of_16_bits_are_not_called_baseline() {
        let rgb = test_rgb(90, 70);
        let j = Encoder::new(80).progressive(false).encode_rgb(&rgb, 90, 70);
        // The first DQT segment's first table, in 16 bits per step.
        let at = markers(&j, 0xDB)[0];
        let len = u16::from_be_bytes([j[at + 2], j[at + 3]]) + 64;
        let mut wide = j[..at + 2].to_vec();
        wide.extend(len.to_be_bytes());
        wide.push(0x10 | j[at + 4]);
        wide.extend(j[at + 5..at + 69].iter().flat_map(|&q| [0, q]));
        wide.extend(&j[at + 69..]);
        let o = optimize_jpeg_baseline(&wide).unwrap();
        assert_eq!(sof_marker(&o), 0xC1);
        assert_eq!(px(&o), px(&j));
        assert_eq!(sof_marker(&optimize_jpeg_baseline(&j).unwrap()), 0xC0);
        // Reading our own output gives the same file.
        assert_eq!(optimize_jpeg_baseline(&o).unwrap(), o);
    }

    #[test]
    fn rejects_non_jpeg() {
        assert_eq!(optimize_jpeg(b""), Err(Error::NotJpeg));
        assert_eq!(optimize_jpeg(b"\xff\xd8"), Err(Error::Damaged));
        assert_eq!(optimize_jpeg(&[0u8; 64]), Err(Error::NotJpeg));
        assert_eq!(optimize_jpeg(b"\x89PNG\r\n\x1a\n"), Err(Error::NotJpeg));
    }

    #[test]
    fn jpeg_info_reads_the_frame_header() {
        let rgb = test_rgb(160, 120);
        let j = Encoder::new(80)
            .progressive(true)
            .encode_rgb(&rgb, 160, 120);
        let i = jpeg_info(&j).unwrap();
        assert_eq!(
            (i.width, i.height, i.components, i.progressive),
            (160, 120, 3, true)
        );
        let gray: Vec<u8> = rgb.chunks(3).map(|p| p[0]).collect();
        let g = Encoder::new(80)
            .progressive(false)
            .encode_gray(&gray, 160, 120);
        let i = jpeg_info(&g).unwrap();
        assert_eq!((i.components, i.progressive), (1, false));
        let cmyk = vec![90u8; 160 * 120 * 4];
        let k = Encoder::new(80).encode_cmyk(&cmyk, 160, 120, None);
        assert_eq!(jpeg_info(&k).unwrap().components, 4);
        // A bare SOF with no scan still answers: it is a header probe.
        let sof = j.windows(2).position(|w| w == [0xFF, 0xC2]).unwrap();
        let len = u16::from_be_bytes([j[sof + 2], j[sof + 3]]) as usize;
        let mut bare = vec![0xFF, 0xD8];
        bare.extend_from_slice(&j[sof..sof + 2 + len]);
        assert_eq!(jpeg_info(&bare).unwrap().width, 160);
        // Cut anywhere before the SOF ends: an error, never a panic.
        for n in 0..sof + 2 + len {
            assert!(jpeg_info(&j[..n]).is_err());
        }
        assert!(jpeg_info(b"\xff\xd8\xff\xd9").is_err());
    }

    #[test]
    fn limits_refuse_before_decoding() {
        let rgb = test_rgb(160, 120);
        let j = Encoder::new(80)
            .progressive(true)
            .encode_rgb(&rgb, 160, 120);
        let px = Limits::default().max_pixels(160 * 120);
        assert!(crate::decode_jpeg_with(&j, &px).is_ok());
        assert!(optimize_jpeg_baseline_with(&j, &px).is_ok());
        let px = Limits::default().max_pixels(160 * 120 - 1);
        assert_eq!(
            crate::decode_jpeg_with(&j, &px).err(),
            Some(Error::TooLarge)
        );
        assert_eq!(optimize_jpeg_with(&j, &px).err(), Some(Error::TooLarge));
        // Scans: 0xFF 0xDA never occurs inside entropy data (stuffing).
        let scans = j.windows(2).filter(|w| w == &[0xFF, 0xDA]).count() as u32;
        assert!(scans > 1);
        let sc = Limits::default().max_scans(scans);
        assert!(crate::decode_jpeg_with(&j, &sc).is_ok());
        let sc = Limits::default().max_scans(scans - 1);
        assert_eq!(
            crate::decode_jpeg_with(&j, &sc).err(),
            Some(Error::TooLarge)
        );
        assert!(Limits::default().max_scans >= 64);
        // CMYK goes through the same gate.
        let cmyk = vec![77u8; 160 * 120 * 4];
        let k = Encoder::new(80).encode_cmyk(&cmyk, 160, 120, None);
        let px = Limits::default().max_pixels(160 * 120);
        assert!(crate::decode_cmyk_with(&k, &px).is_ok());
        let px = Limits::default().max_pixels(160 * 120 - 1);
        assert_eq!(
            crate::decode_cmyk_with(&k, &px).err(),
            Some(Error::TooLarge)
        );
    }

    /// One 8x8 gray block whose coefficient 1 starts at -8192 (AC-first
    /// scan at Al=13), followed by refinement scans with Al running 13..0
    /// four times over, each setting the correction bit. Inconsistent
    /// successive approximation drives the value past i16.
    #[test]
    fn inconsistent_refinement_is_refused_not_wrapped() {
        fn seg(o: &mut Vec<u8>, m: u8, p: &[u8]) {
            o.extend_from_slice(&[0xFF, m]);
            o.extend_from_slice(&((p.len() + 2) as u16).to_be_bytes());
            o.extend_from_slice(p);
        }
        let mut o = vec![0xFF, 0xD8];
        let mut dqt = vec![0u8];
        dqt.extend_from_slice(&[1u8; 64]);
        seg(&mut o, 0xDB, &dqt);
        seg(&mut o, 0xC2, &[8, 0, 8, 0, 8, 1, 1, 0x11, 0]);
        // AC table 0: '0' -> 0x00 (EOB), '1' -> 0x01 (run 0, size 1).
        let mut dht = vec![0x10, 2];
        dht.extend_from_slice(&[0u8; 15]);
        dht.extend_from_slice(&[0x00, 0x01]);
        seg(&mut o, 0xC4, &dht);
        seg(&mut o, 0xDA, &[1, 1, 0, 1, 1, 13]);
        o.push(0b1011_1111); // symbol 0x01, magnitude bit 0 (-1), pad
        for _ in 0..4 {
            for al in (0..=13u8).rev() {
                seg(&mut o, 0xDA, &[1, 1, 0, 1, 1, ((al + 1) << 4) | al]);
                o.push(0b0111_1111); // EOB, correction bit 1, pad
            }
        }
        o.extend_from_slice(&[0xFF, 0xD9]);
        let l = Limits::default().max_scans(1000);
        assert!(crate::decode_jpeg_with(&o, &l).is_err());
        assert!(optimize_jpeg_with(&o, &l).is_err());
    }
}
