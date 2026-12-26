//! Packed arithmetic and comparisons. See pi32v2-isa tools/hwtest/semantics/{q,r}.py.
use super::*;

fn lanes(x: u64, bits: u32, total: u32) -> impl Iterator<Item = u64> {
    (0..total / bits).map(move |k| (x >> (k * bits)) & mask(bits))
}

fn join(xs: impl Iterator<Item = i64>, bits: u32) -> u64 {
    xs.enumerate()
        .fold(0, |a, (k, x)| a | ((x as u64) & mask(bits)) << (k as u32 * bits))
}

fn sign(v: i64, k: usize) -> i64 {
    1 - 2 * ((v >> k) & 1)
}

/// x clamped to the signed or unsigned range of `bits` bits.
fn clip(x: i64, bits: u32, signed: bool) -> i64 {
    if signed {
        x.clamp(-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1)
    } else {
        x.clamp(0, (1i64 << bits) - 1)
    }
}

/// One lane of an add / subtract with a mode such as `(ssat,x2)`: a and b raw `bits`-bit lanes; the raw
/// lane result (r.py `lane`).
fn lane(a: u64, b: u64, sign: i64, mode: i64, bits: u32) -> u64 {
    let (signed, x2) = mode_parts(mode);
    let average = mode & 4 != 0;
    let (a, b) = if signed {
        (sx(a, bits), sx(b, bits))
    } else {
        (a as i64, b as i64)
    };
    let mut t = a + sign * b;
    if !average {
        if x2 {
            t *= 2;
            // a doubled difference that overflows gives 0, not the maximum (the unit)
            if sign < 0 && !signed && t >= 1i64 << bits {
                t = 0;
            }
        }
        t = if signed { ssat(t, bits) } else { usat(t, bits) };
    } else {
        t = (t + x2 as i64) >> 1;
    }
    t as u64 & mask(bits)
}

/// A raw `bits`-bit lane shifted by n: lsl, lsr, asr, shl3 (r.py `shift_lane`).
fn shift_lane(kind: usize, v: u64, n: u32, bits: u32) -> u64 {
    let m = mask(bits);
    match kind {
        id::LSL_RHRHI | id::LSL_RHRHR | id::LSL_V_RRI | id::LSL_V_RRR => {
            if n < bits {
                (v << n) & m
            } else {
                0
            }
        }
        id::LSR_RHRHI | id::LSR_RHRHR | id::LSR_V_RRI | id::LSR_V_RRR => {
            if n < bits {
                v >> n
            } else {
                0
            }
        }
        id::ASR_RHRHI | id::ASR_RHRHR | id::ASR_V_RRI | id::ASR_V_RRR => (sx(v, bits) >> n.min(bits)) as u64 & m,
        _ => (((sx(v, bits) as i128) << n.min(64)).clamp(-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1)) as u64 & m,
    }
}

// The two halfword operators and the mode are fixed by the class.
fn two_lanes(base: usize) -> Option<((i64, i64), i64)> {
    Some(match base {
        id::ADDADD_RRHRHRHRH_USAT => ((1, 1), 0),
        id::ADDSUB_RRHRHRHRH_USAT => ((1, -1), 0),
        id::SUBADD_RRHRHRHRH_USAT => ((-1, 1), 0),
        id::SUBSUB_RRHRHRHRH_USAT => ((-1, -1), 0),
        id::ADDADD_RRHRHRHRH_SSAT => ((1, 1), 1),
        id::ADDSUB_RRHRHRHRH_SSAT => ((1, -1), 1),
        id::SUBADD_RRHRHRHRH_SSAT => ((-1, 1), 1),
        id::SUBSUB_RRHRHRHRH_SSAT => ((-1, -1), 1),
        id::ADDADD_RRHRHRHRH_USAT_X2 => ((1, 1), 2),
        id::ADDSUB_RRHRHRHRH_USAT_X2 => ((1, -1), 2),
        id::SUBADD_RRHRHRHRH_USAT_X2 => ((-1, 1), 2),
        id::SUBSUB_RRHRHRHRH_USAT_X2 => ((-1, -1), 2),
        id::ADDADD_RRHRHRHRH_SSAT_X2 => ((1, 1), 3),
        id::ADDSUB_RRHRHRHRH_SSAT_X2 => ((1, -1), 3),
        id::SUBADD_RRHRHRHRH_SSAT_X2 => ((-1, 1), 3),
        id::SUBSUB_RRHRHRHRH_SSAT_X2 => ((-1, -1), 3),
        id::ADDADD_RRHRHRHRH_UAVG => ((1, 1), 4),
        id::ADDSUB_RRHRHRHRH_UAVG => ((1, -1), 4),
        id::SUBADD_RRHRHRHRH_UAVG => ((-1, 1), 4),
        id::SUBSUB_RRHRHRHRH_UAVG => ((-1, -1), 4),
        id::ADDADD_RRHRHRHRH_SAVG => ((1, 1), 5),
        id::ADDSUB_RRHRHRHRH_SAVG => ((1, -1), 5),
        id::SUBADD_RRHRHRHRH_SAVG => ((-1, 1), 5),
        id::SUBSUB_RRHRHRHRH_SAVG => ((-1, -1), 5),
        id::ADDADD_RRHRHRHRH_RND_UAVG => ((1, 1), 6),
        id::ADDSUB_RRHRHRHRH_RND_UAVG => ((1, -1), 6),
        id::SUBADD_RRHRHRHRH_RND_UAVG => ((-1, 1), 6),
        id::SUBSUB_RRHRHRHRH_RND_UAVG => ((-1, -1), 6),
        id::ADDADD_RRHRHRHRH_RND_SAVG => ((1, 1), 7),
        id::ADDSUB_RRHRHRHRH_RND_SAVG => ((1, -1), 7),
        id::SUBADD_RRHRHRHRH_RND_SAVG => ((-1, 1), 7),
        id::SUBSUB_RRHRHRHRH_RND_SAVG => ((-1, -1), 7),
        _ => return None,
    })
}
#[derive(Clone, Copy, PartialEq)]
enum Reduce {
    All,
    Any,
    Each,
}
enum Cond {
    Eq,
    Ne,
    Ge,
    Lt,
    Gt,
    Le,
}
use Cond::*;
use Reduce::*;

fn comparison(base: usize) -> Option<(Reduce, Cond, bool, bool)> {
    Some(match base {
        id::ALL_EQ_PPP_V => (All, Eq, false, true),
        id::ALL_NE_PPP_V => (All, Ne, false, true),
        id::ALL_GE_PPP_V => (All, Ge, false, true),
        id::ALL_LT_PPP_V => (All, Lt, false, true),
        id::ALL_GT_PPP_V => (All, Gt, false, true),
        id::ALL_LE_PPP_V => (All, Le, false, true),
        id::ALLS_GE_PPP_V => (All, Ge, true, true),
        id::ALLS_LT_PPP_V => (All, Lt, true, true),
        id::ALLS_GT_PPP_V => (All, Gt, true, true),
        id::ALLS_LE_PPP_V => (All, Le, true, true),
        id::ALL_EQ_RRR_V => (All, Eq, false, false),
        id::ALL_NE_RRR_V => (All, Ne, false, false),
        id::ALL_GE_RRR_V => (All, Ge, false, false),
        id::ALL_LT_RRR_V => (All, Lt, false, false),
        id::ALL_GT_RRR_V => (All, Gt, false, false),
        id::ALL_LE_RRR_V => (All, Le, false, false),
        id::ALLS_GE_RRR_V => (All, Ge, true, false),
        id::ALLS_LT_RRR_V => (All, Lt, true, false),
        id::ALLS_GT_RRR_V => (All, Gt, true, false),
        id::ALLS_LE_RRR_V => (All, Le, true, false),
        id::ANY_EQ_PPP_V => (Any, Eq, false, true),
        id::ANY_NE_PPP_V => (Any, Ne, false, true),
        id::ANY_GE_PPP_V => (Any, Ge, false, true),
        id::ANY_LT_PPP_V => (Any, Lt, false, true),
        id::ANY_GT_PPP_V => (Any, Gt, false, true),
        id::ANY_LE_PPP_V => (Any, Le, false, true),
        id::ANYS_GE_PPP_V => (Any, Ge, true, true),
        id::ANYS_LT_PPP_V => (Any, Lt, true, true),
        id::ANYS_GT_PPP_V => (Any, Gt, true, true),
        id::ANYS_LE_PPP_V => (Any, Le, true, true),
        id::ANY_EQ_RRR_V => (Any, Eq, false, false),
        id::ANY_NE_RRR_V => (Any, Ne, false, false),
        id::ANY_GE_RRR_V => (Any, Ge, false, false),
        id::ANY_LT_RRR_V => (Any, Lt, false, false),
        id::ANY_GT_RRR_V => (Any, Gt, false, false),
        id::ANY_LE_RRR_V => (Any, Le, false, false),
        id::ANYS_GE_RRR_V => (Any, Ge, true, false),
        id::ANYS_LT_RRR_V => (Any, Lt, true, false),
        id::ANYS_GT_RRR_V => (Any, Gt, true, false),
        id::ANYS_LE_RRR_V => (Any, Le, true, false),
        id::CMP_EQ_PPP_V => (Each, Eq, false, true),
        id::CMP_NE_PPP_V => (Each, Ne, false, true),
        id::CMP_GE_PPP_V => (Each, Ge, false, true),
        id::CMP_LT_PPP_V => (Each, Lt, false, true),
        id::CMP_GT_PPP_V => (Each, Gt, false, true),
        id::CMP_LE_PPP_V => (Each, Le, false, true),
        id::CMPS_GE_PPP_V => (Each, Ge, true, true),
        id::CMPS_LT_PPP_V => (Each, Lt, true, true),
        id::CMPS_GT_PPP_V => (Each, Gt, true, true),
        id::CMPS_LE_PPP_V => (Each, Le, true, true),
        id::CMP_EQ_RRR_V => (Each, Eq, false, false),
        id::CMP_NE_RRR_V => (Each, Ne, false, false),
        id::CMP_GE_RRR_V => (Each, Ge, false, false),
        id::CMP_LT_RRR_V => (Each, Lt, false, false),
        id::CMP_GT_RRR_V => (Each, Gt, false, false),
        id::CMP_LE_RRR_V => (Each, Le, false, false),
        id::CMPS_GE_RRR_V => (Each, Ge, true, false),
        id::CMPS_LT_RRR_V => (Each, Lt, true, false),
        id::CMPS_GT_RRR_V => (Each, Gt, true, false),
        id::CMPS_LE_RRR_V => (Each, Le, true, false),
        _ => return None,
    })
}

pub(super) fn handler(base: usize) -> Option<Handler> {
    Some(match base {
        // halfword add / subtract
        id::ADD_RHRHI | id::SUB_RHRHI | id::ADD_RHRHRH | id::SUB_RHRHRH => |x, o, _| {
            let sign = if matches!(o.base, id::ADD_RHRHI | id::ADD_RHRHRH) {
                1
            } else {
                -1
            };
            let a = half(x.r[o.r(b's')], o.high(b'm')) as i64;
            let b = if matches!(o.base, id::ADD_RHRHI | id::SUB_RHRHI) {
                o.v(b'p')
            } else {
                half(x.r[o.r(b't')], o.high(b'p')) as i64
            };
            let d = o.r(b'r');
            x.wh(d, o.high(b'n'), (a + sign * b) as u64 as u32);
        },
        id::ADD_RHRHRHE | id::SUB_RHRHRHE => |x, o, _| {
            let sign = if o.base == id::ADD_RHRHRHE { 1 } else { -1 };
            let a = half(x.r[o.r(b's')], o.high(b'm')) as u64;
            let b = half(x.r[o.r(b't')], o.high(b'p')) as u64;
            let v = lane(a, b, sign, o.v(b'q'), 16);
            let d = o.r(b'r');
            x.wh(d, o.high(b'n'), v as u32);
        },
        id::SUB_RRRE => |x, o, _| {
            let (a, b) = (x.r[o.r(b's')], x.r[o.r(b't')]);
            let signed = o.high(b'n');
            let (a, b) = if signed {
                (a as i32 as i64, b as i32 as i64)
            } else {
                (a as i64, b as i64)
            };
            let t = a - b;
            let t = if signed { ssat(t, 32) } else { usat(t, 32) };
            x.w(o.r(b'r'), t as u32);
        },
        // halfword shifts, by an immediate or a register's low 8 bits
        id::LSL_RHRHI
        | id::LSR_RHRHI
        | id::ASR_RHRHI
        | id::SHL3_RHRHI
        | id::LSL_RHRHR
        | id::LSR_RHRHR
        | id::ASR_RHRHR
        | id::SHL3_RHRHR => |x, o, _| {
            let kind = o.base;
            let a = half(x.r[o.r(b's')], o.high(b'm')) as u64;
            let n = if matches!(o.base, id::LSL_RHRHI | id::SHL3_RHRHI | id::LSR_RHRHI | id::ASR_RHRHI) {
                o.v(b'p') as u32
            } else {
                x.r[o.r(b't')] & 0xff
            };
            let v = shift_lane(kind, a, n, 16);
            let d = o.r(b'r');
            x.wh(d, o.high(b'n'), v as u32);
        },
        // both halves shifted
        id::LSL_V_RRI
        | id::LSR_V_RRI
        | id::ASR_V_RRI
        | id::SHL3_V_RRI
        | id::LSL_V_RRR
        | id::LSR_V_RRR
        | id::ASR_V_RRR
        | id::SHL3_V_RRR => |x, o, _| {
            let kind = o.base;
            let n = if matches!(o.base, id::LSL_V_RRI | id::SHL3_V_RRI | id::LSR_V_RRI | id::ASR_V_RRI) {
                o.v(b'n') as u32
            } else {
                x.r[o.r(b't')] & 0xff
            };
            let a = x.r[o.r(b's')] as u64;
            let v = shift_lane(kind, a & 0xffff, n, 16) | shift_lane(kind, a >> 16, n, 16) << 16;
            x.w(o.r(b'r'), v as u32);
        },
        // four byte lanes
        id::ADD4_PPR => |x, o, _| {
            let s = o.r(b's');
            let acc = lanes16(x.r[s], x.r[s + 1]);
            let b = bytes4(x.r[o.r(b't')]);
            pack16(x, [0, 1, 2, 3].map(|k| acc[k] + b[k]), o.r(b'r'));
        },
        id::ADD4_PRR => |x, o, _| {
            let sign = if !o.high(b'n') { 1 } else { -1 };
            let (a, b) = (bytes4(x.r[o.r(b's')]), bytes4(x.r[o.r(b't')]));
            pack16(x, [0, 1, 2, 3].map(|k| a[k] + sign * b[k]), o.r(b'r'));
        },
        // (`sum.acc.*.rrr`: instruction revision 3 forms this chip runs as add4 (rnd, uavg))
        id::ADD4_RRR_RND_UAVG | id::SUM_ACC_USAT_RRR | id::SUM_ACC_SSAT_RRR | id::SUM_ACC_MSAT_RRR => |x, o, _| {
            let (a, b) = (bytes4(x.r[o.r(b's')]), bytes4(x.r[o.r(b't')]));
            let v = (0..4).fold(0u32, |v, k| v | (((a[k] + b[k] + 1) >> 1) as u32) << (8 * k));
            x.w(o.r(b'r'), v);
        },
        // two lanes of halves with a mode
        _ if two_lanes(base).is_some() => |x, o, _| {
            let (sg, mode) = two_lanes(o.base).unwrap();
            let (s, t) = (x.r[o.r(b's')], x.r[o.r(b't')]);
            let hi = lane(
                half(s, o.high(b'n')) as u64,
                half(t, o.high(b'p')) as u64,
                sg.0,
                mode,
                16,
            );
            let lo = lane(
                half(s, o.high(b'm')) as u64,
                half(t, o.high(b'q')) as u64,
                sg.1,
                mode,
                16,
            );
            x.w(o.r(b'r'), (hi << 16 | lo) as u32);
        },
        id::ADDSUB_RHRHI_SAT => |x, o, _| {
            let sign = if !o.high(b'o') { 1 } else { -1 };
            let v = lane(
                half(x.r[o.r(b's')], o.high(b'm')) as u64,
                o.v(b'p') as u64,
                sign,
                o.v(b'q'),
                16,
            );
            let d = o.r(b'r');
            x.wh(d, o.high(b'n'), v as u32);
        },
        id::ADDSUB_RHRHI_MODE => |x, o, _| {
            let sg = [1, 0].map(|k| sign(o.v(b'p'), k));
            let s = x.r[o.r(b's')];
            let q = o.v(b'q') as u64;
            let hi = lane(half(s, o.high(b'n')) as u64, q, sg[0], o.v(b'i'), 16);
            let lo = lane(half(s, o.high(b'm')) as u64, q, sg[1], o.v(b'i'), 16);
            x.w(o.r(b'r'), (hi << 16 | lo) as u32);
        },
        id::ADDSUB_PQQ_SAT => |x, o, _| {
            let sg = [1, 0].map(|k| sign(o.v(b'n'), k));
            let (sr, mr) = (o.v(b's'), o.v(b'm'));
            let regs = |r: i64| (2 * (r >> 2) + (r >> 1 & 1), 2 * (r >> 2) + (r & 1));
            let ((a0, a1), (b0, b1)) = (regs(sr), regs(mr));
            let hi = lane(x.r[a0 as usize] as u64, x.r[b0 as usize] as u64, sg[0], o.v(b'p'), 32);
            let lo = lane(x.r[a1 as usize] as u64, x.r[b1 as usize] as u64, sg[1], o.v(b'p'), 32);
            let d = o.r(b'r');
            x.w(d + 1, hi as u32);
            x.w(d, lo as u32);
        },
        id::ADDSUB_PPP_MODE => |x, o, _| {
            let sg = [0, 1, 2, 3].map(|k| sign(o.v(b'n'), k));
            // (printed from the top lane down)
            let (s, t) = (o.r(b's'), o.r(b't'));
            let (a, b) = (lanes16(x.r[s], x.r[s + 1]), lanes16(x.r[t], x.r[t + 1]));
            let m = o.v(b'm');
            let v = [0, 1, 2, 3].map(|k| lane(a[k] as u64, b[k] as u64, sg[k], m, 16) as i64);
            pack16(x, v, o.r(b'r'));
        },
        id::ABS_RHRH | id::NEGS_RHRH => |x, o, _| {
            let v = sx(half(x.r[o.r(b's')], o.high(b'm')) as u64, 16);
            let y = clip(if o.base == id::ABS_RHRH { v.abs() } else { -v }, 16, true);
            x.wh(o.r(b'r'), o.high(b'n'), y as u32);
        },
        id::UMAX_RHRHRH
        | id::SMAX_RHRHRH
        | id::UMIN_RHRHRH
        | id::SMIN_RHRHRH
        | id::UMAX_V_RRR
        | id::SMAX_V_RRR
        | id::UMIN_V_RRR
        | id::SMIN_V_RRR => |x, o, _| {
            let h = matches!(
                o.base,
                id::UMAX_RHRHRH | id::SMAX_RHRHRH | id::UMIN_RHRHRH | id::SMIN_RHRHRH
            );
            let (a, b) = if h {
                (
                    half(x.r[o.r(b's')], o.high(b'm')) as u64,
                    half(x.r[o.r(b't')], o.high(b'p')) as u64,
                )
            } else {
                (x.r[o.r(b's')] as u64, x.r[o.r(b't')] as u64)
            };
            let (signed, max) = (
                matches!(
                    o.base,
                    id::SMAX_RHRHRH | id::SMIN_RHRHRH | id::SMAX_V_RRR | id::SMIN_V_RRR
                ),
                matches!(
                    o.base,
                    id::UMAX_RHRHRH | id::SMAX_RHRHRH | id::UMAX_V_RRR | id::SMAX_V_RRR
                ),
            );
            let tot = if h { 16 } else { 32 };
            let ys = lanes(a, 16, tot).zip(lanes(b, 16, tot)).map(|(p, q)| {
                let (p, q) = if signed {
                    (sx(p, 16), sx(q, 16))
                } else {
                    (p as i64, q as i64)
                };
                if max {
                    p.max(q)
                } else {
                    p.min(q)
                }
            });
            let y = join(ys, 16) as u32;
            if h {
                x.wh(o.r(b'r'), o.high(b'n'), y)
            } else {
                x.w(o.r(b'r'), y)
            }
        },
        _ if comparison(base).is_some() => |x, o, _| {
            let (reduce, cond, signed, pairs) = comparison(o.base).unwrap();
            let (bits, total) = if pairs { (16, 64) } else { (8, 32) };
            let (a, b) = if pairs {
                (x.pair(o.r(b's')), x.pair(o.r(b't')))
            } else {
                (x.r[o.r(b's')] as u64, x.r[o.r(b't')] as u64)
            };

            let mut m = lanes(a, bits, total).zip(lanes(b, bits, total)).map(|(p, q)| {
                let (p, q) = if signed {
                    (sx(p, bits), sx(q, bits))
                } else {
                    (p as i64, q as i64)
                };
                match cond {
                    Eq => p == q,
                    Ne => p != q,
                    Ge => p >= q,
                    Lt => p < q,
                    Gt => p > q,
                    Le => p <= q,
                }
            });
            let y = match reduce {
                All if m.all(|v| v) => mask(total),
                Any if m.any(|v| v) => mask(total),
                Each => join(m.map(|v| -(v as i64)), bits),
                _ => 0,
            };
            if pairs {
                x.wp(o.r(b'r'), y)
            } else {
                x.w(o.r(b'r'), y as u32)
            }
        },
        id::SAT8_U_RHRH | id::SAT8_S_RHRH => |x, o, _| {
            let signed = o.base == id::SAT8_S_RHRH;
            let v = half(x.r[o.r(b's')], o.high(b'm')) as u64;
            let v = if signed { sx(v, 16) } else { v as i64 };
            let y = clip(v, 8, signed);
            x.wh(o.r(b'r'), o.high(b'n'), y as u32);
            let f = nz(x.f, y as u64, 16);
            x.flags(f);
        },
        // (revision-3 spellings this chip runs as sat16)
        id::SAT8_U_RR | id::SAT8_S_RR => |x, o, _| {
            let signed = o.base == id::SAT8_S_RR;
            let v = x.r[o.r(b's')];
            let v = if signed { v as i32 as i64 } else { v as i64 };
            let y = clip(v, 16, signed);
            x.w(o.r(b'r'), y as u32);
            let f = nz(x.f, y as u64, 32);
            x.flags(f);
        },
        id::VSAT16_U_RP | id::VSAT16_S_RP | id::PACKB_RP | id::PACKB_RPE | id::PACKB_RP_STOU => |x, o, _| {
            let src = if matches!(o.base, id::VSAT16_U_RP | id::VSAT16_S_RP) {
                b'p'
            } else {
                b's'
            };
            let mode = match o.base {
                id::VSAT16_U_RP => 0,
                id::VSAT16_S_RP => 1,
                id::PACKB_RP => 2,
                id::PACKB_RP_STOU => 3,
                _ => o.v(b'n'),
            };
            let xs = lanes(x.pair(o.r(src)), 16, 64).map(|v| match mode {
                0 => clip(v as i64, 8, false),
                1 => clip(sx(v, 16), 8, true),
                3 => clip(sx(v, 16), 8, false),
                _ => v as i64,
            });
            x.w(o.r(b'r'), join(xs, 8) as u32);
        },
        id::UNPACKB_U_PR | id::UNPACKB_S_PR | id::UNPACK4_U_PR | id::UNPACK4_S_PR => |x, o, _| {
            let signed = matches!(o.base, id::UNPACKB_S_PR | id::UNPACK4_S_PR);
            let dest = if matches!(o.base, id::UNPACK4_U_PR | id::UNPACK4_S_PR) {
                b'p'
            } else {
                b'r'
            };
            let xs = lanes(x.r[o.r(b's')] as u64, 8, 32).map(|v| if signed { sx(v, 8) } else { v as i64 });
            x.wp(o.r(dest), join(xs, 16));
        },
        id::MTS0_PRR | id::MTS1_PRR => |x, o, _| {
            let bits = if o.base == id::MTS0_PRR { 8 } else { 16 };
            // (low lane first: t0, s0, t1, s1, ...)
            let xs = lanes(x.r[o.r(b's')] as u64, bits, 32)
                .zip(lanes(x.r[o.r(b't')] as u64, bits, 32))
                .flat_map(|(a, b)| [b as i64, a as i64]);
            x.wp(o.r(b'r'), join(xs, bits));
        },
        id::SAD4_ACC_PRR => |x, o, _| {
            // (each lane saturates on its own, without carry)
            let d = o.r(b'r');
            let acc = lanes(x.pair(d), 16, 64);
            let (a, b) = (lanes(x.r[o.r(b's')] as u64, 8, 32), lanes(x.r[o.r(b't')] as u64, 8, 32));
            let xs = acc
                .zip(a.zip(b))
                .map(|(v, (a, b))| (v as i64 + (a as i64 - b as i64).abs()).min(65535));
            x.wp(d, join(xs, 16));
        },
        id::ALIGN8_RRR => |x, o, _| {
            let n = 8;
            let v = ((x.r[o.r(b's')] as u64) << 32 | x.r[o.r(b't')] as u64) >> n;
            x.w(o.r(b'r'), v as u32);
        },
        id::PACK_RRHRH => |x, o, _| {
            let v = half(x.r[o.r(b's')], o.high(b'n')) << 16 | half(x.r[o.r(b't')], o.high(b'm'));
            x.w(o.r(b'r'), v);
        },
        // `><`: a shift by a signed count, left for a positive one
        id::XCHG_PR | id::XCHG_PR_SAT | id::XCHG_RHRHR | id::XCHG_RHRHR_SAT | id::XCHG_RRR_SAT | id::XCHG_V_RRR => {
            |x, o, _| {
                #[derive(PartialEq, Copy, Clone)]
                enum Shape {
                    Pair,
                    Vector,
                    Half,
                    Word,
                }
                use Shape::*;
                let shape = match o.base {
                    id::XCHG_PR | id::XCHG_PR_SAT => Pair,
                    id::XCHG_RHRHR | id::XCHG_RHRHR_SAT => Half,
                    id::XCHG_V_RRR => Vector,
                    _ => Word,
                };
                let sat_ = matches!(o.base, id::XCHG_RRR_SAT | id::XCHG_PR_SAT | id::XCHG_RHRHR_SAT);
                let bits: u32 = match shape {
                    Pair => 64,
                    Half | Vector => 16,
                    _ => 32,
                };
                let count = x.r[o.r(if shape == Pair { b's' } else { b't' })] as u64;
                let n = sx(
                    count,
                    match bits {
                        16 => 5,
                        32 => 6,
                        _ => 7,
                    },
                );
                let src = match shape {
                    Pair => x.pair(o.r(b'r')),
                    Half => half(x.r[o.r(b's')], o.high(b'm')) as u64,
                    _ => x.r[o.r(b's')] as u64,
                };
                let one = |v: u64| -> i64 {
                    let val: i128 = if sat_ { sx(v, bits) as i128 } else { v as i128 };
                    let val = if n >= 0 { val << n } else { val >> -n };
                    if sat_ {
                        val.clamp(-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1) as i64
                    } else {
                        (val as u128 & mask(bits) as u128) as i64
                    }
                };
                let total = match shape {
                    Pair => 64,
                    Vector => 32,
                    _ => bits,
                };
                let y = join(lanes(src, bits, total).map(one), bits);
                let carry = if n != 0 {
                    let sh = if n > 0 { bits as i64 - n } else { -n - 1 };
                    (src >> sh) & 1
                } else {
                    ((x.f >> 1) & 1) as u64
                };
                let shifted = (x.f & !F_C) | (carry as u32) << 1;
                match shape {
                    Pair => {
                        x.wp(o.r(b'r'), y);
                        x.flags(shifted);
                    }
                    Half => x.wh(o.r(b'r'), o.high(b'n'), y as u32),
                    Vector => x.w(o.r(b'r'), y as u32),
                    _ => {
                        x.w(o.r(b'r'), y as u32);
                        let f = nz(shifted, y, 32);
                        x.flags(f);
                    }
                }
            }
        }
        // each byte shifted right by 0..7 on its own; no flags
        id::LSR_RRI_VB => |x, o, _| {
            let (v, n) = (x.r[o.r(b's')], o.v(b'n') as u32);
            let r = (0..4).fold(0u32, |a, i| a | (((v >> (8 * i)) & 0xff) >> n) << (8 * i));
            x.w(o.r(b'r'), r);
        },
        // each halfword of the pair shifted right (sign fill) by 0..7, rounded (a tie up); no flags
        id::ASR_PPI_RND_VH => |x, o, _| {
            let n = o.v(b'n') as u32;
            let (s, d) = (o.r(b's'), o.r(b'r'));
            for k in 0..2 {
                let v = x.r[s + k];
                let mut r = 0u32;
                for i in 0..2 {
                    let h = ((v >> (16 * i)) & 0xffff) as u16 as i16 as i64;
                    let h = if n == 0 { h } else { (h + (1i64 << (n - 1))) >> n };
                    r |= ((h as u32) & 0xffff) << (16 * i);
                }
                x.w(d + k, r);
            }
        },
        // the CORDIC unit (see copex.rs)
        id::COPEX_PPI => |x, o, _| {
            let v = x.pair(o.r(b's'));
            x.wp(o.r(b'r'), super::copex::copex(v, o.v(b'n') as u32));
        },
        _ => return None,
    })
}
