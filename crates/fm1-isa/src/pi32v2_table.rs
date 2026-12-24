//! Independent first-match decoder generated from the CC0 pi32v2-isa table.
//! Windows start with the first halfword in bits 0..15. Operand bits are
//! listed most significant first. The corpus decoder never calls this module.

pub use crate::pi32v2::{id, FORMS};

/// How a field's raw value reads (pi32v2-isa docs/TABLE-FORMAT.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// a register r0..r15 (`gpr_lo`: r0..r7)
    Gpr,
    GprLo,
    /// r8..r15, 3 bits
    GprHi,
    /// a register pair, its even register: 2 * raw
    Pair,
    /// two registers of a pair: (2 * (raw >> 2) + (raw >> 1 & 1), 2 * (raw >> 2) + (raw & 1))
    PairRegs,
    /// 1 << raw
    Bit,
    /// !(1 << raw)
    Invbit,
    /// a 12-bit modified immediate (`modimm`), inverted with `invert`
    Modimm,
    /// one of `values`, by raw index
    Enum,
    /// raw * scale + add, `zero_as` for 0
    Uimm,
    /// the same, raw sign-extended first
    Simm,
    /// a register mask, bit n = rn
    Rmask,
    /// 0..3: r3 down to r<raw>; 4..15: r<raw> down to r4
    Rlist4,
    /// a special register by number
    Sr,
    /// a special-register mask
    Srmask,
}

pub struct Field {
    pub name: u8,
    pub kind: Kind,
    /// window bits, most significant first
    pub bits: &'static [u8],
    pub scale: i32,
    pub add: i32,
    pub zero_as: Option<i32>,
    pub invert: bool,
    pub values: &'static [&'static str],
}

pub struct Form {
    pub entry: crate::IsaEntry,
    /// Index of the standalone instruction, also for a parallel head.
    pub base: usize,
    /// Named as in the standalone instruction.
    pub fields: &'static [Field],
}

impl Field {
    /// The field's raw value in an instruction window.
    #[inline]
    pub fn raw(&self, win: u64) -> u32 {
        self.bits.iter().fold(0, |v, &b| v << 1 | ((win >> b) & 1) as u32)
    }

    /// The field's value as pi32v2-isa's models take it (tools/hwtest/check.py `operands`): a register number
    /// (`gpr_hi` + 8, a pair's even register), a constant (bit, invbit, modimm), an immediate (scale, add,
    /// zero_as), an enum's index; the masks and lists raw.
    pub fn value(&self, win: u64) -> i64 {
        let r = self.raw(win);
        let width = self.bits.len() as u32;
        match self.kind {
            Kind::Gpr | Kind::GprLo => r as i64,
            Kind::GprHi => r as i64 + 8,
            Kind::Pair => 2 * r as i64,
            Kind::Bit => (1u32 << (r & 31)) as i64,
            Kind::Invbit => (!(1u32 << (r & 31))) as i64,
            Kind::Modimm => (modimm(r) ^ if self.invert { u32::MAX } else { 0 }) as i64,
            Kind::Uimm | Kind::Simm => {
                let v = if self.kind == Kind::Simm && width > 0 && r >> (width - 1) & 1 != 0 {
                    r as i64 - (1i64 << width)
                } else {
                    r as i64
                };
                match self.zero_as {
                    Some(z) if r == 0 => z as i64,
                    _ => v * self.scale as i64 + self.add as i64,
                }
            }
            Kind::Enum | Kind::PairRegs | Kind::Rmask | Kind::Rlist4 | Kind::Sr | Kind::Srmask => r as i64,
        }
    }

    /// An enum field's text.
    pub fn text(&self, win: u64) -> &'static str {
        self.values.get(self.raw(win) as usize).copied().unwrap_or("")
    }
}

/// A 12-bit modified immediate: 8 bits repeated in a pattern, or rotated (as in ARM Thumb-2).
pub fn modimm(raw: u32) -> u32 {
    if raw >> 10 == 0 {
        let xy = raw & 0xff;
        [xy, xy * 0x0001_0001, xy * 0x0100_0100, xy * 0x0101_0101][(raw >> 8 & 3) as usize]
    } else {
        let (rot, byte) = (raw >> 7, 0x80 | (raw & 0x7f));
        byte.rotate_right(rot)
    }
}

/// Keep the table's precedence, even if a later match has a more specific mask.
pub fn decode(win: u64) -> Option<&'static Form> {
    FORMS.iter().find(|f| win & f.entry.mask == f.entry.match_)
}

/// Inverse of taking a reference to a form's entry. No search on execution.
pub fn form_of(entry: &crate::IsaEntry) -> Option<&'static Form> {
    let first = &FORMS[0].entry as *const _ as usize;
    let offset = (entry as *const _ as usize).checked_sub(first)?;
    FORMS.get(offset / std::mem::size_of::<Form>()).filter(|f| std::ptr::eq(&f.entry, entry))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_and_operands() {
        let w = 0xe004_e420; // add4.ppr, table example
        let f = decode(w).unwrap();
        assert_eq!(f.base, id::ADD4_PPR);
        assert_eq!(f.entry.name, "pi:add4.ppr");
        let operand = |key| f.fields.iter().find(|field| field.name == key).unwrap().value(w);
        assert_eq!((operand(b'r'), operand(b's')), (14, 0));
        assert_eq!(modimm(0x1ff), 0x00ff_00ff);
        assert!(form_of(&crate::ISA[0]).is_none());
        for form in FORMS {
            assert!(std::ptr::eq(form_of(&form.entry).unwrap(), form));
            let base = &FORMS[form.base];
            assert_eq!(base.entry.name, form.entry.name.trim_end_matches(".p"));
            for field in base.fields {
                assert!(form.fields.iter().any(|f| f.name == field.name), "{}", form.entry.name);
            }
        }
    }
}
