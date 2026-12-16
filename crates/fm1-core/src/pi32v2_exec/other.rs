//! Carry rotates, high-half stores, read-modify-write and binary16.
//! See pi32v2-isa tools/hwtest/semantics/{p,m2,s}.py.
use super::*;

/// `shift64`'s rorc.
fn rorc(x: u64, cin: u64, c: u32, bits: u32) -> (u64, u64) {
    let m: u128 = (1u128 << bits) - 1;
    let v: u128 = (cin as u128) << (bits - 1) | x as u128;
    let k = (bits - c % bits) % bits;
    let v = if k == 0 { v } else { ((v << k) | (v >> (bits - k))) & m };
    ((v & ((1u128 << (bits - 1)) - 1)) as u64, (v >> (bits - 1)) as u64 & 1)
}

/// A finite float's bits rounded to binary16, nearest even (s.py `encode` at 5 / 10 bits): past the range
/// the infinity of its sign.
fn f32_to_f16(b: u32) -> u16 {
    let sign = ((b >> 16) & 0x8000) as u16;
    let (exp, man) = ((b >> 23) & 0xff, b & 0x7f_ffff);
    if exp == 0 && man == 0 {
        return sign;
    }
    // the value is m * 2^e
    let (m, e) = if exp == 0 {
        (man as u64, -149i32)
    } else {
        ((man | 0x80_0000) as u64, exp as i32 - 150)
    };
    let exponent = 63 - m.leading_zeros() as i32 + e; // floor(log2)
    let shift = exponent.max(-14) - 10;
    let mut n = if e >= shift {
        m << (e - shift)
    } else {
        // (m < 2^24: a shift of 64 or more leaves less than half the last place, 0)
        let k = (shift - e) as u32;
        if k >= 64 {
            0
        } else {
            let (q, rem, half) = (m >> k, m & ((1u64 << k) - 1), 1u64 << (k - 1));
            if rem > half || (rem == half && q & 1 != 0) {
                q + 1
            } else {
                q
            }
        }
    };
    let mut ex = exponent;
    if n >= 1 << 11 {
        n >>= 1;
        ex += 1;
    }
    let expbits = if n >= 1 << 10 { (ex + 15).max(1) } else { 0 };
    if expbits >= 31 {
        return sign | 0x7c00;
    }
    sign | (expbits as u16) << 10 | (n & 0x3ff) as u16
}

/// A finite binary16's bits as a float's (exact).
fn f16_to_f32(h: u16) -> u32 {
    let sign = ((h >> 15) as u32) << 31;
    let (exp, man) = (((h >> 10) & 0x1f) as u32, (h & 0x3ff) as u32);
    if exp == 0 {
        // (a subnormal: man * 2^-24, exact in a float)
        sign | (man as f32 * f32::powi(2.0, -24)).to_bits()
    } else {
        sign | (exp + 112) << 23 | man << 13
    }
}

pub(super) fn handler(base: usize) -> Option<Handler> {
    Some(match base {
        id::RMW_AND_INVR | id::RMW_SHL3_I | id::RMW_SHL3_R => |x, o, bus| {
            let addr = x.r[o.r(b'r')].wrapping_add(o.v(b'n') as u32);
            let old = bus.read32(addr);
            let new = if o.base == id::RMW_AND_INVR {
                old & !x.r[o.r(b's')]
            } else {
                // (the count's low 8 bits, 32 and up as 32; signed saturating)
                let c = (if o.base == id::RMW_SHL3_I {
                    o.v(b'm') as u32
                } else {
                    x.r[o.r(b's')]
                } & 0xff)
                    .min(32);
                ((old as i32 as i64) << c).clamp(i32::MIN as i64, i32::MAX as i64) as u32
            };
            bus.write32(addr, new);
        },
        id::ST_H_HI_IDX | id::ST_H_HI_IDXS => |x, o, bus| {
            let i = x.r[o.r(b's')];
            let addr = x.r[o.r(b'r')].wrapping_add(if o.base == id::ST_H_HI_IDXS { i << 1 } else { i });
            bus.write16(addr, (x.r[o.r(b't')] >> 16) as u16);
        },
        // the 33-bit (carry, rs) rotated right by c (0..32); N Z, C the bit rotated into it, V kept
        id::CYCC_RRI | id::CYCC_RRR => |x, o, _| {
            let c = if o.base == id::CYCC_RRI {
                o.v(b'n') as u32
            } else {
                (x.r[o.r(b't')] & 0xff).min(32)
            };
            let (v, cy) = rorc(x.r[o.r(b's')] as u64, (x.f >> 1 & 1) as u64, c, 33);
            x.w(o.r(b'r'), v as u32);
            let f = (x.f & F_V) | if cy != 0 { F_C } else { 0 } | nz(0, v, 32);
            x.flags(f);
        },
        // the 65-bit (carry, pair) rotated right by c (a count of 0 changes nothing, 64 and up as 64); only C
        id::CYCC_PI | id::CYCC_PR => |x, o, _| {
            let c = if o.base == id::CYCC_PI {
                o.v(b'n') as u32
            } else {
                x.r[o.r(b's')] & 0xff
            };
            let d = o.r(b'r');
            // (a count of 0 still writes the pair, unchanged: as a pair's head it wins, cycc.pr.p)
            if c == 0 {
                let v = x.pair(d);
                x.wp(d, v);
            } else {
                let (v, cy) = rorc(x.pair(d), (x.f >> 1 & 1) as u64, c.min(64), 65);
                x.wp(d, v);
                let f = (x.f & !F_C) | if cy != 0 { F_C } else { 0 };
                x.flags(f);
            }
        },
        id::FCMP_RR => |x, o, _| {
            let f = crate::fcmp_flags(x.r[o.r(b'r')], x.r[o.r(b's')]);
            x.flags(f);
        },
        // rD.l = the float rounded to binary16 (nearest even); a NaN keeps its sign and class, not its payload
        id::FTOF_HALF_RR => |x, o, _| {
            let b = x.r[o.r(b's')];
            let sign = ((b >> 16) & 0x8000) as u16;
            let h = if (b >> 23) & 0xff != 0xff {
                f32_to_f16(b)
            } else if b & 0x7f_ffff == 0 {
                sign | 0x7c00
            } else if b & 0x40_0000 != 0 {
                sign | 0x7e00
            } else {
                sign | 0x7c01
            };
            x.wh(o.r(b'r'), false, h as u32);
        },
        // rD = rS.l as a float (exact); a NaN as above
        id::FTOF_FULL_RR => |x, o, _| {
            let h = x.r[o.r(b's')] & 0xffff;
            let sign = (h >> 15) << 31;
            let v = if (h >> 10) & 0x1f != 0x1f {
                f16_to_f32(h as u16)
            } else if h & 0x3ff == 0 {
                sign | 0x7f80_0000
            } else if h & 0x200 != 0 {
                sign | 0x7fc0_0000
            } else {
                sign | 0x7f80_0001
            };
            x.w(o.r(b'r'), v);
        },

        _ => return None,
    })
}
