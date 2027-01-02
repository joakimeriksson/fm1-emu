//! `copex`, the AC791N's CORDIC unit: `r1_r0 = copex(r1_r0) (n)`. From pi32v2-isa
//! docs/COPEX.md and its FM-1 capture hw/fm1-2026-12-23-copex (whose verify.py holds the
//! formulas); tests/pi32v2.rs replays part of that capture.
//!
//! The source and the result are register pairs: x is the even (low) word, y the odd one, and
//! the result is laid out the same way. Float results are the formula in f64 rounded to f32:
//! the unit itself is off the formula by up to about 2.5e-7, so they agree with it to that, not
//! bit for bit. The conversions (13, 14, 29, 30) are exact, as on the unit.
//!
//! Not modelled:
//! - COPEX.md's "Not IEEE 754" cases: NaN, infinity and subnormal bit patterns taken as plain
//!   numbers, results past the float range wrapping round, modes 11, 12, 17, 18, 20, 21, 27 and
//!   28 when the exponents differ by 32 or more, ln outside 2^-65..2^63.
//! - The odd word of 22 to 26: the unit leaves an internal value there; this writes 0
//!   (felucca-bsp chip/fm1_copex.h reads only the even word of those modes).
//! - How the integer modes 2, 5, 6, 8, 9 and 10 split a value into mantissa and scale: the value
//!   is the unit's, the bits may differ.
//! - 15 and 31, whose result depends on the copex before: the source pair is copied.

const K: f64 = 1.646_760_258_121_065_6; // circular CORDIC gain
const H: f64 = 0.828_159_360_960_215_7; // hyperbolic CORDIC gain

/// The result pair of mode `n & 31` for the source pair `v`.
pub(super) fn copex(v: u64, n: u32) -> u64 {
    use std::f64::consts::PI;
    let (xw, yw) = (v as u32, (v >> 32) as u32);
    let pair = |even: u32, odd: u32| (odd as u64) << 32 | even as u64;
    let (xf, yf) = (f32::from_bits(xw) as f64, f32::from_bits(yw) as f64);
    let (xi, yi) = (xw as i32 as f64, yw as i32 as f64);
    let f = |r: f64| (r as f32).to_bits();
    // fixed point with `frac` fraction bits
    let fix = |r: f64, frac: i32| (r * (frac as f64).exp2()).round().clamp(i32::MIN as f64, i32::MAX as f64) as i32 as u32;
    // 2, 5, 6, 8, 9, 10: a mantissa in the even word, its number of fraction bits in the odd
    // word's low byte (value = even / 2^(i8)odd)
    let scaled = |r: f64| -> u64 {
        if r == 0.0 || !r.is_finite() {
            return 0;
        }
        let frac = (28 - r.abs().log2().floor() as i32).clamp(-128, 127); // |even| in [2^28, 2^29)
        pair(fix(r, frac), frac as i8 as u8 as u32)
    };
    // 7, 8: x * 2^-y, y a signed count
    let shifted = || xw as f64 * (-yi).exp2();
    let q24 = 2f64.powi(24); // angles and exponents of the integer modes: 24 fraction bits
    match n & 31 {
        // integers; the results of 0, 1, 3 and 4 have 29 fraction bits
        0 => {
            let a = xi / q24 * PI;
            pair(fix(a.cos(), 29), fix(a.sin(), 29))
        }
        1 if xi == 0.0 && yi == 0.0 => 0,
        1 => pair(fix(yi.atan2(xi) / PI, 29), 29),
        2 => scaled(K * xi.hypot(yi)),
        3 => {
            let a = xi / q24;
            pair(fix(a.cosh(), 29), fix(a.sinh(), 29))
        }
        4 if yi == 0.0 => 0,
        4 => pair(fix((yi / xi.abs()).atanh(), 29), 29),
        5 => scaled(H * (xi * xi - yi * yi).max(0.0).sqrt()),
        6 => scaled((xi / q24).exp()),
        7 => pair(fix(shifted().ln(), 24), 24),
        8 => scaled(H * shifted().sqrt()),
        9 => scaled(xi * yi),
        10 => scaled(if xi == 0.0 { 0.0 } else { yi / xi }),
        // floats: cos and sin of pi x in the even and the odd word (fm1_copex.h's sincos)
        16 => pair(f((xf * PI).cos()), f((xf * PI).sin())),
        17 | 18 => pair(f(K * xf.hypot(yf)), f(yf.atan2(xf) / PI)),
        19 => pair(f(xf.cosh()), f(xf.sinh())),
        20 if yw == 0 => 0,
        20 | 21 => pair(f(H * (xf * xf - yf * yf).max(0.0).sqrt()), f((yf / xf).atanh())),
        22 => pair(f(xf.exp()), 0),
        // (ln of a negative x is ln |x| on the unit, as the capture and felucca-bsp ACCEL.md show)
        23 => pair(if xw == 0 { f(f64::NEG_INFINITY) } else { f(xf.abs().ln()) }, 0),
        24 => pair(f(H * xf.sqrt()), 0),
        25 => pair(f(xf * yf), 0),
        26 => pair(f(yf / xf), 0),
        // one result in the even word, y copied to the odd one
        11 | 27 => pair(f(xf + yf), yw),
        12 | 28 => pair(f(yf - xf), yw),
        13 | 29 => pair((xf + 0.5).floor().clamp(i32::MIN as f64, i32::MAX as f64) as i32 as u32, yw),
        14 | 30 => pair(int_to_float_towards_zero(xw as i32), yw),
        _ => v,
    }
}

/// An integer to a float, rounded towards zero (`as` rounds to nearest): keep the top 24
/// significant bits, which convert exactly.
fn int_to_float_towards_zero(i: i32) -> u32 {
    let m = i.unsigned_abs();
    let drop = 8u32.saturating_sub(m.leading_zeros());
    let f = (m >> drop << drop) as f32;
    (if i < 0 { -f } else { f }).to_bits()
}

#[cfg(test)]
mod tests {
    use super::copex;
    fn even(v: u64) -> f32 {
        f32::from_bits(v as u32)
    }
    fn odd(v: u64) -> f32 {
        f32::from_bits((v >> 32) as u32)
    }
    fn arg(x: f32) -> u64 {
        x.to_bits() as u64
    }

    #[test]
    fn modes_of_fm1_copex_h() {
        // felucca-bsp chip/fm1_copex.h: 16 sincos (cos even, sin odd), 22 exp, 23 ln, 24 sqrt * H
        let sc = copex(arg(1.0 / 6.0), 16);
        assert!((even(sc) - 0.866_025_4).abs() < 2.5e-7, "cos {}", even(sc));
        assert!((odd(sc) - 0.5).abs() < 2.5e-7, "sin {}", odd(sc));
        assert!((even(copex(arg(1.0), 22)) / std::f32::consts::E - 1.0).abs() < 2.5e-7);
        assert!((even(copex(arg(10.0), 23)) - 10f32.ln()).abs() < 2.5e-7);
        assert!((even(copex(arg(2.0), 24)) * 1.207_497_1 / 2f32.sqrt() - 1.0).abs() < 2.5e-7);
    }

    #[test]
    fn integer_to_float_rounds_towards_zero() {
        // COPEX.md: "integer to float, towards zero"; FM-1 capture: 7fffffff -> 4effffff
        assert_eq!(copex(0x7fff_ffff, 14) as u32, 0x4eff_ffff);
        assert_eq!(copex(0xfc8f_4809, 30) as u32, 0xcc5c_2dfd);
        assert_eq!(copex(0x8000_0000, 14) as u32, 0xcf00_0000);
        assert_eq!(copex(0x0000_0007 | 0x1234_5678 << 32, 30), 0x1234_5678_40e0_0000);
    }

    #[test]
    fn shift_counts_take_any_odd_word() {
        // 7 and 8 scale x by 2^-y; y = 0x80000000 must not overflow a negation
        let _ = copex(0x8000_0000_0000_0001, 7);
        let _ = copex(0x8000_0000_0000_0001, 8);
    }
}
