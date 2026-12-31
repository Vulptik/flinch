//! smallpeg — a from-scratch, dependency-free JPEG encoder in pure Rust.
//!
//! Color transform, DCT, quantization and Huffman coding are all hand-rolled
//! from the JPEG standard (ITU-T T.81). No dependencies, no `unsafe`, and
//! `wasm32-unknown-unknown` is a first-class target.
//!
//! # What the encoder does by default
//!
//! - **Progressive, chosen by measurement.** The scan script is optimized
//!   per image (band split points, point-transform depth, DC precision are
//!   each priced with real statistics passes); both progressive and baseline
//!   entropy streams are then rendered and the smaller one ships. Set
//!   [`Encoder::progressive(false)`](Encoder::progressive) to force baseline
//!   sequential output for targets that cannot take progressive files.
//! - **Per-image optimized Huffman tables**, always on — the encoder is
//!   two-pass by design: pass 1 collects symbol statistics, pass 2 emits the
//!   entropy-coded stream, which is also the structure trellis quantization
//!   needs.
//! - **Trellis quantization.** Every AC coefficient is re-decided by dynamic
//!   programming against the real run-length/EOB structure; the DC
//!   coefficients form per-component DPCM chains and get their own Viterbi
//!   pass.
//! - **AAN scaled DCT**, with descaling folded into the quantization
//!   divisors and verified bit-for-bit against the naive orthonormal
//!   transform in tests.
//! - **Quality-adaptive quantization tables**, with two presets —
//!   [`QuantPreset::Photo`] (the default) and [`QuantPreset::AnnexK`].
//! - **Clipped-pixel deringing.** Pixels at full white decode to 255
//!   whatever value past 255 they are encoded as, so in blocks that mix
//!   white with darker content they are re-chosen as a smooth continuation
//!   of the neighboring edge rising past the clip point. Quantization
//!   ripple then lands above 255, where the decoder's clamp removes it,
//!   instead of showing as haze around text and line art. Photographs are
//!   essentially unaffected. Off at qualities where a quantization step
//!   reaches 1, where it could push coefficients out of baseline range.
//!
//! # Decoding
//!
//! [`decode_jpeg`] decodes grayscale and color JPEGs (baseline and
//! progressive, any sampling) to 8-bit gray or RGB, following the color
//! space conventions mainstream decoders use and their default
//! interpolating chroma upsampling; [`decode_cmyk`] does the same for
//! four-component files without color conversion (see below). Both take
//! untrusted input and return an [`Error`] rather than panic.
//!
//! # Example
//!
//! ```
//! let (width, height) = (64u32, 48u32);
//! let rgb = vec![128u8; (width * height * 3) as usize];
//!
//! let jpeg = smallpeg::Encoder::new(85)
//!     .sampling(smallpeg::Sampling::S420)
//!     .encode_rgb(&rgb, width, height);
//! assert_eq!(&jpeg[..2], &[0xFF, 0xD8]); // SOI
//!
//! // Downsample first when the target is "small" (usually it is):
//! let half = smallpeg::resize_rgb(&rgb, width, height, width / 2, height / 2);
//! let small = smallpeg::Encoder::new(80).encode_rgb(&half, width / 2, height / 2);
//! assert!(small.len() < jpeg.len());
//!
//! // Shrink an existing JPEG without touching its pixels:
//! if let Ok(opt) = smallpeg::optimize_jpeg(&jpeg) {
//!     assert!(opt.len() <= jpeg.len());
//! }
//! ```
//!
//! # CMYK
//!
//! Four-component JPEGs (CMYK and YCCK, common in print-oriented PDFs) can
//! be decoded, resized and re-encoded without ever being converted to RGB:
//! [`decode_cmyk`] returns the stored channel values and the file's Adobe
//! APP14 coding, [`resize_cmyk`] filters each channel linearly, and
//! [`Encoder::encode_cmyk`] writes them back with an APP14 that matches
//! the coding it performed. Whether the values are inverted ("Adobe" CMYK)
//! is never interpreted, so it survives the round trip as long as the
//! decoded [`CmykImage::adobe`] is passed back.
//!
//! ```
//! # let src = smallpeg::Encoder::new(90).encode_cmyk(
//! #     &vec![128u8; 32 * 32 * 4], 32, 32, Some(smallpeg::AdobeTransform::Ycck));
//! let img = smallpeg::decode_cmyk(&src).expect("a four-component JPEG");
//! let (w, h) = (img.width / 2, img.height / 2);
//! let small = smallpeg::resize_cmyk(&img.pixels, img.width, img.height, w, h);
//! let mut enc = smallpeg::Encoder::new(85);
//! if let Some(icc) = smallpeg::jpeg_icc_profile(&src) {
//!     enc = enc.icc_profile(&icc);
//! }
//! let jpeg = enc.encode_cmyk(&small, w, h, img.adobe);
//! # assert_eq!(smallpeg::decode_cmyk(&jpeg).unwrap().adobe, img.adobe);
//! ```
//!
//! # Color profiles
//!
//! The encoder takes raw RGB bytes and never sees the source file, so it
//! cannot know what color space those bytes are in. Output carries no ICC
//! profile unless you attach one with [`Encoder::icc_profile`], and
//! decoders then read it as sRGB. Pixels in another space (Display P3 is
//! the usual case: iPhone photos, macOS screenshots and renders) come out
//! with visibly shifted colors unless the source's profile is forwarded or
//! the pixels are converted to sRGB first. The decoders here, like most
//! image decoding crates, hand back raw pixels and leave the profile aside,
//! so it is easy to drop by accident; [`jpeg_icc_profile`] reads it from
//! the source JPEG. [`optimize_jpeg`] is unaffected: it keeps the input's APPn
//! segments as they are.
//!
//! # Panics
//!
//! The encoding and resizing entry points take the pixel buffer and its
//! dimensions as separate arguments, and panic when they disagree — see the
//! `# Panics` section on each. [`optimize_jpeg`], [`upright_jpeg`] and the
//! decoders take untrusted bytes instead and never panic: they return an [`Error`] for anything
//! they cannot handle safely. Memory follows the declared frame size,
//! not the file size, so for untrusted input check [`jpeg_info`] or pass
//! [`Limits`] with a pixel budget to the `_with` variants.

#![forbid(unsafe_code)]
// The DSP-style loops in this crate index several arrays with one shared
// position; the iterator forms clippy suggests obscure the math.
#![allow(clippy::needless_range_loop)]

mod cmyk;
mod component;
mod dct;
mod decode;
mod dering;
mod document;
mod error;
mod huffman;
#[cfg(feature = "jxl")]
mod jxl;
mod math;
mod meta;
mod mpf;
mod optimize;
mod parallel;
mod progressive;
mod quant;
mod resize;
mod symbols;
mod trellis;
mod upright;

pub use cmyk::{AdobeTransform, CmykImage, decode_cmyk, decode_cmyk_with};
pub use decode::{DecodedImage, decode_jpeg, decode_jpeg_with};
pub use error::Error;
#[cfg(feature = "jxl")]
pub use jxl::{JxlOptions, JxlOutput, jpeg_to_jxl, jpeg_to_jxl_with};
pub use meta::{apply_orientation, jpeg_icc_profile, strip_metadata};
pub use optimize::{
    JpegInfo, Limits, jpeg_info, optimize_jpeg, optimize_jpeg_baseline,
    optimize_jpeg_baseline_with, optimize_jpeg_with,
};
pub use resize::{
    CropRect, crop, fit_within, resize_cmyk, resize_gray, resize_gray_linear, resize_rgb,
    resize_rgb_linear, resize_rgba,
};
pub use upright::{upright_jpeg, upright_jpeg_with};

use crate::component::{Component, Halves, dct_block, interleave_order};
use crate::dct::dequant_scale;
use crate::document::encode_document;
use crate::quant::{
    BASE_QT_CHROMA, BASE_QT_LUMA, BASE_QT_PHOTO_CHROMA, BASE_QT_PHOTO_LUMA, scaled_photo_table,
    scaled_quant_table,
};

#[cfg(all(feature = "parallel", target_arch = "wasm32"))]
compile_error!("feature \"parallel\" is not supported on wasm32 targets (no std threads)");

/// Chroma subsampling mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sampling {
    /// Full chroma resolution (4:4:4).
    S444,
    /// 2x2 chroma subsampling (4:2:0).
    S420,
}

/// Base quantization table preset (scaled by the `quality` setting).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuantPreset {
    /// The ITU T.81 Annex K example tables, as many other encoders use
    /// them. Files come out larger than with `Photo` at equal quality.
    AnnexK,
    /// Tables chosen by measurement (starting point in THIRD_PARTY.md).
    /// The better pick for photographs, documents and scans alike.
    Photo,
}

/// JPEG encoder, configured by chaining the builder methods below.
///
/// Built with [`Encoder::new`] from a quality value; every other setting has
/// a measured default, so `Encoder::new(q).encode_rgb(..)` is the intended
/// way to use this crate.
pub struct Encoder {
    quality: u8,
    sampling: Sampling,
    quant: QuantPreset,
    lambda: f32,
    deadzone: (f32, f32),
    /// AQ-lite (ringing control): (flat pixel-variance threshold, strong
    /// threshold, lambda gain < 1 applied to at-risk blocks, lambda boost
    /// >= 1 applied everywhere else). gain >= 1 disables.
    aq_lite: (f32, f32, f32, f32),
    /// Experimental table-shape tweaks: (chroma step scale, luma HF blend
    /// toward flat). (1.0, 0.0) = untouched presets.
    table_tweak: (f32, f32),
    /// None = pick automatically from the quant preset.
    chroma_lambda_scale: Option<f32>,
    /// Clipped-pixel deringing on luma: (overshoot cap in sample units,
    /// solver sweep limit, also treat black). None = off.
    dering: Option<(f32, u32, bool)>,
    /// CMYK deringing component mask override (None = per-coding default).
    cmyk_dering: Option<u8>,
    progressive: bool,
    /// Worker threads for the parallel stages; 0 = automatic.
    threads: usize,
    icc: Option<Vec<u8>>,
    exif: Option<Vec<u8>>,
}

/// Default rate-distortion trade-off for trellis quantization, in units of
/// (quantization steps)^2 per bit. Tuned on the bench corpus: smaller keeps
/// more coefficients (higher PSNR), larger drops more (smaller files).
const DEFAULT_LAMBDA: f32 = 0.06;

/// AQ-lite (ringing control), kept off: reduced lambda at strong-edge /
/// flat-neighbor sites, optional boost elsewhere. Measured against the
/// SSIM2 + butteraugli-3-norm gate and rejected — the one-sided form is
/// bounded by nearest rounding (baseline JPEG has one table), and the
/// two-sided form pays more in global SSIM2 than it wins in worst-case
/// butteraugli, which as a max statistic does not respond consistently
/// to a binary block classifier. Left as a documented negative result.
const AQ_FLAT_VAR: f32 = 1.0;
const AQ_STRONG_VAR: f32 = 1000.0;
const AQ_GAIN: f32 = 1.0; // >= 1.0 = disabled
const AQ_BOOST: f32 = 1.0;

/// Adaptive deadzone (visual masking): busy blocks hide quantization
/// noise, so their trellis lambda is scaled up by (activity)^alpha, capped.
/// Flat blocks stay at the base lambda — nearest rounding is already the
/// most precise thing the syntax allows there, so masking is one-sided.
const DEADZONE_ALPHA: f32 = 0.0; // masking-direction boost lost to SSIM2; keep off
const DEADZONE_CAP: f32 = 2.0;

/// The coarsest DC step up to `step` with which flat white (DC 1016) decodes
/// as 255, not 254 or less: paper keeps its color. All blocks share the
/// step, so white around text stays the same white. At qualities up to 47
/// (`Photo`) or 67 (`AnnexK`) this can make the DC step finer, with
/// `both_ends` up to 52 or 70.
///
/// With `both_ends`, flat 0 (DC -1024) decodes as 0 too. CMYK needs that, as
/// its paper can be at either end. Elsewhere 0 may come out as 1: nobody
/// sees that, and the steps that suit both are fewer.
pub(crate) fn exact_white(step: u16, both_ends: bool) -> u16 {
    // Whether `dc` lies close enough to a level that decodes right. About
    // halfway between two, the DC trellis is free to pick the wrong one.
    let near = |dc: i32, least: i32, s: i32| {
        let level = (dc + s / 2) / s * s;
        level >= least && (level - dc).abs() * 5 <= s * 2
    };
    // A sample is the DC over 8, rounded, then clamped to 0..=255.
    let exact = |s: i32| near(1016, 1013, s) && (!both_ends || near(1024, 1021, s));
    (1..=step).rev().find(|&s| exact(s as i32)).unwrap_or(1)
}

/// Chroma trellis lambda scale per preset. Annex K's chroma steps are ~6x
/// coarser than luma, so step-unit distortion undervalues the real pixel
/// error of dropping a chroma coefficient — full-strength chroma trellis
/// cost ~2 dB for ~2% there, hence the tiny scale. The Photo preset's
/// chroma steps are about as fine as its luma steps, so its chroma trellis
/// is safe at half strength — and at full strength once the distortion is
/// frequency-weighted (`TRELLIS_FREQ_GAMMA_PHOTO`), which is how the RGB
/// path runs it.
const CHROMA_SCALE_ANNEXK: f32 = 0.05;
const CHROMA_SCALE_PHOTO: f32 = 0.5;
const CHROMA_SCALE_PHOTO_WEIGHTED: f32 = 1.0;

/// Frequency weighting of the AC trellis distortion for the Photo preset
/// on RGB input: coefficient k's squared step-unit error is multiplied by
/// (q_k / geometric mean of the AC steps)^gamma. Plain step units (gamma
/// 0) treat a one-step error the same everywhere; true pixel error (gamma
/// 2) wrecks gradients (see `trellis_ac`). A mild 0.5 makes coarse-step
/// high frequencies a little dearer to drop and fine-step low frequencies
/// a little cheaper, and with it the chroma trellis is best at the luma
/// lambda. Chosen on CLIC 2020 professional at 4:2:0 (0.35-1.0 plateau or
/// worse); on images held out from that choice (CLIC mobile, Kodak,
/// rendered documents) output is 0-2% smaller at 4:2:0 and 2-3.5% at
/// 4:4:4 at equal SSIMULACRA2 / butteraugli, at the same encode time.
/// Annex K, grayscale and CMYK keep plain step units (not measured).
const TRELLIS_FREQ_GAMMA_PHOTO: f32 = 0.5;

/// Chroma quant-step multiplier for the Photo preset at 4:4:4. Photo's
/// chroma table is about as fine as its luma table, which is balanced at
/// 4:2:0; at 4:4:4 chroma has four times the samples and that table
/// overspends on it. Doubling the chroma steps was 5-10% smaller at equal SSIMULACRA2
/// and 9-14% at equal butteraugli on photos held out from the choice of
/// factor (CLIC 2020 mobile, Kodak), and neutral to slightly better on
/// rendered documents. 2.5 and 3 won further at high quality but lost
/// around SSIMULACRA2 70, documents included. Measured up to quality 95;
/// above that it fades to 1 so quality 100 keeps all-1 tables. (Measured
/// with the tables used up to 0.20.)
fn photo_444_chroma_factor(quality: u8) -> f32 {
    (1.0 + (100.0 - quality as f32) / 5.0).clamp(1.0, 2.0)
}

/// Clipped-pixel deringing (see `dering`): luma pixels at full white may
/// be pushed up to this far past 255 along the neighboring edge's slope,
/// with at most this many solver sweeps. Measured on rendered documents
/// (Latin and Japanese text, tables, charts): 17-19% smaller at equal
/// SSIMULACRA2 and 10-13% at equal butteraugli, with 48 and 64 tied and
/// 32 slightly behind; photographs are neutral (within 0.2%). Black is
/// left alone: dark ink carried almost none of the gain.
const DERING_CAP: f32 = 48.0;
/// Hard limit on the overshoot, whatever `Encoder::dering` asks for: keeps
/// the coefficient-range argument in `make_dering` valid.
const DERING_CAP_MAX: f32 = 64.0;
/// Largest coefficient magnitude baseline JPEG can code (see `push_block`).
const COEF_MAX: f32 = 1023.0;
const DERING_SWEEPS: u32 = 10;

/// Output slots for one band of MCU rows, per component: its blocks and the
/// counts of their AC symbols (see `dct_block`).
struct RowsOut<'a> {
    raw: [Halves<'a>; 3],
    ac_freq: &'a mut [[u32; 256]; 3],
}

// The lines below are functions of their own, not inlined: a WebAssembly
// engine starts with quickly compiled code and moves to the optimized one
// when a function is called again, so a loop over the whole image inside one
// call would run slowly to its end.
#[inline(always)]
fn cbcr(p: &[u8]) -> (f32, f32) {
    let (rr, gg, bb) = (p[0] as f32, p[1] as f32, p[2] as f32);
    (
        -0.168736 * rr - 0.331264 * gg + 0.5 * bb + 128.0,
        0.5 * rr - 0.418688 * gg - 0.081312 * bb + 128.0,
    )
}

#[inline(never)]
fn luma_line(src: &[u8], dst: &mut [f32]) {
    for (d, p) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
        *d = 0.299 * p[0] as f32 + 0.587 * p[1] as f32 + 0.114 * p[2] as f32;
    }
}

#[inline(never)]
fn chroma_line(src: &[u8], cb: &mut [f32], cr: &mut [f32]) {
    for ((b, r), p) in cb.iter_mut().zip(cr).zip(src.as_chunks::<3>().0) {
        (*b, *r) = cbcr(p);
    }
}

#[inline(never)]
fn half_chroma_line(top: &[u8], bottom: &[u8], cb: &mut [f32], cr: &mut [f32]) {
    let w = top.len() / 3;
    for (cx, (cb, cr)) in cb.iter_mut().zip(cr).enumerate() {
        let x0 = (cx * 2).min(w - 1);
        let x1 = (cx * 2 + 1).min(w - 1);
        let (b00, r00) = cbcr(&top[x0 * 3..][..3]);
        let (b01, r01) = cbcr(&top[x1 * 3..][..3]);
        let (b10, r10) = cbcr(&bottom[x0 * 3..][..3]);
        let (b11, r11) = cbcr(&bottom[x1 * 3..][..3]);
        *cb = (b00 + b01 + b10 + b11) * 0.25;
        *cr = (r00 + r01 + r10 + r11) * 0.25;
    }
}

impl Encoder {
    /// New encoder at the given quality, on the usual 1-100 JPEG scale
    /// (values outside it are clamped, not rejected).
    ///
    /// Defaults: 4:2:0 subsampling, [`QuantPreset::Photo`] tables, trellis
    /// quantization on, clipped-pixel deringing on, progressive output.
    pub fn new(quality: u8) -> Self {
        Self {
            quality: quality.clamp(1, 100),
            sampling: Sampling::S420,
            quant: QuantPreset::Photo,
            lambda: DEFAULT_LAMBDA,
            deadzone: (DEADZONE_ALPHA, DEADZONE_CAP),
            aq_lite: (AQ_FLAT_VAR, AQ_STRONG_VAR, AQ_GAIN, AQ_BOOST),
            table_tweak: (1.0, 0.0),
            chroma_lambda_scale: None,
            dering: Some((DERING_CAP, DERING_SWEEPS, false)),
            cmyk_dering: None,
            progressive: true,
            threads: 0,
            icc: None,
            exif: None,
        }
    }

    /// Chroma subsampling mode. Defaults to [`Sampling::S420`].
    pub fn sampling(mut self, sampling: Sampling) -> Self {
        self.sampling = sampling;
        self
    }

    /// Choose the base quantization tables.
    pub fn quant_preset(mut self, preset: QuantPreset) -> Self {
        self.quant = preset;
        self
    }

    /// The luma and chroma tables at this quality.
    fn quant_tables(&self) -> [[u16; 64]; 2] {
        let q = self.quality;
        let mut tables = match self.quant {
            QuantPreset::AnnexK => {
                [&BASE_QT_LUMA, &BASE_QT_CHROMA].map(|b| scaled_quant_table(b, q))
            }
            QuantPreset::Photo => {
                let mut t =
                    [&BASE_QT_PHOTO_LUMA, &BASE_QT_PHOTO_CHROMA].map(|b| scaled_photo_table(b, q));
                if q < 100 {
                    // A step of 1 would turn deringing off (see
                    // `make_dering`), which costs text more than it gives.
                    t[0] = t[0].map(|v| v.max(2));
                }
                t
            }
        };
        tables[0][0] = exact_white(tables[0][0], false);
        tables
    }

    /// Progressive output is the default: the scan script is optimized per
    /// image and the result still has to beat the baseline render to ship.
    /// Pass `false` to force baseline sequential output (single scan,
    /// maximum decoder compatibility — e.g. JPEGs embedded in PDFs, where
    /// progressive support across viewers is not a safe bet).
    ///
    /// This method and the `false` (baseline) mode are stable API:
    /// downstream users pin their compatibility guarantees on it.
    pub fn progressive(mut self, on: bool) -> Self {
        self.progressive = on;
        self
    }

    /// Number of worker threads used with the `parallel` feature. `0` (the
    /// default) uses the available cores, up to 8; a count above 64 is
    /// taken as 64. Small images use fewer than asked for, down to the
    /// calling thread alone, since starting threads would cost more than
    /// it saves. The output is the same for any count; without the feature
    /// everything runs on the calling thread.
    pub fn threads(mut self, n: usize) -> Self {
        self.threads = n;
        self
    }

    /// Embed an ICC color profile (the raw profile bytes) in the output,
    /// as the standard `ICC_PROFILE` APP2 marker sequence — chunked when
    /// the profile exceeds one segment's capacity (65,519 bytes). Profiles
    /// larger than the format's hard limit of 255 chunks (~16.7 MB) are
    /// not emitted. Stable API.
    ///
    /// Without a profile, decoders treat the output as sRGB. When the
    /// pixels come from a non-sRGB source (Display P3 and the like),
    /// forward that source's profile here, or the colors shift. See
    /// [Color profiles](crate#color-profiles).
    ///
    /// ```
    /// # let (rgb, width, height) = (vec![0u8; 16 * 16 * 3], 16u32, 16u32);
    /// # let source_jpeg: &[u8] = &[];
    /// // or the profile your image decoder read from another kind of file
    /// let source_icc = smallpeg::jpeg_icc_profile(source_jpeg);
    ///
    /// let mut enc = smallpeg::Encoder::new(85);
    /// if let Some(icc) = &source_icc {
    ///     enc = enc.icc_profile(icc);
    /// }
    /// let jpeg = enc.encode_rgb(&rgb, width, height);
    /// # assert_eq!(&jpeg[..2], &[0xFF, 0xD8]);
    /// ```
    pub fn icc_profile(mut self, profile: &[u8]) -> Self {
        self.icc = Some(profile.to_vec());
        self
    }

    /// Embed EXIF metadata (the TIFF stream, without the `Exif\0\0`
    /// header) as an APP1 marker. EXIF is defined as a single segment, so
    /// payloads over 65,527 bytes are not emitted. Stable API.
    pub fn exif(mut self, tiff: &[u8]) -> Self {
        self.exif = Some(tiff.to_vec());
        self
    }

    /// Render the APP1 (EXIF) and APP2 (ICC) segments placed right after
    /// the JFIF APP0 header, in that order — the layout common tools
    /// produce when a file carries both.
    fn app_markers(&self) -> Vec<u8> {
        let mut out = Vec::new();
        if let Some(tiff) = self.exif.as_deref()
            && tiff.len() <= 65533 - 6
        {
            out.extend_from_slice(&[0xFF, 0xE1]);
            out.extend_from_slice(&((2 + 6 + tiff.len()) as u16).to_be_bytes());
            out.extend_from_slice(b"Exif\0\0");
            out.extend_from_slice(tiff);
        }
        if let Some(icc) = self.icc.as_deref() {
            const CHUNK: usize = 65533 - 14; // len field + "ICC_PROFILE\0" + seq/count
            let chunks = icc.chunks(CHUNK.max(1));
            let n = chunks.len();
            if (1..=255).contains(&n) && !icc.is_empty() {
                for (i, c) in chunks.enumerate() {
                    out.extend_from_slice(&[0xFF, 0xE2]);
                    out.extend_from_slice(&((2 + 12 + 2 + c.len()) as u16).to_be_bytes());
                    out.extend_from_slice(b"ICC_PROFILE\0");
                    out.push(i as u8 + 1);
                    out.push(n as u8);
                    out.extend_from_slice(c);
                }
            }
        }
        out
    }

    /// Override the trellis rate-distortion lambda. Exposed for tuning;
    /// the default is right for almost everyone.
    #[doc(hidden)]
    pub fn trellis_lambda(mut self, lambda: f32) -> Self {
        self.lambda = lambda.max(0.0);
        self
    }

    /// Override the chroma lambda scale. Exposed for tuning.
    #[doc(hidden)]
    pub fn trellis_chroma_scale(mut self, scale: f32) -> Self {
        self.chroma_lambda_scale = Some(scale.max(0.0));
        self
    }

    /// Override the AQ-lite ringing-control parameters. Exposed for tuning.
    #[doc(hidden)]
    pub fn aq_lite(mut self, flat_var: f32, strong_var: f32, gain: f32, boost: f32) -> Self {
        self.aq_lite = (
            flat_var.max(0.0),
            strong_var.max(0.0),
            gain.max(0.0),
            boost.max(1.0),
        );
        self
    }

    /// Override the adaptive-deadzone masking strength. Exposed for tuning.
    #[doc(hidden)]
    pub fn deadzone(mut self, alpha: f32, cap: f32) -> Self {
        self.deadzone = (alpha.max(0.0), cap.max(1.0));
        self
    }

    /// Experimental quant-table shape tweaks. Exposed for tuning.
    #[doc(hidden)]
    pub fn table_tweak(mut self, chroma_scale: f32, luma_hf_blend: f32) -> Self {
        self.table_tweak = (chroma_scale.max(0.05), luma_hf_blend.clamp(0.0, 1.0));
        self
    }

    /// Turn clipped-pixel deringing on (the default) or off.
    ///
    /// It pays off on content with exact-white areas next to hard edges:
    /// rendered documents, screenshots, line art (17–19% smaller at equal
    /// SSIMULACRA2 on rendered documents). Images that are themselves
    /// decoded JPEGs, such as those re-compressed out of PDFs, measured
    /// neutral while encoding about 25% slower, so turning it off there
    /// saves time at no cost. Stable API.
    pub fn deringing(mut self, on: bool) -> Self {
        self.dering = on.then_some((DERING_CAP, DERING_SWEEPS, false));
        self
    }

    /// Clipped-pixel deringing parameters. Exposed for tuning; pass
    /// `sweeps == 0` to turn it off.
    #[doc(hidden)]
    pub fn dering(mut self, cap: f32, sweeps: u32, low: bool) -> Self {
        self.dering = (sweeps > 0).then_some((cap, sweeps, low));
        self
    }

    /// Which components of `encode_cmyk` output are deringed (bit i =
    /// component i). Exposed for tuning.
    #[doc(hidden)]
    pub fn cmyk_dering(mut self, mask: u8) -> Self {
        self.cmyk_dering = Some(mask);
        self
    }

    /// Deringing for a component quantized with `qt`, if enabled. Off when
    /// any step is 1: samples pushed past the clip points widen a block's
    /// range beyond 255, and at step 1 its coefficients can then exceed
    /// what baseline JPEG can code (AC size 10, |c| <= 1023). With every
    /// step at 2 or more, even the widest overshot block (range 255 plus
    /// twice the cap) stays well inside.
    fn make_dering(&self, qt: &[u16; 64]) -> Option<dering::Dering> {
        if qt.iter().any(|&q| q < 2) {
            return None;
        }
        self.dering
            .map(|(cap, sweeps, low)| dering::Dering::new(cap.min(DERING_CAP_MAX), sweeps, low))
    }

    fn chroma_scale(&self) -> f32 {
        self.chroma_lambda_scale.unwrap_or(match self.quant {
            QuantPreset::AnnexK => CHROMA_SCALE_ANNEXK,
            QuantPreset::Photo => CHROMA_SCALE_PHOTO,
        })
    }

    /// (chroma lambda scale, distortion frequency-weight gamma) for the RGB
    /// path, where the Photo preset pairs weighting with a full-strength
    /// chroma trellis. An explicit `chroma_lambda_scale` still wins.
    fn rgb_trellis_tuning(&self) -> (f32, f32) {
        match self.quant {
            QuantPreset::AnnexK => (self.chroma_scale(), 0.0),
            QuantPreset::Photo => (
                self.chroma_lambda_scale
                    .unwrap_or(CHROMA_SCALE_PHOTO_WEIGHTED),
                TRELLIS_FREQ_GAMMA_PHOTO,
            ),
        }
    }

    /// Encode interleaved 8-bit RGB pixels.
    ///
    /// # Panics
    ///
    /// Panics if `rgb.len()` is not exactly `width * height * 3`, or if
    /// either dimension is 0 or above 65535 (the JPEG frame-header limit).
    pub fn encode_rgb(&self, rgb: &[u8], width: u32, height: u32) -> Vec<u8> {
        match self.encode_rgb_until(rgb, width, height, || false) {
            Some(jpeg) => jpeg,
            None => unreachable!("an encode that is never stopped always finishes"),
        }
    }

    /// Like [`Encoder::encode_rgb`], but checks `stop` between encoding
    /// stages and returns `None` as soon as it returns `true`, to abandon an
    /// encode whose result is no longer needed. With the `parallel` feature
    /// a stage takes at most a few tens of milliseconds at 2560x1440.
    ///
    /// # Panics
    ///
    /// Same as [`Encoder::encode_rgb`].
    pub fn encode_rgb_until(
        &self,
        rgb: &[u8],
        width: u32,
        height: u32,
        stop: impl Fn() -> bool + Sync,
    ) -> Option<Vec<u8>> {
        assert_eq!(rgb.len() as u64, samples(width, height, 3));
        assert!(width > 0 && height > 0 && width <= 65535 && height <= 65535);
        let (w, h) = (width as usize, height as usize);
        let [mut qt_luma, mut qt_chroma] = self.quant_tables();
        let (tw_c, tw_b) = self.table_tweak;
        // The tweak overrides the automatic 4:4:4 chroma scale, so tuning
        // runs see exactly the factor they set.
        let chroma_factor = if tw_c != 1.0 {
            tw_c
        } else if self.sampling == Sampling::S444 && self.quant == QuantPreset::Photo {
            photo_444_chroma_factor(self.quality)
        } else {
            1.0
        };
        if chroma_factor != 1.0 {
            for v in qt_chroma.iter_mut() {
                *v = ((*v as f32 * chroma_factor).round() as i32).clamp(1, 255) as u16;
            }
        }
        if tw_b > 0.0 {
            for v in qt_luma.iter_mut() {
                let blended = math::exp(math::ln(*v as f32) * (1.0 - tw_b) + math::ln(16.0) * tw_b);
                *v = (blended.round() as i32).clamp(1, 255) as u16;
            }
        }
        // Luma block grid must cover whole MCUs (2x2 blocks in 4:2:0).
        let (h2, v2) = match self.sampling {
            Sampling::S444 => (1usize, 1usize),
            Sampling::S420 => (2, 2),
        };
        let mcu_w = ceil_div(w, 8 * h2);
        let mcu_h = ceil_div(h, 8 * v2);
        let lbw = mcu_w * h2;
        let (cw, chh) = (ceil_div(w, h2), ceil_div(h, v2)); // chroma sample dims

        let comps = {
            let recip_l = dequant_scale(&qt_luma);
            let recip_c = dequant_scale(&qt_chroma);
            let der = self.make_dering(&qt_luma);

            // No blocks reserved here: they are allocated in place below,
            // whole, so that bands of rows can be written into them.
            let mut comps = vec![
                Component::with_grid(
                    lbw,
                    ceil_div(w, 8),
                    ceil_div(h, 8),
                    h2 as u8,
                    v2 as u8,
                    0,
                    0,
                ),
                Component::with_grid(mcu_w, ceil_div(cw, 8), ceil_div(chh, 8), 1, 1, 1, 0),
                Component::with_grid(mcu_w, ceil_div(cw, 8), ceil_div(chh, 8), 1, 1, 1, 0),
            ];

            // Color-convert and DCT one MCU row at a time: the strips below are
            // the only pixel-domain buffers, so peak memory stays proportional
            // to the coefficients, not to three full f32 planes. Strips are
            // padded to whole MCUs (edge replication baked in) so block
            // extraction is branch-free.
            //
            // MCU rows are independent, so bands of rows are encoded in
            // parallel, each writing its blocks in place.
            let ypw = lbw * 8;
            let cpw = mcu_w * 8;
            let (luma_row, chroma_row) = (lbw * v2, mcu_w);
            // The `high` parts in a row, so that they leave one piece of free
            // memory behind.
            let rows = [luma_row, chroma_row, chroma_row];
            for (c, row) in comps.iter_mut().zip(rows) {
                c.raw.low = vec![[0; 64]; row * mcu_h];
            }
            for (c, row) in comps.iter_mut().zip(rows) {
                c.raw.high = vec![[0; 64]; row * mcu_h];
            }
            let encode_rows = |first: usize, out: RowsOut<'_>| {
                let RowsOut {
                    raw: [y, mut cb, mut cr],
                    ac_freq: [y_freq, cb_freq, cr_freq],
                } = out;
                let mut ystrip = vec![0f32; ypw * 8 * v2];
                let mut cbstrip = vec![0f32; cpw * 8];
                let mut crstrip = vec![0f32; cpw * 8];
                let mut px = [0f32; 64];
                for k in 0..cb.0.len() / chroma_row {
                    let my = first + k;
                    for r in 0..8 * v2 {
                        let sy = (my * 8 * v2 + r).min(h - 1);
                        let src = &rgb[sy * w * 3..][..w * 3];
                        let dst = &mut ystrip[r * ypw..][..ypw];
                        luma_line(src, &mut dst[..w]);
                        let last = dst[w - 1];
                        dst[w..].fill(last);
                    }
                    if h2 == 2 {
                        // 4:2:0 — per-pixel conversion, then the same box average
                        // (identical arithmetic order to the old plane pipeline).
                        for r in 0..8 {
                            // Clamp in chroma sample space so padded rows replicate
                            // the last real chroma row (not a recomputed variant).
                            let cy = (my * 8 + r).min(chh - 1);
                            let y0 = (cy * 2).min(h - 1);
                            let y1 = (cy * 2 + 1).min(h - 1);
                            half_chroma_line(
                                &rgb[y0 * w * 3..][..w * 3],
                                &rgb[y1 * w * 3..][..w * 3],
                                &mut cbstrip[r * cpw..][..cw],
                                &mut crstrip[r * cpw..][..cw],
                            );
                            let (lb, lr) = (cbstrip[r * cpw + cw - 1], crstrip[r * cpw + cw - 1]);
                            cbstrip[r * cpw + cw..(r + 1) * cpw].fill(lb);
                            crstrip[r * cpw + cw..(r + 1) * cpw].fill(lr);
                        }
                    } else {
                        for r in 0..8 {
                            let sy = (my * 8 + r).min(h - 1);
                            chroma_line(
                                &rgb[sy * w * 3..][..w * 3],
                                &mut cbstrip[r * cpw..][..w],
                                &mut crstrip[r * cpw..][..w],
                            );
                            let (lb, lr) = (cbstrip[r * cpw + w - 1], crstrip[r * cpw + w - 1]);
                            cbstrip[r * cpw + w..(r + 1) * cpw].fill(lb);
                            crstrip[r * cpw + w..(r + 1) * cpw].fill(lr);
                        }
                    }
                    let mut slots = y.0[k * luma_row..][..luma_row]
                        .iter_mut()
                        .zip(&mut y.1[k * luma_row..][..luma_row]);
                    for br in 0..v2 {
                        for bx in 0..lbw {
                            for yy in 0..8 {
                                let row = &ystrip[(br * 8 + yy) * ypw + bx * 8..][..8];
                                for (d, &sv) in px[yy * 8..yy * 8 + 8].iter_mut().zip(row) {
                                    *d = sv - 128.0;
                                }
                            }
                            if let Some(d) = &der {
                                d.apply(&mut px);
                            }
                            if let Some(slot) = slots.next() {
                                dct_block(&mut px, &recip_l, slot, y_freq);
                            }
                        }
                    }
                    for (strip, raw, freq) in [
                        (&cbstrip, &mut cb, &mut *cb_freq),
                        (&crstrip, &mut cr, &mut *cr_freq),
                    ] {
                        let low = &mut raw.0[k * chroma_row..][..chroma_row];
                        let high = &mut raw.1[k * chroma_row..][..chroma_row];
                        for bx in 0..mcu_w {
                            for yy in 0..8 {
                                let row = &strip[yy * cpw + bx * 8..][..8];
                                for (d, &sv) in px[yy * 8..yy * 8 + 8].iter_mut().zip(row) {
                                    *d = sv - 128.0;
                                }
                            }
                            let slot = (&mut low[bx], &mut high[bx]);
                            dct_block(&mut px, &recip_c, slot, freq);
                        }
                    }
                }
            };
            let blocks = (luma_row + 2 * chroma_row) * mcu_h;
            let workers = parallel::threads(self.threads, blocks).min(mcu_h);
            {
                let [cy, ccb, ccr] = comps.as_mut_slice() else {
                    unreachable!("RGB encodes three components")
                };
                let band = mcu_h.div_ceil(workers);
                let mut freqs = vec![[[0u32; 256]; 3]; workers];
                let bands = (cy.raw.chunks_mut(band * luma_row))
                    .zip(ccb.raw.chunks_mut(band * chroma_row))
                    .zip(ccr.raw.chunks_mut(band * chroma_row))
                    .zip(&mut freqs)
                    .enumerate()
                    .map(|(i, (((y, cb), cr), ac_freq))| {
                        let raw = [y, cb, cr];
                        (i * band, RowsOut { raw, ac_freq })
                    });
                parallel::for_each(bands, |(first, out)| encode_rows(first, out));
                for freq in &freqs {
                    for (c, freq) in [&mut *cy, ccb, ccr].into_iter().zip(freq) {
                        for (sum, n) in c.ac_freq.iter_mut().zip(freq) {
                            *sum += n;
                        }
                    }
                }
            }
            comps
        };
        if stop() {
            return None;
        }

        let order = interleave_order(&comps, mcu_w, mcu_h);
        let (chroma_scale, freq_gamma) = self.rgb_trellis_tuning();
        encode_document(
            comps,
            &order,
            &[qt_luma, qt_chroma],
            width as u16,
            height as u16,
            &self.app_markers(),
            self.lambda,
            chroma_scale,
            freq_gamma,
            self.progressive,
            self.deadzone,
            self.aq_lite,
            true,
            self.threads,
            &stop,
        )
    }

    /// Encode 8-bit grayscale pixels.
    ///
    /// # Panics
    ///
    /// Panics if `gray.len()` is not exactly `width * height`, or if either
    /// dimension is 0 or above 65535 (the JPEG frame-header limit).
    pub fn encode_gray(&self, gray: &[u8], width: u32, height: u32) -> Vec<u8> {
        assert_eq!(gray.len() as u64, samples(width, height, 1));
        assert!(width > 0 && height > 0 && width <= 65535 && height <= 65535);
        let (w, h) = (width as usize, height as usize);
        let [qt, _] = self.quant_tables();
        let bw = ceil_div(w, 8);
        let bh = ceil_div(h, 8);
        let c = {
            let recip = dequant_scale(&qt);
            let der = self.make_dering(&qt);
            let mut c = Component::with_grid(bw, bw, bh, 1, 1, 0, bw * bh);
            let mut px = [0f32; 64];
            for by in 0..bh {
                for bx in 0..bw {
                    if bx * 8 + 8 <= w && by * 8 + 8 <= h {
                        for yy in 0..8 {
                            let row = &gray[(by * 8 + yy) * w + bx * 8..][..8];
                            for (d, &sv) in px[yy * 8..yy * 8 + 8].iter_mut().zip(row) {
                                *d = sv as f32 - 128.0;
                            }
                        }
                    } else {
                        for yy in 0..8 {
                            for xx in 0..8 {
                                let sx = (bx * 8 + xx).min(w - 1);
                                let sy = (by * 8 + yy).min(h - 1);
                                px[yy * 8 + xx] = gray[sy * w + sx] as f32 - 128.0;
                            }
                        }
                    }
                    if let Some(d) = &der {
                        d.apply(&mut px);
                    }
                    c.push_block(&mut px, &recip);
                }
            }
            c
        };
        let order: Vec<(usize, usize)> = (0..bw * bh).map(|i| (0, i)).collect();
        encode_document(
            vec![c],
            &order,
            &[qt],
            width as u16,
            height as u16,
            &self.app_markers(),
            self.lambda,
            self.chroma_scale(),
            0.0,
            self.progressive,
            self.deadzone,
            self.aq_lite,
            true,
            self.threads,
            &|| false,
        )
        .unwrap_or_else(|| unreachable!("an encode that is never stopped always finishes"))
    }
}

// ---------------------------------------------------------------- helpers

fn ceil_div(a: usize, b: usize) -> usize {
    a.div_ceil(b)
}

/// How many samples an image of this size has. In `usize` the product can
/// wrap around on 32-bit targets, to a length that a wrong buffer has.
fn samples(width: u32, height: u32, channels: usize) -> u64 {
    (width as u64 * height as u64).saturating_mul(channels as u64)
}

// ---------------------------------------------------------------- tests

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quant::ZIGZAG;

    fn psnr(a: &[u8], b: &[u8]) -> f64 {
        let mse: f64 = a
            .iter()
            .zip(b)
            .map(|(&x, &y)| {
                let d = x as f64 - y as f64;
                d * d
            })
            .sum::<f64>()
            / a.len() as f64;
        10.0 * (255.0f64 * 255.0 / mse).log10()
    }

    fn test_image(w: u32, h: u32) -> Vec<u8> {
        let mut rgb = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                rgb.push((x * 255 / w) as u8);
                rgb.push((y * 255 / h) as u8);
                rgb.push(((x + y) * 128 / (w + h)) as u8);
            }
        }
        rgb
    }

    #[test]
    fn roundtrip_rgb_444() {
        let (w, h) = (65u32, 41u32); // non-multiple-of-8 on purpose
        let rgb = test_image(w, h);
        let jpg = Encoder::new(90)
            .sampling(Sampling::S444)
            .encode_rgb(&rgb, w, h);
        let img = image::load_from_memory(&jpg).expect("decodable");
        assert_eq!((img.width(), img.height()), (w, h));
        let dec = img.to_rgb8();
        assert!(psnr(&rgb, dec.as_raw()) > 30.0, "psnr too low");
    }

    /// The (id, natural-order table) pairs of every DQT in `jpg`.
    fn dqt_tables(jpg: &[u8]) -> Vec<(u8, [u16; 64])> {
        let mut out = Vec::new();
        let mut i = 2;
        while i + 4 <= jpg.len() && jpg[i] == 0xFF && jpg[i + 1] != 0xDA {
            let len = u16::from_be_bytes([jpg[i + 2], jpg[i + 3]]) as usize;
            if jpg[i + 1] == 0xDB {
                let mut t = [0u16; 64];
                for k in 0..64 {
                    t[ZIGZAG[k]] = jpg[i + 5 + k] as u16;
                }
                out.push((jpg[i + 4], t));
            }
            i += 2 + len;
        }
        out
    }

    #[test]
    fn rgb_trellis_tuning_follows_preset() {
        let photo = Encoder::new(80);
        assert_eq!(
            photo.rgb_trellis_tuning(),
            (CHROMA_SCALE_PHOTO_WEIGHTED, TRELLIS_FREQ_GAMMA_PHOTO)
        );
        let annexk = Encoder::new(80).quant_preset(QuantPreset::AnnexK);
        assert_eq!(annexk.rgb_trellis_tuning(), (CHROMA_SCALE_ANNEXK, 0.0));
        let manual = Encoder::new(80).trellis_chroma_scale(0.25);
        assert_eq!(manual.rgb_trellis_tuning().0, 0.25);
    }

    #[test]
    fn equal_quantization_tables_are_written_once() {
        let (w, h) = (64u32, 48u32);
        let rgb = test_image(w, h);
        for progressive in [false, true] {
            for (q, preset, tables) in [
                (50, QuantPreset::Photo, 2),
                (100, QuantPreset::Photo, 1),
                (100, QuantPreset::AnnexK, 1),
                (75, QuantPreset::AnnexK, 2),
            ] {
                let jpg = Encoder::new(q)
                    .quant_preset(preset)
                    .progressive(progressive)
                    .encode_rgb(&rgb, w, h);
                assert_eq!(dqt_tables(&jpg).len(), tables, "q{q}");
                let img = image::load_from_memory(&jpg).unwrap().to_rgb8();
                assert!(psnr(&rgb, &img) > 25.0, "q{q}");
            }
        }
    }

    /// On a page with ink, where the DC of a white block is not free of its
    /// neighbors as on a blank one.
    #[test]
    fn white_paper_is_exact_at_every_quality() {
        let (w, h) = (160usize, 64usize);
        // Strokes in every third block; the others are all white.
        let ink = |x: usize, y: usize| x / 8 % 3 == 1 && y / 8 % 2 == 1 && (x * 5 + y) % 7 < 3;
        let page: Vec<u8> = (0..w * h)
            .map(|i| if ink(i % w, i / w) { 20 } else { 255 })
            .collect();
        let rgb: Vec<u8> = page.iter().flat_map(|&v| [v; 3]).collect();
        let cmyk: Vec<u8> = page.iter().flat_map(|&v| [255, 255, 255, v]).collect();
        let (pw, ph) = (w as u32, h as u32);
        let check = |px: &[u8], n: usize, what: &str| {
            for (i, p) in px.chunks_exact(n).enumerate() {
                if i / w / 8 % 2 == 0 {
                    assert!(p.iter().all(|&v| v == 255), "{what} pixel {i}: {p:?}");
                }
            }
        };
        for q in 1..=100 {
            for preset in [QuantPreset::Photo, QuantPreset::AnnexK] {
                let e = Encoder::new(q)
                    .quant_preset(preset)
                    .sampling(Sampling::S444);
                let what = format!("q{q} {preset:?}");
                for j in [e.encode_rgb(&rgb, pw, ph), e.encode_gray(&page, pw, ph)] {
                    let ours = decode_jpeg(&j).unwrap();
                    check(&ours.pixels, ours.channels as usize, &what);
                    let img = image::load_from_memory(&j).unwrap().to_rgb8();
                    check(&img, 3, &what);
                }
                let j = e.encode_cmyk(&cmyk, pw, ph, Some(AdobeTransform::Cmyk));
                check(&decode_cmyk(&j).unwrap().pixels, 4, &what);
                // YCCK codes this paper as Y = 0; then paper stored as 0.
                let j = e.encode_cmyk(&cmyk, pw, ph, Some(AdobeTransform::Ycck));
                check(&decode_cmyk(&j).unwrap().pixels, 4, &what);
                let ink: Vec<u8> = cmyk.iter().map(|v| 255 - v).collect();
                let j = e.encode_cmyk(&ink, pw, ph, None);
                let back = decode_cmyk(&j).unwrap().pixels;
                check(&back.iter().map(|v| 255 - v).collect::<Vec<_>>(), 4, &what);
            }
        }
    }

    #[test]
    fn photo_tables_keep_deringing_below_quality_100() {
        for q in 1..100 {
            let e = Encoder::new(q);
            assert!(e.make_dering(&e.quant_tables()[0]).is_some(), "q{q}");
        }
        assert_eq!(Encoder::new(100).quant_tables(), [[1; 64]; 2]);
    }

    /// A higher quality never makes a step coarser.
    #[test]
    fn photo_tables_get_finer_with_quality() {
        for q in 1..100 {
            let (a, b) = (Encoder::new(q), Encoder::new(q + 1));
            for (a, b) in a.quant_tables().iter().zip(&b.quant_tables()) {
                assert!(a.iter().zip(b).all(|(a, b)| a >= b), "q{q}");
            }
        }
    }

    #[test]
    fn photo_444_doubles_chroma_steps() {
        let (w, h) = (64u32, 48u32);
        let rgb = test_image(w, h);
        let tables =
            |q: u8, s: Sampling| dqt_tables(&Encoder::new(q).sampling(s).encode_rgb(&rgb, w, h));
        for q in [50u8, 75, 95] {
            let (t420, t444) = (tables(q, Sampling::S420), tables(q, Sampling::S444));
            assert_eq!(t420[0], t444[0], "luma unchanged at q{q}");
            for k in 0..64 {
                let chroma = t420.last().unwrap().1[k];
                assert_eq!(t444[1].1[k], (chroma * 2).min(255), "q{q} step {k}");
            }
        }
        // Quality 100 keeps all-1 tables; AnnexK is untouched.
        assert!(
            tables(100, Sampling::S444)
                .iter()
                .all(|(_, t)| t.iter().all(|&v| v == 1))
        );
        let ak = |s: Sampling| {
            dqt_tables(
                &Encoder::new(75)
                    .quant_preset(QuantPreset::AnnexK)
                    .sampling(s)
                    .encode_rgb(&rgb, w, h),
            )
        };
        assert_eq!(ak(Sampling::S420), ak(Sampling::S444));
    }

    #[test]
    fn roundtrip_rgb_420() {
        let (w, h) = (130u32, 97u32);
        let rgb = test_image(w, h);
        let jpg = Encoder::new(85).encode_rgb(&rgb, w, h);
        let img = image::load_from_memory(&jpg).expect("decodable");
        assert_eq!((img.width(), img.height()), (w, h));
        let dec = img.to_rgb8();
        assert!(psnr(&rgb, dec.as_raw()) > 30.0, "psnr too low");
    }

    #[test]
    fn roundtrip_gray() {
        let (w, h) = (100u32, 60u32);
        let gray: Vec<u8> = (0..w * h).map(|i| (i % 251) as u8).collect();
        let jpg = Encoder::new(90).encode_gray(&gray, w, h);
        let img = image::load_from_memory(&jpg).expect("decodable");
        assert_eq!((img.width(), img.height()), (w, h));
    }

    #[test]
    fn flat_image_is_tiny() {
        let rgb = vec![128u8; 64 * 64 * 3];
        let jpg = Encoder::new(80).encode_rgb(&rgb, 64, 64);
        assert!(
            jpg.len() < 1500,
            "flat image should compress hard: {}",
            jpg.len()
        );
    }
}

#[cfg(test)]
mod meta_tests {
    use super::*;

    fn segments(j: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        let mut pos = 2;
        while j[pos + 1] != 0xDA {
            let m = j[pos + 1];
            let len = ((j[pos + 2] as usize) << 8) | j[pos + 3] as usize;
            out.push((m, j[pos + 4..pos + 2 + len].to_vec()));
            pos += 2 + len;
        }
        out
    }

    fn test_rgb(w: u32, h: u32) -> Vec<u8> {
        (0..w * h)
            .flat_map(|i| {
                let x = (i % w) * 255 / w;
                let y = (i / w) * 255 / h;
                [x as u8, y as u8, 128]
            })
            .collect()
    }

    #[test]
    fn icc_and_exif_are_embedded_and_survive_optimize() {
        let rgb = test_rgb(40, 30);
        let icc: Vec<u8> = (0..1000u32).map(|i| i as u8).collect();
        let exif: Vec<u8> = b"II*\0test-tiff-stream".to_vec();
        let j = Encoder::new(80)
            .icc_profile(&icc)
            .exif(&exif)
            .encode_rgb(&rgb, 40, 30);
        let segs = segments(&j);
        let app1: Vec<_> = segs.iter().filter(|s| s.0 == 0xE1).collect();
        assert_eq!(app1.len(), 1);
        assert_eq!(&app1[0].1[..6], b"Exif\0\0");
        assert_eq!(&app1[0].1[6..], &exif[..]);
        let app2: Vec<_> = segs.iter().filter(|s| s.0 == 0xE2).collect();
        assert_eq!(app2.len(), 1);
        assert_eq!(&app2[0].1[..12], b"ICC_PROFILE\0");
        assert_eq!(&app2[0].1[12..14], &[1, 1]);
        assert_eq!(&app2[0].1[14..], &icc[..]);
        // Pixels are unaffected by metadata.
        let plain = Encoder::new(80).encode_rgb(&rgb, 40, 30);
        let a = image::load_from_memory(&j).unwrap().to_rgb8();
        let b = image::load_from_memory(&plain).unwrap().to_rgb8();
        assert_eq!(a.into_raw(), b.into_raw());
        // And the lossless optimizer passes them through verbatim.
        let opt = optimize_jpeg(&j).unwrap();
        let osegs = segments(&opt);
        assert!(osegs.iter().any(|s| s.0 == 0xE1 && s.1[6..] == exif[..]));
        assert!(osegs.iter().any(|s| s.0 == 0xE2 && s.1[14..] == icc[..]));
    }

    #[test]
    fn large_icc_is_chunked() {
        let rgb = test_rgb(16, 16);
        let icc: Vec<u8> = (0..150_000u32).map(|i| (i * 7) as u8).collect();
        let j = Encoder::new(80).icc_profile(&icc).encode_rgb(&rgb, 16, 16);
        let segs = segments(&j);
        let chunks: Vec<_> = segs.iter().filter(|s| s.0 == 0xE2).collect();
        assert_eq!(chunks.len(), 3);
        let mut got = Vec::new();
        for (i, c) in chunks.iter().enumerate() {
            assert_eq!(&c.1[..12], b"ICC_PROFILE\0");
            assert_eq!(c.1[12] as usize, i + 1);
            assert_eq!(c.1[13] as usize, 3);
            got.extend_from_slice(&c.1[14..]);
        }
        assert_eq!(got, icc);
        assert!(image::load_from_memory(&j).is_ok());
    }

    #[test]
    fn oversized_exif_is_skipped() {
        let rgb = test_rgb(16, 16);
        let big = vec![0u8; 70_000];
        let j = Encoder::new(80).exif(&big).encode_gray(
            &rgb.chunks(3).map(|p| p[0]).collect::<Vec<_>>(),
            16,
            16,
        );
        assert!(!segments(&j).iter().any(|s| s.0 == 0xE1));
        assert!(image::load_from_memory(&j).is_ok());
    }

    /// Every Huffman symbol a file defines must be codable in baseline
    /// 8-bit JPEG: DC sizes up to 11, AC sizes up to 10 (T.81 F.1.2).
    /// Strict decoders (macOS ImageIO) reject the whole file otherwise.
    fn assert_symbols_in_range(j: &[u8], what: &str) {
        for (m, p) in segments(j) {
            if m != 0xC4 {
                continue;
            }
            let mut i = 0;
            while i + 17 <= p.len() {
                let class = p[i] >> 4;
                let n: usize = p[i + 1..i + 17].iter().map(|&c| c as usize).sum();
                for &sym in &p[i + 17..i + 17 + n] {
                    if class == 0 {
                        assert!(sym <= 11, "{what}: DC size {sym}");
                    } else {
                        assert!(sym & 0x0F <= 10, "{what}: AC symbol {sym:#04x}");
                    }
                }
                i += 17 + n;
            }
        }
    }

    #[test]
    fn hard_edges_at_high_quality_stay_baseline_codable() {
        // A QR-like pattern: 3-pixel black/white modules, the worst case
        // for coefficient magnitude (and for deringing overshoot).
        let (w, h) = (111u32, 111u32);
        let gray: Vec<u8> = (0..w * h)
            .map(|i| {
                let (x, y) = ((i % w) / 3, (i / w) / 3);
                let v = (x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)) >> 7;
                if v & 1 == 1 { 0 } else { 255 }
            })
            .collect();
        let rgb: Vec<u8> = gray.iter().flat_map(|&v| [v, v, v]).collect();
        let cmyk: Vec<u8> = gray.iter().flat_map(|&v| [0, 0, 0, 255 - v]).collect();
        for q in [90u8, 93, 95, 97, 100] {
            for preset in [QuantPreset::AnnexK, QuantPreset::Photo] {
                for prog in [false, true] {
                    let mk = || Encoder::new(q).quant_preset(preset).progressive(prog);
                    let tag = format!("q{q} {preset:?} prog={prog}");
                    let g = mk().encode_gray(&gray, w, h);
                    assert_symbols_in_range(&g, &format!("gray {tag}"));
                    assert!(optimize_jpeg(&g).is_ok(), "gray {tag}");
                    let c = mk().sampling(Sampling::S444).encode_rgb(&rgb, w, h);
                    assert_symbols_in_range(&c, &format!("rgb {tag}"));
                    assert!(optimize_jpeg(&c).is_ok(), "rgb {tag}");
                    for adobe in [None, Some(AdobeTransform::Ycck)] {
                        let k = mk().encode_cmyk(&cmyk, w, h, adobe);
                        assert_symbols_in_range(&k, &format!("cmyk {adobe:?} {tag}"));
                        assert!(decode_cmyk(&k).is_ok(), "cmyk {adobe:?} {tag}");
                    }
                }
            }
        }
    }

    /// Gradient + xorshift noise with flat panels, at odd sizes so MCU
    /// padding and uneven bands are exercised.
    fn image(w: u32, h: u32) -> Vec<u8> {
        let mut s = 0x2545_f491_4f6c_dd1du64;
        let mut px = Vec::with_capacity((w * h * 3) as usize);
        for y in 0..h {
            for x in 0..w {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                let n = (s >> 58) as u8;
                if (x / 40 + y / 30) % 3 == 0 {
                    px.extend_from_slice(&[230, 232, 235]);
                } else {
                    px.extend_from_slice(&[
                        (x % 256) as u8 ^ n,
                        (y % 256) as u8,
                        n.wrapping_mul(4),
                    ]);
                }
            }
        }
        px
    }

    #[test]
    fn output_is_identical_for_every_thread_count() {
        // The largest has work for many workers; small images use few.
        for (w, h) in [(1031u32, 701u32), (333, 251), (17, 9), (8, 300), (640, 16)] {
            let rgb = image(w, h);
            for sampling in [Sampling::S420, Sampling::S444] {
                for progressive in [true, false] {
                    for quality in [50u8, 93] {
                        let enc = |t: usize| {
                            Encoder::new(quality)
                                .sampling(sampling)
                                .progressive(progressive)
                                .threads(t)
                                .encode_rgb(&rgb, w, h)
                        };
                        let one = enc(1);
                        assert!(decode_jpeg(&one).is_ok(), "{w}x{h} undecodable");
                        for t in [2, 3, 8, 0, usize::MAX] {
                            assert!(
                                one == enc(t),
                                "{w}x{h} {sampling:?} progressive={progressive} q{quality} differs at {t} threads"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod stop_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn image() -> (Vec<u8>, u32, u32) {
        let (w, h) = (200u32, 120u32);
        let px = (0..w * h)
            .flat_map(|i| [(i % 251) as u8, (i / 7 % 256) as u8, (i * 13 % 256) as u8])
            .collect();
        (px, w, h)
    }

    #[test]
    fn a_stop_at_any_stage_returns_none_and_never_stopping_matches_encode_rgb() {
        let (rgb, w, h) = image();
        for progressive in [true, false] {
            let enc = Encoder::new(90).progressive(progressive);
            let full = enc.encode_rgb(&rgb, w, h);
            assert_eq!(enc.encode_rgb_until(&rgb, w, h, || false), Some(full));
            // Count the stage boundaries, then stop at each one in turn.
            let polls = AtomicUsize::new(0);
            enc.encode_rgb_until(&rgb, w, h, || {
                polls.fetch_add(1, Ordering::Relaxed);
                false
            });
            let polls = polls.into_inner();
            assert!(
                polls >= 3,
                "progressive={progressive}: only {polls} stage checks"
            );
            for at in 1..=polls {
                let seen = AtomicUsize::new(0);
                let out = enc.encode_rgb_until(&rgb, w, h, || {
                    seen.fetch_add(1, Ordering::Relaxed) + 1 >= at
                });
                assert_eq!(
                    out, None,
                    "progressive={progressive}: stop at check {at} was ignored"
                );
                assert_eq!(
                    seen.into_inner(),
                    at,
                    "progressive={progressive}: kept polling after stopping"
                );
            }
        }
    }
}
