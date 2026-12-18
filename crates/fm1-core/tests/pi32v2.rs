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
    let mut cpu = Cpu::new(0);
    let mut count = 0;
    for line in extra.as_deref().unwrap_or(include_str!("pi32v2.cases")).lines() {
        let t: Vec<_> = line.split_whitespace().collect();
        let pc = hex(t[3]);
        let mut mem = Memory::default();
        for i in (0..t[2].len()).step_by(2) {
            mem.write8(pc + (i / 2) as u32, hex(&t[2][i..i + 2]) as u8);
        }
        let win = mem.read32(pc) as u64 | (mem.read32(pc + 4) as u64) << 32;
        let name = decode_info(win, pc).and_then(|(_, name)| name.strip_prefix("pi:"));
        if extra.is_some() && name.is_none() {
            continue;
        }
        assert_eq!(name, Some(t[1]), "{line}");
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
        cpu.step(&mut mem).unwrap_or_else(|e| panic!("{line} {e:?}"));
        if cpu.pair_pending.is_some() {
            cpu.step(&mut mem).unwrap_or_else(|e| panic!("{line} {e:?}"))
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
fn flag_audit_tracks_carry_input_and_float_compare() {
    // followup-p.jsonl:107 and followup-s.jsonl:397
    let mut cpu = Cpu::new(0);
    let mut mem = Memory::default();
    mem.write32(0, 0xdf01_e1cc);
    mem.write32(4, 0x0214_e53f);
    let rotate = cpu.flag_audit(&mut mem, 0).unwrap();
    assert_eq!(rotate.reads, fm1_core::F_C);
    assert!(rotate.writes && !rotate.all && !rotate.dropped);
    let compare = cpu.flag_audit(&mut mem, 4).unwrap();
    assert_eq!(compare.reads, 0);
    assert!(compare.writes && compare.all && !compare.dropped);
}
