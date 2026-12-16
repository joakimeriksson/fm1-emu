//! Last-resort AC791N instructions. The ordinary decoder, raw fallbacks
//! and JIT keep priority. See pi32v2-isa tools/hwtest/semantics/p.py and k2.py.
use crate::{Bus, Cpu, Instruction, F_C, F_N, F_V, F_Z};
use fm1_isa::pi32v2_table::{self as table, id, Form};

/// The pinned table names fields with single letters. Collect the operands
/// once into fixed slots, including the renamed fields of parallel heads.
struct Ops {
    base: usize,
    values: [i64; 26],
}

impl Ops {
    fn new(form: &Form, raw: u64) -> Self {
        let mut values = [0; 26];
        for field in form.fields {
            values[(field.name - b'a') as usize] = field.value(raw);
        }
        Self {
            base: form.base,
            values,
        }
    }

    fn v(&self, key: u8) -> i64 {
        self.values[(key - b'a') as usize]
    }

    fn r(&self, key: u8) -> usize {
        self.v(key) as usize
    }

    fn high(&self, key: u8) -> bool {
        self.v(key) != 0
    }
}

/// The register state a form runs on: the inputs as they were (`r`), the results (`cpu`).
struct X<'a> {
    cpu: &'a mut Cpu,
    r: [u32; 16],
    f: u32,
    wrote: [u32; 16],
}

impl X<'_> {
    /// Write a pair (n even): the low word to n, the high one to n + 1.
    fn wp(&mut self, n: usize, v: u64) {
        self.w(n, v as u32);
        self.w(n + 1, (v >> 32) as u32);
    }

    /// Write register n, recording it.
    fn w(&mut self, n: usize, v: u32) {
        self.cpu.regs[n & 15] = v;
        self.wrote[n & 15] = u32::MAX;
    }
    fn wh(&mut self, n: usize, high: bool, v: u32) {
        let sh = if high { 16 } else { 0 };
        let m = 0xffffu32 << sh;
        let n = n & 15;
        self.cpu.regs[n] = (self.cpu.regs[n] & !m) | ((v & 0xffff) << sh);
        self.wrote[n] |= m;
    }
    /// The pair at n (even), as it was.
    fn pair(&self, n: usize) -> u64 {
        self.r[n & 15] as u64 | (self.r[(n + 1) & 15] as u64) << 32
    }
    fn flags(&mut self, f: u32) {
        self.cpu.flags = f & 0xf;
    }
}
/// x's low `bits` bits as a signed number.
fn sx(x: u64, bits: u32) -> i64 {
    if bits >= 64 {
        return x as i64;
    }
    let x = x & mask(bits);
    if bits > 0 && x >> (bits - 1) & 1 != 0 {
        x as i64 - (1i64 << bits)
    } else {
        x as i64
    }
}

fn usat(v: i64, bits: u32) -> i64 {
    v.clamp(0, (1i64 << bits) - 1)
}

fn ssat(v: i64, bits: u32) -> i64 {
    v.clamp(-(1i64 << (bits - 1)), (1i64 << (bits - 1)) - 1)
}

fn sat(v: i64, signed: bool, bits: u32) -> u64 {
    (if signed { ssat(v, bits) } else { usat(v, bits) }) as u64 & mask(bits)
}

/// The half of v (`.h` or `.l`).
fn half(v: u32, high: bool) -> u32 {
    if high {
        v >> 16
    } else {
        v & 0xffff
    }
}

/// The four bytes of v, lowest first.
fn bytes4(v: u32) -> [i64; 4] {
    [0, 8, 16, 24].map(|k| ((v >> k) & 0xff) as i64)
}

/// A pair's four 16-bit lanes.
fn lanes16(lo: u32, hi: u32) -> [i64; 4] {
    [
        (lo & 0xffff) as i64,
        (lo >> 16) as i64,
        (hi & 0xffff) as i64,
        (hi >> 16) as i64,
    ]
}

/// Four 16-bit lanes into the pair at d.
fn pack16(x: &mut X, ls: [i64; 4], d: usize) {
    let l = ls.map(|v| (v as u64 & 0xffff) as u32);
    x.w(d, l[0] | l[1] << 16);
    x.w(d + 1, l[2] | l[3] << 16);
}

fn sb(v: i64) -> i64 {
    if v & 0x80 != 0 {
        v - 256
    } else {
        v
    }
}

// Modes use bit 0 for signed lanes and bit 1 for doubling.
fn mode_parts(m: i64) -> (bool, bool) {
    (m & 1 != 0, m & 2 != 0)
}

fn mask(bits: u32) -> u64 {
    if bits >= 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    }
}

/// N and Z of a `bits`-bit result over the old flags' C and V.
fn nz(f: u32, x: u64, bits: u32) -> u32 {
    let x = x & mask(bits);
    (f & (F_C | F_V)) | if x == 0 { F_Z } else { 0 } | if x >> (bits - 1) & 1 != 0 { F_N } else { 0 }
}

// Selection has no side effects. An unmodelled first match stays a decode error.
type Handler = fn(&mut X, &Ops, &mut dyn Bus);

mod dsp;
mod multiply;
mod other;

fn handler(base: usize) -> Option<Handler> {
    Some(match base {
        id::INSERT_RRRIIRII | id::UEXTRA_RRRIIRII | id::SEXTRA_RRRIIRII => |x, o, _| {
            let t = x.r[o.r(b't')];
            let (p, l) = (t >> 8 & 31, t & 31);
            let src = x.r[o.r(b's')];
            let d = o.r(b'r');
            let v = match o.base {
                id::INSERT_RRRIIRII => crate::bit_insert(x.r[d], src, p, l),
                id::UEXTRA_RRRIIRII => crate::bit_extract(src, p, l, false),
                _ => crate::bit_extract(src, p, l, true),
            };
            x.w(d, v);
            let f = nz(x.f, v as u64, 32);
            x.flags(f);
        },
        id::ROR_RRR => |x, o, _| {
            let v = x.r[o.r(b's')].rotate_right(x.r[o.r(b't')] & 31);
            x.w(o.r(b'r'), v);
            let f = nz(x.f, v as u64, 32);
            x.flags(f);
        },
        // a signed 6-bit count in rt's low bits: left for a positive one, right (zero fill) for a negative one
        id::XCHG_RRR => |x, o, _| {
            let v = x.r[o.r(b's')];
            let c = (x.r[o.r(b't')] & 63) as i32;
            let c = if c >= 32 { c - 64 } else { c };
            let mut cy = x.f >> 1 & 1;
            let r = if c > 0 {
                cy = v >> (32 - c) & 1;
                v << c
            } else if c < 0 {
                cy = v >> (-c - 1) & 1;
                v.checked_shr((-c) as u32).unwrap_or(0)
            } else {
                v
            };
            x.w(o.r(b'r'), r);
            let f = (x.f & F_V) | cy << 1 | nz(0, r as u64, 32);
            x.flags(f);
        },
        // a pair shifted right by 0..64, rounded to the nearest (ties by the mode: up, to even, away from
        // zero, toward zero), saturated to 32 bits (unsigned for >>, signed for >>>); N Z, C the rounding bit
        id::SHIFTR_RPI_MODE | id::SHIFTR_RPR_MODE => |x, o, _| {
            let imm = o.base == id::SHIFTR_RPI_MODE;
            let xx = x.pair(o.r(b's'));
            let c = (if imm { o.v(b'm') as u32 } else { x.r[o.r(b't')] & 0xff }).min(64);
            let mode = o.v(if imm { b'p' } else { b'm' });
            let arith = o.v(b'n') != 0;
            let xv: i128 = if arith { xx as i64 as i128 } else { xx as i128 };
            let mut q = xv >> c;
            let rem2 = 2 * (xv - (q << c));
            let unit = 1i128 << c;
            if c > 0 && rem2 > unit {
                q += 1;
            } else if c > 0 && rem2 == unit {
                q += [1, q & 1, (xv >= 0) as i128, (xv < 0) as i128][mode as usize & 3];
            }
            let r = if arith {
                q.clamp(i32::MIN as i128, i32::MAX as i128) as i64 as u32
            } else {
                q.min(u32::MAX as i128) as u32
            };
            let cy = if c > 0 { (xx >> (c - 1)) & 1 } else { 0 };
            x.w(o.r(b'r'), r);
            let f = (x.f & F_V) | (cy as u32) << 1 | nz(0, r as u64, 32);
            x.flags(f);
        },
        // (this chip does not count bits: the pair form copies the low half of the pair's low register)
        id::POPCNT_R_PAIR => |x, o, _| {
            let v = x.r[o.r(b's')] & 0xffff;
            x.wh(o.r(b'r'), false, v);
        },
        // zcmp: 0, 1 or -1 by the sign; N and Z
        id::SGN_RR => |x, o, _| {
            let v = x.r[o.r(b's')];
            let r = if v == 0 {
                0
            } else if (v as i32) < 0 {
                u32::MAX
            } else {
                1
            };
            x.w(o.r(b'r'), r);
            let f = nz(x.f, r as u64, 32);
            x.flags(f);
        },
        id::MOV_HALF => |x, o, _| {
            let s = x.r[o.r(b's')];
            let src = if o.v(b'm') != 0 { s >> 16 } else { s & 0xffff };
            x.wh(o.r(b'r'), o.high(b'n'), src);
        },
        _ => {
            return multiply::handler(base)
                .or_else(|| dsp::handler(base))
                .or_else(|| other::handler(base))
        }
    })
}

pub(super) fn decode(win: u64, addr: u32) -> Option<Instruction> {
    let form = table::decode(win)?;
    handler(form.base)?;
    let entry = &form.entry;
    Some(Instruction {
        addr,
        raw: win & mask(8 * entry.len as u32),
        entry,
    })
}

pub(super) fn reads_carry(insn: &Instruction) -> bool {
    matches!(
        table::form_of(insn.entry).unwrap().base,
        id::CYCC_RRI | id::CYCC_RRR | id::CYCC_PI | id::CYCC_PR
    )
}

pub(super) fn writes_all(insn: &Instruction) -> bool {
    table::form_of(insn.entry).unwrap().base == id::FCMP_RR
}

pub(super) fn writes_flags(insn: &Instruction) -> bool {
    let base = table::form_of(insn.entry).unwrap().base;
    reads_carry(insn)
        || base == id::FCMP_RR
        || matches!(
            base,
            id::SAT8_U_RHRH
                | id::SAT8_S_RHRH
                | id::SAT8_U_RR
                | id::SAT8_S_RR
                | id::XCHG_PR
                | id::XCHG_PR_SAT
                | id::XCHG_RRR_SAT
        )
        || multiply::writes_carry(base)
        || matches!(
            base,
            id::INSERT_RRRIIRII
                | id::UEXTRA_RRRIIRII
                | id::SEXTRA_RRRIIRII
                | id::ROR_RRR
                | id::XCHG_RRR
                | id::SHIFTR_RPI_MODE
                | id::SHIFTR_RPR_MODE
                | id::SGN_RR
        )
}

pub(super) fn run(cpu: &mut Cpu, bus: &mut dyn Bus, insn: &Instruction, pair: bool) {
    let form = table::form_of(insn.entry).expect("fallback entry");
    let o = Ops::new(form, insn.raw);
    let mut x = X {
        r: cpu.regs,
        f: cpu.flags,
        cpu,
        wrote: [0; 16],
    };
    handler(o.base).unwrap()(&mut x, &o, bus);
    if pair {
        x.cpu.pair_pending = Some((x.cpu.regs, x.wrote));
        x.cpu.regs = x.r;
    }
}
