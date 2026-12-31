//! Base quantization tables, zigzag order and quality scaling.

#[rustfmt::skip]
pub(crate) const BASE_QT_LUMA: [u16; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61,
    12, 12, 14, 19, 26, 58, 60, 55,
    14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62,
    18, 22, 37, 56, 68, 109, 103, 77,
    24, 35, 55, 64, 81, 104, 113, 92,
    49, 64, 78, 87, 103, 121, 120, 101,
    72, 92, 95, 98, 112, 100, 103, 99,
];

#[rustfmt::skip]
pub(crate) const BASE_QT_CHROMA: [u16; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99,
    18, 21, 26, 66, 99, 99, 99, 99,
    24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99,
];

// The Photo preset's base tables. They began as one widely used table
// (provenance in THIRD_PARTY.md) and were reshaped by search: with g the
// geometric mean of its AC steps, each step v became
//   luma   0.84  * v * (v / g)^-0.5, * 0.75 where row + column <= 2
//   chroma 0.756 * v * (v / g)^-0.3, * 1.15 there
// with the DC step only scaled. That is, flatter: high frequencies finer.
// DC and the steps where row + column <= 2 were then set by hand, finer:
// smaller files for photographs, and smooth gradients no longer lost.
// The search minimized size at equal SSIMULACRA2, DSSIM and butteraugli
// (3-norm) together, over qualities 40 to 97 at 4:2:0, on Kodak, CLIC 2020
// professional and rendered pages; the steps set by hand also saw a few
// CLIC 2020 mobile photos. On images not used for either (48 other mobile
// photos, 10 other pages), sizes changed by -7.8/-1.5/+0.1% and
// -6.5/-5.2/-8.4% at equal SSIMULACRA2/DSSIM/butteraugli.
#[rustfmt::skip]
pub(crate) const BASE_QT_PHOTO_LUMA: [u16; 64] = [
    10,  14,  20,  28,  33,  40,  49,  61,
    14,  20,  30,  34,  39,  42,  48,  57,
    20,  30,  32,  37,  43,  52,  63,  77,
    28,  34,  37,  42,  48,  57,  68,  82,
    33,  39,  43,  48,  55,  64,  76,  91,
    40,  42,  52,  57,  64,  74,  86, 102,
    49,  48,  63,  68,  76,  86,  99, 105,
    61,  57,  77,  82,  91, 102, 105, 105,
];

#[rustfmt::skip]
pub(crate) const BASE_QT_PHOTO_CHROMA: [u16; 64] = [
    10,  16,  20,  20,  25,  33,  44,  58,
    16,  20,  21,  26,  31,  34,  42,  54,
    20,  21,  24,  29,  36,  47,  61,  81,
    20,  26,  29,  34,  42,  53,  68,  89,
    25,  31,  36,  42,  50,  63,  79, 102,
    33,  34,  47,  53,  63,  76,  94, 120,
    44,  42,  61,  68,  79,  94, 116, 126,
    58,  54,  81,  89, 102, 120, 126, 126,
];

#[rustfmt::skip]
pub(crate) const ZIGZAG: [usize; 64] = [
     0,  1,  8, 16,  9,  2,  3, 10,
    17, 24, 32, 25, 18, 11,  4,  5,
    12, 19, 26, 33, 40, 48, 41, 34,
    27, 20, 13,  6,  7, 14, 21, 28,
    35, 42, 49, 56, 57, 50, 43, 36,
    29, 22, 15, 23, 30, 37, 44, 51,
    58, 59, 52, 45, 38, 31, 39, 46,
    53, 60, 61, 54, 47, 55, 62, 63,
];

/// Conventional quality scaling of a base table (quality 50 = the table).
pub(crate) fn scaled_quant_table(base: &[u16; 64], quality: u8) -> [u16; 64] {
    scaled(base, quality, 100)
}

/// [`scaled_quant_table`] for the Photo tables. Above quality 80 the steps
/// shrink a little slower than by convention, up to 1.28 times as large
/// from 95 on: with it, a quality number means about the same measured
/// quality as with the tables used up to 0.20.
pub(crate) fn scaled_photo_table(base: &[u16; 64], quality: u8) -> [u16; 64] {
    let over = quality.clamp(80, 95) as u32 - 80;
    scaled(base, quality, 100 + over * 28 / 15)
}

/// `percent` multiplies the steps besides.
fn scaled(base: &[u16; 64], quality: u8, percent: u32) -> [u16; 64] {
    let scale = if quality < 50 {
        5000 / quality as u32
    } else {
        200 - 2 * quality as u32
    };
    let mut out = [0u16; 64];
    for (o, &b) in out.iter_mut().zip(base) {
        *o = ((b as u32 * scale * percent + 5000) / 10000).clamp(1, 255) as u16;
    }
    out
}
