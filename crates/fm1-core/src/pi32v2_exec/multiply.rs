//! Saturating products, multiply-accumulate and post-increment operands.
//! See pi32v2-isa tools/hwtest/semantics/{r,d2}.py.
use super::*;

/// A 16 x 16 product as a mode says: signed for ssat, doubled for x2 (r.py `_mulsat`).
fn mulsat(a: u32, b: u32, mode: i64) -> (i64, bool) {
    let (sg, x2) = mode_parts(mode);
    let (a, b) = if sg {
        (sx(a as u64, 16), sx(b as u64, 16))
    } else {
        (a as i64, b as i64)
    };
    (a * b * if x2 { 2 } else { 1 }, sg)
}

/// The (high, low) products of a `*|*` form (r.py `_products`).
fn products(x: &X, o: &Ops, mode: i64, imm: bool) -> ([i64; 2], bool) {
    let (sg, x2) = mode_parts(mode);
    let s = x.r[o.r(b's')];
    let mut out = [0i64; 2];
    for (k, (sel_s, sel_t)) in [(b'n', b'p'), (b'm', b'q')].into_iter().enumerate() {
        let a = half(s, o.high(sel_s)) as u64;
        let a = if sg { sx(a, 16) } else { a as i64 };
        let b = if imm {
            o.v(b'p')
        } else {
            let b = half(x.r[o.r(b't')], o.high(sel_t)) as u64;
            if sg {
                sx(b, 16)
            } else {
                b as i64
            }
        };
        out[k] = a * b * if x2 { 2 } else { 1 };
    }
    (out, sg)
}

/// mul2 / madd.mul2 / msub.mul2 and their kin (r.py `_mk_mul2`): acc 0, 1 or -1.
fn mul2(x: &mut X, o: &Ops, pair: bool, imm: bool, acc: i64, mode: Option<i64>) {
    // Bit-12 encodings have only the two doubled modes.
    let mode = if matches!(
        o.base,
        id::MUL2_PRHRHRHRHE_B12 | id::MADD_MUL2_PRHRHRHRHE_B12 | id::MSUB_MUL2_PRHRHRHRHE_B12
    ) {
        Some(2 | o.v(b'i'))
    } else {
        mode
    };
    let m = mode.unwrap_or_else(|| o.v(b'i'));
    let ([hi, lo], sg) = products(x, o, m, imm);
    let d = o.r(b'r');
    if pair {
        for (reg, p) in [(d + 1, hi), (d, lo)] {
            let base = if sg { x.r[reg] as i32 as i64 } else { x.r[reg] as i64 };
            let v = if acc != 0 {
                sat(base + acc * p, sg, 32)
            } else {
                sat(p, sg, 32)
            };
            x.w(reg, v as u32);
        }
    } else {
        let mut parts = [0u64; 2];
        for (k, (shift, p)) in [(16, hi), (0, lo)].into_iter().enumerate() {
            // (the accumulator lane read unsigned, as in the halfword accumulators)
            let lane_acc = (x.r[d] >> shift & 0xffff) as i64;
            parts[k] = if acc != 0 {
                sat(lane_acc + acc * p, sg, 16)
            } else {
                sat(p, sg, 16)
            };
        }
        x.w(d, (parts[0] << 16 | parts[1]) as u32);
    }
}

fn acc_of(base: usize) -> i64 {
    match base {
        id::MADD_RHRHRHE
        | id::MADD_RRHRHE
        | id::MADD_RRHI_SSAT
        | id::MADD_MUL2_RRHRHRHRHE
        | id::MADD_MUL2_PRHRHRHRHE
        | id::MADD_MUL2_PRHRHRHRHE_B12
        | id::MADD_MUL2_PRHRHI_SSAT
        | id::MADD_MUL2_PRHRHI_USAT
        | id::SUM_ACC_S_PRHRHRHRH
        | id::SUM_ACC_U_PRHRHRHRH
        | id::MADD_MUL4_U_PRR
        | id::MADD_MUL4_M_PRR => 1,
        id::MSUB_RHRHRHE
        | id::MSUB_RRHRHE
        | id::MSUB_RRHI_SSAT
        | id::MSUB_RRHI_USAT
        | id::MSUB_MUL2_RRHRHRHRHE
        | id::MSUB_MUL2_PRHRHRHRHE
        | id::MSUB_MUL2_PRHRHRHRHE_B12
        | id::MSUB_MUL2_PRHRHI_SSAT
        | id::MSUB_MUL2_PRHRHI_USAT
        | id::SUM_NACC_S_PRHRHRHRH
        | id::SUM_NACC_U_PRHRHRHRH => -1,
        _ => 0,
    }
}

#[derive(Clone, Copy)]
enum Address {
    OneImm,
    OneReg,
    TwoImm,
    TwoReg,
}
use Address::*;

// The HH immediate family can reset the chip. For HH register increments
// the second load is a word, just as in HW (d2.py).
fn memory_op(base: usize) -> Option<(Address, u32, bool, i64)> {
    Some(match base {
        id::MUL_MEM2_WW_I_U => (TwoImm, 32, false, 0),
        id::MUL_MEM2_WW_I_S => (TwoImm, 32, true, 0),
        id::MADD_MEM2_WW_I_U => (TwoImm, 32, false, 1),
        id::MADD_MEM2_WW_I_S => (TwoImm, 32, true, 1),
        id::MSUB_MEM2_WW_I_U => (TwoImm, 32, false, -1),
        id::MSUB_MEM2_WW_I_S => (TwoImm, 32, true, -1),
        id::MUL_MEM2_HW_I_U => (TwoImm, 16, false, 0),
        id::MUL_MEM2_HW_I_S => (TwoImm, 16, true, 0),
        id::MADD_MEM2_HW_I_U => (TwoImm, 16, false, 1),
        id::MADD_MEM2_HW_I_S => (TwoImm, 16, true, 1),
        id::MSUB_MEM2_HW_I_U => (TwoImm, 16, false, -1),
        id::MSUB_MEM2_HW_I_S => (TwoImm, 16, true, -1),
        id::MUL_MEM1_W_R_U => (OneReg, 32, false, 0),
        id::MUL_MEM1_W_R_S => (OneReg, 32, true, 0),
        id::MADD_MEM1_W_R_U => (OneReg, 32, false, 1),
        id::MADD_MEM1_W_R_S => (OneReg, 32, true, 1),
        id::MSUB_MEM1_W_R_U => (OneReg, 32, false, -1),
        id::MSUB_MEM1_W_R_S => (OneReg, 32, true, -1),
        id::MUL_MEM1_H_R_U => (OneReg, 16, false, 0),
        id::MUL_MEM1_H_R_S => (OneReg, 16, true, 0),
        id::MADD_MEM1_H_R_U => (OneReg, 16, false, 1),
        id::MADD_MEM1_H_R_S => (OneReg, 16, true, 1),
        id::MSUB_MEM1_H_R_U => (OneReg, 16, false, -1),
        id::MSUB_MEM1_H_R_S => (OneReg, 16, true, -1),
        id::MUL_MEM1_W_I_U => (OneImm, 32, false, 0),
        id::MUL_MEM1_W_I_S => (OneImm, 32, true, 0),
        id::MADD_MEM1_W_I_U => (OneImm, 32, false, 1),
        id::MADD_MEM1_W_I_S => (OneImm, 32, true, 1),
        id::MSUB_MEM1_W_I_U => (OneImm, 32, false, -1),
        id::MSUB_MEM1_W_I_S => (OneImm, 32, true, -1),
        id::MUL_MEM1_H_I_U => (OneImm, 16, false, 0),
        id::MUL_MEM1_H_I_S => (OneImm, 16, true, 0),
        id::MADD_MEM1_H_I_U => (OneImm, 16, false, 1),
        id::MADD_MEM1_H_I_S => (OneImm, 16, true, 1),
        id::MSUB_MEM1_H_I_U => (OneImm, 16, false, -1),
        id::MSUB_MEM1_H_I_S => (OneImm, 16, true, -1),
        id::MUL_MEM2_WW_RH_U => (TwoReg, 32, false, 0),
        id::MUL_MEM2_WW_RH_S => (TwoReg, 32, true, 0),
        id::MADD_MEM2_WW_RH_U => (TwoReg, 32, false, 1),
        id::MADD_MEM2_WW_RH_S => (TwoReg, 32, true, 1),
        id::MSUB_MEM2_WW_RH_U => (TwoReg, 32, false, -1),
        id::MSUB_MEM2_WW_RH_S => (TwoReg, 32, true, -1),
        id::MUL_MEM2_HW_RH_U => (TwoReg, 16, false, 0),
        id::MUL_MEM2_HW_RH_S => (TwoReg, 16, true, 0),
        id::MUL_MEM2_HH_RH_U => (TwoReg, 16, false, 0),
        id::MUL_MEM2_HH_RH_S => (TwoReg, 16, true, 0),
        id::MADD_MEM2_HW_RH_U => (TwoReg, 16, false, 1),
        id::MADD_MEM2_HW_RH_S => (TwoReg, 16, true, 1),
        id::MADD_MEM2_HH_RH_U => (TwoReg, 16, false, 1),
        id::MADD_MEM2_HH_RH_S => (TwoReg, 16, true, 1),
        id::MSUB_MEM2_HW_RH_U => (TwoReg, 16, false, -1),
        id::MSUB_MEM2_HW_RH_S => (TwoReg, 16, true, -1),
        id::MSUB_MEM2_HH_RH_U => (TwoReg, 16, false, -1),
        id::MSUB_MEM2_HH_RH_S => (TwoReg, 16, true, -1),
        _ => return None,
    })
}

pub(super) fn writes_carry(base: usize) -> bool {
    memory_op(base).is_some_and(|(_, _, _, acc)| acc != 0)
}

fn memory(x: &mut X, o: &Ops, bus: &mut dyn Bus) {
    let (address, w0, signed, acc) = memory_op(o.base).unwrap();
    let rd = |bus: &mut dyn Bus, a: u32, bits: u32| {
        if bits == 16 {
            bus.read16(a) as u64
        } else {
            bus.read32(a) as u64
        }
    };
    let s = o.r(b's');
    let a = rd(bus, x.r[s], w0);
    let b;
    if matches!(address, OneReg | OneImm) {
        let (bv, inc) = if matches!(address, OneImm) {
            (x.r[o.r(b't')], o.v(b'n') as u32)
        } else {
            (x.r[o.r(b'u')], x.r[o.r(b't')])
        };
        b = bv as u64;
        x.w(s, x.r[s].wrapping_add(inc));
    } else {
        let (second, inc_a, inc_b) = if matches!(address, TwoImm) {
            (o.r(b't'), o.v(b'n') as u32, o.v(b'm') as u32)
        } else {
            let t = x.r[o.r(b't')];
            (o.r(b'u'), sx((t >> 16) as u64, 16) as u32, sx(t as u64, 16) as u32)
        };
        b = rd(bus, x.r[second], 32);
        // (shared bases keep the first operand's increment)
        x.w(second, x.r[second].wrapping_add(inc_b));
        x.w(s, x.r[s].wrapping_add(inc_a));
    }
    let (a, b) = if signed {
        (sx(a, w0), sx(b, 32))
    } else {
        (a as i64, b as i64)
    };
    let product = (a as i128 * b as i128) as u64;
    let d = o.r(b'r');

    let result = if acc == 0 {
        product
    } else {
        let old = x.pair(d);
        let (r, carry) = if acc > 0 {
            old.overflowing_add(product)
        } else {
            (old.wrapping_sub(product), old >= product)
        };
        let f = (x.f & !F_C) | if carry { F_C } else { 0 };
        x.flags(f);
        r
    };
    // (the pair result wins over a coincident base update)
    x.wp(d, result);
}

pub(super) fn handler(base: usize) -> Option<Handler> {
    Some(match base {
        // 16 x 16 multiplies
        id::MUL_RHRHRHE => |x, o, _| {
            let (p, sg) = mulsat(
                half(x.r[o.r(b's')], o.high(b'm')),
                half(x.r[o.r(b't')], o.high(b'p')),
                o.v(b'q'),
            );
            let d = o.r(b'r');
            x.wh(d, o.high(b'n'), sat(p, sg, 16) as u32);
        },
        id::MUL_RRHRHE => |x, o, _| {
            let (p, sg) = mulsat(
                half(x.r[o.r(b's')], o.high(b'n')),
                half(x.r[o.r(b't')], o.high(b'm')),
                o.v(b'p'),
            );
            x.w(o.r(b'r'), sat(p, sg, 32) as u32);
        },
        id::MADD_RHRHRHE | id::MSUB_RHRHRHE => |x, o, _| {
            let sign = acc_of(o.base);
            let (p, sg) = mulsat(
                half(x.r[o.r(b's')], o.high(b'm')),
                half(x.r[o.r(b't')], o.high(b'p')),
                o.v(b'q'),
            );
            let d = o.r(b'r');
            // (the accumulator lane is read as unsigned even for ssat)
            let a = half(x.r[d], o.high(b'n')) as i64;
            x.wh(d, o.high(b'n'), sat(a + sign * p, sg, 16) as u32);
        },
        id::MADD_RRHRHE | id::MSUB_RRHRHE => |x, o, _| {
            let sign = acc_of(o.base);
            let (p, sg) = mulsat(
                half(x.r[o.r(b's')], o.high(b'n')),
                half(x.r[o.r(b't')], o.high(b'm')),
                o.v(b'p'),
            );
            let d = o.r(b'r');
            let a = if sg { x.r[d] as i32 as i64 } else { x.r[d] as i64 };
            x.w(d, sat(a + sign * p, sg, 32) as u32);
        },
        id::MUL_RRHI_SSAT | id::MADD_RRHI_SSAT | id::MSUB_RRHI_SSAT | id::MUL_RRHI_USAT | id::MSUB_RRHI_USAT => {
            |x, o, _| {
                let acc = acc_of(o.base);
                let signed = matches!(o.base, id::MUL_RRHI_SSAT | id::MADD_RRHI_SSAT | id::MSUB_RRHI_SSAT);
                let a = half(x.r[o.r(b's')], o.high(b'n')) as u64;
                let a = if signed { sx(a, 16) } else { a as i64 };
                let mut p = a * o.v(b'm');
                let d = o.r(b'r');
                if acc != 0 {
                    let base = if signed { x.r[d] as i32 as i64 } else { x.r[d] as i64 };
                    p = base + acc * p;
                }
                x.w(d, sat(p, signed, 32) as u32);
            }
        }
        // two parallel 16 x 16 multiplies
        id::MUL2_RRHRHRHRHE | id::MADD_MUL2_RRHRHRHRHE | id::MSUB_MUL2_RRHRHRHRHE => |x, o, _| {
            mul2(x, o, false, false, acc_of(o.base), None);
        },
        id::MUL2_PRHRHRHRHE
        | id::MADD_MUL2_PRHRHRHRHE
        | id::MSUB_MUL2_PRHRHRHRHE
        | id::MUL2_PRHRHRHRHE_B12
        | id::MADD_MUL2_PRHRHRHRHE_B12
        | id::MSUB_MUL2_PRHRHRHRHE_B12 => |x, o, _| {
            mul2(x, o, true, false, acc_of(o.base), None);
        },
        id::MUL2_PRHRHI_SSAT | id::MADD_MUL2_PRHRHI_SSAT | id::MSUB_MUL2_PRHRHI_SSAT => |x, o, _| {
            mul2(x, o, true, true, acc_of(o.base), Some(1));
        },
        id::MUL2_PRHRHI_USAT | id::MADD_MUL2_PRHRHI_USAT | id::MSUB_MUL2_PRHRHI_USAT => |x, o, _| {
            mul2(x, o, true, true, acc_of(o.base), Some(0));
        },
        // sum(... *|* ...) into a pair: this chip runs them as the mul2 forms, (usat) for (u), (ssat) for (s)
        id::SUM_S_PRHRHRHRH | id::SUM_ACC_S_PRHRHRHRH | id::SUM_NACC_S_PRHRHRHRH => |x, o, _| {
            let acc = acc_of(o.base);
            mul2(x, o, true, false, acc, Some(1));
        },
        id::SUM_U_PRHRHRHRH | id::SUM_ACC_U_PRHRHRHRH | id::SUM_NACC_U_PRHRHRHRH => |x, o, _| {
            let acc = acc_of(o.base);
            mul2(x, o, true, false, acc, Some(0));
        },
        // four byte lanes multiplied
        id::MUL4_U_PRR | id::MUL4_M_PRR => |x, o, _| {
            let (a, b) = (bytes4(x.r[o.r(b's')]), bytes4(x.r[o.r(b't')]));
            let m = o.base == id::MUL4_M_PRR;
            pack16(
                x,
                [0, 1, 2, 3].map(|k| a[k] * if m { sb(b[k]) } else { b[k] }),
                o.r(b'r'),
            );
        },
        id::MUL4_M_PRI => |x, o, _| {
            let a = bytes4(x.r[o.r(b's')]);
            let n = o.v(b'n');
            pack16(x, a.map(|v| v * n), o.r(b'r'));
        },
        id::MADD_MUL4_U_PRR | id::MADD_MUL4_M_PRR => |x, o, _| {
            let d = o.r(b'r');
            let acc = lanes16(x.r[d], x.r[d + 1]);
            let (a, b) = (bytes4(x.r[o.r(b's')]), bytes4(x.r[o.r(b't')]));
            let m = o.base == id::MADD_MUL4_M_PRR;
            pack16(
                x,
                [0, 1, 2, 3].map(|k| acc[k] + a[k] * if m { sb(b[k]) } else { b[k] }),
                d,
            );
        },
        _ if memory_op(base).is_some() => memory,
        _ => return None,
    })
}
