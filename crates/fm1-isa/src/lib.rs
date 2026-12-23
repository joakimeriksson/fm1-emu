//! FM-1 instruction set: decoder and disassembler tables generated from
//! `isa/fm1.yaml` (see `generated_isa.rs`, `docs/isa-notes.md`).
//!
//! Bit numbering: the instruction's bytes b0..bn form a little-endian
//! integer (b0 = bits 0..7, ...). Decode reads up to 6 bytes of window,
//! then walks entries in priority order (longest, mask popcount, corpus
//! count); an entry whose recorded corpus samples contain the observed
//! bytes wins ties against sibling masks.

mod fpu;
mod pi32v2;
pub mod pi32v2_table;
mod generated_isa;
pub use fpu::{FALLBACK, FPU};
pub use generated_isa::ISA;

/// One instruction class in the mask/decode table (mirrors a YAML entry).
#[derive(Debug, PartialEq, Eq)]
pub struct IsaEntry {
    pub name: &'static str,
    /// Primary normalized syntax, e.g. `[--sp] = {rets, R*2}`.
    pub syntax: &'static str,
    /// Instruction length in bytes.
    pub len: u8,
    /// Corpus occurrences (all five objdump corpora) — a weight for coverage reports.
    pub count: u32,
    /// Constant bits mask over the little-endian word value.
    pub mask: u64,
    /// Required value under `mask`.
    pub match_: u64,
    /// Coarse class: alu / imm / load / store / stack / branch / control /
    /// system / rep / alu_imm / misc.
    pub group: &'static str,
    /// Aliased normalized spellings of the same encoding family.
    pub alt: &'static [&'static str],
    /// Observed byte-strings (little-endian u64s) from the ISA corpora;
    /// used only as a decode tiebreak between sibling masks.
    pub samples: &'static [u64],
    /// Solver-verified operand slots (empty until solve_hot.py solved them
    /// corpus-wide; regeneration requires none missing).
    pub slots: &'static [SlotSpec],
}

/// Operand-slot kinds resolved by tools/solve_slots.py against all corpora.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotKind {
    /// Plain little-endian concat of pieces == printed value.
    Imm,
    /// printed == mult * sext(concat) (branches: byte offset from pc_next).
    Rel,
    /// printed == concat - adj (adj stored positive, e.g. N-1 encoded).
    Adj,
    /// Register block: regs = max(n,hi)..min(n,lo) descending.
    Blk,
    /// printed == mult * concat - adj (unsigned scaled offsets; `rep` N = 2*(f+1)).
    Scaled,
    /// printed is a constant (`adj` holds it); no bits consumed.
    Const,
    /// Shift counts: a zero field means 32.
    Zero32,
    /// printed == 1 << concat (bit set/test masks).
    Bit,
    /// printed == !(1 << concat) as u32 (bit clear masks).
    NBit,
    /// The 12-bit composed immediate at bits 16-27 (see [`composed_imm`]).
    Composed,
    /// Inverted composed immediate (`&= ~x` forms print the inverted value).
    NComposed,
}

/// The 12-bit "composed" immediate used by `R = #h`, the 4-byte
/// register-immediate ALU forms and `[R+#i] op= #h`: a 4-bit `code` and an
/// 8-bit `m`. Fitted on every 4-byte ALU/mov-immediate in the V13 corpus
/// (6878 + 129 samples, 0 mismatches, 2026-10-09):
///   code 0        literal m
///   code 1        m replicated per halfword      (0x5f -> 0x005f005f)
///   code 2        m<<8 replicated per halfword   (0x64 -> 0x64006400)
///   code 3        m replicated per byte          (0xcc -> 0xcccccccc)
///   code 4..15    float-like: exponent E = code<<1 | m>>7 (8..31),
///                 mantissa 0x80 | (m & 0x7f), value = mantissa << (32 - E)
///                 (0x4,0x7f -> 0xff000000; 0xf,0xff -> 0x1fe)
pub fn composed_imm(code: u32, m: u32) -> u32 {
    match code {
        0 => m,
        1 => m.wrapping_mul(0x0001_0001),
        2 => (m << 8).wrapping_mul(0x0001_0001),
        3 => m.wrapping_mul(0x0101_0101),
        _ => {
            let e = (code << 1) | (m >> 7);
            (0x80 | (m & 0x7f)) << (32 - e)
        }
    }
}

/// One operand slot's encoding.
#[derive(Debug, PartialEq, Eq)]
pub struct SlotSpec {
    pub kind: SlotKind,
    /// Contiguous bit-ranges (lsb, msb), concatenated low-piece-first.
    pub pieces: &'static [(u8, u8)],
    pub mult: i32,
    pub adj: i32,
    pub hi: u8,
    pub lo: u8,
}

impl SlotSpec {
    /// Little-endian bit-concat of the pieces from `raw`.
    pub fn concat(&self, raw: u64) -> u32 {
        let mut r = 0u32;
        let mut bits = 0u8;
        for &(lsb, msb) in self.pieces {
            let w = msb - lsb + 1;
            r |= (((raw >> lsb) & ((1u64 << w) - 1)) as u32) << bits;
            bits += w;
        }
        r
    }

    pub fn bits(&self) -> u8 {
        self.pieces.iter().map(|p| p.1 - p.0 + 1).sum()
    }

    /// The slot's numeric value (registers: reg number; blocks: field n).
    pub fn value(&self, raw: u64) -> i64 {
        let c = self.concat(raw);
        match self.kind {
            SlotKind::Imm | SlotKind::Blk => c as i64,
            SlotKind::Adj => c as i64 - self.adj as i64,
            SlotKind::Scaled => self.mult as i64 * c as i64 - self.adj as i64,
            SlotKind::Const => self.adj as i64,
            SlotKind::Zero32 => if c == 0 { 32 } else { c as i64 },
            SlotKind::Bit => 1i64 << (c & 31),
            SlotKind::Composed => composed_imm((raw >> 24) as u32 & 0xf, (raw >> 16) as u32 & 0xff) as i64,
            SlotKind::NComposed => (!composed_imm((raw >> 24) as u32 & 0xf, (raw >> 16) as u32 & 0xff)) as i64,
            SlotKind::NBit => (!(1u32 << (c & 31))) as i64,
            SlotKind::Rel => {
                let w = self.bits();
                let m = 1u32.checked_shl((w.min(31)) as u32).unwrap_or(0).wrapping_sub(1);
                let s = sext(c & m, w);
                self.mult as i64 * s
            }
        }
    }

    /// Register-block register list: [max(n,hi) .. min(n,lo)] descending.
    pub fn block_regs(&self, raw: u64) -> Vec<u8> {
        let n = self.concat(raw);
        let top = n.max(self.hi as u32) as u8;
        let bottom = n.min(self.lo as u32) as u8;
        if top < bottom {
            return Vec::new();
        }
        (bottom..=top).rev().collect()
    }
}

fn sext(v: u32, bits: u8) -> i64 {
    let v = v & ((1u32 << bits) - 1);
    if bits < 32 && v & (1 << (bits - 1)) != 0 {
        (v as i64) - (1i64 << bits)
    } else {
        v as i64
    }
}

/// A successfully decoded instruction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instruction {
    pub addr: u32,
    /// The window it was decoded from, as a little-endian integer: the instruction's bytes
    /// and, above its `len`, whatever followed them in the window (zeros for `decode_bytes`).
    pub raw: u64,
    /// Class resolved from the table.
    pub entry: &'static IsaEntry,
}

impl Instruction {
    /// Number of bytes this instruction occupies.
    pub fn len(&self) -> u8 {
        self.entry.len
    }

    /// Whether the instruction takes zero bytes (never true; present for
    /// clippy's len/is_empty convention).
    pub fn is_empty(&self) -> bool {
        self.entry.len == 0
    }

    /// Primary syntax (normalized form).
    pub fn syntax(&self) -> &'static str {
        self.entry.syntax
    }

    /// True if `form` equals the primary or any aliased spelling.
    pub fn has_syntax(&self, form: &str) -> bool {
        self.entry.syntax == form || self.entry.alt.contains(&form)
    }
}

#[derive(Clone, PartialEq, Eq)]
pub enum DecodeError {
    /// No table entry matched the window.
    UnknownInstruction { raw: u64, addr: u32 },
}

// (in hex: the derived form printed the address in decimal, 33568008 for 0x02003508)
impl std::fmt::Debug for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DecodeError::UnknownInstruction { raw, addr } => {
                write!(f, "UnknownInstruction {{ raw: {raw:#014x}, addr: {addr:#010x} }}")
            }
        }
    }
}

/// Classes whose corpus-mined mask is wider than the instructions it stands for: the words they
/// really cover. The rest of the mask decodes as nothing in the vendor objdump (20260730.1, -mcpu=r3)
/// and in pi32v2-isa's table, and on an FM-1 (pi32v2-isa hw/fm1-2026-11-15-excprobe, group 14) runs as something else.
///
/// This narrowing is here alone: `isa/fm1.yaml` (which `tools/build_isa.py` makes `generated_isa.rs`
/// from) still has the mined mask, so `tools/check_isa.py`, `tools/disasm.py` and
/// `tools/audit_decode.py` show these words as the wide class does. An entry there is one mask
/// and match, and the words covered are two patterns.
fn covers(e: &IsaEntry, win: u64) -> bool {
    match e.name {
        // `R = #i`: `rN = 0..255` for r0..r7 (`001i iiii 01jj jrrr`) and `rN = 0` for r8..r15
        // (`0001 0100 1100 0rrr`). The other 521 words of c040/0040 `decode_win` gives the nop
        // class. Measured on an FM-1: `45 00`..`48 00`, which change nothing (4 of 4). The other
        // 517 are taken to do the same, not measured: the record has undecoded words that trap
        // and one that writes a register, so one of these may yet turn out to do more.
        "r_mov_i_l2" => win & 0xe0c0 == 0x2040 || win & 0xfff8 == 0x14c0,
        _ => true,
    }
}

/// Decode from a zero-extended little-endian window of up to 6 bytes.
pub fn decode_win(win: u64, addr: u32) -> Result<Instruction, DecodeError> {
    // FM1_ISA_SCAN=1: the whole table for every decode, as before the indexed decode (for comparisons)
    static SCAN: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_ISA_SCAN").is_ok_and(|v| v != "0"));
    if *SCAN {
        return decode_win_scan(win, addr);
    }
    decode_among(win, addr, candidates(win as u16).iter().map(|&i| &generated_isa::ISA[i as usize]))
}

/// `decode_win` as it was before the indexed decode: every class of the table looked at. The reference the
/// indexed scan is tested against.
pub fn decode_win_scan(win: u64, addr: u32) -> Result<Instruction, DecodeError> {
    decode_among(win, addr, generated_isa::ISA.iter())
}

/// The classes of the table a window starting with these two bytes can match, in the
/// table's order: those whose mask and match agree with them in the low 16 bits. Every class
/// outside the list fails `(win & mask) == match_` for such a window, so a scan of the list finds
/// what a scan of the table finds, in the same order. A list is made the first time its two bytes
/// are met (one pass over the table, what every decode cost before) and kept for the process.
/// Guest code met for the first time was decoded at ~38 us an instruction on a Cortex-A53: a
/// note or a screen that ran a few thousand new instructions held the emulator for 20-150 ms.
fn candidates(low: u16) -> &'static [u16] {
    static LISTS: std::sync::LazyLock<Vec<std::sync::OnceLock<Box<[u16]>>>> =
        std::sync::LazyLock::new(|| (0..1 << 16).map(|_| std::sync::OnceLock::new()).collect());
    // (a list is made from the list of its first byte alone, itself made from the table once: a
    // tenth of the table to look at, since making the lists was what was left of a first decode)
    static FIRST: std::sync::LazyLock<Vec<Box<[u16]>>> = std::sync::LazyLock::new(|| {
        (0..256u64)
            .map(|b| generated_isa::ISA.iter().enumerate().filter(|(_, e)| (b & e.mask & 0xff) == (e.match_ & 0xff)).map(|(i, _)| i as u16).collect())
            .collect()
    });
    LISTS[low as usize].get_or_init(|| {
        let low = low as u64;
        FIRST[low as usize & 0xff]
            .iter()
            .copied()
            .filter(|&i| {
                let e = &generated_isa::ISA[i as usize];
                (low & e.mask & 0xffff) == (e.match_ & 0xffff)
            })
            .collect()
    })
}
const _: () = assert!(generated_isa::ISA.len() <= u16::MAX as usize);

fn decode_among(win: u64, addr: u32, classes: impl Iterator<Item = &'static IsaEntry>) -> Result<Instruction, DecodeError> {
    // the FPU first: its encodings never appear in the objdump corpora, and the float
    // compares are the integer ones plus a flag bit the corpus masks may not pin down
    for e in fpu::FPU.iter().chain(fpu::FLAG_BRANCH) {
        if (win & e.mask) == e.match_ {
            return Ok(Instruction { addr, raw: win, entry: e });
        }
    }
    let mut best: Option<&'static IsaEntry> = None;
    // a word a class's mask takes but `covers` does not: it changes nothing on an FM-1
    let mut nothing = false;
    for e in classes {
        if (win & e.mask) == e.match_ && !covers(e, win) {
            nothing = true;
        } else if (win & e.mask) == e.match_ {
            // Sample tiebreak compares only the entries own length bytes
            // (samples are stored as len-byte little-endian integers, the
            // window is always a 6-byte fetch).
            let len_mask = (1u64 << (e.len as u32 * 8)) - 1;
            let obs = win & len_mask;
            if e.samples.contains(&obs) {
                best = Some(e);
                break;
            }
            if best.is_none() {
                best = Some(e);
            }
        }
    }
    if best.is_none() {
        best = fpu::FALLBACK.iter().find(|e| (win & e.mask) == e.match_);
    }
    if best.is_none() && nothing {
        // (`45 00`..`48 00`: no register, flag or trap, 4 of 4)
        best = generated_isa::ISA.iter().find(|e| e.name == "nop");
    }
    match best {
        Some(e) => Ok(Instruction {
            addr,
            raw: win,
            entry: e,
        }),
        None => Err(DecodeError::UnknownInstruction { raw: win, addr }),
    }
}

thread_local! {
    static DECODE_CACHE: std::cell::RefCell<std::collections::HashMap<u64, Option<&'static IsaEntry>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

/// `decode_win` memoised on the window's low 6 bytes: the class only depends on those
/// (no mask reaches past them), and the scan over every class is the emulator's hot spot.
/// A caller's window may be longer (fm1-core's is 8 bytes): the bytes above belong to the
/// next instruction and are no part of the key, or every place an instruction stands in
/// would have a line of its own.
pub fn decode_win_cached(win: u64, addr: u32) -> Result<Instruction, DecodeError> {
    let key = win & 0xffff_ffff_ffff;
    let hit = DECODE_CACHE.with(|c| c.borrow().get(&key).copied());
    let entry = match hit {
        Some(e) => e,
        None => {
            let e = decode_win(win, addr).ok().map(|i| i.entry);
            DECODE_CACHE.with(|c| c.borrow_mut().insert(key, e));
            e
        }
    };
    match entry {
        Some(entry) => Ok(Instruction { addr, raw: win, entry }),
        None => Err(DecodeError::UnknownInstruction { raw: win, addr }),
    }
}

/// Decode from raw instruction bytes (up to 6).
pub fn decode_bytes(bytes: &[u8], addr: u32) -> Result<Instruction, DecodeError> {
    let mut win = 0u64;
    for (i, b) in bytes.iter().take(6).enumerate() {
        win |= (*b as u64) << (8 * i);
    }
    decode_win(win, addr)
}

/// How many classes the table holds (for tests / traps).
pub fn entry_count() -> usize {
    generated_isa::ISA.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The indexed scan gives the class the scan of the whole table gives: for every
    /// sample of every class with each of several tails after it, and for random windows.
    #[test]
    fn the_indexed_decode_is_the_table_scan() {
        let same = |win: u64| {
            let (a, b) = (decode_win(win, 0), decode_win_scan(win, 0));
            match (&a, &b) {
                (Ok(x), Ok(y)) => assert!(std::ptr::eq(x.entry, y.entry), "{win:#x}: {} against {}", x.entry.name, y.entry.name),
                (Err(_), Err(_)) => {}
                _ => panic!("{win:#x}: {} against {}", a.is_ok(), b.is_ok()),
            }
        };
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let mut n = 0u64;
        for (k, e) in generated_isa::ISA.iter().enumerate() {
            // (every sample of every 7th class, the first three of the others: the scan is slow)
            let take = if k % 7 == 0 { usize::MAX } else { 3 };
            for &sample in e.samples.iter().take(take) {
                let bits = e.len as u32 * 8;
                for tail in [0, u64::MAX, rnd()] {
                    let win = if bits >= 48 { sample } else { (sample | tail << bits) & 0xffff_ffff_ffff };
                    same(win);
                    n += 1;
                }
            }
        }
        for _ in 0..200_000 {
            same(rnd() & 0xffff_ffff_ffff);
        }
        assert!(n > 1000);
    }

    fn le(hex: &str) -> Result<Instruction, DecodeError> {
        decode_bytes(&hex::bytes(hex), 0)
    }

    // tiny local hex helper so tests need no external crate
    mod hex {
        pub fn bytes(hex: &str) -> Vec<u8> {
            (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect()
        }
    }

    #[test]
    fn table_has_everything() {
        // 2916 classes as of the five-corpus build
        assert!(entry_count() > 1000);
    }

    #[test]
    fn words_r_mov_i_l2_does_not_cover_are_nops() {
        // an FM-1 (pi32v2-isa hw/fm1-2026-11-15-excprobe, group 14): `45 00`..`48 00` change nothing (4 of 4)
        for w in ["4500", "4600", "4700", "4800"] {
            assert_eq!(le(w).unwrap().syntax(), "nop", "{w}");
        }
        // `45 20` (r5 = 0) is still the constant
        assert_eq!(le("4520").unwrap().entry.name, "r_mov_i_l2");
    }

    #[test]
    fn the_float_compare_branches_are_the_words_with_second_word_bits_11_10_at_10() {
        // (`00 e8 01 1a`: bits 27..26 = 10, a branch; `.. 01 1e`: 11, the five an FM-1 trapped on)
        for (lo, name) in [("00e8", "iff_r_eq_r_goto_i"), ("00e9", "iff_r_uge_r_goto_i"), ("00ec", "iff_r_ugt_r_goto_i"),
                           ("00ed", "iff_r_ge_r_goto_i"), ("00ee", "iff_r_gt_r_goto_i")] {
            let branch = le(&format!("{lo}011a")).unwrap();
            assert_eq!((branch.entry.name, branch.entry.len), (name, 4), "{lo} 01 1a");
            let trap = le(&format!("{lo}011e")).unwrap();
            assert_eq!((trap.syntax(), trap.entry.len), ("illegal", 4), "{lo} 01 1e");
            assert!(trap.entry.name.ends_with("_ill"), "{}", trap.entry.name);
        }
        // (bit 27 clear: not these classes at all, as before)
        assert!(le("00e80112").map_or(true, |i| !i.entry.name.starts_with("iff_")));
    }

    #[test]
    fn nop_is_0000() {
        let i = le("0000").unwrap();
        assert_eq!(i.syntax(), "nop");
        assert_eq!(i.len(), 2);
    }

    #[test]
    fn register_block_pushes_decode_with_sample_priority() {
        // `74 04` = {rets, r4}; `75 04` = {rets, r5, r4} — sibling masks.
        assert_eq!(le("7404").unwrap().syntax(), "[--sp] = {rets, R*1}");
        assert_eq!(le("7504").unwrap().syntax(), "[--sp] = {rets, R*2}");
    }

    #[test]
    fn sp_from_any_register() {
        // `64 e0 80 Ne`: sp = rN, the register in bits 28-31 (FM1 Open's `sp = r5` is `5e`)
        for n in 0..16u64 {
            let i = decode_win(0x0e80_e064 | n << 28, 0).unwrap();
            assert_eq!(i.syntax(), "sp = R");
            assert_eq!(i.entry.slots[0].value(i.raw), n as i64);
        }
    }

    #[test]
    fn alias_spellings_are_matched() {
        // merged family: primary keeps the most common spelling
        let i = le("0000").unwrap();
        assert!(i.has_syntax("nop"));
        assert!(!i.has_syntax("totally not nop"));
    }

    #[test]
    fn unknown_bytes_are_rejected() {
        assert!(matches!(
            decode_win(0xffff_ffff_ffff, 0),
            Err(DecodeError::UnknownInstruction { .. })
        ));
    }

    #[test]
    fn the_decode_cache_keys_on_the_six_bytes_a_class_can_see() {
        // no class looks past them: a longer window's upper bytes are the next instruction's
        for e in ISA.iter().chain(FPU).chain(FALLBACK) {
            assert!(e.len <= 6 && e.mask >> 48 == 0, "{}", e.name);
        }
        // `05 ff d9 41 f2 00`, a 6-byte branch, in three 8-byte windows: one cache line, each
        // answer with its own window
        for up in [0u64, 0x1234, 0xffff] {
            let win = 0x00f2_41d9_ff05 | up << 48;
            let (i, plain) = (decode_win_cached(win, 8).unwrap(), decode_win(win, 8).unwrap());
            assert_eq!((i.raw, i.addr, i.len()), (win, 8, 6));
            assert_eq!(i, plain);
        }
        assert_eq!(DECODE_CACHE.with(|c| c.borrow().len()), 1);
    }

    #[test]
    fn six_byte_loads_decode() {
        // from corpus: `if (R == #i) goto #i` is a 6-byte form
        let i = le("05ffd941f200"); // 43fa8: if (r4 ?? 473) goto 484
        assert_eq!(i.unwrap().len(), 6);
    }
}
