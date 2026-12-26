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

/// Run one `copex` word on `cpu` the way the clock loop does: run_fast hands a fallback form
/// back to step.
fn copex_run(cpu: &mut Cpu, mem: &mut Memory, word: u32, fast: bool) {
    mem.write32(0, word);
    cpu.pc = 0;
    if fast {
        assert_eq!(cpu.run_fast(mem, 1).unwrap().0, 0, "copex is a step form");
    }
    cpu.step(mem).unwrap();
    assert_eq!(cpu.pc, 4);
}

#[test]
fn copex_words_of_loom8() {
    // LOOM-8 0.44 halted at its first copex (felucca-bsp chip/fm1_copex.h, -DFM_COPEX=1):
    // `ff e1 16 00` is r1_r0 = copex(r1_r0) (22), exp. 0x4210e1ff: r5_r4 = copex(r3_r2) (16),
    // cos and sin of pi x, to pin the operand pairs and which word holds which result.
    let f = f32::from_bits;
    for fast in [false, true] {
        let mut mem = Memory::default();
        let mut cpu = Cpu::new(0);
        cpu.regs[0] = 1.0f32.to_bits();
        copex_run(&mut cpu, &mut mem, 0x0016_e1ff, fast);
        assert!((f(cpu.regs[0]) / std::f32::consts::E - 1.0).abs() < 2.5e-7, "{}", f(cpu.regs[0]));
        cpu.regs[2] = (1.0f32 / 6.0).to_bits();
        cpu.regs[3] = 0;
        copex_run(&mut cpu, &mut mem, 0x4210_e1ff, fast);
        assert!((f(cpu.regs[4]) - 0.866_025_4).abs() < 2.5e-7, "cos {}", f(cpu.regs[4]));
        assert!((f(cpu.regs[5]) - 0.5).abs() < 2.5e-7, "sin {}", f(cpu.regs[5]));
        assert_eq!(cpu.regs[2], (1.0f32 / 6.0).to_bits(), "the source pair stays");
    }
}

#[test]
fn copex_fm1_capture() {
    // tests/copex.cases (tools/copex_cases.py): FM-1 results from pi32v2-isa's copex capture,
    // in the domain of its verify.py. The unit and this are each within verify.py's limit of
    // the formula (2.5e-7; 4e-7 for 7 and 23, 6e-7 for 9), so they agree within twice it;
    // the conversions and the copied odd words exactly.
    let s32 = |u: u32| u as i32 as f64;
    // a result pair as numbers: (even, odd), the odd one None where no result is defined
    let read = |mode: u32, lo: u32, hi: u32| -> (f64, Option<f64>) {
        match mode {
            0 | 3 => (s32(lo) / 2f64.powi(29), Some(s32(hi) / 2f64.powi(29))),
            1 | 4 => (s32(lo) / 2f64.powi(29), None),
            7 => (s32(lo) / 2f64.powi(24), None),
            2 | 5 | 6 | 8 | 9 | 10 => (s32(lo) * 2f64.powi(-((hi as u8 as i8) as i32)), None),
            13 | 29 => (s32(lo), Some(hi as f64)),
            11 | 12 | 14 | 27 | 28 | 30 => (f32::from_bits(lo) as f64, Some(hi as f64)),
            16..=21 => (f32::from_bits(lo) as f64, Some(f32::from_bits(hi) as f64)),
            _ => (f32::from_bits(lo) as f64, None),
        }
    };
    let mut mem = Memory::default();
    let mut cpu = Cpu::new(0);
    let mut count = 0;
    for line in include_str!("copex.cases").lines().filter(|l| !l.starts_with('#')) {
        let t: Vec<u32> = line.split_whitespace().map(hex).collect();
        let mode: u32 = line.split_whitespace().next().unwrap().parse().unwrap();
        let (x, y, lo, hi) = (t[1], t[2], t[3], t[4]);
        cpu.regs[0] = x;
        cpu.regs[1] = y;
        copex_run(&mut cpu, &mut mem, 0xe1ff | mode << 16, false);
        let (want, got) = (read(mode, lo, hi), read(mode, cpu.regs[0], cpu.regs[1]));
        let limit = 2.0 * match mode {
            9 => 6e-7,
            7 | 23 => 4e-7,
            _ => 2.5e-7,
        };
        let exact = matches!(mode, 13 | 14 | 29 | 30);
        let absolute = matches!(mode, 0 | 1 | 3 | 4 | 7 | 16);
        let close = |w: f64, g: f64, absolute: bool| {
            let err = (w - g).abs();
            if mode == 23 {
                err <= limit || err / w.abs().max(1e-30) <= limit
            } else if absolute || w == 0.0 {
                err <= limit
            } else {
                err / w.abs() <= limit
            }
        };
        if exact {
            assert_eq!(cpu.regs[0], lo, "{line}: even word");
        } else {
            assert!(close(want.0, got.0, absolute), "{line}: even {} here {}", want.0, got.0);
        }
        if let (Some(w), Some(g)) = (want.1, got.1) {
            if matches!(mode, 11..=14 | 27..=30) {
                assert_eq!(cpu.regs[1], hi, "{line}: the odd word is y");
            } else {
                // (the odd word of 17, 18, 20, 21 is an angle or an atanh: absolute; sinh too)
                assert!(close(w, g, absolute || (17..=21).contains(&mode)), "{line}: odd {w} here {g}");
            }
        }
        count += 1;
    }
    assert_eq!(count, 1200);
}
