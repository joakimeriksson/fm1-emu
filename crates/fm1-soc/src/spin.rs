//! (docs/core-speedups.md, S3) Core 1 spinning with nothing to do, for any firmware.
//!
//! **FM1_C1_SPIN=1 (default off; inexact).** Core 1 waiting for a job often does not poll in a
//! round that comes back to the state it began in (which `run_cpu1`'s probes find and stop at,
//! exactly): a wait may sum a ring of words or run a divide chain between looks at its job
//! word, so its registers move every round. A probe here steps core 1 through one round in
//! the interpreter, on a bus that lets through only loads from RAM and the XIP image (any store,
//! peripheral access, lock or `idle` ends it); back at the pc it began at, the round is
//! remembered with core 1's state then and every word it loaded or was decoded from. While core
//! 1 is at that pc in that state and every one of those words holds what it held, the round
//! would go the same way and store nothing, so core 1 is held there: the run's cycles pass, its
//! instructions count as run, and the registers the rounds would have moved stay where they
//! were. That last part is what is inexact: a core 1 that waits so finishes such a sum only in
//! the rounds it really runs. Whatever changes a word of the round (core 0
//! posting a job, an interrupt's handler, DMA) ends the hold at the next look, and an interrupt
//! for core 1 is taken before any look.
//!
//! Probes that find nothing back off (doubling, per pc). Per thread: the main thread's core 1
//! (`run_cpu1`) and the worker's (`par`) each have their own.

use fm1_core::{Bus, Cpu, PlainState};

/// FM1_C1_SPIN=1 (default off).
pub fn on() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| match std::env::var("FM1_C1_SPIN") {
        Ok(v) => v == "1",
        // with the HLE model unless FM1_HLE_C1SPIN=0 (docs/core-speedups.md, S3)
        Err(_) => crate::hle::c1spin(),
    });
    *V
}

/// The most probe steps saved up (`Spin::credit`).
const CREDIT_MAX: i64 = 1 << 14;

/// The longest round a probe steps through.
const ROUND_MAX: u32 = 256;

#[derive(Default)]
struct Spin {
    /// the remembered round: core 1's state at its start, the words it loaded or was decoded
    /// from, its length
    start: Option<PlainState>,
    reads: Vec<(u32, u32)>,
    round: u32,
    /// no probe at these pcs before the n-th look (pc, run count, backoff)
    hold: Vec<(u32, u64, u64)>,
    looks: u64,
    /// probe steps that may still be spent: one earned per look, one per 64 cycles held
    credit: i64,
    /// cycles held, probes, probes that found a round
    held: u64,
    probes: u64,
    hits: u64,
    /// cycles held since core 1 last ran for real, and: the next look runs it for real
    since_real: u64,
    real_next: bool,
}

/// FM1_C1_SPIN_CAP: after this many cycles held, core 1 runs one run for real before it
/// may be held again (0: never). A round that loads only but leaves by its registers (in one
/// firmware's wait a register moves like a random generator's state) was held for good:
/// its registers never moved, so it never left, and core 1's audio work stopped (section 22).
fn cap() -> u64 {
    static V: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_C1_SPIN_CAP").ok().and_then(|v| v.parse().ok()).unwrap_or(1 << 16)
    });
    *V
}

thread_local! {
    static SPIN: std::cell::RefCell<Spin> = std::cell::RefCell::new(Spin::default());
}

/// (cycles held, probes, rounds found) on this thread.
pub fn stats() -> (u64, u64, u64) {
    SPIN.with(|s| {
        let s = s.borrow();
        (s.held, s.probes, s.hits)
    })
}

struct ProbeBus<'a> {
    ram: &'a [u8],
    ram_base: u32,
    xip: &'a [u8],
    xip_base: u32,
    bad: bool,
    reads: &'a mut Vec<(u32, u32)>,
    /// the data words loaded (not fetched), in order, and whether the next load is a fetch
    data: &'a mut Vec<u32>,
    fetching: bool,
}

impl ProbeBus<'_> {
    fn word(&mut self, w: u32) -> Option<u32> {
        let r = w.wrapping_sub(self.ram_base) as usize;
        let x = w.wrapping_sub(self.xip_base) as usize;
        let src = if r + 4 <= self.ram.len() {
            &self.ram[r..r + 4]
        } else if x + 4 <= self.xip.len() {
            &self.xip[x..x + 4]
        } else {
            self.bad = true;
            return None;
        };
        let v = u32::from_le_bytes([src[0], src[1], src[2], src[3]]);
        self.reads.push((w, v));
        if !self.fetching {
            self.data.push(w);
        }
        Some(v)
    }
    fn load(&mut self, a: u32, len: u32) -> u32 {
        // (the aligned words the bytes lie in, each logged)
        let w0 = a & !3;
        let Some(lo) = self.word(w0) else { return 0 };
        let v = if (a & 3) + len > 4 {
            let Some(hi) = self.word(w0.wrapping_add(4)) else { return 0 };
            ((hi as u64) << 32 | lo as u64) >> (8 * (a & 3))
        } else {
            (lo as u64) >> (8 * (a & 3))
        };
        (v & ((1u64 << (8 * len)) - 1)) as u32
    }
}

impl Bus for ProbeBus<'_> {
    fn read8(&mut self, a: u32) -> u8 {
        self.load(a, 1) as u8
    }
    fn read16(&mut self, a: u32) -> u16 {
        self.load(a, 2) as u16
    }
    fn read32(&mut self, a: u32) -> u32 {
        self.load(a, 4)
    }
    fn fetch32(&mut self, a: u32) -> u32 {
        self.fetching = true;
        let v = self.load(a, 4);
        self.fetching = false;
        v
    }
    fn write8(&mut self, _: u32, _: u8) {
        self.bad = true;
    }
    fn write16(&mut self, _: u32, _: u16) {
        self.bad = true;
    }
    fn write32(&mut self, _: u32, _: u32) {
        self.bad = true;
    }
    fn hw_lock(&mut self, _: u32, _: bool) -> bool {
        self.bad = true;
        true
    }
    fn test_set8(&mut self, _: u32) -> u8 {
        self.bad = true;
        0
    }
    fn spin(&mut self, _: u32, _: u32) {
        self.bad = true;
    }
    fn idle(&mut self, _: u32) {
        self.bad = true;
    }
    fn illegal(&mut self, _: u32) -> bool {
        self.bad = true;
        false
    }
    fn rti(&mut self, _: u32, _: usize) {
        self.bad = true;
    }
    fn code_mark(&mut self, _: u32, _: u32) {
        self.bad = true;
    }
}

fn holds(ram: &[u8], ram_base: u32, xip: &[u8], xip_base: u32, reads: &[(u32, u32)]) -> bool {
    reads.iter().all(|&(w, v)| {
        let r = w.wrapping_sub(ram_base) as usize;
        let x = w.wrapping_sub(xip_base) as usize;
        let src = if r + 4 <= ram.len() { &ram[r..r + 4] } else if x + 4 <= xip.len() { &xip[x..x + 4] } else { return false };
        u32::from_le_bytes([src[0], src[1], src[2], src[3]]) == v
    })
}

/// Core 1 about to run `left` cycles with nothing pending for it: may it be held where it is?
/// Returns the cycles held (0: run it). `ram`/`xip`: the memory as core 1 sees it.
pub fn hold(c1: &mut Cpu, ram: &[u8], ram_base: u32, xip: &[u8], xip_base: u32, left: u64) -> u64 {
    if left < 256 || c1.cost_model {
        return 0;
    }
    SPIN.with(|s| {
        let s = &mut *s.borrow_mut();
        s.looks += 1;
        s.credit = (s.credit + 1).min(CREDIT_MAX);
        if s.real_next {
            s.real_next = false;
            return 0;
        }
        let Some(now) = c1.plain_state() else { return 0 };
        if let Some(start) = s.start.as_ref() {
            if start.same_regs(&now) && holds(ram, ram_base, xip, xip_base, &s.reads) {
                c1.insn_count += left;
                s.held += left;
                s.credit = (s.credit + (left / 64) as i64).min(CREDIT_MAX);
                s.since_real += left;
                if cap() != 0 && s.since_real >= cap() {
                    s.since_real = 0;
                    s.real_next = true;
                }
                return left;
            }
        }
        let pc = c1.pc;
        if let Some(h) = s.hold.iter().find(|h| h.0 == pc) {
            if s.looks < h.1 {
                return 0;
            }
        }
        if s.credit <= 0 {
            return 0;
        }
        // a probe: two rounds in the interpreter, undone whatever it finds
        s.probes += 1;
        let count = c1.insn_count;
        let mut reads = Vec::new();
        let (mut data1, mut data2) = (Vec::new(), Vec::new());
        let mut steps = 0u32;
        let mut path: [Vec<u32>; 2] = [Vec::new(), Vec::new()];
        let mut found = false;
        let mut reads1 = Vec::new();
        let mut fixed = false;
        for r in 0..2 {
            let data = if r == 0 { &mut data1 } else { &mut data2 };
            let mut bus = ProbeBus { ram, ram_base, xip, xip_base, bad: false, reads: &mut reads, data, fetching: false };
            let mut n = 0u32;
            found = loop {
                path[r].push(c1.pc);
                if c1.step(&mut bus).is_err() || bus.bad || !c1.irq_levels.is_empty() {
                    break false;
                }
                n += 1;
                if c1.pc == pc && c1.plain_state().is_some() {
                    break true;
                }
                if n >= ROUND_MAX {
                    break false;
                }
            };
            if r == 0 && found && c1.plain_state() == Some(now) {
                // a round that comes back to the state it began in: `run_cpu1`'s own probe stops
                // there exactly and costs less; not one for this
                fixed = true;
                break;
            }
            if r == 0 {
                steps = n;
                // (only the first round's words decide a hold: it is the round held)
                reads1 = reads.clone();
                reads1.sort_unstable();
                reads1.dedup();
            }
            if !found {
                break;
            }
        }
        // A wait, not a computation: both rounds took the same path, and both loaded at least
        // one RAM word at the same address that is not on the stack (a flag or job word another
        // core, a handler or DMA changes). A search or a sum over a table loads other addresses
        // each round, and its stack words are its own; those run.
        s.credit -= ((path[0].len() + path[1].len()) as i64).max(64); // (a probe costs at least 64: its buffers)
        let sp = now_sp(&now, c1);
        let poll = |w: &u32| {
            let r = w.wrapping_sub(ram_base) as usize;
            r < ram.len() && !(sp.wrapping_sub(64)..sp.wrapping_add(512)).contains(w)
        };
        let waits = found && path[0] == path[1] && data1.iter().filter(|w| poll(w)).any(|w| data2.contains(w));
        if log_on() && !waits {
            eprintln!("spin miss at {pc:#010x}: found {found} paths {} {} same {} data1 {:x?} data2 {:x?} sp {sp:#x}", path[0].len(), path[1].len(), path[0] == path[1], &data1[..data1.len().min(6)], &data2[..data2.len().min(6)]);
        }
        // (an inner loop with no poll of its own, a divide chain inside a wait, say: core 1 is run
        // on, for real, to where it leaves it, the steps kept, and the wait around it looked at
        // from there: the steps load only, as running them compiled would)
        if found && !waits && path[0] == path[1] && left >= ROUND_MAX as u64 {
            c1.set_plain_state(&now);
            c1.insn_count = count;
            let inner: std::collections::HashSet<u32> = path[0].iter().copied().collect();
            let (mut sink, mut d) = (Vec::new(), Vec::new());
            let mut bus = ProbeBus { ram, ram_base, xip, xip_base, bad: false, reads: &mut sink, data: &mut d, fetching: false };
            let mut n = 0u64;
            let out = loop {
                if c1.step(&mut bus).is_err() || bus.bad || !c1.irq_levels.is_empty() {
                    break false;
                }
                n += 1;
                if !inner.contains(&c1.pc) && c1.plain_state().is_some() {
                    break true;
                }
                if n >= ROUND_MAX as u64 {
                    break false;
                }
            };
            if log_on() {
                eprintln!("spin run-on from {pc:#010x}: {out} after {n} to {:#010x} bad {}", c1.pc, bus.bad);
            }
            if out {
                let to = c1.pc;
                s.hold.retain(|h| h.0 != to); // (looked at from there next)
                return n; // (run: core 1's count moved with the steps)
            }
        }
        let found = waits;
        let reads = reads1;
        c1.set_plain_state(&now);
        c1.insn_count = count;
        if found {
            // (a word read with two values within the round: not one to hold)
            if !reads.windows(2).any(|p| p[0].0 == p[1].0) {
                if log_on() {
                    eprintln!("spin round at {pc:#010x}: {steps} steps, {} words, regs {:x?}", reads.len(), c1.regs);
                }
                s.start = Some(now);
                s.reads = reads;
                s.round = steps;
                s.hits += 1;
                s.hold.retain(|h| h.0 != pc);
                // (held from here: core 1 is back in the state the round began in, the words as
                // it just read them)
                c1.insn_count += left;
                s.held += left;
                return left;
            }
        }
        if fixed {
            c1.set_plain_state(&now);
            c1.insn_count = count;
            s.hold.retain(|h| h.0 != pc);
            if s.hold.len() >= 64 {
                s.hold.remove(0);
            }
            s.hold.push((pc, s.looks + (1 << 14), 1 << 14));
            return 0;
        }
        match s.hold.iter_mut().find(|h| h.0 == pc) {
            Some(h) => {
                h.2 = (h.2 * 2).min(1 << 14);
                h.1 = s.looks + h.2;
            }
            None => {
                if s.hold.len() >= 64 {
                    s.hold.remove(0);
                }
                s.hold.push((pc, s.looks + 16, 16));
            }
        }
        0
    })
}

fn now_sp(_now: &PlainState, c1: &Cpu) -> u32 {
    c1.sp
}

/// FM1_C1_SPIN_LOG=1: each round found, each probe that found none, each run-on, to stderr.
fn log_on() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("FM1_C1_SPIN_LOG").is_some());
    *V
}
