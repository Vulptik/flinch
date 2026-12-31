//! The few functions the crate needs beyond the basic operations.
//!
//! The standard library's `sin`, `ln`, `exp` and so on come from the
//! system, and round differently on each: now and then a native build and
//! WebAssembly then wrote different files for the same image. These use
//! only operations that give the same result everywhere, in f64, and the
//! f32 ones round once at the end.

use std::f64::consts::{LN_2, PI, SQRT_2};

/// `x` less the nearest multiple of pi, and whether that is an odd one.
/// For small |x|: the error grows with it, 1e-16 for each pi.
fn turn(x: f64) -> (f64, bool) {
    let n = (x / PI).round();
    (x - n * PI, n % 2.0 != 0.0)
}

/// Sine, for |x| up to some tens.
pub(crate) fn sin(x: f32) -> f32 {
    // The Taylor series up to r^19: what is left out is below 1e-15 at
    // pi / 2.
    let (r, odd) = turn(x as f64);
    let (mut term, mut sum) = (r, r);
    for k in 1..10 {
        let k = (2 * k) as f64;
        term *= -r * r / (k * (k + 1.0));
        sum += term;
    }
    (if odd { -sum } else { sum }) as f32
}

/// Cosine, for |x| up to some tens.
pub(crate) fn cos(x: f64) -> f64 {
    // Up to r^20.
    let (r, odd) = turn(x);
    let (mut term, mut sum) = (1.0, 1.0);
    for k in 1..11 {
        let k = (2 * k) as f64;
        term *= -r * r / (k * (k - 1.0));
        sum += term;
    }
    if odd { -sum } else { sum }
}

/// `x` as `m * 2^e`, for a normal, positive `x`: `e`, and the natural
/// logarithm of `m`, which is within a factor of the square root of 2
/// around 1.
fn split_ln(x: f64) -> (f64, f64) {
    const FRACTION: u64 = (1 << 52) - 1;
    let bits = x.to_bits();
    let mut e = (bits >> 52) as i32 - 1023;
    let mut m = f64::from_bits(bits & FRACTION | 1023 << 52);
    if m > SQRT_2 {
        m *= 0.5;
        e += 1;
    }
    // ln m = 2 atanh s, by its series up to s^21: s is at most 0.172, and
    // what is left out below 1e-18.
    let s = (m - 1.0) / (m + 1.0);
    let z = s * s;
    let mut sum = 0.0;
    for k in (0..11).rev() {
        sum = sum * z + 1.0 / (2 * k + 1) as f64;
    }
    (e as f64, 2.0 * s * sum)
}

/// Natural logarithm of a normal, positive number.
pub(crate) fn ln(x: f32) -> f32 {
    let (e, l) = split_ln(x as f64);
    (e * LN_2 + l) as f32
}

/// Base-2 logarithm of a normal, positive number.
pub(crate) fn log2(x: f64) -> f64 {
    let (e, l) = split_ln(x);
    e + l / LN_2
}

fn exp64(x: f64) -> f64 {
    // Past these the result is 0 or infinite in f32 all the same.
    let x = x.clamp(-200.0, 200.0);
    let n = (x / LN_2).round();
    let r = x - n * LN_2;
    // The Taylor series up to r^14, at most 0.35 from 0.
    let mut sum = 1.0;
    for k in (1..15).rev() {
        sum = sum * r / k as f64 + 1.0;
    }
    sum * f64::from_bits(((n as i64 + 1023) as u64) << 52)
}

/// e to the power of `x`.
pub(crate) fn exp(x: f32) -> f32 {
    exp64(x as f64) as f32
}

/// A normal, positive `x` to the power of `y`.
pub(crate) fn pow(x: f32, y: f32) -> f32 {
    let (e, l) = split_ln(x as f64);
    exp64(y as f64 * (e * LN_2 + l)) as f32
}

/// The `N`th root (3 or 5) of `x` in 0..=1, not 0, by Newton's method from
/// above.
pub(crate) fn root<const N: usize>(x: f64) -> f64 {
    let n = N as f64;
    // The eighth root is above it, and near enough to start from.
    let mut y = x.sqrt().sqrt().sqrt();
    loop {
        let power = (1..N).fold(1.0, |p, _| p * y);
        let next = ((n - 1.0) * y + x / power) / n;
        // It falls until rounding stops it.
        if next >= y {
            return y;
        }
        y = next;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whether `a` is the f64 value `want` rounded to f32, or next to it.
    fn near(a: f32, want: f64) -> bool {
        (a as f64 - want).abs() <= want.abs() * 6.1e-8
    }

    #[test]
    fn own_functions_match_the_libraries() {
        for i in -94_250..=94_250 {
            let x = i as f32 / 10_000.0;
            assert!((sin(x) as f64 - (x as f64).sin()).abs() < 6.1e-8, "{x}");
            let x = i as f64 / 4_000.0;
            assert!((cos(x) - x.cos()).abs() < 1e-14, "{x}");
        }
        for i in 1..=100_000 {
            let x = i as f64 / 100_000.0;
            assert!((root::<3>(x) - x.cbrt()).abs() < 1e-15, "{x}");
            assert!((root::<5>(x) - x.powf(0.2)).abs() < 1e-15, "{x}");
        }
        // Every 997th f32 from 1e-9 to 1e9.
        for bits in (1e-9f32.to_bits()..1e9f32.to_bits()).step_by(997) {
            let x = f32::from_bits(bits);
            let f = x as f64;
            // Near 1 a logarithm has no such relative precision to give.
            assert!((ln(x) as f64 - f.ln()).abs() <= f.ln().abs() * 6.1e-8 + 1e-15);
            assert!((log2(f) - f.log2()).abs() <= f.log2().abs() * 1e-15 + 1e-15);
            assert!(near(pow(x, 0.5), f.sqrt()), "{x}");
        }
        for i in -80_000..=80_000 {
            let x = i as f32 / 1_000.0;
            assert!(near(exp(x), (x as f64).exp()), "{x}");
        }
        assert_eq!(
            (sin(0.0), cos(0.0), ln(1.0), exp(0.0)),
            (0.0, 1.0, 0.0, 1.0)
        );
        for e in -30..=30 {
            assert_eq!(log2(2f64.powi(e)), e as f64);
        }
        assert_eq!((exp(-1e9), exp(1e9)), (0.0, f32::INFINITY));
    }

    #[test]
    fn results_are_the_same_on_every_system() {
        // A checksum of the results' bits, so that a change that depends on
        // the system shows up on the others.
        let mut sum = 0u64;
        let mut add = |v: u64| sum = sum.rotate_left(5).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ v;
        for i in 1..=20_000 {
            let x = i as f32 / 777.0;
            for v in [sin(x), ln(x), exp(x - 13.0), pow(x, 0.5)] {
                add(v.to_bits() as u64);
            }
            add(cos(x as f64).to_bits());
            add(log2(x as f64).to_bits());
        }
        assert_eq!(sum, 0x37ec_b503_c674_fc18, "{sum:#x}");
    }
}
