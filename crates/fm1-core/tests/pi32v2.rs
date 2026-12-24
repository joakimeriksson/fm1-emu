//! Saved CC0 FM-1 results from pi32v2-isa. See tools/pi32v2_cases.py for the
//! full replay. Each line gives source, form, bytes, PC and flags before/after,
//! 16 input registers, initial address:value words and expected key=value
//! changes (keys 0..f are registers). All numbers are hexadecimal.
use fm1_core::{decode_info, Bus, Cpu};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Default, PartialEq)]
struct Memory(BTreeMap<u32, u8>);

impl Bus for Memory {
    fn read8(&mut self, a: u32) -> u8 {
        *self.0.get(&a).unwrap_or(&0)
    }
    fn read16(&mut self, a: u32) -> u16 {
        u16::from_le_bytes(std::array::from_fn(|i| self.read8(a + i as u32)))
    }
    fn read32(&mut self, a: u32) -> u32 {
        u32::from_le_bytes(std::array::from_fn(|i| self.read8(a + i as u32)))
    }
    fn write8(&mut self, a: u32, v: u8) {
        self.0.insert(a, v);
    }
    fn write16(&mut self, a: u32, v: u16) {
        for (i, b) in v.to_le_bytes().into_iter().enumerate() {
            self.write8(a + i as u32, b)
        }
    }
    fn write32(&mut self, a: u32, v: u32) {
        for (i, b) in v.to_le_bytes().into_iter().enumerate() {
            self.write8(a + i as u32, b)
        }
    }
}

fn hex(s: &str) -> u32 {
    u32::from_str_radix(s, 16).unwrap()
}

#[test]
fn hardware() {
    let extra = std::env::var("FM1_CASES")
        .ok()
        .map(|p| std::fs::read_to_string(p).unwrap());
    let saved = include_str!("pi32v2.cases");
    let corpus = include_str!("pi32v2-corpus.cases");
    let forms: std::collections::BTreeSet<_> = saved
        .lines()
        .map(|line| line.split_whitespace().nth(1).unwrap())
        .collect();
    let mut cpu = Cpu::new(0);
    let mut count = 0;
    let cases = extra.as_deref().unwrap_or(saved);
    let overlap = if extra.is_none() { corpus } else { "" };
    for (line, corpus_hit) in cases
        .lines()
        .map(|l| (l, false))
        .chain(overlap.lines().map(|l| (l, true)))
    {
        let t: Vec<_> = line.split_whitespace().collect();
        let pc = hex(t[3]);
        let mut mem = Memory::default();
        for i in (0..t[2].len()).step_by(2) {
            mem.write8(pc + (i / 2) as u32, hex(&t[2][i..i + 2]) as u8);
        }
        let win = mem.read32(pc) as u64 | (mem.read32(pc + 4) as u64) << 32;
        let decoded = decode_info(win, pc);
        // Keep every table hit. Also replay the same captured forms when
        // their operands select a corpus class or a raw decoder.
        if extra.is_some()
            && !forms.contains(t[1])
            && !decoded.is_some_and(|(_, name)| name.starts_with("pi:"))
        {
            continue;
        }
        let name = decoded.expect(line).1;
        if corpus_hit {
            assert_eq!(
                fm1_isa::decode_win_cached(win, pc).unwrap().entry.name,
                name,
                "{line}"
            );
        } else if extra.is_none() {
            if t[1] == "rmw.and.invr" {
                assert!(!name.starts_with("pi:"), "{line}");
            } else {
                assert_eq!(name.strip_prefix("pi:"), Some(t[1]), "{line}");
            }
        }
        let form = fm1_isa::pi32v2_table::decode(win).unwrap();
        assert_eq!(form.entry.name.strip_prefix("pi:"), Some(t[1]), "{line}");
        cpu.pc = pc;
        cpu.flags = hex(t[5]);
        cpu.regs = std::array::from_fn(|i| hex(t[7 + i]));
        let mut regs = cpu.regs;
        for token in &t[23..] {
            if let Some((a, v)) = token.split_once(':') {
                mem.write32(hex(a), hex(v))
            }
        }
        let mut expected = mem.clone();
        for token in &t[23..] {
            if let Some((key, v)) = token.split_once('=') {
                let k = hex(key);
                if k < 16 {
                    regs[k as usize] = hex(v)
                } else {
                    expected.write32(k, hex(v))
                }
            }
        }
        cpu.step(&mut mem)
            .unwrap_or_else(|e| panic!("{line} {e:?}"));
        if cpu.pair_pending.is_some() {
            cpu.step(&mut mem)
                .unwrap_or_else(|e| panic!("{line} {e:?}"))
        }
        assert_eq!(cpu.pc, hex(t[4]), "{line}");
        assert_eq!(cpu.regs, regs, "{line}");
        assert_eq!(cpu.flags & 15, hex(t[6]), "{line}");
        assert_eq!(mem, expected, "{line}");
        if extra.is_some() {
            eprintln!("PASS {line}");
        }
        count += 1;
    }
    assert!(count > 0);
    eprintln!("Replayed {count} FM-1 cases");
}

#[test]
fn corpus_keeps_priority() {
    for entry in fm1_isa::ISA {
        for &win in entry.samples {
            if fm1_isa::decode_win_cached(win, 0).is_ok() {
                let (_, class) = decode_info(win, 0).unwrap();
                assert!(!class.starts_with("pi:"), "{win:x} {}", entry.name);
            }
        }
    }
}

#[test]
fn flag_audit_tracks_float_compare() {
    // followup-s.jsonl:397
    let mut cpu = Cpu::new(0);
    let mut mem = Memory::default();
    mem.write32(0, 0x0214_e53f);
    let compare = cpu.flag_audit(&mut mem, 0).unwrap();
    assert_eq!(compare.reads, 0);
    assert!(compare.writes && compare.all && !compare.dropped);
}

#[test]
fn fallback_head_then_block_load() {
    // fm1-2026-10-24-v3/results.jsonl:880, relocated to XIP for block execution.
    // r5.l = r14.h # then r5 = [r6-16]. The head wins only the low half.
    let pc = 0x0200_0000;
    let mut cpu = Cpu::new(pc);
    let mut mem = Memory::default();
    mem.write32(pc, 0x5e40_f068);
    mem.write16(pc + 4, 0x7c65);
    cpu.regs[5] = 0x5555_5555;
    cpu.regs[6] = 0x1c21f50;
    cpu.regs[14] = 0x531b_a7fa;
    mem.write32(0x1c21f40, 0x909c_bbce);
    cpu.step(&mut mem).unwrap();
    assert_eq!(cpu.regs[5], 0x5555_5555);
    assert_eq!(cpu.run_fast(&mut mem, 1).unwrap().0, 1);
    assert_eq!(cpu.regs[5], 0x909c_531b);
    assert!(cpu.pair_pending.is_none());
}

#[test]
fn chained_heads_follow_the_core_pair_rule() {
    // Synthetic sequence, not a capture. The first head's high half must
    // stay pending through the fallback head, even when the load writes r2.
    let mut mem = Memory::default();
    mem.write32(0, 0xe221_f012); // r2.h = 0xe221 #
    mem.write32(4, 0x2200_f068); // r2.l = r2.l #
    mem.write16(8, 0x6312); // r2 = [r1+12]
    let mut cpu = Cpu::new(0);
    cpu.regs[1] = 0x80;
    cpu.regs[2] = 0x1234_5678;
    mem.write32(0x8c, 0x9001_7ba7);
    cpu.step(&mut mem).unwrap();
    cpu.step(&mut mem).unwrap();
    assert_eq!(cpu.regs[2], 0x1234_5678);
    cpu.step(&mut mem).unwrap();
    assert_eq!(cpu.regs[2], 0xe221_5678);
    assert!(cpu.pair_pending.is_none());
}

#[test]
fn carry_rotate_counts_and_corpus_words() {
    // All four corpus classes, plus the same register/immediate forms
    // outside the corpus. Rotate one bit at a time as a reference.
    let mut cpu = Cpu::new(0);
    let mut mem = Memory::default();
    let mut checked = 0;
    for form in fm1_isa::pi32v2_table::FORMS {
        let e = &form.entry;
        if !e.name.starts_with("pi:cycc.") {
            continue;
        }
        let pair = e.name.starts_with("pi:cycc.p");
        let bits = if pair { 64 } else { 32 };
        for hi in 0..=0xffffu64 {
            let word = (hi << 16) | (e.match_ & 0xffff);
            if word & e.mask != e.match_ {
                continue;
            }
            checked += 1;
            let reg = |key| {
                form.fields
                    .iter()
                    .find(|f| f.name == key)
                    .unwrap()
                    .value(word) as usize
            };
            mem.write32(0, word as u32);
            cpu.pc = 0;
            cpu.regs = std::array::from_fn(|i| 0x8123_4500 + 17 * i as u32);
            cpu.flags = fm1_core::F_C;
            let d = reg(b'r');
            let mut value = if pair {
                cpu.regs[d] as u64 | (cpu.regs[d + 1] as u64) << 32
            } else {
                cpu.regs[reg(b's')] as u64
            };
            let n = match form.fields.iter().find(|f| f.name == b'n') {
                Some(f) => f.value(word) as u32,
                None => (cpu.regs[reg(if pair { b's' } else { b't' })] & 255).min(bits),
            };
            let mut c = 1;
            for _ in 0..n {
                (value, c) = (value >> 1 | c << (bits - 1), value & 1);
            }
            let flags = cpu.flag_audit(&mut mem, 0).unwrap();
            assert_eq!(flags.reads, fm1_core::F_C);
            assert!(flags.writes && !flags.all && !flags.dropped);
            cpu.step(&mut mem).unwrap();
            assert_eq!(cpu.pair_pending.is_some(), e.name.ends_with(".p"));
            if cpu.pair_pending.is_some() {
                mem.write16(4, 0x6230); // r0 = [r3+8], the head wins any overlap
                cpu.step(&mut mem).unwrap();
            }
            assert_eq!(cpu.regs[d], value as u32, "{word:x}");
            if pair {
                assert_eq!(cpu.regs[d + 1], (value >> 32) as u32, "{word:x}");
            }
            assert_eq!(cpu.flags & fm1_core::F_C != 0, c != 0, "{word:x}");
        }
    }
    assert_eq!(checked, 25_856);
}
