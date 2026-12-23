//! Warm lists: what a core's block table and JIT made in a session, so that a later
//! session can make it ahead of time (`Cpu::warm_apply`), before the guest first runs it, without
//! changing the run.
//!
//! A session that records (`Cpu::warm_record`) notes every block it builds (`Kind::Build`), every
//! unit its JIT compiles once a block is hot (`Kind::Code`) and every rep loop compiled as a loop
//! of its own (`Kind::Rep`). What a compile makes is a function of the block's micro-ops (from the
//! guest's code bytes), those of an if-else block's then-part and of the blocks that fall through
//! from it (`Cpu::then_of`, `Cpu::fall_through`; those only outside a construct: `inside`), the
//! core's fixed setup, and the values of the guest registers as the block began where the code
//! generator consults them (`jit::Gen::hint`: which path a load tries first, a P33 word's inline
//! access). Those values are recorded (`hint`), only for the registers the generator read.
//! `sig` hashes the other inputs (`crate::unit_inputs`). A block over RAM carries the length and
//! hash of the bytes it was built from (`Cpu::bbytes`).
//!
//! Applying a list builds blocks where the block table has room, and compiles units into a store
//! of their own: compiled code is not interchangeable with the interpreter in time (a call may run
//! past its limit, `jit::loop_budget`), so a unit must start to run when the run would compile it,
//! not before. The run takes a unit from the store at that moment if its compile would have the same
//! inputs and the registers the generator read the same values (`jit::Jit::take_pending`).

/// What an entry stands for.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    /// a block built (its instructions decoded)
    Build,
    /// a block's body compiled
    Code,
    /// a rep loop's body compiled as a loop of its own (`jit::Jit::rep_entry`)
    Rep,
}

/// One block or compiled unit of a session.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Entry {
    pub kind: Kind,
    /// `Cpu::core_id`
    pub core: u8,
    pub pc: u32,
    /// Code: compiled for a call inside a then-part or rep loop (then no fall-through blocks)
    pub inside: bool,
    /// Rep: the rep's end
    pub end: u32,
    /// Code: (register, value) the code generator consulted
    pub hint: Vec<(u8, u32)>,
    /// over RAM: the length and FNV-1a hash of the bytes the block was built from
    pub ram: Option<(u32, u64)>,
    /// Code / Rep: a hash of the compile's other inputs (`Cpu::unit_sig`); 0 unknown
    pub sig: u64,
}

/// What identifies an entry in a list: one per block (its RAM bytes included) and kind.
pub type Key = (Kind, u8, u32, u32, Option<(u32, u64)>);

impl Entry {
    pub fn key(&self) -> Key {
        (self.kind, self.core, self.pc, self.end, self.ram)
    }

    /// One line of text (no newline): `B|C|R core pc [i] [e=end] [h=r:v,...] [r=len:hash] [s=sig]`.
    pub fn to_line(&self) -> String {
        let mut s = format!("{} {} {:08x}", match self.kind { Kind::Build => 'B', Kind::Code => 'C', Kind::Rep => 'R' }, self.core, self.pc);
        if self.inside {
            s.push_str(" i");
        }
        if self.kind == Kind::Rep {
            s.push_str(&format!(" e={:08x}", self.end));
        }
        if !self.hint.is_empty() {
            let h: Vec<String> = self.hint.iter().map(|(r, v)| format!("{r:x}:{v:x}")).collect();
            s.push_str(&format!(" h={}", h.join(",")));
        }
        if let Some((n, h)) = self.ram {
            s.push_str(&format!(" r={n:x}:{h:016x}"));
        }
        if self.sig != 0 {
            s.push_str(&format!(" s={:016x}", self.sig));
        }
        s
    }

    /// The entry of a line `to_line` wrote; None: not one.
    pub fn parse(line: &str) -> Option<Entry> {
        let mut w = line.split_ascii_whitespace();
        let kind = match w.next()? {
            "B" => Kind::Build,
            "C" => Kind::Code,
            "R" => Kind::Rep,
            _ => return None,
        };
        let core: u8 = w.next()?.parse().ok()?;
        let pc = u32::from_str_radix(w.next()?, 16).ok()?;
        let mut e = Entry { kind, core, pc, inside: false, end: 0, hint: Vec::new(), ram: None, sig: 0 };
        for f in w {
            if f == "i" {
                e.inside = true;
            } else if let Some(v) = f.strip_prefix("e=") {
                e.end = u32::from_str_radix(v, 16).ok()?;
            } else if let Some(v) = f.strip_prefix("h=") {
                for p in v.split(',') {
                    let (r, x) = p.split_once(':')?;
                    let r = u8::from_str_radix(r, 16).ok()?;
                    if r > 15 {
                        return None;
                    }
                    e.hint.push((r, u32::from_str_radix(x, 16).ok()?));
                }
            } else if let Some(v) = f.strip_prefix("r=") {
                let (n, h) = v.split_once(':')?;
                e.ram = Some((u32::from_str_radix(n, 16).ok()?, u64::from_str_radix(h, 16).ok()?));
            } else if let Some(v) = f.strip_prefix("s=") {
                e.sig = u64::from_str_radix(v, 16).ok()?;
            } else {
                return None;
            }
        }
        (core <= 1 && (kind == Kind::Rep) == (e.end != 0)).then_some(e)
    }
}

/// A core's entries of the session so far, in the order they were made, once each (`Entry::key`).
#[derive(Debug, Default)]
pub struct Log {
    pub entries: Vec<Entry>,
    seen: std::collections::HashSet<Key>,
}

impl Log {
    pub(crate) fn note(&mut self, e: Entry) {
        if self.seen.insert(e.key()) {
            self.entries.push(e);
        }
    }
    /// The entries, the log emptied.
    pub fn take(&mut self) -> Vec<Entry> {
        self.seen.clear();
        std::mem::take(&mut self.entries)
    }
}

/// What `Cpu::warm_apply` did with a list.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// entries for this core
    pub listed: u64,
    /// blocks built ahead and kept (over XIP, from XIP alone)
    pub built: u64,
    /// units compiled ahead, kept until the run compiles them (rep loops included)
    pub compiled: u64,
    /// nothing to do: built, compiled or compiled ahead already
    pub already: u64,
    /// over RAM whose bytes are not the ones recorded: left alone
    pub changed: u64,
    /// its place in the block table held by another block: left alone (`Cpu::warm_apply`)
    pub taken: u64,
    /// built, but put back: over RAM, or from a line whose decoding read RAM (its unit is still
    /// compiled ahead)
    pub undone: u64,
    /// compiled ahead, but from other inputs than the recorded compile's (`Entry::sig`; it is
    /// installed only if the run's compile has them too)
    pub differs: u64,
    /// not code here, outside the PC limits, the JIT off or out of room, or not compiled for
    /// another reason the run would not compile it either
    pub other: u64,
}

impl Stats {
    pub fn add(&mut self, o: &Stats) {
        self.listed += o.listed;
        self.built += o.built;
        self.compiled += o.compiled;
        self.already += o.already;
        self.changed += o.changed;
        self.taken += o.taken;
        self.undone += o.undone;
        self.differs += o.differs;
        self.other += o.other;
    }
}

/// FNV-1a, 64 bits.
pub fn fnv(h: u64, b: &[u8]) -> u64 {
    b.iter().fold(h, |h, &x| (h ^ x as u64).wrapping_mul(0x100_0000_01b3))
}
pub const FNV0: u64 = 0xcbf2_9ce4_8422_2325;

/// The emulator build a list belongs to: a hash of the sources of fm1-isa, fm1-core and fm1-soc
/// (fm1-core's build.rs). A list made by another build is not applied.
pub fn build_id() -> &'static str {
    env!("FM1_WARM_BUILD")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_reads_back_as_the_entry() {
        let es = [
            Entry { kind: Kind::Build, core: 0, pc: 0x0200_1000, inside: false, end: 0, hint: vec![], ram: None, sig: 0 },
            Entry { kind: Kind::Code, core: 1, pc: 0x01c0_1000, inside: true, end: 0, hint: vec![(0, 7), (15, 0xffff_fff0)], ram: Some((38, 0x0123_4567_89ab_cdef)), sig: 99 },
            Entry { kind: Kind::Rep, core: 0, pc: 0x0200_2000, inside: false, end: 0x0200_2006, hint: vec![], ram: None, sig: 1 },
        ];
        for e in es {
            assert_eq!(Entry::parse(&e.to_line()), Some(e.clone()), "{}", e.to_line());
        }
        assert_eq!(Entry::parse("C 2 02000000"), None);
        assert_eq!(Entry::parse("R 0 02000000"), None);
        assert_eq!(Entry::parse("B 0 02000000 h=10:1"), None);
    }
}
