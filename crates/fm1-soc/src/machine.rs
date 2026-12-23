//! Running the cores against the SoC: cpu0's block loop (fm1-live and the browser build share
//! it), and cpu1 next to it once the firmware releases it.
//!
//! cpu1 has no clock of its own. cpu0 runs in slices of `SLICE` instructions; after each,
//! cpu1 may run as many instructions as cycles passed (idle skips included, so it keeps the
//! hardware's pace, where both cores run at the CPU clock), through `Core1Bus`, whose tick
//! budget stops its interpreter and compiled code alike. It stops early once it is back at
//! the pc it started from with the same registers: a polling loop with nothing to do (the
//! stock firmware's job loop, X0X's), which would otherwise cost as much as cpu0.
//!
//! The chip interleaves the cores instruction by instruction, so a lock is held for nanoseconds;
//! here a core that finds one held (`lockset` denied, `testset` on a taken byte it spins on:
//! `Soc::waits`) would spin through its whole slice, the holder not running. So it hands over
//! instead: cpu1 ends its run (cpu0's slice is next), cpu0 ends its slice early, and cpu1 then
//! runs on while it holds the lock, to its `lockclr` or within 64 instructions of the store that
//! clears the byte, the clock moving for cpu0's retries, which are not run (a FreeRTOS SMP
//! kernel, Bubba Machine's, takes the hardware lock around every critical section: without
//! this, most of its slow-path instructions were `lockset` retries). cpu0's interrupts wait up
//! to a slice meanwhile.

use crate::flaky::FlakyCore1;
use crate::fwsc::{self, UsrLayout};
use crate::{p33, stock_boot, stock_from_package, FlashPart, Region, Soc, Stock, Wait, XipCache, FLASH_SIZE, RAM_BASE, VEC_BASE};
use fm1_core::{cnt, Bus, Cpu, PlainState};

/// cpu0 runs in slices of this many instructions once cpu1 is running, cpu1 after each.
pub const SLICE: u32 = 1024;

/// Experiment: cpu0's slice (FM1_SLICE, default `soc_slice`) and cpu1's busy chunk (FM1_CORE1_CHUNK,
/// default 256). Larger values mean fewer switches between the cores; they change timing.
fn slice_env() -> Option<u32> {
    static V: std::sync::LazyLock<Option<u32>> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_SLICE").ok().and_then(|v| v.parse().ok()).filter(|&v| v >= 64)
    });
    *V
}

/// The slice: FM1_SLICE when set, else `SLICE`.
pub fn soc_slice(_soc: &Soc) -> u32 {
    slice_env().unwrap_or(SLICE)
}
/// FM1_CORE1_REARM: how many times a core 1 run may start a new idle probe (default 64, was 16;
/// 0: off). A core 1 that polls between jobs went on running its polling loop for real once 16
/// were spent (the probes are exact).
pub(crate) fn core1_rearms() -> u32 {
    static V: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_CORE1_REARM").ok().and_then(|v| v.parse().ok()).unwrap_or(64)
    });
    *V
}

/// `core1_rearms`, times a divider while the key scan is held to its heartbeat (FM1_HLE_SCAN):
/// with fewer key-scan interrupts core 1's polling loop between jobs runs longer between them,
/// and with too few probes a run it was run out for real.
pub(crate) fn core1_rearms_for(soc: &Soc) -> u32 {
    // (FM1_HLE_SCAN) a key scan held to its heartbeat: as a divider of the hardware's
    // ~4.5 kHz sweeps
    let div = if soc.periph.hst[crate::hle::ST_SWEEP_HELD] != 0 { crate::hle::scan_rearm_div() } else { 1 };
    core1_rearms().saturating_mul(div.min(1 << 16) as u32)
}

pub(crate) fn core1_chunk() -> u64 {
    static V: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_CORE1_CHUNK").ok().and_then(|v| v.parse().ok()).filter(|&v| v >= 64).unwrap_or(256)
    });
    *V
}

/// cpu1's view of the SoC: no clock, a budget of ticks instead. `spent`: the ticks its
/// instructions took, all of them (FM1_STRICT: one that costs more than is left of the budget, or a
/// flash cache miss, still costs all of it; the budget only stops the run)
pub struct Core1Bus<'a> {
    pub soc: &'a mut Soc,
    pub budget: u64,
    /// what cpu0 spins on meanwhile (`run_cpu1`'s `until`): a run that releases the hardware
    /// lock ends at the `lockclr`, so cpu0 gets it at the instruction the chip's would. (A byte
    /// lock's release is a RAM store, which compiled code makes without the bus: that run ends
    /// at its call's end, `SPIN_CALL` instructions at most past the store, compiled or not.)
    pub until: Option<Wait>,
    pub spent: u64,
}

impl Core1Bus<'_> {
    #[inline(always)]
    fn count_io(&mut self, a: u32) {
        // (not the clock's counters, TIMER5's and the tick's, nor TIMER5's ignored count write:
        // the worker serves those itself, `par::ParBus`)
        // nor SRAM2, which the worker reads and writes itself too (`par::ParBus`)
        if (a.wrapping_sub(RAM_BASE) as usize) >= self.soc.ram.len() && !matches!(a, 0x10904 | 0x1eef0f0)
            && !(crate::sram2_inline() && (a.wrapping_sub(crate::SRAM2_BASE) as usize) < self.soc.sram2.len())
        {
            self.soc.core1_io += 1;
        }
    }
    /// A write that reset the chip (PR_PWR) ends cpu1's run at its next tick: cpu0 carries
    /// the reset out at once (`run_blocks`), and cpu1 makes no writes the chip would not.
    #[inline]
    fn stop_at_reset(&mut self) {
        if self.soc.reset_due() {
            self.budget = self.budget.min(1);
        }
    }
}

// Every method of `Bus` is spelled out here, none left to its default. Not passed on to the SoC:
// the clock (`tick`, `tick_room`, `add_ticks`, `next_tick_due`: the budget instead, time stands
// still while core 1 runs), `irq_window` and `service` (they end the run; the SoC's `next_due` is
// cpu0's to zero) and `idle` (core 1's sleep, not cpu0's idle skip).
impl Bus for Core1Bus<'_> {
    fn read8(&mut self, a: u32) -> u8 {
        self.count_io(a);
        self.soc.core1_read8(a)
    }
    fn read16(&mut self, a: u32) -> u16 {
        self.count_io(a);
        self.soc.core1_read16(a)
    }
    fn read32(&mut self, a: u32) -> u32 {
        self.count_io(a);
        let v = self.soc.core1_read32(a);
        if self.soc.periph.core1_polls {
            self.budget = self.budget.min(1); // (`run_cpu1` ends the run there)
        }
        v
    }
    fn fetch32(&mut self, a: u32) -> u32 {
        self.soc.fetch32(a)
    }
    fn write8(&mut self, a: u32, v: u8) {
        self.count_io(a);
        self.soc.write8(a, v);
        self.stop_at_reset();
    }
    fn write16(&mut self, a: u32, v: u16) {
        self.count_io(a);
        self.soc.write16(a, v);
        self.stop_at_reset();
    }
    fn write32(&mut self, a: u32, v: u32) {
        self.count_io(a);
        self.soc.write32(a, v);
        self.stop_at_reset();
    }
    fn tick(&mut self) -> bool {
        let stall = std::mem::take(&mut self.soc.core1_ticks);
        self.spent += 1 + stall;
        self.budget = self.budget.saturating_sub(1 + stall);
        self.budget == 0
    }
    fn fetch_cost(&mut self, pc: u32) {
        fm1_core::Bus::fetch_cost(&mut *self.soc, pc);
    }
    fn irq_pending(&self) -> bool {
        self.soc.periph.any_pending()
    }
    fn jit_mem(&mut self) -> Option<fm1_core::JitMem> {
        // a flaky core 1 runs interpreted: compiled code reads RAM without the bus
        if self.soc.flaky_core1.is_some() {
            return None;
        }
        self.soc.jit_mem()
    }
    fn code_writes(&self) -> Option<u64> {
        self.soc.code_writes()
    }
    fn code_mark(&mut self, lo: u32, hi: u32) {
        self.soc.code_mark(lo, hi)
    }
    fn tick_room(&self) -> u64 {
        self.budget.saturating_sub(1)
    }
    fn add_ticks(&mut self, n: u64) {
        let stall = std::mem::take(&mut self.soc.core1_ticks);
        self.spent += n + stall;
        self.budget = self.budget.saturating_sub(n + stall);
    }
    fn hw_lock(&mut self, core: u32, set: bool) -> bool {
        let got = self.soc.hw_lock(core, set);
        // a `lockclr` with cpu0 spinning on the lock: the run ends after it (see `until`)
        if !set && self.until == Some(Wait::Lock) {
            self.budget = self.budget.min(1);
        }
        // denied: the run ends here (a micro-op in compiled code runs on otherwise)
        if self.soc.waits[1].is_some() {
            self.budget = self.budget.min(1);
        }
        got
    }
    fn spin(&mut self, core: u32, addr: u32) {
        self.soc.spin(core, addr);
        if self.soc.waits[1].is_some() {
            self.budget = self.budget.min(1);
        }
    }
    fn irq_window(&mut self) {
        // (cpu1's loop looks at its interrupts before every run; a short stretch ends soon)
        if self.soc.periph.any_pending() {
            self.budget = self.budget.min(1);
        }
    }
    fn service(&mut self) {
        self.budget = self.budget.min(1);
    }
    fn idle(&mut self, _core: u32) {
        // the core sleeps: this run ends after the instruction, and `run_cpu1` runs it again
        // only once an interrupt from its bank is pending
        self.soc.cpu1_idle = true;
        self.budget = self.budget.min(1);
    }
    fn illegal(&mut self, core: u32) -> bool {
        self.budget = self.budget.min(1); // (the exception is cpu0's to take: back to it)
        self.soc.illegal(core)
    }
    fn next_tick_due(&self) -> bool {
        self.budget <= 1
    }
}

/// cpu1's loads through the SoC, for a runner that steps it against the SoC itself (fm1-emu):
/// the SoC as it is, but for a flaky core 1's misreads (`Soc::flaky_core1`).
pub struct Core1Loads<'a>(pub &'a mut Soc);

// The SoC's own answers but for the loads. Not passed on: `jit_mem` (None, see there) and
// `fetch_cost` (its default, nothing: the flash cache it would charge is FM1_STRICT's, and a
// runner with that clock runs core 1 through `Core1Bus`).
impl Bus for Core1Loads<'_> {
    fn read8(&mut self, a: u32) -> u8 {
        self.0.core1_read8(a)
    }
    fn read16(&mut self, a: u32) -> u16 {
        self.0.core1_read16(a)
    }
    fn read32(&mut self, a: u32) -> u32 {
        self.0.core1_read32(a)
    }
    fn fetch32(&mut self, a: u32) -> u32 {
        self.0.fetch32(a)
    }
    fn write8(&mut self, a: u32, v: u8) {
        self.0.write8(a, v)
    }
    fn write16(&mut self, a: u32, v: u16) {
        self.0.write16(a, v)
    }
    fn write32(&mut self, a: u32, v: u32) {
        self.0.write32(a, v)
    }
    fn tick(&mut self) -> bool {
        self.0.tick()
    }
    fn irq_pending(&self) -> bool {
        self.0.irq_pending()
    }
    fn jit_mem(&mut self) -> Option<fm1_core::JitMem> {
        None // (as Core1Bus's: interpreted, every load through the bus)
    }
    fn tick_room(&self) -> u64 {
        self.0.tick_room()
    }
    fn add_ticks(&mut self, n: u64) {
        self.0.add_ticks(n)
    }
    fn hw_lock(&mut self, core: u32, set: bool) -> bool {
        self.0.hw_lock(core, set)
    }
    fn spin(&mut self, core: u32, addr: u32) {
        self.0.spin(core, addr)
    }
    fn next_tick_due(&self) -> bool {
        self.0.next_tick_due()
    }
    fn idle(&mut self, core: u32) {
        self.0.idle(core)
    }
    fn illegal(&mut self, core: u32) -> bool {
        self.0.illegal(core)
    }
    fn irq_window(&mut self) {
        self.0.irq_window()
    }
    fn service(&mut self) {
        self.0.service()
    }
    fn code_writes(&self) -> Option<u64> {
        self.0.code_writes()
    }
    fn code_mark(&mut self, lo: u32, hi: u32) {
        self.0.code_mark(lo, hi)
    }
}

/// Exact skipping of cpu0's polling loops. A loop that goes round with nothing to do (FM1-DOOM's
/// and ZP-12's main loops: a watchdog kick through the P33 port and a look at flags the
/// interrupts set, ~110 instructions) leaves the machine as it found it each time round, and
/// until the next timed event nothing it reads can change: every round runs the same.
///
/// `probe_loop` runs cpu0 on in the interpreter through `ProbeBus`, which logs the RAM words
/// stored to (with what they held) and lets through only loads that merely look
/// (`Soc::pure_read`) and stores whose effect is compared afterwards (`Soc::loop_write_ok`: the
/// P33 port, the FM-1's instant ADC). Back at the pc it began at with the same core state, the
/// same port and ADC, and every word the round stored to holding what it held when the round
/// began, the round is a fixed point: the rounds that fit before the next due tick and within
/// the budget are skipped as k * L cycles at once, which leaves the machine as running them
/// would, at the same cycle. A probe that finds no such round (an impure access, an event, too
/// long) undoes everything it ran (core, RAM, port, ADC, clock), so the run goes on exactly as
/// without it.
///
/// Probes run interpreted, a step at a time: where they find nothing, or rounds too long for
/// what they skip (Ctl's and Polly's ~640-instruction rounds, between stretches of real work),
/// they cost more than compiled code running the loop. So probing again after one that failed
/// backs off, and probes spend a credit: one per instruction they step, earned back by what
/// they skip (an instruction compiled code would have run is worth 1/16 of a step, an
/// interpreted one 1/4) and slowly with time (1/2048 a cycle), so loops that show up later
/// are still found.
///
/// With core 1 running, cpu0 runs in slices of `SLICE` instructions, and a skip that stays inside
/// one holds a round or two after the probe's own: it never pays (Adrift's and Orrery's main
/// loops: found by 964 of 1002 probes, 0.1% of the cycles skipped). A skip may go past the slice
/// when core 1 does nothing meanwhile, which `core1_quiet` establishes before a whole slice:
/// asleep (it wakes with an interrupt of its own bank, and a skip ends before the next timed
/// event), held or stopped, or polling in a round that returns to the state it began in, reads
/// only RAM and the flash window, and leaves every word it stores as it was. Its runs in the
/// slices skipped would each be that round again so long as it is still asleep, held or polling
/// as it was and the words its round reads or stores hold what they held. cpu0 runs between the
/// look and the probe (an interrupt handler may, and return to the loop), so the probe that
/// skips checks both again, that cpu0 has not been held meanwhile, and that cpu0's own rounds
/// store to none of those words (a word a round changes
/// and puts back is another word at a slice's end, in the middle of a round). cpu0 then runs on
/// to the end of the slice the skip ended in, so the slices are where they would be, and core 1
/// runs for that last slice (`run_dual`). Not with a core 1 that misreads (`Soc::flaky_core1`):
/// its skipped rounds would have drawn from the generator.
///
/// **FM1_WAIT_IDLE=1 (`free`, not exact; on by default with FM1_HLE_WAIT).** A wait
/// that only loads is treated as `idle` is. A round a probe has proved, whose instructions all
/// read only registers, sp and what they load from RAM or the XIP image and write only
/// registers (`Cpu::loads_only_at`: no store, no peripheral, no call into the bus), is kept as a
/// `Known`: the registers and sp before each of its instructions, and every word it loaded or
/// was decoded from, with its value. Whenever cpu0 is later at one of those instructions with
/// those registers and the words still hold those values, the round is the same fixed point (a
/// step of such an instruction is a function of the registers, sp and what it loads), so
/// `run_blocks` skips its rounds up to the next event at once, without stepping, wherever the
/// block loop looks, and does not count them against the run's instructions (the guest's
/// instruction count and clock move as if they had run). An interrupt taken out of such a round
/// asks for a look after its `rti` (`watch`), so the wait is found again where the handler
/// returns into it. A firmware may wait so for each LCD transfer, for example.
///
/// What differs from running the rounds (and from the probes above, which count what they skip):
/// cpu0's slices and `Machine::run`'s calls end after as many instructions *run*, so while cpu0
/// waits they span more of the guest's time and core 1 is handed its cycles in longer pieces, up
/// to the next event (as it is while cpu0 idles). The cycle at which cpu0 leaves the wait and
/// everything it computes are the same; how the two cores' steps interleave is not.
pub struct LoopSkip {
    /// FM1_NO_LOOPSKIP: off (for A/B runs; the result is the same)
    pub enabled: bool,
    /// no probe before this cycle (after one that failed or skipped little)
    pub(crate) next_try: u64,
    backoff: u64,
    /// probe steps that may still be spent, and the cycle the time's share was last added at
    credit: i64,
    credit_at: u64,
    /// cycles (= instructions) skipped, probes made, probes that found a loop
    pub skipped: u64,
    pub probes: u64,
    pub hits: u64,
    /// the last round found was cut short by the slice's end, not by an event: worth a look at
    /// core 1 (`run_dual`)
    cut: bool,
    /// Instructions past the slice that a skip may take (`run_dual`, before a slice of cpu0 that
    /// begins with core 1 quiet; 0: none); core 1 as it was found (held, stopped by a fault,
    /// asleep); the RAM words its round read or stored, with what they held; and the
    /// instructions of that round (0: it does not run).
    pub(crate) beyond: u32,
    c1_was: (bool, bool, bool),
    c1_words: Vec<(u32, u32)>,
    /// the words its round read through the flash window (addresses), with what they read
    c1_flash: Vec<(u32, u32)>,
    c1_round: u32,
    /// no look at core 1 before this cycle (after one that no skip past the slice followed),
    /// and the wait, doubled each time
    c1_next: u64,
    c1_backoff: u64,
    /// A skip went past its slice: the cycle the last slice it reached began at, the slices
    /// before that one, whose runs of core 1 were not made, and what cpu0 left of that last slice
    /// (0 unless its run ended early there: a lock core 1 holds, a release). `run_dual` takes
    /// it, or drops it where the chip reset in that slice.
    pub(crate) passed: Option<(u64, u32, u32)>,
    /// skips of a remembered round (no probe), and the cycles they skipped (also in `skipped`)
    pub fast: u64,
    pub fast_skipped: u64,
    /// FM1_WAIT_IDLE (`Machine::start`): rounds remembered and skipped like
    /// `idle` (see above); off, nothing below is used
    pub free: bool,
    /// an interrupt was taken out of a remembered round: look again after its `rti` (`Soc::rti`)
    pub(crate) watch: bool,
    known: Vec<Known>,
    known_next: usize,
    /// the lowest and highest pc of any remembered round (none: an empty range), looked at
    /// before the list is
    known_lo: u32,
    known_hi: u32,
    // (buffers kept between probes)
    log: Vec<(u32, u32)>,
    seen: Vec<Visit>,
    scratch: Vec<(u32, u32)>,
    /// the core before each of a probe's steps (None: not a plain state), the words its steps
    /// loaded, and how many of its bus calls a remembered round may not have
    states: Vec<Option<PlainState>>,
    reads: Vec<(u32, u32)>,
    impure: u32,
}

/// A round a probe proved and that only loads (see `LoopSkip`). Every instruction of it reads
/// only registers, sp and what it loads, and writes only registers (`Cpu::loads_only_at`): so
/// the round is the same from any plain state with these registers and sp, whatever else the
/// core holds (an interrupt taken out of the wait leaves another return address in reti, a
/// handler's repeat loop another `rep_start`), and it leaves the rest of the core alone.
struct Known {
    /// the core before each instruction of the round (all plain states), from the instruction
    /// the probe began at; compared by pc, registers and sp (`PlainState::same_regs`)
    states: Vec<Option<PlainState>>,
    /// the lowest and highest pc among them
    lo: u32,
    hi: u32,
    /// the aligned words the round loads and is decoded from, with what they held
    reads: Vec<(u32, u32)>,
}

/// The remembered rounds kept (the oldest is replaced).
const KNOWN_MAX: usize = 32;
/// The longest round that is remembered.
const KNOWN_LEN: usize = 64;

/// FM1_WAIT_IDLE=1 (or `all`; not exact): see `LoopSkip`; 0: off. Unset: on with the HLE model
/// (FM1_HLE_WAIT, default on). The same for every firmware.
pub fn wait_idle(_xip: &[u8]) -> bool {
    match std::env::var("FM1_WAIT_IDLE").as_deref() {
        Ok(v) => !v.is_empty() && v != "0",
        Err(_) => crate::hle::wait(),
    }
}

/// Is the aligned word at `w` plain memory whose loads only look and that `Soc::read32` reads on
/// its fast paths: RAM, or the XIP image?
#[inline]
fn plain_word(soc: &Soc, w: u32) -> bool {
    w & 3 == 0 && ((w.wrapping_sub(RAM_BASE) as u64 + 4 <= soc.ram.len() as u64) || (w.wrapping_sub(crate::XIP_BASE) as u64 + 4 <= soc.xip.len() as u64))
}

/// One visit of a probe to the pc it began at: the core, the P33 port, the ADC then, the
/// instructions run before it and the length of the store log.
#[derive(Clone, Copy)]
struct Visit {
    core: PlainState,
    p33: p33::Snap,
    adc: crate::periph::AdcState,
    at: u32,
    log: usize,
    /// the lengths of the load log and the impure-call count then
    reads: usize,
    impure: u32,
}

impl LoopSkip {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            next_try: 0,
            backoff: 0,
            credit: CREDIT_MAX,
            credit_at: 0,
            skipped: 0,
            probes: 0,
            hits: 0,
            cut: false,
            beyond: 0,
            c1_was: (false, false, false),
            c1_words: Vec::new(),
            c1_flash: Vec::new(),
            c1_round: 0,
            c1_next: 0,
            c1_backoff: 0,
            passed: None,
            fast: 0,
            fast_skipped: 0,
            free: false,
            watch: false,
            known: Vec::new(),
            known_next: 0,
            known_lo: u32::MAX,
            known_hi: 0,
            log: Vec::new(),
            seen: Vec::new(),
            scratch: Vec::new(),
            states: Vec::new(),
            reads: Vec::new(),
            impure: 0,
        }
    }

    /// Is cpu0 at an instruction of a remembered round, in a plain state with the registers and
    /// sp it had there, with every word the round loads holding what it held, and the round
    /// inside the PC limits? Then the round's length: until the next event, cpu0 goes round as
    /// the probe that found it did. Err(true): not with those registers, but at an instruction
    /// of a remembered round whose words hold what they held (the wait again, entered with
    /// other registers): worth a probe now. Err(false): nowhere near one.
    #[inline]
    fn known_round(cpu: &Cpu, soc: &mut Soc) -> Result<u64, bool> {
        let pc = cpu.pc;
        if pc < soc.loop_skip.known_lo || pc > soc.loop_skip.known_hi {
            return Err(false);
        }
        // (the list out of the SoC while its words are read through it)
        let mut known = std::mem::take(&mut soc.loop_skip.known);
        let l = Self::known_in(&mut known, pc, cpu, soc);
        soc.loop_skip.known = known;
        l
    }

    #[inline]
    fn known_in(known: &mut [Known], pc: u32, cpu: &Cpu, soc: &mut Soc) -> Result<u64, bool> {
        let mut near = false;
        let mut now = None;
        for i in 0..known.len() {
            let e = &known[i];
            if pc < e.lo || pc > e.hi || !e.states.iter().flatten().any(|s| s.pc() == pc) {
                continue;
            }
            if now.is_none() {
                now = cpu.plain_state();
            }
            let Some(now) = now.as_ref() else { return Err(false) };
            let same = e.states.iter().flatten().any(|s| s.same_regs(now));
            if !same && near {
                continue;
            }
            if !e.reads.iter().all(|&(w, v)| soc.read32(w) == v) {
                continue;
            }
            // (code outside the PC limits is the block loop's: as a probe leaves it)
            if cpu.pc_win.is_some_and(|w| e.states.iter().flatten().any(|s| w.iter().all(|&(lo, hi)| !(lo..=hi).contains(&s.pc())))) {
                continue;
            }
            if same {
                let l = e.states.len() as u64;
                known.swap(0, i); // (the one in use first)
                return Ok(l);
            }
            near = true;
        }
        Err(near)
    }

    /// Remember the round a probe just proved: its last `l` steps (`states`, `reads` from
    /// `reads0` on), if it only loaded.
    fn remember(&mut self, cpu: &Cpu, soc: &mut Soc, l: usize, reads0: usize) {
        if !self.free || l == 0 || l > KNOWN_LEN || self.states.len() < l {
            return;
        }
        let states = self.states[self.states.len() - l..].to_vec();
        // (every instruction's own state: one that is not plain cannot be compared; and the
        // words it is decoded from, the 8-byte window of `fetch_at`, which the core reads from
        // its decode cache without the bus when it has them)
        if states.iter().any(|s| s.is_none()) {
            return;
        }
        let mut reads = self.reads[reads0..].to_vec();
        for s in states.iter().flatten() {
            let w = s.pc() & !3;
            for k in 0..3 {
                let a = w.wrapping_add(4 * k);
                if !plain_word(soc, a) {
                    return;
                }
                reads.push((a, soc.read32(a)));
            }
        }
        reads.sort_unstable();
        reads.dedup();
        // (a word logged with two values changed within the round: not a round to remember)
        if reads.windows(2).any(|p| p[0].0 == p[1].0) {
            return;
        }
        let (lo, hi) = states.iter().flatten().fold((u32::MAX, 0), |(lo, hi), s| (lo.min(s.pc()), hi.max(s.pc())));
        if !states.iter().flatten().all(|s| cpu.loads_only_at(s.pc())) {
            return;
        }
        if self.known.iter().any(|e| e.reads == reads && e.states.len() == states.len() && e.states.iter().flatten().zip(states.iter().flatten()).all(|(a, b)| a.same_regs(b))) {
            return;
        }
        let e = Known { states, lo, hi, reads };
        if self.known.len() < KNOWN_MAX {
            self.known.push(e);
        } else {
            self.known[self.known_next % KNOWN_MAX] = e;
            self.known_next += 1;
        }
        self.known_lo = self.known.iter().map(|e| e.lo).min().unwrap_or(u32::MAX);
        self.known_hi = self.known.iter().map(|e| e.hi).max().unwrap_or(0);
    }

    /// May a probe start at cycle `now`? (the time's share of the credit added first)
    fn may_probe(&mut self, now: u64) -> bool {
        if now < self.next_try {
            return false;
        }
        let earned = (now.saturating_sub(self.credit_at) / 2048).min(CREDIT_MAX as u64) as i64;
        self.credit = (self.credit + earned).min(CREDIT_MAX);
        self.credit_at = now;
        self.credit > 0
    }

    /// No probe for a while (doubling up to ~17 ms at 240 MHz, from now).
    fn back_off(&mut self, now: u64) {
        self.backoff = (self.backoff * 2).clamp(1 << 11, 1 << 22);
        self.next_try = now + self.backoff;
    }
}

/// The longest a probe follows cpu0 looking for a round.
const PROBE_MAX: u32 = 2048;
/// A probe only where the run has at least this many instructions left, and as many cycles
/// before the next event: a round must fit a few times to pay for the probe.
const PROBE_MIN: u32 = 1024;
/// The most probe steps the credit holds (`LoopSkip`): what skipping has earned beyond it is
/// not kept for later.
const CREDIT_MAX: i64 = 1 << 16;
/// The visits to its starting pc a probe keeps to compare with (the last ones).
const VISITS: usize = 8;

/// cpu0 as a probe sees the SoC (see `LoopSkip`): an access that a skipped round could not
/// repeat is not made (a load reads 0) and marks the probe `bad`; RAM stores are logged.
struct ProbeBus<'a> {
    soc: &'a mut Soc,
    bad: bool,
    /// RAM words (offsets) stored to, with what they held before
    log: &'a mut Vec<(u32, u32)>,
    /// the P33 port before the probe's first store to it
    p33: &'a mut Option<p33::P33>,
    /// (remembered rounds) the aligned words loaded, with what they held; and the count
    /// of what a remembered round may not do (a store, a load elsewhere, a call into the bus)
    reads: &'a mut Vec<(u32, u32)>,
    impure: &'a mut u32,
    /// FM1_WAIT_IDLE is on: the loads are logged
    record: bool,
}

impl ProbeBus<'_> {
    /// May the load of the word at `a` go ahead?
    #[inline]
    fn load(&mut self, a: u32) -> bool {
        if self.bad {
            return false;
        }
        if (a.wrapping_sub(RAM_BASE) as usize) < self.soc.ram.len() || self.soc.pure_read(a) {
            return true;
        }
        self.bad = true;
        false
    }

    /// A load of `width` bytes at `a` went ahead: the aligned words it covers, for a
    /// remembered round.
    #[inline]
    fn note(&mut self, a: u32, width: u32) {
        if !self.record {
            return;
        }
        let w = a & !3;
        let n = if (a & 3) + width > 4 { 2 } else { 1 };
        for k in 0..n {
            let w = w.wrapping_add(4 * k);
            if !plain_word(self.soc, w) {
                *self.impure += 1;
                return;
            }
            let v = self.soc.read32(w);
            self.reads.push((w, v));
        }
    }

    /// May a store of `width` bytes at `a` go ahead? (`word`: the address the SoC's slow path
    /// writes outside RAM: `a` for a word store, the aligned word for narrower ones.)
    #[inline]
    fn store(&mut self, a: u32, width: u32, word: u32) -> bool {
        *self.impure += 1;
        if self.bad {
            return false;
        }
        let o = a.wrapping_sub(RAM_BASE);
        if (o as usize) < self.soc.ram.len() {
            // not into code (its stores are counted) and not past RAM's end
            if o as usize + width as usize > self.soc.ram.len() || self.soc.ram.is_code(o) {
                self.bad = true;
                return false;
            }
            let w = o & !3;
            self.log.push((w, self.soc.ram.read32(w)));
            // (an unaligned word store reaches into the next word)
            if (o & 3) + width > 4 {
                self.log.push((w + 4, self.soc.ram.read32(w + 4)));
            }
            return true;
        }
        if !self.soc.loop_write_ok(word) {
            self.bad = true;
            return false;
        }
        if self.p33.is_none() && word.wrapping_sub(p33::P33::CON) < 8 {
            *self.p33 = Some(self.soc.p33.clone());
        }
        true
    }
}

// Left to `Bus`'s defaults on purpose: `tick` (`probe_loop` ticks the SoC itself, between steps),
// `jit_mem`, `tick_room`, `add_ticks`, `next_tick_due`, `code_writes` and `code_mark` (a probe
// steps: no compiled code, no blocks built, and a store into code ends it) and `fetch_cost` (no
// probe runs with the cost model: `run_blocks`).
impl Bus for ProbeBus<'_> {
    fn read8(&mut self, a: u32) -> u8 {
        if self.load(a & !3) { self.note(a, 1); self.soc.read8(a) } else { 0 }
    }
    fn read16(&mut self, a: u32) -> u16 {
        if self.load(a & !3) { self.note(a, 2); self.soc.read16(a) } else { 0 }
    }
    fn read32(&mut self, a: u32) -> u32 {
        if self.load(a) { self.note(a, 4); self.soc.read32(a) } else { 0 }
    }
    fn fetch32(&mut self, a: u32) -> u32 {
        if self.load(a) { self.note(a, 4); self.soc.fetch32(a) } else { 0 }
    }
    fn write8(&mut self, a: u32, v: u8) {
        if self.store(a, 1, a & !3) {
            self.soc.write8(a, v)
        }
    }
    fn write16(&mut self, a: u32, v: u16) {
        if self.store(a, 2, a & !3) {
            self.soc.write16(a, v)
        }
    }
    fn write32(&mut self, a: u32, v: u32) {
        if self.store(a, 4, a) {
            self.soc.write32(a, v)
        }
    }
    fn irq_pending(&self) -> bool {
        self.soc.periph.any_pending()
    }
    fn hw_lock(&mut self, _core: u32, _set: bool) -> bool {
        self.bad = true;
        true
    }
    fn spin(&mut self, _core: u32, _addr: u32) {
        self.bad = true; // (a byte lock's round: not a polling loop)
    }
    fn idle(&mut self, _core: u32) {
        self.bad = true;
    }
    fn irq_window(&mut self) {
        *self.impure += 1; // (not a round to remember)
        // (nothing is pending while a probe runs; were it, the SoC would want a look now)
        if self.soc.periph.any_pending() {
            self.bad = true;
        }
    }
    fn service(&mut self) {
        self.bad = true; // (an rti: not a polling round)
    }
    fn illegal(&mut self, _core: u32) -> bool {
        self.bad = true; // (the exception: not a polling round)
        true
    }
}

/// The longest round of core 1's that counts as polling here: well inside what a run of it
/// spends looking for its way back (`run_cpu1_in`'s 512).
const QUIET_MAX: u32 = 256;

/// Core 1 as `core1_quiet` sees the SoC: loads from RAM (noted, with what they read) and from
/// the code in flash, stores to RAM (logged, with what was there); anything else is not polling.
struct QuietBus<'a, 'b> {
    bus: Core1Bus<'a>,
    bad: bool,
    /// RAM words (offsets) stored to, with what they held before
    log: &'b mut Vec<(u32, u32)>,
    /// RAM words read or stored to, with what they held when the round first touched them
    words: &'b mut Vec<(u32, u32)>,
    /// words read through the flash window (addresses), with what they read: flash is written
    /// over SPI and the window follows it (and SFCENC), so they are not for ever what they were
    flash: &'b mut Vec<(u32, u32)>,
}

impl QuietBus<'_, '_> {
    fn load(&mut self, a: u32, width: u32) -> bool {
        if self.bad {
            return false;
        }
        let o = a.wrapping_sub(RAM_BASE);
        if (o as usize) < self.bus.soc.ram.len() {
            let mut w = o & !3;
            while w < o + width && (w as usize) < self.bus.soc.ram.len() {
                self.note(w);
                w += 4;
            }
            return true;
        }
        if matches!(self.bus.soc.region(a), Region::Xip | Region::XipFlash) {
            let mut w = a & !3;
            while w < a + width {
                if !self.flash.iter().any(|e| e.0 == w) {
                    let v = self.bus.soc.read32(w);
                    self.flash.push((w, v));
                }
                w += 4;
            }
            return true;
        }
        self.bad = true;
        false
    }

    /// (a word the round stores without a look at it is one too: with another value in it,
    /// the round would change it)
    fn note(&mut self, w: u32) {
        if !self.words.iter().any(|e| e.0 == w) {
            self.words.push((w, self.bus.soc.ram.read32(w)));
        }
    }

    fn store(&mut self, a: u32, width: u32) -> bool {
        if self.bad {
            return false;
        }
        let o = a.wrapping_sub(RAM_BASE);
        if (o as usize) >= self.bus.soc.ram.len() || o as usize + width as usize > self.bus.soc.ram.len() || self.bus.soc.ram.is_code(o) {
            self.bad = true;
            return false;
        }
        let w = o & !3;
        self.note(w);
        self.log.push((w, self.bus.soc.ram.read32(w)));
        if (o & 3) + width > 4 {
            self.note(w + 4);
            self.log.push((w + 4, self.bus.soc.ram.read32(w + 4)));
        }
        true
    }
}

impl Bus for QuietBus<'_, '_> {
    fn read8(&mut self, a: u32) -> u8 {
        if self.load(a, 1) { self.bus.read8(a) } else { 0 }
    }
    fn read16(&mut self, a: u32) -> u16 {
        if self.load(a, 2) { self.bus.read16(a) } else { 0 }
    }
    fn read32(&mut self, a: u32) -> u32 {
        if self.load(a, 4) { self.bus.read32(a) } else { 0 }
    }
    fn fetch32(&mut self, a: u32) -> u32 {
        if self.load(a, 4) { self.bus.fetch32(a) } else { 0 }
    }
    fn write8(&mut self, a: u32, v: u8) {
        if self.store(a, 1) {
            self.bus.write8(a, v)
        }
    }
    fn write16(&mut self, a: u32, v: u16) {
        if self.store(a, 2) {
            self.bus.write16(a, v)
        }
    }
    fn write32(&mut self, a: u32, v: u32) {
        if self.store(a, 4) {
            self.bus.write32(a, v)
        }
    }
    fn irq_pending(&self) -> bool {
        self.bus.soc.periph.any_pending()
    }
    fn hw_lock(&mut self, _core: u32, _set: bool) -> bool {
        self.bad = true;
        true
    }
    fn spin(&mut self, _core: u32, _addr: u32) {
        self.bad = true;
    }
    fn idle(&mut self, _core: u32) {
        self.bad = true;
    }
    fn irq_window(&mut self) {
        self.bad = true;
    }
    fn service(&mut self) {
        self.bad = true;
    }
    fn illegal(&mut self, _core: u32) -> bool {
        self.bad = true;
        true
    }
}

/// Would core 1's runs do nothing, slice after slice, while cpu0 goes round a polling loop
/// (`LoopSkip`)? Then a skip that begins in cpu0's next slice may take `beyond` instructions past
/// it. Held, stopped by a fault or asleep, it does not run. Awake, its next run is tried here and
/// undone: stepped from where it stands until it is back there with the registers it had, which
/// is where a run of it with a whole slice's cycles ends (`run_cpu1_in`: "polling with nothing to
/// do"); quiet if that comes within `QUIET_MAX` instructions with the whole core as it was,
/// nothing read but RAM and the flash window, and every word stored to holding what it held. A
/// run of it from this state does the same while it is held, stopped or asleep as it is now and
/// the words its round read or stored hold the same: both noted here for the probe that skips,
/// which checks them again (cpu0 runs in between). A core 1 that misreads its loads
/// (`Soc::flaky_core1`) is never quiet awake: a round of it draws from the generator, which
/// the rounds skipped would not.
fn core1_quiet(c1: &mut Cpu, soc: &mut Soc, beyond: u32) {
    let mut ls = std::mem::replace(&mut soc.loop_skip, LoopSkip::new(true));
    ls.c1_words.clear();
    ls.c1_flash.clear();
    ls.c1_round = 0;
    ls.c1_was = core1_stands(soc);
    let quiet = if ls.c1_was != (false, false, false) {
        true
    } else if soc.periph.any_pending() || c1.cost_model || soc.flaky_core1.is_some() {
        false
    } else if let Some(start) = c1.plain_state() {
        let (pc0, regs0, sp0, insns0, syntax0) = (c1.pc, c1.regs, c1.sp, c1.insn_count, c1.cur_syntax);
        ls.scratch.clear();
        let mut round = 0;
        for i in 1..=QUIET_MAX {
            let core = Core1Bus { soc: &mut *soc, budget: u64::MAX, until: None, spent: 0 };
            let mut bus = QuietBus { bus: core, bad: false, log: &mut ls.scratch, words: &mut ls.c1_words, flash: &mut ls.c1_flash };
            let ok = c1.step(&mut bus).is_ok() && !bus.bad;
            if !ok || soc.periph.any_pending() || soc.reset_due() {
                break;
            }
            if c1.pc == pc0 && c1.sp == sp0 && c1.regs == regs0 {
                // (where its run ends: the round is one only if all of the core is back, and
                // every word it touched holds what it held: `words` has each as first met)
                if c1.plain_state() == Some(start) && ls.c1_words.iter().all(|&(w, v)| soc.ram.read32(w) == v) {
                    round = i;
                }
                break;
            }
        }
        // undone, found or not: core 1 has not run
        for &(w, old) in ls.scratch.iter().rev() {
            soc.ram.restore32(w, old);
        }
        c1.set_plain_state(&start);
        c1.insn_count = insns0;
        c1.cur_syntax = syntax0;
        ls.c1_round = round;
        round > 0
    } else {
        false
    };
    if quiet {
        ls.beyond = beyond;
    } else {
        ls.c1_words.clear();
        ls.c1_flash.clear();
    }
    soc.loop_skip = ls;
}

/// Core 1 as a look finds it and a skip must find it still: held, stopped by a fault, asleep.
fn core1_stands(soc: &Soc) -> (bool, bool, bool) {
    (soc.core_paused(1), soc.cpu1_fault.is_some(), soc.cpu1_idle)
}

/// Look for a polling loop at cpu0's pc (see `LoopSkip`), with the tick of the instruction there
/// paid. Returns the instructions run, skipped rounds included (at most `budget`; the next
/// one's tick unpaid), or 0: no loop, and nothing changed.
fn probe_loop(cpu: &mut Cpu, soc: &mut Soc, slice: u32, beyond: u32) -> u32 {
    let budget = slice.saturating_add(beyond);
    let Some(start) = cpu.plain_state() else { return 0 };
    let pc0 = start.pc();
    let (cycles0, due0, adc0, insns0) = (soc.periph.cycles, soc.periph.next_due, soc.periph.adc_state(), cpu.insn_count);
    let wdt0 = soc.periph.wdt_at;
    let syntax0 = cpu.cur_syntax;
    let mut ls = std::mem::replace(&mut soc.loop_skip, LoopSkip::new(true));
    soc.loop_skip.free = ls.free; // (the stand-in, while the probe runs)
    ls.probes += 1;
    ls.log.clear();
    ls.seen.clear();
    ls.states.clear();
    ls.reads.clear();
    ls.impure = 0;
    let mut reads0 = 0usize;
    let mut p33_was: Option<p33::P33> = None;
    let mut i = 0u32;
    let mut visits = 0usize;
    let found = loop {
        if cpu.pc == pc0 {
            if let Some(core) = cpu.plain_state() {
                let (p33, adc) = (soc.p33.snap(), soc.periph.adc_state());
                let visit = Visit { core, p33, adc, at: i, log: ls.log.len(), reads: ls.reads.len(), impure: ls.impure };
                match ls.seen.iter().position(|v| v.core == core && v.p33 == p33 && v.adc == adc) {
                    Some(j) => {
                        // every word the round stored to holds what it held when it began
                        // (the first old value logged for it in the round)
                        let round = &ls.log[ls.seen[j].log..];
                        ls.scratch.clear();
                        ls.scratch.extend_from_slice(round);
                        ls.scratch.sort_by_key(|e| e.0);
                        ls.scratch.dedup_by_key(|e| e.0);
                        if ls.scratch.iter().all(|&(w, old)| soc.ram.read32(w) == old) {
                            // (a round that only loaded is remembered; `usize::MAX`: not one)
                            reads0 = if ls.seen[j].impure == ls.impure { ls.seen[j].reads } else { usize::MAX };
                            break Ok(i - ls.seen[j].at);
                        }
                        // (a first round that set something up: compare with this one on)
                        ls.seen[j] = visit;
                    }
                    // (the last few visits: a loop may settle after a few rounds)
                    None if ls.seen.len() < VISITS => ls.seen.push(visit),
                    None => ls.seen[visits % VISITS] = visit,
                }
                visits += 1;
            }
        }
        if i >= budget || i >= PROBE_MAX {
            break Err(false);
        }
        // (code outside the PC limits is the block loop's: it raises the guard where a block out
        // there is entered, and a step checks no limits)
        if cpu.pc_win.is_some_and(|w| w.iter().all(|&(lo, hi)| !(lo..=hi).contains(&cpu.pc))) {
            break Err(false);
        }
        // (the first instruction's tick is paid; with something due the block loop goes on)
        if i > 0 && soc.periph.tick() {
            break Err(true);
        }
        if ls.free {
            ls.states.push(cpu.plain_state());
        }
        let mut bus = ProbeBus { soc: &mut *soc, bad: false, log: &mut ls.log, p33: &mut p33_was, reads: &mut ls.reads, impure: &mut ls.impure, record: ls.free };
        let ok = cpu.step(&mut bus).is_ok();
        // (a reset asked for: it comes after this round, not after the skipped ones)
        if !ok || bus.bad || soc.periph.any_pending() || soc.reset_due() {
            break Err(false);
        }
        i += 1;
    };
    // Past the slice only with core 1 still quiet (cpu0 has run since the look: a handler may
    // have resumed or held it, or stored to a word of its round): held, stopped or asleep as it
    // was, the words its round read or stored holding what they held (those read through the
    // flash window too), and the rounds found here storing to none of them. And not with cpu0
    // held since the look (C0_CON, which `run_dual` acts on at a slice's start: from the next
    // slice on cpu0 stands still, it does not go round). (A probe that ran past the slice itself
    // and finds it not so found nothing: undone, as any other.)
    let quiet = beyond > 0 && found.is_ok() && core1_stands(soc) == ls.c1_was && !soc.core_paused(0)
        && ls.c1_flash.iter().all(|&(a, v)| soc.read32(a) == v)
        && ls.c1_words.iter().all(|&(w, v)| soc.ram.read32(w) == v && !ls.log.iter().any(|e| e.0 == w));
    let found = if !quiet && i > slice { Err(false) } else { found };
    let budget = if quiet { budget } else { slice };
    let ran = match found {
        Ok(l) => {
            if reads0 != usize::MAX {
                ls.remember(cpu, soc, l as usize, reads0);
            }
            // whole rounds whose ticks all fall before the next due one (cycles + k * l stays
            // below it), and within the budget. (A round that feeds the watchdog leaves its
            // deadline as the probe's feed set it, not the last skipped round's: the skip ends
            // before the deadline the feed before the probe set, and the round after it feeds
            // again, so it is reached only where it would be without the skip.)
            let l = l as u64;
            let c = soc.periph.cycles;
            let due = soc.periph.next_due;
            let by_event = due.saturating_sub(c + 1) / l;
            let by_budget = (budget - i) as u64 / l;
            let k = by_event.min(by_budget);
            // (cut short by the slice: `run_dual` looks at core 1 before the next one)
            ls.cut = (slice.saturating_sub(i) as u64 / l) < by_event;
            soc.periph.cycles += k * l;
            cpu.insn_count += k * l;
            let worth = if cpu.jit_on { 16 } else { 4 };
            ls.credit = (ls.credit + (k * l / worth) as i64 - i as i64).min(CREDIT_MAX);
            ls.hits += 1;
            ls.skipped += k * l;
            // a probe interprets a round or two: worth it again when it skipped well over that
            if k * l >= 8 * i as u64 {
                ls.backoff = 0;
                ls.next_try = 0;
            } else if by_event < by_budget {
                ls.next_try = due; // an event is near: look again after it
            } else {
                ls.back_off(soc.periph.cycles);
            }
            i + (k * l) as u32
        }
        Err(event) => {
            // undo it all: the block loop runs from where the probe began, as without it
            for &(w, old) in ls.log.iter().rev() {
                soc.ram.restore32(w, old);
            }
            if let Some(p) = p33_was {
                soc.p33 = p;
            }
            soc.periph.set_adc_state(adc0);
            soc.periph.next_due = due0;
            soc.periph.wdt_at = wdt0;
            soc.reset_req = None;
            soc.periph.cycles = cycles0;
            cpu.set_plain_state(&start);
            cpu.insn_count = insns0;
            cpu.cur_syntax = syntax0;
            ls.credit -= i as i64;
            ls.cut = false;
            if event {
                ls.next_try = due0; // look again after it
            } else {
                ls.back_off(cycles0);
            }
            0
        }
    };
    soc.loop_skip = ls;
    ran
}

/// (diagnosis) FM1_IRQ_TRACE: every interrupt core 0 takes, and every audio half the DMA
/// takes (`Soc::advance`), on stderr, with the last two halves' hashes
pub static IRQ_TRACE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("FM1_IRQ_TRACE").is_some());
pub static HALF_ADR: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static HALF_ADR2: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// (diagnosis) hashes of the last two halves' words as they are now in RAM
pub fn half_hashes(soc: &mut Soc) -> String {
    let mut out = String::new();
    for a in [&HALF_ADR, &HALF_ADR2] {
        let v = a.load(std::sync::atomic::Ordering::Relaxed);
        let (adr, n) = (v as u32, (v >> 32) as u32);
        let h = (0..n).fold(0u32, |h, i| h.rotate_left(5) ^ soc.read32(adr.wrapping_add(i * 4)));
        out += &format!("{adr:08x}:{h:08x} ");
    }
    out
}

/// Before cpu0's next block or instruction (`run_blocks`, and a runner's reference loop, one
/// instruction an iteration: fm1-live's FM1_NO_BLOCKS, so the two agree): the PC limits the
/// firmware wrote handed to the core, "in an ISR" for TIMER4's idle skip, and the interrupt that
/// is due taken (the CPU exception once: entering its handler clears it).
pub fn cpu0_between(cpu: &mut Cpu, soc: &mut Soc) {
    if soc.pc_guard_dirty {
        soc.pc_guard_dirty = false;
        cpu.pc_win = soc.pc_windows();
    }
    soc.periph.in_isr = !cpu.irq_levels.is_empty();
    if soc.periph.any_pending() {
        cnt::bump(cnt::PENDING);
        if let Some((irq, prio)) = soc.pending_irq() {
            if cpu.irq_ready(prio) {
                let handler = soc.read32(VEC_BASE + 4 * irq as u32);
                if *IRQ_TRACE {
                    let hh = half_hashes(soc);
                    eprintln!("IRQ {} {} {} {:08x} {} {}", soc.periph.cycles, irq, prio, cpu.pc, cpu.irq_levels.len(), hh);
                }
                cpu.interrupt(handler, prio);
                if cnt::phase() == cnt::WAIT {
                    let scan = irq == crate::periph::IRQ_SPI2; // (the key-matrix scan's interrupt)
                    cnt::set_phase(if scan { cnt::SCAN } else { cnt::OTHER });
                    if scan {
                        cnt::bump(cnt::PERIODS);
                    }
                }
                cnt::bump(cnt::TAKE);
                cnt::ev("take", handler as u64);
                // the handler's first instruction may stay in compiled code (a micro-op now):
                // TIMER4's idle skip must see "in an ISR" from that instruction on
                soc.periph.in_isr = true;
                if irq == 1 {
                    soc.periph.exc_pending = false; // (the exception: taken once)
                }
            }
        }
    }
}

/// One instruction of cpu0 in a reference loop (after `cpu0_between`), with the PC limits as
/// `run_blocks` has them, checked here at every instruction: the first one fetched outside them
/// runs, then the CPU exception (DBG_MSG bit 12).
pub fn cpu0_step(cpu: &mut Cpu, soc: &mut Soc) -> Result<(), String> {
    let (_, trip) = cpu.pc_enter(cpu.pc);
    if let Err(e) = cpu.step(soc) {
        return Err(format!("{e:?} at pc {:#010x}", cpu.pc));
    }
    if trip {
        soc.guard_trip(12);
    }
    Ok(())
}

/// cpu0's block loop: interrupts taken between blocks, the SoC serviced when a tick is due.
/// `pending_tick` carries a tick already spent on the next instruction across calls. Returns
/// the instructions run: n, or fewer when cpu0 released cpu1 or the chip reset (it stops right
/// there; after a reset `soc.resets` has counted up, and cpu0 is back at its start), or when
/// it found a lock core 1 holds (`Soc::waits`, with core 1 running: `run_dual` hands over).
pub fn run_blocks(cpu: &mut Cpu, soc: &mut Soc, n: u32, pending_tick: &mut bool) -> Result<u32, String> {
    // (more than asked, to the end of a later slice, where a loop skip went past this one: `LoopSkip`)
    let mut n = n;
    soc.take_boot(cpu);
    if soc.reset_due() {
        // (one that came due while cpu0 was held, or in cpu1's run: `run_dual`; n may be 0)
        soc.chip_reset(cpu);
        return Ok(0);
    }
    let mut done = 0u32;
    let mut ticked = std::mem::take(pending_tick);
    cnt::bump(cnt::RUNCALLS);
    while done < n {
        cnt::bump(cnt::LOOP);
        cnt::ev("loop", cpu.pc as u64);
        crate::par::service(soc);
        if ticked || soc.periph.tick() {
            cnt::bump(cnt::ADV);
            cnt::ev("adv", soc.periph.cycles);
            soc.advance(0);
        }
        ticked = false;
        if soc.reset_due() {
            soc.chip_reset(cpu);
            break;
        }
        // (FM1_WAIT_IDLE) an interrupt about to be taken out of a remembered round: a
        // look after its rti
        let waiting = soc.loop_skip.free && soc.loop_skip.enabled && cpu.irq_levels.is_empty() && soc.periph.any_pending() && LoopSkip::known_round(cpu, soc).is_ok();
        cpu0_between(cpu, soc);
        if waiting && !cpu.irq_levels.is_empty() {
            soc.loop_skip.watch = true;
        }
        let now = soc.periph.cycles;
        // not while a release is latched: run_fast's return must break below where it would
        // without the skip (lib.rs latches again on any later 0 -> 1 of 0x10008 bit 3)
        // nor on FM1_STRICT's clock, whichever part of it is on: a probe counts an instruction as one
        // tick (the cost model: each its own), its loads from XIP would move the flash cache and
        // charge its misses, and a misaligned access raised in a probe that is then undone would
        // stay raised
        let exact = soc.xip_cache.is_none() && !soc.strict_align && !cpu.cost_model;
        let beyond = soc.loop_skip.beyond;
        // (FM1_WAIT_IDLE) a remembered round: its rounds before the next due tick skipped
        // without a probe (k * l cycles, the next instruction's tick unpaid, as `probe_loop`
        // skips them), and not counted in `done`: see `LoopSkip`
        if soc.loop_skip.free && soc.loop_skip.enabled && exact && !soc.cpu1_release && !soc.periph.any_pending() {
            match LoopSkip::known_round(cpu, soc) {
                Ok(l) => {
                    let k = soc.periph.next_due.saturating_sub(now) / l;
                    if k > 0 {
                        soc.periph.cycles += k * l - 1;
                        cpu.insn_count += k * l;
                        let worth = if cpu.jit_on { 16 } else { 4 };
                        let ls = &mut soc.loop_skip;
                        ls.credit = (ls.credit + (k * l / worth) as i64).min(CREDIT_MAX);
                        ls.skipped += k * l;
                        ls.fast += 1;
                        ls.fast_skipped += k * l;
                        continue; // (the next instruction's tick unpaid)
                    }
                }
                // the wait with registers not yet remembered: a probe here and now (it is exact
                // wherever it is made; its steps are paid from the credit as any probe's), to
                // remember them too
                Err(true) if soc.loop_skip.credit > 0 => {
                    let k = probe_loop(cpu, soc, n - done, beyond);
                    if k > 0 {
                        done += k;
                        continue;
                    }
                }
                Err(_) => {}
            }
        }
        if soc.loop_skip.enabled && exact && !soc.cpu1_release && (n - done).saturating_add(beyond) >= PROBE_MIN && !soc.periph.any_pending() && soc.loop_skip.may_probe(now) {
            if soc.periph.next_due < soc.periph.cycles + PROBE_MIN as u64 {
                soc.loop_skip.next_try = soc.periph.next_due; // too close to the next event
            } else {
                let k = probe_loop(cpu, soc, n - done, beyond);
                if k > 0 {
                    done += k;
                    if done > n {
                        // Past the slice (core 1 quiet): on to the end of the slice this one
                        // ended in, so the next begins where it would have. That last slice
                        // began `rem` cycles ago (a skipped instruction is a cycle), or is the
                        // whole one just skipped; core 1's runs after the ones before it were
                        // not made.
                        let over = done - n;
                        let (full, rem) = (over / SLICE, over % SLICE);
                        let (back, before) = if rem > 0 { (rem, full + 1) } else { (SLICE, full) };
                        soc.loop_skip.passed = Some((soc.periph.cycles - back as u64, before, 0));
                        n = (n + over.div_ceil(SLICE) * SLICE).min(n + beyond);
                        soc.loop_skip.beyond = 0;
                    }
                    continue; // (the next instruction's tick unpaid)
                }
            }
        }
        let mut stepped = false;
        match cpu.run_fast(soc, n - done) {
            Ok((0, _)) => {
                cnt::bump(cnt::RF_ZERO);
                cnt::bump(cnt::STEP);
                cnt::ev("step", cpu.pc as u64);
                if let Err(e) = cpu.step(soc) {
                    return Err(format!("{e:?} at pc {:#010x}", cpu.pc));
                }
                done += 1;
                stepped = true;
            }
            Ok((k, due)) => {
                cnt::add(cnt::INTERP_INS, k as u64);
                cnt::bump(if due { cnt::RF_DUE } else if done + k >= n { cnt::RF_BUDGET } else { cnt::RF_OTHER });
                cnt::ev(if due { "rf_due" } else if done + k >= n { "rf_budget" } else { "rf_other" }, cpu.pc as u64);
                done += k;
                ticked = due;
            }
            Err(e) => return Err(format!("{e:?} at pc {:#010x}", cpu.pc)),
        }
        if std::mem::take(&mut cpu.pc_trip) {
            // code fetched outside the PC limits: that instruction runs, then the CPU exception
            // (DBG_MSG bit 12; on an FM-1 harbor's probes from RAM stopped so, reti the next pc)
            if !stepped {
                if let Err(e) = cpu.step(soc) {
                    return Err(format!("{e:?} at pc {:#010x}", cpu.pc));
                }
                done += 1;
            }
            soc.guard_trip(12);
        }
        if soc.cpu1_release {
            break; // core 1 starts now (run_dual)
        }
        if soc.waits[0].is_some() {
            break; // spinning on a lock core 1 holds: core 1 runs now (run_dual)
        }
    }
    if let Some(passed) = soc.loop_skip.passed.as_mut() {
        passed.2 = n.saturating_sub(done);
    }
    // the next instruction's tick may already have happened: carry it
    *pending_tick = ticked;
    Ok(done)
}

/// cpu1 once cpu0 released it (`0x10008 |= 8`): its entry is the word at 0x01C7FFF8 (the
/// stock firmware's stub at 0x020001B8 and X0X's entry both put it there; older images
/// without it: the RAM job loop at 0x01C022B6). It starts in supervisor mode.
pub fn released_cpu1(soc: &mut Soc, ram_size: usize) -> Option<Cpu> {
    if soc.cpu1_fault.is_some() {
        return None; // (stopped on a fault: held until a chip reset)
    }
    if !std::mem::take(&mut soc.cpu1_release) && soc.read32(0x10008) & 8 == 0 {
        return None;
    }
    soc.cpu1_idle = false;
    let entry = soc.read32(0x01C7_FFF8);
    let in_code = (0x0200_0000..0x0300_0000).contains(&entry) || (RAM_BASE..RAM_BASE + ram_size as u32).contains(&entry);
    if std::env::var_os("FM1_DUAL_TRACE").is_some() {
        eprintln!("cpu1 released at {} ms (entry {entry:#010x})", soc.periph.ms());
    }
    let mut c1 = Cpu::new(if in_code { entry } else { RAM_BASE + 0x22b6 });
    c1.core_id = 1;
    c1.stop_checks = true; // (run_cpu1's probe stops it: see there)
    c1.usp = RAM_BASE + 0x15eb4;
    c1.sp = RAM_BASE + 0x16eb4;
    Some(c1)
}

/// Run cpu1 for up to `cycles` instructions: interrupts from its own bank, then blocks or
/// single steps; back where it started with nothing changed means it is idle. It also stops
/// where it finds a lock cpu0 holds (`Soc::waits`: cpu0's slice is next, the rest of this run
/// forfeited, as a polling loop's) and, given `until` (what cpu0 spins on: `run_dual`), once
/// cpu0 would get it. Returns the instructions run, `cycles` at most (a stretch may run on a
/// little past them) and 2^20 at most: what a run that used all of those was due beyond them is
/// counted in `Soc::core1_dropped` and not run.
pub fn run_cpu1(c1: &mut Cpu, soc: &mut Soc, cycles: u64, until: Option<Wait>) -> Result<u64, String> {
    if soc.core_paused(1) || soc.reset_due() || soc.cpu1_fault.is_some() {
        return Ok(0);
    }
    if soc.cpu1_idle {
        // asleep since its `idle`: on again only with an interrupt from its bank pending
        if !(soc.periph.any_pending() && soc.pending_irq_for(1).is_some()) {
            return Ok(0);
        }
        soc.cpu1_idle = false;
    }
    let probe = (c1.pc, c1.regs, c1.sp);
    c1.probe[..16].copy_from_slice(&c1.regs);
    c1.probe[16] = c1.sp;
    // (with FM1_STRICT's costs, an instruction that ran past the slice's end is owed from the next one)
    let mut cycles = cycles;
    if c1.cost_model {
        let d = soc.core1_debt.min(cycles);
        soc.core1_debt -= d;
        cycles -= d;
        if cycles == 0 {
            return Ok(0);
        }
    }
    soc.core1_charging = true;
    soc.core1_runs += 1;
    let r = run_cpu1_in(c1, soc, cycles, probe, until);
    soc.core1_charging = false;
    r
}

fn run_cpu1_in(c1: &mut Cpu, soc: &mut Soc, cycles: u64, probe: (u32, [u32; 16], u32), until: Option<Wait>) -> Result<u64, String> {
    let budget = cycles.min(1 << 20);
    let mut left = budget;
    // first a block at a time, looking for the way back to where it started (a polling loop
    // goes round in well under this); then, busy, in big stretches. With cpu0 spinning on what
    // it holds, no probing and no stretch: a run that releases the hardware lock ends at the
    // `lockclr` (`Core1Bus::until`), one that clears a byte lock at the end of a short call
    // (`SPIN_CALL`: the budget holds to the instruction, so compiled code and the interpreter
    // end at the same one, and what cpu0 misses of the release is the same in both, and little).
    let mut probing = if until.is_some() { 0 } else { 512u64 };
    let mut probe = probe;
    let mut spin_looked = false;
    let mut rearms = 0u32;
    while left > 0 {
        // A run that began mid-job never gets back to where it began: when its probe has found
        // nothing, probe again from here (an idle loop comes back round to any of its pcs with
        // the same registers). Not inside a repeat or a pending pair, whose state is not in the
        // registers.
        if probing == 0 && until.is_none() && rearms < core1_rearms_for(soc) && left > 512
            && c1.rep_end == 0 && c1.pair_pending.is_none() && c1.pred_skips.is_empty() && c1.hold_irq == 0
        {
            probe = (c1.pc, c1.regs, c1.sp);
            c1.probe[..16].copy_from_slice(&c1.regs);
            c1.probe[16] = c1.sp;
            probing = 512;
            rearms += 1;
        }
        let irq = if soc.periph.any_pending() { soc.pending_irq_for(1) } else { None };
        if let Some((irq, prio)) = irq {
            if c1.irq_ready(prio) {
                let handler = soc.read32(VEC_BASE + 4 * irq as u32);
                c1.interrupt(handler, prio);
            }
        }
        if irq.is_none() && until.is_none() {
            // (FM1_C1_SPIN) a spin with nothing to do: held to the run's end
            // (one look a run, and another after a look that ran core 1 on)
            let ran = if crate::spin::on() && !spin_looked {
                let k = crate::spin::hold(c1, soc.ram.bytes(), RAM_BASE, &soc.xip, crate::XIP_BASE, left);
                spin_looked = k == 0;
                k
            } else {
                0
            };
            if ran != 0 {
                left -= ran;
                probing = probing.saturating_sub(ran);
                continue;
            }
        }
        // Probing with nothing pending for core 1, the calls below (a block each) run back to
        // back in one stretch (`Cpu::stop_pc`), which returns only where one of them ends and
        // this loop could decide otherwise: back where it started, after anything that may have
        // touched a peripheral (which alone could make an interrupt pending: time stands still
        // while core 1 runs), or with `probing` or `left` spent. The same calls, checked at the
        // same points. (Melodee 1.4.5's core 1 polls in most slices, about 22 blocks a pass; a
        // call each was 12% of a Pixel 7 Pro's time.)
        let stretch = probing > 0 && irq.is_none() && c1.jit_on && c1.stop_checks;
        let busy = if probing > 0 { 0 } else { left.min(if matches!(until, Some(Wait::Byte(_))) { SPIN_CALL } else { core1_chunk() }) };
        // (a stretch: its last call may end up to `STRETCH_ROOM` past what is left, and its ticks
        // never run out)
        let span = if stretch { probing.min(left) + fm1_core::STRETCH_ROOM as u64 } else { busy };
        let budget0 = span.max(64) + 1;
        let mut bus = Core1Bus { soc: &mut *soc, budget: budget0, until, spent: 0 };
        // (probing: the block at pc, to its last instruction or to where the probe began if that
        // lies inside it, whether it runs compiled or not)
        let chunk = if stretch || probing == 0 { span } else { c1.block_len_to(&mut bus, probe.0).max(1) as u64 };
        if stretch {
            c1.stop_pc = probe.0;
            c1.stop_io = 0;
        }
        let k = c1.run_fast(&mut bus, chunk as u32);
        c1.stop_pc = 0;
        let k = match k {
            Ok((0, _)) => {
                if let Err(e) = c1.step(&mut bus) {
                    return Err(format!("cpu1: {e:?} at pc {:#010x}", c1.pc));
                }
                1
            }
            Ok((k, _)) => k as u64,
            Err(e) => return Err(format!("cpu1: {e:?} at pc {:#010x}", c1.pc)),
        };
        // (with FM1_STRICT's costs, core 1's time is the ticks it spent, not its instructions: all
        // of them, not what they took of the budget, which stops at 0)
        let k = if c1.cost_model {
            let stall = std::mem::take(&mut bus.soc.core1_ticks);
            (bus.spent + stall).max(1)
        } else {
            k
        };
        if c1.cost_model && k > left {
            soc.core1_debt += k - left;
        }
        left = left.saturating_sub(k);
        probing = probing.saturating_sub(k);
        // (first: a wait set by the step just made is for this run to take, whatever else ends it)
        if soc.waits[1].take().is_some() {
            break; // spinning on a lock cpu0 holds: cpu0's slice is next
        }
        if soc.reset_due() {
            break; // (cpu1 wrote PR_PWR: `Core1Bus::stop_at_reset`)
        }
        if soc.cpu1_idle {
            break; // asleep (`Core1Bus::idle`)
        }
        if std::mem::take(&mut soc.periph.core1_polls) {
            break; // polling TIMER4, which stands still while core 1 runs
        }
        if c1.pc == probe.0 && c1.sp == probe.2 && c1.regs == probe.1 {
            break; // polling with nothing to do
        }
        if until.is_some_and(|w| !soc.still_waits(0, w)) {
            break; // cpu0 would get what it spins on now: back to it
        }
    }
    // (a run that used its whole budget, cut by the cap: the rest of what it was due is not run)
    if left == 0 {
        soc.core1_dropped += cycles - budget;
    }
    Ok(budget - left)
}

/// cpu1's calls while cpu0 spins on a byte lock it holds (`run_cpu1`'s `until`): how far past
/// the store that clears it cpu1 may run before cpu0 sees it (compiled code stores RAM without
/// the bus, so the store itself cannot end the run, as a `lockclr` does).
const SPIN_CALL: u64 = 64;

/// cpu0 alone ran in stretches of this many instructions until it released cpu1, and the rest
/// of the stretch it released it in was not run. The block loop stops at the release itself
/// now (`run_blocks`), so cpu0 runs alone in one stretch; the instructions it gives up stay the
/// same (to the next multiple of this), so cpu1 starts where it did.
const SOLO_CHUNK: u32 = 4096;

/// Run n instructions of cpu0 through `run0` (the block loop, or a caller's own: it returns the
/// instructions run, fewer than asked only when cpu0 released cpu1 or the chip reset, and it
/// carries out a reset that is due, even when asked for none), with cpu1 alongside once it is
/// released.
pub fn run_dual(
    cpu1: &mut Option<Cpu>,
    soc: &mut Soc,
    n: u32,
    ram_size: usize,
    jit_on: bool,
    mut run0: impl FnMut(&mut Soc, u32) -> Result<u32, String>,
) -> Result<(), String> {
    let mut done = 0;
    // (a chip reset holds core 1 again: then cpu0 alone, until it releases it once more)
    while done < n {
        let resets = soc.resets;
        done = run_dual_from(cpu1, soc, done, n, ram_size, jit_on, &mut run0)?;
        if soc.resets == resets {
            break;
        }
        *cpu1 = None;
    }
    Ok(())
}

/// `run_dual` with cpu1 on a worker thread (`par`), a slice behind cpu0. Falls back to
/// `run_dual` after a chip reset (cpu1 is held again).
pub fn run_threaded(
    cpu1: &mut Option<Cpu>,
    soc: &mut Soc,
    n: u32,
    ram_size: usize,
    jit_on: bool,
    par: &mut crate::par::Par,
    mut run0: impl FnMut(&mut Soc, u32) -> Result<u32, String>,
) -> Result<(), String> {
    let resets = soc.resets;
    let mut done = 0u32;
    let r = (|| -> Result<(), String> {
        let c1 = cpu1.as_mut().expect("cpu1");
        let slice = soc_slice(soc);
        soc.periph.room_cap = slice as u64;
        soc.cpu1_running = true;
        soc.cpu1_threaded = true;
        let mut owed = std::mem::take(&mut par.owed);
        while done < n {
            let mut k = (n - done).min(slice);
            let c0 = soc.periph.cycles;
            let ran = if soc.core_paused(0) && !soc.reset_due() {
                soc.advance(k as u64);
                if soc.reset_due() {
                    run0(soc, 0)?;
                }
                k
            } else {
                run0(soc, k)?
            };
            let dt = soc.periph.cycles - c0;
            // cpu1 still on an earlier run after a whole slice: on with cpu0, the slice owed to
            // cpu1 (`par::lag`), unless it is too far behind
            if ran >= k && par.running() && owed + dt <= crate::par::lag(slice) && soc.resets == resets && soc.waits[0].is_none() {
                owed += dt;
                done += ran;
                continue;
            }
            let dt = dt + std::mem::take(&mut owed);
            // the previous slice's cpu1 run (it went on meanwhile)
            let why = if ran < k { 3 } else if par.running() { 1 } else { 2 };
            par_result(par.finish_for(soc, why), soc)?;
            if soc.resets != resets {
                done += ran;
                return Ok(());
            }
            done += ran;
            k = k.saturating_sub(ran);
            let wait = soc.waits[0].take();
            if k > 0 {
                let Some(w) = wait else {
                    // (short of the slice with no lock to wait for: as run_dual_from)
                    done += k;
                    par.start(soc, c1, dt);
                    continue;
                };
                // cpu0 spins on a lock cpu1 holds: cpu1 gets the rest of the slice too, the clock
                // moving for cpu0's retries, which are not run (as run_dual_from's handover, but
                // on the worker, whose bus cpu1's compiled code calls, and without its early end)
                let _ = w;
                par.start(soc, c1, dt + k as u64);
                par_result(par.finish_for(soc, 4), soc)?;
                soc.waits[0].take();
                soc.advance(k as u64);
                done += k;
                if soc.reset_due() {
                    run0(soc, 0)?;
                    if soc.resets != resets {
                        return Ok(());
                    }
                }
                continue;
            }
            par.start(soc, c1, dt);
        }
        par.owed = owed;
        Ok(())
    })();
    soc.cpu1_threaded = false;
    let last = par.finish(soc);
    r?;
    par_result(last, soc)?;
    if soc.resets != resets {
        *cpu1 = None;
        if done < n {
            return run_dual(cpu1, soc, n - done, ram_size, jit_on, run0);
        }
    }
    Ok(())
}

/// A worker run's end as `run_cpu1_on` takes a fault.
fn par_result(r: Result<u64, String>, soc: &mut Soc) -> Result<u64, String> {
    match r {
        Err(e) if soc.cpu1_survives => {
            eprintln!("cpu1 stopped at {} ms: {e} (the chip's core would fault; cpu0 goes on alone)", soc.periph.ms());
            soc.cpu1_fault = Some(e);
            if soc.lock_owner == Some(1) {
                soc.lock_owner = None;
            }
            soc.waits = [None; 2];
            Ok(0)
        }
        r => r,
    }
}

/// `run_dual` from `done` instructions on, until n or a chip reset; returns the new `done`.
fn run_dual_from(
    cpu1: &mut Option<Cpu>,
    soc: &mut Soc,
    mut done: u32,
    n: u32,
    ram_size: usize,
    jit_on: bool,
    run0: &mut impl FnMut(&mut Soc, u32) -> Result<u32, String>,
) -> Result<u32, String> {
    let resets = soc.resets;
    soc.cpu1_running = cpu1.is_some();
    while cpu1.is_none() {
        *cpu1 = released_cpu1(soc, ram_size).map(|mut c| {
            c.jit_on = jit_on;
            // (FM1_STRICT costs core 1's instructions as core 0's)
            c.cost_model = soc.xip_cache.is_some();
            // a warm list recorded for the machine: core 1's too
            c.warm_record(soc.warm_rec);
            c
        });
        if cpu1.is_some() || done >= n {
            break;
        }
        let k = n - done;
        soc.periph.room_cap = k as u64;
        let ran = run0(soc, k)?;
        if soc.resets != resets {
            return Ok(done + ran);
        }
        done = if ran < k { (done + ran).div_ceil(SOLO_CHUNK).saturating_mul(SOLO_CHUNK).min(n) } else { n };
    }
    let Some(c1) = cpu1.as_mut() else { return Ok(done) };
    let slice = soc_slice(soc);
    soc.periph.room_cap = slice as u64;
    soc.cpu1_running = true;
    while done < n {
        // a slice of cpu0, then cpu1 for the cycles it took. cpu0 stops short of the slice where
        // it finds a lock core 1 holds (`Soc::waits`): cpu1 gets its cycles, then runs on while
        // it holds the lock (to the slice's end at most), the clock moving for cpu0's retries,
        // which are not run (the chip's cpu0 spins there, its interrupts disabled: the SDK's
        // critical sections); then cpu0 goes on with the rest of the slice. The slice's cycles
        // and instructions stay what they are, retries counted as instructions.
        let mut k = (n - done).min(slice);
        while k > 0 {
            let c0 = soc.periph.cycles;
            let ran = if soc.core_paused(0) && !soc.reset_due() {
                soc.advance(k as u64); // held by cpu1 (C0_CON bit 2): time runs on
                if soc.reset_due() {
                    run0(soc, 0)?; // (a reset is cpu0's to carry out, held or not)
                }
                k
            } else {
                // A round of cpu0's that the slice cut short: may its skip go past the slice?
                // (`LoopSkip`.) Only before a whole slice (what is left of one after a lock's
                // hand-over gives core 1 less than a round's cycles: its run then ends in the
                // middle of one), and only where a probe may follow at once: the look steps core
                // 1 through a round, and one that no skip past the slice follows is paid for
                // nothing, so the next waits, twice as long each time.
                let beyond = n - done - k;
                let ls = &soc.loop_skip;
                let look = beyond > 0 && k == SLICE && ls.cut && ls.enabled && ls.credit > 0 && c0 >= ls.next_try && c0 >= ls.c1_next
                    && !soc.periph.any_pending() && soc.periph.next_due >= c0 + PROBE_MIN as u64;
                if look {
                    core1_quiet(c1, soc, beyond);
                }
                let ran = run0(soc, k);
                let ls = &mut soc.loop_skip;
                ls.beyond = 0;
                if look && ls.passed.is_some() {
                    ls.c1_backoff = 0;
                } else if look {
                    ls.c1_backoff = (ls.c1_backoff * 2).clamp(1 << 13, 1 << 22);
                    ls.c1_next = c0 + ls.c1_backoff;
                }
                ran?
            };
            if soc.resets != resets {
                // (a skip past the slice whose last slice the chip reset in: core 1 is held again,
                // and what was kept for its run is not for the one after its next release)
                soc.loop_skip.passed = None;
                return Ok(done + ran);
            }
            done += ran;
            // core 1 for the slice's cycles: the last slice's, where a skip passed some, whose
            // runs of core 1 (its round each time) count as run; and what is left of the slice
            // is that last slice's
            let from = match soc.loop_skip.passed.take() {
                Some((from, before, left)) => {
                    c1.insn_count += before as u64 * soc.loop_skip.c1_round as u64;
                    k = left;
                    from
                }
                None => {
                    k = k.saturating_sub(ran);
                    c0
                }
            };
            let dt = soc.periph.cycles - from;
            run_cpu1_on(c1, soc, dt, None)?;
            // (a denial at the slice's last instruction: taken, and the next slice's try sets it again or not)
            let wait = soc.waits[0].take();
            if k == 0 {
                break;
            }
            // (short of the slice with no lock to wait for: a latched release, see run_blocks;
            // the rest of the slice is forfeited)
            let Some(w) = wait else {
                done += k;
                break;
            };
            let mut spun = if soc.still_waits(0, w) { run_cpu1_on(c1, soc, k as u64, Some(w))? } else { 0 };
            if soc.still_waits(0, w) {
                spun = k as u64; // core 1 stopped still holding it (asleep, polling, a lock of its own): the rest of the slice would spin too
            }
            if spun > 0 {
                soc.advance(spun);
                done += spun as u32;
                k -= spun as u32;
                if soc.reset_due() {
                    run0(soc, 0)?; // (as held: a reset is cpu0's to carry out)
                    if soc.resets != resets {
                        return Ok(done);
                    }
                }
            }
        }
    }
    Ok(done)
}

/// `run_cpu1` for `run_dual`: a fault on core 1 halts the machine, unless the core survives
/// (`Soc::cpu1_survives`): then it stops alone, as the chip's core 1 faults there and stops, and
/// cpu0 goes on (a firmware built for a core 1 that fails falls back to one core: felucca-bsp's
/// cpu2_fallback), and the hardware lock it held is released (cpu0 would spin on `lockset` for
/// ever, nothing to hand the machine to).
fn run_cpu1_on(c1: &mut Cpu, soc: &mut Soc, cycles: u64, until: Option<Wait>) -> Result<u64, String> {
    match run_cpu1(c1, soc, cycles, until) {
        Ok(k) => Ok(k),
        Err(e) if soc.cpu1_survives => {
            eprintln!("cpu1 stopped at {} ms: {e} (the chip's core would fault; cpu0 goes on alone)", soc.periph.ms());
            soc.cpu1_fault = Some(e);
            if soc.lock_owner == Some(1) {
                soc.lock_owner = None;
            }
            soc.waits = [None; 2];
            Ok(0)
        }
        Err(e) => Err(e),
    }
}

/// The FM-1's RAM: 1 MiB from `RAM_BASE`.
pub const RAM_SIZE: usize = 1 << 20;
/// A flash sector: what a save holds of the chip, and what `Machine::changed_sectors` compares.
pub const SECTOR: usize = 4096;
/// Where the boot parameters go (r0 at cpu0's entry): near the top of the FM-1's RAM, so what the
/// CRT reads through them stays inside memory.
pub const BOOT_PARAMS: u32 = RAM_BASE + 0x7fc00;

/// How a machine is set up: what a front end chooses, from its command line, its page or its host.
/// None of it is read from the environment here: a front end that has a variable for one of these
/// reads it itself.
#[derive(Clone, Debug)]
pub struct Options {
    /// The CPU clock in MHz (the chip's nominal 240): the timers count its cycles.
    pub mhz: u64,
    /// RAM in bytes (`RAM_SIZE` on an FM-1).
    pub ram_size: usize,
    /// Hot code runs compiled, on cpu0 and on cpu1 once it is released (`run_dual`).
    pub jit: bool,
    /// A firmware waiting on a timer costs nothing to emulate (`Periph::skip_idle`).
    pub skip_idle: bool,
    /// cpu0 starts in user mode, as the SPL hands it over (fm1-core's `Cpu::user`); off: in supervisor
    /// mode, the old single stack.
    pub user: bool,
    /// As an FM-1 is timed (fm1-live's FM1_STRICT): each instruction its measured cost (fm1_core's
    /// op_cost8) on a clock in eighths of a cycle (the HW units' jobs too), the flash cache, misaligned
    /// RAM accesses fault; the interpreter only, and no loop skip (it counts instructions).
    pub strict: bool,
    /// The LCD's transfers take their time at the SPI clock, as on an FM-1 (`Soc::lcd_timed`).
    pub lcd_timed: bool,
    /// Which part the FM-1's flash is.
    pub flash_part: FlashPart,
    /// A fault on core 1 stops that core alone and cpu0 goes on (`Soc::cpu1_survives`).
    pub cpu1_survives: bool,
    /// A flaky core 1 (flaky.rs): the chance that one of its RAM loads misreads, and its generator's seed.
    pub flaky_core1: Option<(f64, u64)>,
    /// A package boot gives the SFC the chip key, and SFCENC as the loader leaves it (`Soc::sfc_boot`):
    /// what the chip holds below the plain window then shows decrypted through XIP. fm1-live boots
    /// so; the page, the plugin and fm1-emu boot without, and their window shows the chip as stored.
    /// That is how each front end has it today, not a design: the switch keeps each as it is.
    pub sfc: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options {
            mhz: 240,
            ram_size: RAM_SIZE,
            jit: false,
            skip_idle: true,
            user: true,
            strict: false,
            lcd_timed: false,
            flash_part: FlashPart::P25q80,
            cpu1_survives: false,
            flaky_core1: None,
            sfc: false,
        }
    }
}

/// An FM-1 as a front end runs it: the cores and the SoC, and what booting, running, halting and
/// saving the flash keep between calls. fm1-live, the page, the plugin and fm1-emu each had these
/// written out; here they are once, and a front end keeps around it only what is its own.
pub struct Machine {
    pub cpu: Cpu,
    /// The second core, from when cpu0 releases it (`run_dual`).
    pub cpu1: Option<Cpu>,
    pub soc: Soc,
    /// The package's USR area (the firmware's patch bank), if it has one, and how its board's stock
    /// firmware lays the bank out in it (`load_syx`).
    pub usr: Option<usize>,
    pub usr_layout: UsrLayout,
    /// a tick already spent on cpu0's next instruction (`run_blocks`)
    pub pending_tick: bool,
    /// why it halted, once it has
    halt: Option<String>,
    /// the flash chip as booted: what `changed_sectors` compares it with
    flash0: Vec<u8>,
    /// FM1_THREADED_CORE1: cpu1's worker thread
    pub par: Option<crate::par::Par>,
    /// the worker did not pay (`Par::unprofitable`): cpu1 runs on this thread again
    pub par_off: bool,
    /// the chip resets count when cpu1's compiled code was last dropped for the worker (a reset
    /// makes a new cpu1, which compiles for `Core1Bus` until the worker takes it)
    pub par_resets: Option<u32>,
}

impl Machine {
    /// The chip and cpu0 as every boot starts them: the image in the XIP window, cpu0 at `entry`
    /// with r0 at an empty boot-parameter pair.
    fn start(xip: Vec<u8>, entry: u32, o: &Options) -> (Cpu, Soc) {
        let mut soc = Soc::new(o.ram_size, xip);
        // (before the boot: the board sets the flash chip's id from it)
        soc.set_flash_part(o.flash_part);
        soc.periph.cycle_ticks = if o.strict { 8 } else { 1 };
        soc.periph.hz = o.mhz * 1_000_000 * soc.periph.cycle_ticks;
        soc.strict_align = o.strict;
        soc.lcd_timed = o.lcd_timed;
        if o.strict {
            soc.loop_skip.enabled = false;
            soc.xip_cache = Some(XipCache::default());
        }
        soc.periph.skip_idle = o.skip_idle;
        soc.loop_skip.free = wait_idle(&soc.xip);
        soc.flaky_core1 = o.flaky_core1.map(|(rate, seed)| FlakyCore1::new(rate, seed));
        soc.cpu1_survives = o.cpu1_survives;
        let mut cpu = Cpu::new(entry);
        // (cpu1 follows cpu0's setting: run_dual)
        cpu.jit_on = o.jit && !o.strict;
        cpu.cost_model = o.strict;
        cpu.user = o.user;
        // The SPL enters the app with r0 -> its boot-parameter struct, whose first word points at a
        // chip-info block (the stock app's boot_hwinfo_save copies both): an all-zero pair, until a
        // package's boot writes the real ones there (`stock_boot`).
        soc.write32(BOOT_PARAMS, BOOT_PARAMS + 0x40);
        cpu.regs[0] = BOOT_PARAMS;
        (cpu, soc)
    }

    fn booted(cpu: Cpu, soc: Soc, usr: Option<usize>, usr_layout: UsrLayout) -> Machine {
        let flash0 = soc.flash.mem.clone();
        Machine { cpu, cpu1: None, soc, usr, usr_layout, pending_tick: false, halt: None, flash0, par: None, par_off: false, par_resets: None }
    }

    /// A bare image mapped at the XIP base and entered at `entry`: a blank flash chip, no board
    /// but the FM-1's, r0 at the empty boot parameters.
    pub fn from_image(xip: Vec<u8>, entry: u32, o: &Options) -> Machine {
        let (cpu, soc) = Self::start(xip, entry, o);
        Self::booted(cpu, soc, None, UsrLayout::FM1)
    }

    /// A firmware from its update package (`stock_from_package`: its XIP window, its flash chip, its
    /// board), with a DX7 bank for its patch area if one is given. Err: not a package, or not a bank.
    pub fn from_package(pkg: &[u8], syx: Option<&[u8]>, o: &Options) -> Result<Machine, String> {
        Ok(Self::from_stock(stock_from_package(pkg, syx)?, o))
    }

    /// The same from a package already unpacked: its board and flash chip, the SPL's boot parameters
    /// (`stock_boot`) and, with `Options::sfc`, the SFC as the loader leaves it.
    pub fn from_stock(st: Stock, o: &Options) -> Machine {
        let (mut cpu, mut soc) = Self::start(st.xip, st.entry, o);
        cpu.regs[0] = stock_boot(&mut soc, &st.flash, BOOT_PARAMS, st.board);
        if o.sfc {
            soc.sfc_boot(st.key, st.app_end);
        }
        Self::booted(cpu, soc, st.usr, st.usr_layout)
    }

    /// Run n instructions of cpu0 in blocks (`run_blocks`), and cpu1 alongside once the firmware
    /// releases it (`run_dual`). An error is why the machine halted, for good: an instruction the
    /// emulator cannot run, and where. It is kept (`halted`), and a halted machine runs no more:
    /// it gives the same error again.
    #[inline]
    pub fn run(&mut self, n: u32) -> Result<(), String> {
        if let Some(why) = &self.halt {
            return Err(why.clone());
        }
        let jit = self.cpu.jit_on;
        // (cpu1's compiled code counts its helper calls when cpu0's does: `Cpu::profile`)
        if let Some(c1) = self.cpu1.as_mut() {
            c1.profile = self.cpu.profile;
        }
        let Machine { cpu, cpu1, soc, pending_tick, par, par_off, par_resets, .. } = self;
        let ram_size = soc.ram.len();
        if par.as_mut().is_some_and(|p| p.unprofitable()) {
            *par = None;
            *par_off = true;
            // (its compiled code calls the worker's bus)
            if let Some(c1) = cpu1.as_mut() {
                c1.drop_jit();
            }
        }
        // (on probation first: cpu1 runs here until it has shown how often it would need the
        // main thread; a core 1 that polls peripherals stays here for good)
        // (once on, it stays on: the worker's requests count as cpu1's I/O too)
        let threaded = crate::par::enabled() && !*par_off && cpu1.is_some()
            && (par.is_some() || (soc.core1_runs >= 50_000 && soc.core1_io * 4 < soc.core1_runs)) && soc.flaky_core1.is_none() && !cpu.cost_model
            && soc.xip_cache.is_none();
        let ran = if threaded {
            if *par_resets != Some(soc.resets) {
                // (compiled code calls the bus it was compiled for: cpu1's so far is Core1Bus's)
                if let Some(c1) = cpu1.as_mut() {
                    c1.drop_jit();
                }
                *par_resets = Some(soc.resets);
            }
            let par = par.get_or_insert_with(crate::par::Par::new);
            run_threaded(cpu1, soc, n, ram_size, jit, par, |soc, k| run_blocks(cpu, soc, k, pending_tick))
        } else {
            run_dual(cpu1, soc, n, ram_size, jit, |soc, k| run_blocks(cpu, soc, k, pending_tick))
        };
        if let Err(why) = &ran {
            self.halt = Some(why.clone());
        }
        ran
    }

    /// (for a front end's log) How the main thread has waited for core 1's worker so far
    /// (`Par::waits`): waits, spin turns, yields, and the time of every 31st wait in ns.
    pub fn core1_waits(&self) -> [u64; 4] {
        self.par.as_ref().map_or([0; 4], |p| p.waits)
    }

    /// (for a front end's log) What makes a run slow that the guest did not ask for:
    /// bodies compiled, the ns that took, times a core's compiled code was all dropped (all three
    /// of every machine in the process: `fm1_core::jit_compile_stats`), and this machine's count
    /// of writes to RAM words marked as code (each drops all compiled code of both cores); then
    /// blocks built, the ns that took and the instructions decoded (`fm1_core::block_build_stats`).
    pub fn jit_churn(&self) -> [u64; 7] {
        let (c, b) = (fm1_core::jit_compile_stats(), fm1_core::block_build_stats());
        [c[0], c[1], c[2], self.soc.ram.code_writes, b[0], b[1], b[2]]
    }

    /// Record a warm list (`fm1_core::warm`) from now on, both cores (core 1 from its
    /// release), or stop and drop what was recorded.
    pub fn warm_record(&mut self, on: bool) {
        self.soc.warm_rec = on;
        self.cpu.warm_record(on);
        if let Some(c1) = self.cpu1.as_mut() {
            c1.warm_record(on);
        }
    }

    /// What both cores recorded since the last call.
    pub fn warm_take(&mut self) -> Vec<fm1_core::warm::Entry> {
        let mut v = self.cpu.warm_take();
        if let Some(c1) = self.cpu1.as_mut() {
            v.extend(c1.warm_take());
        }
        v
    }

    /// Build and compile ahead what a warm list holds (`Cpu::warm_apply`), between runs:
    /// core 0 for the SoC; core 1 for the bus its next run will use, the worker's if the worker
    /// runs it (and the chip has not been reset since: `run` drops core 1's code then), else
    /// `Core1Bus`. The second result names that bus.
    pub fn warm_apply(&mut self, list: &[fm1_core::warm::Entry]) -> (fm1_core::warm::Stats, &'static str) {
        let mut st = self.cpu.warm_apply::<Soc, Soc>(&mut self.soc, list);
        let mut on = "none";
        if let Some(c1) = self.cpu1.as_mut() {
            let worker = self.par.is_some() && !self.par_off && self.par_resets == Some(self.soc.resets);
            let s1 = if worker {
                on = "worker";
                crate::par::warm_core1(c1, &mut self.soc, list)
            } else {
                on = "Core1Bus";
                let mut bus = Core1Bus { soc: &mut self.soc, budget: 1 << 20, until: None, spent: 0 };
                c1.warm_apply::<Core1Bus<'_>, Core1Bus<'_>>(&mut bus, list)
            };
            st.add(&s1);
        }
        (st, on)
    }

    /// Why the machine halted, if it has.
    pub fn halted(&self) -> Option<&str> {
        self.halt.as_deref()
    }

    /// Halt the machine from outside, with why: a front end that caught a failure of its own around
    /// `run` (the plugin, a panic). The first reason stays.
    pub fn halt(&mut self, why: String) {
        self.halt.get_or_insert(why);
    }

    /// The flash chip as booted (the package's, with what the boot laid on it).
    pub fn flash_base(&self) -> &[u8] {
        &self.flash0
    }

    /// The sectors of the flash chip that differ from the booted one, each with its flash offset: what
    /// the firmware wrote (its patches, its settings) and what was put over the boot (`restore_sectors`,
    /// `load_syx`). What a save keeps.
    pub fn changed_sectors(&self) -> Vec<(u32, Vec<u8>)> {
        let (now, then) = (&self.soc.flash.mem, &self.flash0);
        (0..now.len().min(then.len()) / SECTOR)
            .filter(|s| now[s * SECTOR..(s + 1) * SECTOR] != then[s * SECTOR..(s + 1) * SECTOR])
            .map(|s| ((s * SECTOR) as u32, now[s * SECTOR..(s + 1) * SECTOR].to_vec()))
            .collect()
    }

    /// Saved sectors (a run's `changed_sectors`) over the flash: each replaces its whole sector on
    /// the chip and, as the firmware's own erases and programs do, in the XIP window
    /// (`Soc::restore_sector`). The base stays the booted chip. All or nothing: with an offset that
    /// is no sector's, a length that is not a sector's or a sector given twice, nothing is written.
    pub fn restore_sectors(&mut self, sectors: &[(u32, &[u8])]) -> Result<(), String> {
        let mut seen = [false; FLASH_SIZE / SECTOR];
        for &(at, data) in sectors {
            let at = at as usize;
            if at >= FLASH_SIZE || at & (SECTOR - 1) != 0 || data.len() != SECTOR {
                return Err("invalid flash sector offset or length".into());
            }
            if std::mem::replace(&mut seen[at / SECTOR], true) {
                return Err("duplicate flash sector".into());
            }
        }
        for &(at, data) in sectors {
            self.soc.restore_sector(at as usize, data);
        }
        Ok(())
    }

    /// A DX7 32-voice bank into the package's patch area (slots 1-32), over the flash as it is now
    /// (restored sectors too). Only the sectors it changes are written, as `restore_sectors` writes
    /// them: the window keeps the installed code elsewhere, the base stays the booted chip, and the
    /// bank is among the changed sectors. Err: this package has no patch area, or the bank is not
    /// one; nothing is written then.
    pub fn load_syx(&mut self, bank: &[u8]) -> Result<(), String> {
        let usr = self.usr.ok_or("this firmware has no patch area")?;
        let mut flash = self.soc.flash.mem.clone();
        fwsc::usr_load_syx(&mut flash, usr, self.usr_layout, bank, 0)?;
        for at in (0..flash.len()).step_by(SECTOR) {
            if flash[at..at + SECTOR] != self.soc.flash.mem[at..at + SECTOR] {
                self.soc.restore_sector(at, &flash[at..at + SECTOR]);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flaky::{FlakyCore1, MISREAD_BIT};
    use crate::periph::Action;
    use crate::{CPU_HZ, XIP_BASE};

    // Polling loops in XIP code; r1 points 544 bytes past the word the loop polls.
    /// `d5 ec 10 2e` r2 = [r1+-544]
    const LOAD: [u8; 4] = [0xd5, 0xec, 0x10, 0x2e];
    /// `d7 ec 51 38` [r5+-128] = r3
    const STORE: [u8; 4] = [0xd7, 0xec, 0x51, 0x38];
    /// `61 ff 20 20 oo oo` if ((r2 & 0x20) != 0) goto back to 0 (from `len` bytes in)
    fn while_set(len: u32) -> [u8; 6] {
        let o = (-((len + 6) as i32) / 2) as u16;
        [0x61, 0xff, 0x20, 0x20, o as u8, (o >> 8) as u8]
    }
    /// PA5: key 5 (row 1, column 0) pulls it low while down
    const KEY: u8 = 5;
    const PA_IN: u32 = 0x50004;

    fn machine(code: &[u8], regs: &[(usize, u32)], skip: bool) -> (Cpu, Soc) {
        let mut xip = code.to_vec();
        xip.resize(code.len() + 256, 0);
        let mut soc = Soc::new(1 << 20, xip);
        soc.loop_skip.enabled = skip;
        // every column of the key matrix selected: 16 zeros into the shift registers (SRCLK, PA3),
        // latched (RCLK, PA1)
        for _ in 0..16 {
            soc.write32(0x50000, 0);
            soc.write32(0x50000, 8);
        }
        soc.write32(0x50000, 0);
        soc.write32(0x50000, 2);
        let mut cpu = Cpu::new(XIP_BASE);
        for &(r, v) in regs {
            cpu.regs[r] = v;
        }
        (cpu, soc)
    }

    /// The same machine with the loop skip and without, run in odd chunks with keys going down and
    /// up at the given cycles: equal after every chunk (core, clock, the polled-at RAM word).
    fn run_both(code: &[u8], regs: &[(usize, u32)], keys: &[(u64, bool)], total: u32) -> (Cpu, Soc) {
        let (mut a, mut sa) = machine(code, regs, true);
        let (mut b, mut sb) = machine(code, regs, false);
        for &(at, down) in keys {
            sa.periph.script.push_back((at, Action::Key { id: KEY, down }));
            sb.periph.script.push_back((at, Action::Key { id: KEY, down }));
        }
        let (mut ta, mut tb) = (false, false);
        let mut done = 0;
        let mut seen = std::collections::BTreeSet::new();
        while done < total {
            let n = 7919.min(total - done);
            assert_eq!(run_blocks(&mut a, &mut sa, n, &mut ta), Ok(n));
            assert_eq!(run_blocks(&mut b, &mut sb, n, &mut tb), Ok(n));
            done += n;
            assert_eq!((a.pc, a.regs, a.insn_count, ta), (b.pc, b.regs, b.insn_count, tb), "after {done}");
            assert_eq!(sa.periph.cycles, sb.periph.cycles, "after {done}");
            assert_eq!(sa.ram.read32(0x1000), sb.ram.read32(0x1000), "after {done}");
            assert_eq!(sa.p33.snap(), sb.p33.snap(), "after {done}");
            seen.insert(a.pc);
        }
        assert_eq!(sb.loop_skip.probes, 0);
        if !keys.is_empty() {
            assert!(seen.len() >= 4, "both loops seen at chunk ends: {seen:x?}");
        }
        (a, sa)
    }

    #[test]
    fn code_outside_the_pc_limits_raises_the_exception() {
        // the PC limits as Dinghy's fm1_guard_enable sets them, around code that is not in them
        // (harbor's probes from RAM on an FM-1, 2026-10-24): DBG_MSG bit 12 and the exception pend.
        // Both windows start at 0..0x07FFFFFF (pi32v2-isa hw/fm1-2026-11-15-excprobe, group 6), so
        // code keeps running between the writes of window 0 and window 1, as felucca-bsp's
        // fm1_guard_enable needs (FM1 Audio Router and DUB-BOX run from RAM through that gap)
        let code = [0x20u8, 0x00].repeat(32); // csync x 32
        let (mut cpu, mut soc) = machine(&code, &[], false);
        assert_eq!(soc.pc_windows(), Some([(0, 0x07ff_ffff); 2]));
        soc.write32(0x1eef100, 0xf << 4); // IRQ 1 enabled, priority 7 (as fm1_irq.h)
        soc.write32(0x1eee384, XIP_BASE + 0x1000); // window 0 (low, high): past the code
        soc.write32(0x1eee380, XIP_BASE + 0x2000);
        let mut t = false;
        run_blocks(&mut cpu, &mut soc, 4, &mut t).unwrap();
        assert_eq!(soc.dbg_cause, 0, "window 1 as at power-on holds the code");
        soc.write32(0x1eee38c, RAM_BASE); // window 1: RAM
        soc.write32(0x1eee388, RAM_BASE + 0xfff);
        run_blocks(&mut cpu, &mut soc, 8, &mut t).unwrap();
        assert_ne!(soc.read32(0x1eee244) & 1 << 12, 0);
        assert!(soc.periph.exc_pending);
        soc.write32(0x1eee248, 1 << 12); // DBG_MSG_CLR
        assert_eq!(soc.read32(0x1eee244) & 1 << 12, 0);
        // the code inside window 0: nothing
        let (mut cpu, mut soc) = machine(&code, &[], false);
        soc.write32(0x1eee384, XIP_BASE);
        soc.write32(0x1eee380, XIP_BASE + 0xfff);
        run_blocks(&mut cpu, &mut soc, 8, &mut t).unwrap();
        assert!(!soc.periph.exc_pending);
        assert_eq!(soc.dbg_cause, 0);
    }

    #[test]
    fn the_exception_is_dropped_when_irq_1_is_not_enabled() {
        // a guard that trips in a firmware without the exception's handler: the cause is kept, but
        // nothing stays pending for good (no loop skip or idle skip ever again)
        let (_, mut soc) = machine(&[0x20, 0x00], &[], false);
        soc.write32(0x1eee340, 3 << 4); // DBG_EN: AXI read / write invalid
        soc.read32(0x100);
        assert!(!soc.periph.exc_pending);
        assert!(!soc.periph.any_pending());
        assert_ne!(soc.read32(0x1eee244) & 1 << 4, 0);
    }

    #[test]
    fn emu_msg_reads_its_causes_and_a_write_clears_them() {
        // fm1_irq.h's init writes all ones: that clears, and is not read back
        let (_, mut soc) = machine(&[0x20, 0x00], &[], false);
        soc.write32(0x1eef0d4, 0xffff_ffff);
        assert_eq!(soc.read32(0x1eef0d4), 0);
        soc.strict_align = true;
        soc.read32(RAM_BASE + 2); // misaligned: bit 0
        assert_eq!(soc.read32(0x1eef0d4), 1);
        soc.write32(0x1eef0d4, 2); // another bit: bit 0 stays
        assert_eq!(soc.read32(0x1eef0d4), 1);
        soc.write32(0x1eef0d4, 1);
        assert_eq!(soc.read32(0x1eef0d4), 0);
        // DBG_MSG: a console word written there is not read back as causes
        soc.write32(0x1eee244, 0x4142_4344);
        assert_eq!(soc.read32(0x1eee244), 0);
    }

    #[test]
    fn a_word_an_fm1_traps_on_raises_the_illegal_instruction_exception() {
        // `00 e8 01 1e` (pi32v2-isa hw/fm1-2026-11-15-excprobe, group 14), then csync: EMU_MSG bit 1, the
        // CPU exception pending where the firmware has it enabled, and the run goes on (the
        // emulator halted on the word, having no class for it; before that it branched on it)
        let code = [[0x00u8, 0xe8, 0x01, 0x1e].as_slice(), &[0x20, 0x00].repeat(8)].concat();
        for (enabled, jit) in [(true, false), (true, true), (false, false)] {
            let (mut cpu, mut soc) = machine(&code, &[], false);
            cpu.jit_on = jit;
            if enabled {
                soc.write32(0x1eef100, 0xf << 4); // IRQ 1 enabled, priority 7 (as fm1_irq.h)
            }
            let mut t = false;
            run_blocks(&mut cpu, &mut soc, 1, &mut t).unwrap();
            assert_eq!((soc.read32(0x1eef0d4), soc.periph.exc_pending), (2, enabled), "enabled {enabled}, jit {jit}");
            if !enabled {
                assert_eq!(cpu.pc, XIP_BASE + 4);
                run_blocks(&mut cpu, &mut soc, 3, &mut t).unwrap();
                assert_eq!(cpu.pc, XIP_BASE + 10, "the run goes on");
            }
            soc.write32(0x1eef0d4, 2);
            assert_eq!(soc.read32(0x1eef0d4), 0);
        }
    }

    #[test]
    fn llvm_trap_reports_an_illegal_instruction() {
        // btbclr, goto -2. As for the other illegal words we model the cause, not the
        // chip's delay before exception entry (pi32v2-isa hw/fm1-2026-10-24-app2).
        for enabled in [false, true] {
            for jit in [false, true] {
                let (mut cpu, mut soc) = machine(&[0x23, 0x00, 0xf7, 0x9f], &[], false);
                cpu.jit_on = jit;
                if enabled {
                    soc.write32(0x1eef100, 0xf << 4); // IRQ 1 enabled, priority 7
                }
                let mut t = false;
                run_blocks(&mut cpu, &mut soc, 1, &mut t).unwrap();
                assert_eq!((soc.read32(0x1eef0d4), soc.periph.exc_pending), (2, enabled), "enabled {enabled}, jit {jit}");
                if !enabled {
                    run_blocks(&mut cpu, &mut soc, 128, &mut t).unwrap();
                    assert_eq!(cpu.pc, XIP_BASE + 2);
                }
            }
        }
    }

    #[test]
    fn misaligned_words_move_the_aligned_down_word() {
        // an FM-1 (pi32v2-isa hw/fm1-2026-11-15-excprobe, group 1): a misaligned word load gives the aligned-down word, a misaligned
        // word store writes the whole word there; a halfword load at +1 the aligned-down halfword
        let (_, mut soc) = machine(&[0x20, 0x00], &[], false);
        soc.strict_align = true;
        soc.write32(RAM_BASE + 0x100, 0x1122_3344);
        soc.write32(RAM_BASE + 0x104, 0x5566_7788);
        assert_eq!(soc.read32(RAM_BASE + 0x103), 0x1122_3344);
        assert_eq!(soc.read16(RAM_BASE + 0x101), 0x3344);
        soc.write32(RAM_BASE + 0x106, 0xa1b2_c3d4);
        assert_eq!((soc.read32(RAM_BASE + 0x100), soc.read32(RAM_BASE + 0x104)), (0x1122_3344, 0xa1b2_c3d4));
        assert_eq!(soc.emu_cause, 1);
        // RAM's last word as well
        let end = RAM_BASE + soc.ram.len() as u32 - 4;
        soc.write32(end, 0x1122_3344);
        assert_eq!(soc.read32(end + 1), 0x1122_3344);
        soc.write32(end + 3, 0x5566_7788);
        assert_eq!(soc.read32(end), 0x5566_7788);
    }

    /// Both PC limit windows to `lo..=hi`
    fn pc_limits(soc: &mut Soc, lo: u32, hi: u32) {
        for high in [0x1eee380, 0x1eee388] {
            soc.write32(high + 4, lo);
            soc.write32(high, hi);
        }
    }

    #[test]
    fn a_chip_reset_clears_the_guards() {
        // after a watchdog or PR_PWR reset the PC limits and the causes are as at power-on: a boot
        // into code outside the old windows takes no exception
        let code = [0x20u8, 0x00].repeat(32);
        let (mut cpu, mut soc) = machine(&code, &[], false);
        soc.write32(0x1eef100, 0xf << 4);
        let mut t = false;
        run_blocks(&mut cpu, &mut soc, 1, &mut t).unwrap(); // (the boot state taken)
        pc_limits(&mut soc, XIP_BASE + 0x1000, XIP_BASE + 0x2000);
        run_blocks(&mut cpu, &mut soc, 8, &mut t).unwrap();
        assert!(cpu.pc_win.is_some() && soc.dbg_cause != 0);
        soc.emu_cause = 1;
        soc.reset_req = Some(crate::p33::P33::RST_SOFT);
        run_blocks(&mut cpu, &mut soc, 8, &mut t).unwrap();
        assert_eq!(soc.resets, 1);
        assert_eq!((soc.dbg_cause, soc.emu_cause, soc.periph.exc_pending), (0, 0, false));
        assert!(cpu.pc_win.is_none() && soc.pc_windows() == Some([(0, 0x07ff_ffff); 2]));
        run_blocks(&mut cpu, &mut soc, 8, &mut t).unwrap();
        assert_eq!(soc.dbg_cause, 0, "the boot runs outside the old windows: no exception");
    }

    #[test]
    fn the_reference_loop_has_the_pc_limits_and_takes_the_exception_once() {
        // `cpu0_between` / `cpu0_step` (fm1-live's FM1_NO_BLOCKS): the PC limits apply at every
        // instruction, and the exception is taken once (a handler that returns is not re-entered)
        let mut code = [0x20u8, 0x00].repeat(32); // csync x 32
        code.resize(0x100, 0);
        code[0x80..0x82].copy_from_slice(&[0x20, 0x00]); // the handler: csync ...
        let (mut cpu, mut soc) = machine(&code, &[], false);
        soc.write32(0x1eef100, 0xf << 4);
        soc.write32(VEC_BASE + 4, XIP_BASE + 0x80);
        pc_limits(&mut soc, XIP_BASE + 0x80, XIP_BASE + 0xff); // the handler only
        cpu.ie = true;
        cpu.sreg_store[0] |= 0x100;
        let mut taken = 0;
        for _ in 0..6 {
            cpu0_between(&mut cpu, &mut soc);
            if cpu.pc == XIP_BASE + 0x80 {
                taken += 1;
                break;
            }
            cpu0_step(&mut cpu, &mut soc).unwrap();
        }
        assert_eq!(taken, 1, "the exception after the first instruction outside the limits");
        assert_ne!(soc.dbg_cause & 1 << 12, 0);
        assert!(!soc.periph.exc_pending, "taken once");
    }

    #[test]
    fn the_pc_limits_trip_once_until_dbg_con_bit_18() {
        // an FM-1 (pi32v2-isa hw/fm1-2026-11-15-excprobe, groups 6 and 8 to 11): after a trip, code outside the limits sets DBG_MSG bit 12 again but
        // raises nothing until DBG_CON bit 18 is written (it reads back 0)
        let code = [0x20u8, 0x00].repeat(32); // csync x 32
        let (mut cpu, mut soc) = machine(&code, &[], false);
        soc.write32(0x1eef100, 0xf << 4);
        pc_limits(&mut soc, XIP_BASE + 0x1000, XIP_BASE + 0x2000);
        let mut t = false;
        run_blocks(&mut cpu, &mut soc, 8, &mut t).unwrap();
        assert!(soc.periph.exc_pending, "the first trip");
        // (the code inside the windows for a while, then the limits narrowed again)
        let trip_again = |cpu: &mut fm1_core::Cpu, soc: &mut Soc| {
            (soc.periph.exc_pending, soc.dbg_cause) = (false, 0);
            cpu.pc = XIP_BASE;
            soc.write32(0x1eee384, XIP_BASE);
            let mut t = false;
            run_blocks(cpu, soc, 4, &mut t).unwrap();
            cpu.pc = XIP_BASE;
            soc.write32(0x1eee384, XIP_BASE + 0x1000);
            run_blocks(cpu, soc, 4, &mut t).unwrap();
            (soc.periph.exc_pending, soc.dbg_cause & 1 << 12 != 0)
        };
        assert_eq!(trip_again(&mut cpu, &mut soc), (false, true), "spent: the cause only");
        soc.write32(0x1eee344, 1 << 17);
        assert_eq!(trip_again(&mut cpu, &mut soc), (false, true), "bit 17 alone does not re-arm");
        soc.write32(0x1eee344, 1 << 18);
        assert_eq!(soc.read32(0x1eee344), 0, "bit 18 reads back 0");
        assert_eq!(trip_again(&mut cpu, &mut soc), (true, true), "re-armed");
    }

    #[test]
    fn null_page_access_raises_the_exception_once_armed() {
        let (_, mut soc) = machine(&[0x20, 0x00], &[], false);
        soc.write32(0x1eef100, 0xf << 4); // IRQ 1 enabled
        soc.read32(0x100);
        assert!(!soc.periph.exc_pending, "not armed");
        soc.write32(0x1eee340, 3 << 4); // DBG_EN: AXI read / write invalid
        soc.read32(0x100);
        assert!(soc.periph.exc_pending);
        assert_ne!(soc.read32(0x1eee244) & 1 << 4, 0);
    }

    #[test]
    fn polling_loop_skipped_to_the_cycle() {
        // wait for the key (2 instructions a round), then for its release (3), and round again:
        // a round too many or too few in one shows as another place in the other
        let mut code = [LOAD.as_slice(), &while_set(4)].concat();
        code.extend_from_slice(&LOAD);
        code.extend_from_slice(&LOAD);
        code.extend_from_slice(&[0x60, 0xff, 0x20, 0x20, 0xf9, 0xff]); // while clear (back to 10)
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xf1, 0xff]); // back to 0
        let keys: Vec<(u64, bool)> = (0..40).map(|i| (20_011 + i * 13_337 + i * i * 7, i % 2 == 0)).collect();
        let (_, soc) = run_both(&code, &[(1, PA_IN + 544)], &keys, 560_000);
        assert!(soc.loop_skip.skipped > 300_000, "{} skipped", soc.loop_skip.skipped);
    }

    #[test]
    fn round_that_stores_what_is_there_skipped() {
        // [0x1000] = r3 every round: the first changes it, the rest store what is there
        let code = [STORE.as_slice(), &LOAD, &while_set(8)].concat();
        let regs = [(1, PA_IN + 544), (5, RAM_BASE + 0x1000 + 128), (3, 0xdead_beef)];
        let (_, soc) = run_both(&code, &regs, &[], 100_000);
        assert_eq!(soc.ram.read32(0x1000), 0xdead_beef);
        assert!(soc.loop_skip.skipped > 90_000, "{} skipped", soc.loop_skip.skipped);
    }

    #[test]
    fn round_that_changes_ram_not_skipped() {
        // r2 = [w]; [w] = 0x20 twice; while r2 bit 5 is clear: the first round leaves w changed
        // (and the core as it was), the second leaves the loop (for a loop on the spot)
        let code = [LOAD.as_slice(), &STORE, &STORE, &[0x60, 0xff, 0x20, 0x20, 0xf7, 0xff], &[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]].concat();
        let regs = [(1, RAM_BASE + 0x1000 + 544), (5, RAM_BASE + 0x1000 + 128), (3, 0x20)];
        let (cpu, _) = run_both(&code, &regs, &[], 20_000);
        assert_eq!(cpu.pc, XIP_BASE + 18);
    }

    #[test]
    fn watchdog_kick_through_p33_skipped() {
        // P33_CON = 0x11 every round (a transfer: the port's state settles after 255)
        let code = [STORE.as_slice(), &LOAD, &while_set(8)].concat();
        let regs = [(1, PA_IN + 544), (5, crate::p33::P33::CON + 128), (3, 0x11)];
        let (_, soc) = run_both(&code, &regs, &[], 100_000);
        assert!(soc.loop_skip.skipped > 90_000, "{} skipped", soc.loop_skip.skipped);
    }

    /// One P33 access as Felucca's fm1_sys.h makes it (`cmd`: 0x00 write, 0x20 or, 0x80 read).
    fn p33(soc: &mut Soc, cmd: u8, addr: u8, data: u8) -> u8 {
        soc.write32(p33::P33::CON, 1);
        for b in [cmd, addr, data] {
            soc.write32(p33::P33::DAT, b as u32);
            soc.write32(p33::P33::CON, 0x11);
        }
        soc.write32(p33::P33::CON, 0);
        soc.read32(p33::P33::DAT) as u8
    }

    /// `while (PA5 high) { WDT_CON |= 0x40; }  for (;;);` (JieLi's clang -O2): feeds the watchdog
    /// through P33 while key 5 is up, then hangs.
    const FEED: [u8; 54] = [
        0xc0, 0xff, 0x04, 0x00, 0x05, 0x00, 0x01, 0x60, 0x51, 0xe8, 0x14, 0x28, 0xc1, 0xff, 0x08, 0x3e, 0x01, 0x00,
        0x42, 0x31, 0x40, 0xea, 0x01, 0x10, 0x41, 0xea, 0x20, 0x10, 0x92, 0x60, 0x41, 0xea, 0x80, 0x10, 0x92, 0x60,
        0x41, 0xea, 0x40, 0x10, 0x92, 0x60, 0x40, 0xea, 0x00, 0x10, 0x03, 0x60, 0x53, 0xe8, 0xf0, 0x2b, 0xf7, 0x9f,
    ];

    /// `while (PA5 high);  PR_PWR |= 0x10;  for (;;);` (JieLi's clang -O2): a chip reset once key 5
    /// is down.
    const REBOOT: [u8; 48] = [
        0xc0, 0xff, 0x04, 0x00, 0x05, 0x00, 0x01, 0x60, 0x51, 0xe8, 0xfd, 0x2b, 0xc0, 0xff, 0x08, 0x3e, 0x01, 0x00,
        0x40, 0xea, 0x01, 0x00, 0x41, 0xea, 0x20, 0x00, 0x41, 0x31, 0x81, 0x60, 0x41, 0xea, 0xa0, 0x00, 0x81, 0x60,
        0x41, 0xea, 0x10, 0x00, 0x81, 0x60, 0x40, 0xea, 0x00, 0x00, 0xf7, 0x9f,
    ];

    /// `code` with key 5 going down and up at the given cycles, `setup` first, run in odd chunks
    /// with the JIT and interpreted, with the loop skip and without: the same after every chunk
    /// (core, clock, resets). Returns the cycles of the resets, and what the skip skipped.
    fn run_resetting(code: &[u8], setup: fn(&mut Soc), keys: &[(u64, bool)], total: u64) -> (Vec<u64>, u64) {
        run_resetting_in(code, setup, keys, total, 7919)
    }

    /// `run_resetting` with the runner's calls `chunk` instructions long.
    fn run_resetting_in(code: &[u8], setup: fn(&mut Soc), keys: &[(u64, bool)], total: u64, chunk: u32) -> (Vec<u64>, u64) {
        let mut runs = vec![];
        for (jit, skip) in [(false, false), (false, true), (true, false), (true, true)] {
            let (mut cpu, mut soc) = machine(code, &[], skip);
            cpu.jit_on = jit;
            setup(&mut soc);
            for &(at, down) in keys {
                soc.periph.script.push_back((at, Action::Key { id: KEY, down }));
            }
            let (mut ticked, mut chunks, mut resets) = (false, vec![], vec![]);
            while soc.periph.cycles < total {
                run_blocks(&mut cpu, &mut soc, chunk, &mut ticked).unwrap();
                if soc.resets as usize > resets.len() {
                    resets.push(soc.periph.cycles);
                    assert_eq!(cpu.pc, XIP_BASE, "cpu0 from its start");
                }
                chunks.push((cpu.pc, cpu.regs, cpu.insn_count, soc.periph.cycles, soc.resets));
            }
            runs.push((chunks, resets, soc.loop_skip.skipped));
        }
        for r in &runs[1..] {
            assert_eq!(r.0, runs[0].0, "JIT / interpreter, skip / no skip: the same");
        }
        (runs[0].1.clone(), runs[1].2)
    }

    #[test]
    fn watchdog_resets_one_period_after_the_last_feed() {
        const KEY_AT: u64 = 2_000_003;
        let period = CPU_HZ / 1000; // WDT_CON 0: 1 ms
        let setup = |soc: &mut Soc| {
            p33(soc, 0x00, 0x80, 0x40); // WDT_CON = 1 ms, count cleared
            p33(soc, 0x20, 0x80, 0x10); // on
        };
        let (resets, skipped) = run_resetting(&FEED, setup, &[(KEY_AT, true)], 3_000_000);
        // once (a reset stops the watchdog), a period after the last feed, in the last round
        // before the key went down (a round is 13 instructions; the reset comes between blocks)
        assert_eq!(resets.len(), 1, "{resets:?}");
        assert!((KEY_AT + period - 20..KEY_AT + period + 20).contains(&resets[0]), "reset at {}", resets[0]);
        assert!(skipped > 2_000_000, "{skipped} skipped");
    }

    /// `WDT_CON = 0x10;  for (;;);` (FEED's P33 access with the write command and 0x10): the
    /// watchdog switched on from code, 1 ms, never fed.
    const ARM: [u8; 34] = [
        0xc1, 0xff, 0x08, 0x3e, 0x01, 0x00, 0x42, 0x31, 0x40, 0xea, 0x01, 0x10, 0x41, 0xea, 0x00, 0x10, 0x92, 0x60,
        0x41, 0xea, 0x80, 0x10, 0x92, 0x60, 0x41, 0xea, 0x10, 0x10, 0x92, 0x60, 0x40, 0xea, 0x00, 0x10,
    ];

    #[test]
    fn watchdog_armed_from_code_resets_at_the_same_cycle_compiled_or_not() {
        // switched on by code with nothing else due, in calls long enough to run past a period:
        // a reset a period after each boot's arm, compiled or not, with the loop skip or not
        let period = CPU_HZ / 1000;
        let code: Vec<u8> = ARM.iter().chain(&[0xf7, 0x9f]).copied().collect();
        let (resets, _) = run_resetting_in(&code, |_| {}, &[], 5 * period, 1 << 20);
        assert!(resets.len() >= 4, "{resets:?}");
        let mut last = 0;
        for &at in &resets {
            // (a period after the arm, 10-odd instructions into each boot)
            assert!((last + period..last + period + 100).contains(&at), "reset at {at}, the one before at {last}: {resets:?}");
            last = at;
        }
    }

    #[test]
    fn pr_pwr_resets_at_the_same_instruction_compiled_or_not() {
        // down for 200 cycles: it resets, starts again, finds the key still down and resets again
        let (resets, _) = run_resetting(&REBOOT, |_| {}, &[(100_003, true), (100_203, false)], 300_000);
        assert!(resets.len() >= 5 && resets.iter().all(|&c| (100_003..100_250).contains(&c)), "{resets:?}");
    }

    #[test]
    fn pr_pwr_resets_the_chip_and_ram_stays() {
        // a loop on the spot: `goto -2`
        let (mut cpu, mut soc) = machine(&[0xf7, 0x9f], &[(4, 0x1234)], false);
        let mut ticked = false;
        run_blocks(&mut cpu, &mut soc, 1000, &mut ticked).unwrap();
        (cpu.regs[4], cpu.ie) = (0x5678, true);
        soc.write32(RAM_BASE + 0x7fd80, 0x5f627375); // a mailbox word
        soc.write32(0x50008, 0xff); // a port's direction (a chip register)
        p33(&mut soc, 0x20, 0xa0, 0x10); // PR_PWR |= 0x10
        assert!(soc.reset_due());
        let n = run_blocks(&mut cpu, &mut soc, 1000, &mut ticked).unwrap();
        assert!(n < 1000 && soc.resets == 1);
        assert_eq!((cpu.pc, cpu.regs[4], cpu.ie), (XIP_BASE, 0x1234, false), "cpu0 as the loader started it");
        assert_eq!(soc.read32(RAM_BASE + 0x7fd80), 0x5f627375, "RAM stays");
        assert_eq!(soc.read32(0x50008), 0, "the chip's registers as at boot");
        assert_eq!(p33(&mut soc, 0x80, 0x12, 0x5e), p33::P33::RST_SOFT, "RST_SRC: PR_PWR");
        assert_eq!(p33(&mut soc, 0x80, 0xa0, 0x5e), 0, "PR_PWR's bit 4 reads 0");
    }

    #[test]
    fn watchdog_off_or_fed_does_not_reset() {
        // (the loop on the spot is skipped to the next event: here the watchdog's deadline)
        let (mut cpu, mut soc) = machine(&[0xf7, 0x9f], &[], true);
        let mut ticked = false;
        let mut run_to = |cpu: &mut Cpu, soc: &mut Soc, ms: u64| {
            while soc.periph.ms() < ms && soc.resets == 0 {
                run_blocks(cpu, soc, 1 << 20, &mut ticked).unwrap();
            }
        };
        p33(&mut soc, 0x00, 0x80, 0x4a); // 1 s, cleared
        p33(&mut soc, 0x20, 0x80, 0x10); // on
        assert_eq!(p33(&mut soc, 0x80, 0x80, 0x5e), 0x1a, "the clear bit reads 0");
        for t in 1..=3 {
            run_to(&mut cpu, &mut soc, t * 900);
            p33(&mut soc, 0x20, 0x80, 0x40); // fed
        }
        assert_eq!(soc.resets, 0, "fed in time");
        p33(&mut soc, 0x00, 0x80, 0x00); // off
        run_to(&mut cpu, &mut soc, 6000);
        assert_eq!(soc.resets, 0, "switched off");
        p33(&mut soc, 0x00, 0x80, 0x1a); // on again, not fed: 1 s from now
        let on = soc.periph.cycles;
        run_to(&mut cpu, &mut soc, 9000);
        assert_eq!(soc.resets, 1, "run out");
        assert!((on + CPU_HZ * 1000 / 1000..on + CPU_HZ + 2_000_000).contains(&soc.periph.cycles), "{} cycles on", soc.periph.cycles - on);
    }

    /// `PR_PWR |= 0x10;  *(int *)0x01C10000 = 0x600d;  for (;;);` (JieLi's clang -O2): core 1
    /// resets the chip, then stores a word it must not get to.
    const CORE1_REBOOT: [u8; 48] = [
        0xc0, 0xff, 0x08, 0x3e, 0x01, 0x00, 0x40, 0xea, 0x01, 0x00, 0x41, 0xea, 0x20, 0x00, 0x41, 0x31, 0x81, 0x60,
        0x41, 0xea, 0xa0, 0x00, 0x81, 0x60, 0x41, 0xea, 0x10, 0x00, 0x81, 0x60, 0x40, 0xea, 0x00, 0x00, 0xc0, 0xff,
        0x00, 0x00, 0xc1, 0x01, 0x41, 0xe0, 0x0d, 0x60, 0x81, 0x60, 0xf7, 0x9f,
    ];

    /// cpu0 on the spot (`goto -2`) and cpu1 released into `core1`, which follows it; booted
    /// before the release, so a reset holds cpu1 again.
    fn two_cores(core1: &[u8], jit: bool) -> (Cpu, Option<Cpu>, Soc, bool) {
        let (mut cpu, mut soc) = machine(&[&[0xf7, 0x9f], core1].concat(), &[], false);
        cpu.jit_on = jit;
        soc.take_boot(&cpu);
        soc.write32(0x01c7_fff8, XIP_BASE + 2);
        soc.write32(0x10008, 8);
        let (mut c1, mut t) = (None, false);
        run_dual(&mut c1, &mut soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
        assert!(c1.is_some(), "core 1 started");
        (cpu, c1, soc, t)
    }

    #[test]
    fn watchdog_resets_while_core_1_holds_core_0() {
        for jit in [false, true] {
            let (mut cpu, mut c1, mut soc, mut t) = two_cores(&[0xf7, 0x9f], jit);
            soc.write32(0x1eee000, 4); // C0_CON: cpu0 held
            p33(&mut soc, 0x00, 0x80, 0x40); // WDT_CON = 1 ms, count cleared
            p33(&mut soc, 0x20, 0x80, 0x10); // on
            let (on, held) = (soc.periph.cycles, cpu.insn_count);
            while soc.resets == 0 && soc.periph.cycles < on + 2 * CPU_HZ / 1000 {
                run_dual(&mut c1, &mut soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
                assert!(soc.resets == 1 || cpu.insn_count == held, "cpu0 ran while held");
            }
            assert_eq!(soc.resets, 1, "reset while held");
            let late = soc.periph.cycles - on - CPU_HZ / 1000;
            assert!(late <= SLICE as u64, "{late} cycles late");
            assert!(c1.is_none() && !soc.core_paused(0), "core 1 held again, core 0 running");
        }
    }

    #[test]
    fn pr_pwr_from_core_1_stops_it_there() {
        for jit in [false, true] {
            let (mut cpu, mut c1, mut soc, mut t) = two_cores(&CORE1_REBOOT, jit);
            for _ in 0..4 {
                run_dual(&mut c1, &mut soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
            }
            assert_eq!(soc.resets, 1);
            assert!(c1.is_none(), "core 1 held again");
            assert_eq!(soc.read32(RAM_BASE + 0x10000), 0, "core 1 ran on after its reset (jit {jit})");
        }
    }

    /// `idle;  *(int *)0x01C10000 = 0x600d;  for (;;);`: core 1 sleeps, then stores a word.
    const CORE1_IDLE: [u8; 20] = [
        0x01, 0x00, 0xc0, 0xff, 0x00, 0x00, 0xc1, 0x01, 0x41, 0xe0, 0x0d, 0x60, 0x81, 0x60, 0xf7, 0x9f, 0x00, 0x00, 0x00, 0x00,
    ];

    #[test]
    fn core_1_sleeps_on_idle_until_an_interrupt_from_its_bank_is_pending() {
        for jit in [false, true] {
            let (mut cpu, mut c1, mut soc, mut t) = two_cores(&CORE1_IDLE, jit);
            let mut slices = |c1: &mut Option<Cpu>, soc: &mut Soc, n: usize| {
                for _ in 0..n {
                    run_dual(c1, soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
                }
            };
            slices(&mut c1, &mut soc, 8);
            assert!(soc.cpu1_idle, "asleep after idle (jit {jit})");
            assert_eq!(soc.read32(RAM_BASE + 0x10000), 0, "ran on past idle (jit {jit})");
            // a software interrupt (ILAT bit 0, IRQ 120) enabled for cpu0's bank only: not its
            soc.write32(0x1eef13c, 0x3);
            soc.write32(0x1eef1a0, 1);
            slices(&mut c1, &mut soc, 8);
            assert!(soc.cpu1_idle, "woke on an interrupt of the other core's bank (jit {jit})");
            assert_eq!(soc.read32(RAM_BASE + 0x10000), 0);
            // enabled in its own bank (0x1EEF300): it wakes and goes on after the idle
            soc.write32(0x1eef33c, 0x3);
            slices(&mut c1, &mut soc, 8);
            assert!(!soc.cpu1_idle, "still asleep (jit {jit})");
            assert_eq!(soc.read32(RAM_BASE + 0x10000), 0x600d, "did not go on after the idle (jit {jit})");
        }
    }

    /// Core 1 on words no instruction matches (erased flash, as COSMOS 0.23's core 1 entry).
    const CORE1_ERASED: [u8; 8] = [0xff; 8];

    #[test]
    fn a_fault_on_core_1_halts_the_machine_unless_it_survives() {
        for jit in [false, true] {
            // the default: the machine halts there, as any fault
            let (mut cpu, mut soc) = machine(&[&[0xf7, 0x9f], CORE1_ERASED.as_slice()].concat(), &[], false);
            cpu.jit_on = jit;
            soc.take_boot(&cpu);
            soc.write32(0x01c7_fff8, XIP_BASE + 2);
            soc.write32(0x10008, 8);
            let (mut c1, mut t) = (None, false);
            let mut halted = false;
            for _ in 0..4 {
                if run_dual(&mut c1, &mut soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).is_err() {
                    halted = true;
                    break;
                }
            }
            assert!(halted, "ran on past core 1's fault (jit {jit})");
            // opted in: core 1 stops alone, cpu0 goes on, the fault is kept until a reset
            let (mut cpu, mut c1, mut soc, mut t) = {
                let (mut cpu, mut soc) = machine(&[&[0xf7, 0x9f], CORE1_ERASED.as_slice()].concat(), &[], false);
                cpu.jit_on = jit;
                soc.cpu1_survives = true;
                soc.take_boot(&cpu);
                soc.write32(0x01c7_fff8, XIP_BASE + 2);
                soc.write32(0x10008, 8);
                (cpu, None, soc, false)
            };
            let before = cpu.insn_count;
            for _ in 0..4 {
                run_dual(&mut c1, &mut soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
            }
            assert!(soc.cpu1_fault.is_some(), "the fault kept (jit {jit})");
            assert!(cpu.insn_count > before + 2 * SLICE as u64, "cpu0 went on (jit {jit})");
            // core 1 stays where it stopped
            let stopped = c1.as_ref().map(|c| (c.pc, c.insn_count));
            for _ in 0..4 {
                run_dual(&mut c1, &mut soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
            }
            assert_eq!(c1.as_ref().map(|c| (c.pc, c.insn_count)), stopped, "core 1 ran on after its fault (jit {jit})");
        }
    }

    #[test]
    fn a_core_1_that_faults_holding_the_lock_releases_it() {
        // cpu0: lockset, then a word stored, then on the spot; core 1 holds the lock (as state) and
        // faults at once: cpu0 gets the lock and stores, where it would retry `lockset` for ever
        const CPU0: [u8; 14] = [0x41, 0x00, 0xc0, 0xff, 0x04, 0x00, 0xc1, 0x01, 0x41, 0xe0, 0x01, 0x00, 0x81, 0x60];
        for jit in [false, true] {
            let (mut cpu, mut soc) = machine(&[CPU0.as_slice(), &[0xf7, 0x9f], CORE1_ERASED.as_slice()].concat(), &[], false);
            cpu.jit_on = jit;
            soc.cpu1_survives = true;
            soc.take_boot(&cpu);
            soc.write32(0x01c7_fff8, XIP_BASE + 16);
            soc.write32(0x10008, 8);
            soc.lock_owner = Some(1);
            let (mut c1, mut t) = (None, false);
            for _ in 0..6 {
                run_dual(&mut c1, &mut soc, SLICE, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
            }
            assert!(soc.cpu1_fault.is_some(), "core 1 faulted (jit {jit})");
            assert_eq!(soc.read32(RAM_BASE + 0x10004), 1, "cpu0 never got the lock core 1 held (jit {jit})");
        }
    }

    // The two cores on a lock (hand-assembled: `lockset` 41 00, `lockclr` 40 00, `testset b[rN]`
    // bN 00, `ifeq goto` back to the instruction before 40 e8 fd ff, `rN = #i32` cN ff + 4 bytes,
    // `[rB] = rA` and `rN += 1` as `st` / `add1` spell them, `goto rN` dN 00, nop 00 00).
    const LOCKSET: [u8; 2] = [0x41, 0x00];
    const LOCKCLR: [u8; 2] = [0x40, 0x00];
    const NOP: [u8; 2] = [0x00, 0x00];
    const IFEQ_BACK: [u8; 4] = [0x40, 0xe8, 0xfd, 0xff];
    fn imm32(r: u8, v: u32) -> Vec<u8> {
        [vec![0xc0 | r, 0xff], v.to_le_bytes().to_vec()].concat()
    }
    fn st(base: u8, src: u8) -> [u8; 2] {
        (0x6080u16 | src as u16 | (base as u16) << 4).to_le_bytes()
    }
    fn add1(r: u8) -> [u8; 2] {
        (0x21c0u16 | r as u16).to_le_bytes()
    }
    fn goto_r(r: u8) -> [u8; 2] {
        [0xd0 | r, 0x00]
    }
    fn testset(r: u8) -> [u8; 2] {
        [0xb0 | r, 0x00]
    }
    /// The words the lock tests share: the byte lock (its low byte), cpu0's passes, cpu1's rounds.
    const WORD: u32 = RAM_BASE + 0x10000;
    const PASSES: u32 = RAM_BASE + 0x10004;
    const ROUNDS: u32 = RAM_BASE + 0x10008;
    fn word(soc: &Soc, a: u32) -> u32 {
        soc.ram.read32(a - RAM_BASE)
    }

    /// cpu0's code at XIP_BASE with its registers, cpu1's right after it (released before the
    /// first slice, its registers 0, `ram` words preset), the interpreter and the JIT in
    /// lockstep: after every slice the two machines agree on the clock, both cores' counts and
    /// pcs, and the three shared words; `check` sees the interpreter's after each slice.
    fn two_cores_in_lockstep(cpu0: &[u8], regs: &[(usize, u32)], cpu1: &[u8], ram: &[(u32, u32)], lock: bool, slices: usize, mut check: impl FnMut(usize, &Cpu, &Cpu, &Soc)) {
        let code = [cpu0, cpu1].concat();
        let mut ms = [false, true].map(|jit| {
            let (mut cpu, mut soc) = machine(&code, regs, false);
            cpu.jit_on = jit;
            for &(a, v) in ram {
                soc.write32(a, v);
            }
            if lock {
                soc.lock_owner = Some(1);
            }
            soc.take_boot(&cpu);
            soc.write32(0x01c7_fff8, XIP_BASE + cpu0.len() as u32);
            soc.write32(0x10008, 8);
            (cpu, None::<Cpu>, soc, false)
        });
        for s in 0..slices {
            for (jit, (cpu, c1, soc, t)) in ms.iter_mut().enumerate() {
                run_dual(c1, soc, SLICE, 1 << 20, jit == 1, |s, k| run_blocks(cpu, s, k, t)).unwrap();
                assert!(c1.is_some(), "core 1 started (jit {jit})");
            }
            let state = |(cpu, c1, soc, _): &(Cpu, Option<Cpu>, Soc, bool)| {
                let c1 = c1.as_ref().unwrap();
                (soc.periph.cycles, cpu.insn_count, cpu.pc, c1.insn_count, c1.pc, word(soc, WORD), word(soc, PASSES), word(soc, ROUNDS))
            };
            assert_eq!(state(&ms[0]), state(&ms[1]), "the interpreter and the JIT part after slice {s}");
            let (cpu, c1, soc, _) = &ms[0];
            check(s, cpu, c1.as_ref().unwrap(), soc);
        }
    }

    #[test]
    fn cpu0_gets_the_hardware_lock_core_1_holds_within_its_slice() {
        // cpu0: lockset, a pass counted, lockclr, round again. cpu1 starts inside its critical
        // section, holding the lock (`lock_owner`), and holds it 60 instructions of every 66:
        // without the handover cpu0's slice spun through its retries while cpu1 stood still, and
        // it passed only when cpu1 had stopped between lockclr and lockset
        let cpu0 = [&LOCKSET[..], &add1(5), &st(3, 5), &LOCKCLR, &NOP, &NOP, &goto_r(6)].concat();
        let e = XIP_BASE + cpu0.len() as u32;
        let (l, h) = (e + 20, e + 22);
        let cpu1 = [&imm32(6, l)[..], &imm32(7, h), &imm32(1, ROUNDS), &goto_r(7), &LOCKSET, &[NOP; 60].concat(), &LOCKCLR, &add1(5), &st(1, 5), &NOP, &NOP, &goto_r(6)].concat();
        assert_eq!(&cpu1[20..22], &LOCKSET);
        let regs = [(3, PASSES), (6, XIP_BASE)];
        let mut cycles = None;
        two_cores_in_lockstep(&cpu0, &regs, &cpu1, &[], true, 16, |s, cpu, c1, soc| {
            let c0 = *cycles.get_or_insert(soc.periph.cycles - SLICE as u64);
            assert_eq!(soc.periph.cycles - c0, SLICE as u64 * (s as u64 + 1), "the slice's cycles, slice {s}");
            assert!(word(soc, PASSES) >= s as u32 + 1, "cpu0 passed {} times in {} slices (at {:#x}, the lock {:?})", word(soc, PASSES), s + 1, cpu.pc, soc.lock_owner);
            assert!(word(soc, ROUNDS) >= s as u32, "cpu1 went {} rounds in {} slices (at {:#x})", word(soc, ROUNDS), s + 1, c1.pc);
        });
    }

    #[test]
    fn cpu0_gets_the_byte_lock_core_1_holds_within_its_slice() {
        // the same with the SDK's byte spinlock (`testset b[r]; ifeq goto` back), the word cleared
        // to release; cpu1 starts inside its section with the byte taken
        // (cpu0 keeps the byte 3 instructions of every 24: a cpu1 that finds it taken at the end
        // of cpu0's slice forfeits its run, so a cpu0 that held it most of the time would starve it)
        let cpu0 = [&testset(2)[..], &IFEQ_BACK, &add1(5), &st(3, 5), &st(1, 0), &[NOP; 16].concat(), &goto_r(6)].concat();
        let e = XIP_BASE + cpu0.len() as u32;
        let (l, h) = (e + 32, e + 38);
        let cpu1 = [&imm32(6, l)[..], &imm32(7, h), &imm32(2, WORD), &imm32(1, WORD), &imm32(4, ROUNDS), &goto_r(7), &testset(2), &IFEQ_BACK, &[NOP; 60].concat(), &st(1, 0), &add1(5), &st(4, 5), &NOP, &NOP, &goto_r(6)].concat();
        assert_eq!(&cpu1[32..34], &testset(2));
        let regs = [(1, WORD), (2, WORD), (3, PASSES), (6, XIP_BASE)];
        let mut cycles = None;
        two_cores_in_lockstep(&cpu0, &regs, &cpu1, &[(WORD, 0x80)], false, 16, |s, cpu, _, soc| {
            let c0 = *cycles.get_or_insert(soc.periph.cycles - SLICE as u64);
            assert_eq!(soc.periph.cycles - c0, SLICE as u64 * (s as u64 + 1), "the slice's cycles, slice {s}");
            assert!(word(soc, PASSES) >= s as u32 + 1, "cpu0 passed {} times in {} slices", word(soc, PASSES), s + 1);
            assert!(word(soc, ROUNDS) >= s as u32 / 4, "cpu1 went {} rounds in {} slices", word(soc, ROUNDS), s + 1);
            assert!(cpu.insn_count >= 4 * (s as u64 + 1));
        });
    }

    #[test]
    fn a_try_lock_taken_once_records_no_wait() {
        // both cores `testset` a byte that is always taken and go on (a try-lock, a claim-a-job
        // byte): no loop back to it, so no wait: cpu0 runs its whole slice and cpu1 its whole run
        let cpu0 = [&testset(2)[..], &add1(5), &st(3, 5), &goto_r(6)].concat();
        let e = XIP_BASE + cpu0.len() as u32;
        let cpu1 = [&imm32(6, e + 18)[..], &imm32(2, WORD), &imm32(4, ROUNDS), &testset(2), &add1(5), &st(4, 5), &goto_r(6)].concat();
        assert_eq!(&cpu1[18..20], &testset(2));
        let regs = [(2, WORD), (3, PASSES), (6, XIP_BASE)];
        let mut last = None;
        // (a taken byte is 0xff: testset leaves 0xff, an FM-1)
        two_cores_in_lockstep(&cpu0, &regs, &cpu1, &[(WORD, 0xff)], false, 8, |s, cpu, c1, soc| {
            if let Some((i0, i1)) = last {
                assert_eq!(cpu.insn_count - i0, SLICE as u64, "cpu0's instructions in slice {s}");
                assert!(c1.insn_count - i1 >= SLICE as u64 - 64, "cpu1 ran {} instructions in slice {s}", c1.insn_count - i1);
            }
            last = Some((cpu.insn_count, c1.insn_count));
            assert_eq!(word(soc, WORD) & 0xff, 0xff, "the byte stays taken");
        });
    }

    #[test]
    fn a_reset_mid_slice_still_runs_n() {
        // the watchdog runs out inside one of cpu0's slices beside core 1: run_dual still runs n
        // instructions of cpu0 (the slice's to the reset, then from its start)
        let (mut cpu, mut c1, mut soc, mut t) = two_cores(&[0xf7, 0x9f], false);
        p33(&mut soc, 0x00, 0x80, 0x40);
        p33(&mut soc, 0x20, 0x80, 0x10);
        let (before, n) = (cpu.insn_count, 2 * CPU_HZ as u32 / 1000 + 333);
        run_dual(&mut c1, &mut soc, n, 1 << 20, false, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
        assert_eq!(soc.resets, 1);
        assert_eq!(cpu.insn_count - before, n as u64);
    }

    #[test]
    fn a_reset_abandons_the_flash_command_under_way() {
        let (mut cpu, mut soc) = machine(&[0xf7, 0x9f], &[], false);
        let mut ticked = false;
        run_blocks(&mut cpu, &mut soc, 100, &mut ticked).unwrap();
        let spi = |soc: &mut Soc, b: u32| soc.flash.write(crate::spiflash::SPI0_BASE + 8, b);
        // write enable, then a page program to 0x1000 with two bytes sent, chip select still low
        soc.flash.set_cs(true);
        spi(&mut soc, 0x06);
        soc.flash.set_cs(false);
        soc.flash.set_cs(true);
        for b in [0x02, 0x00, 0x10, 0x00, 0x12, 0x34] {
            spi(&mut soc, b);
        }
        p33(&mut soc, 0x20, 0xa0, 0x10);
        run_blocks(&mut cpu, &mut soc, 100, &mut ticked).unwrap();
        assert_eq!(soc.resets, 1);
        // the firmware's first command after the reset: chip select low, then high
        soc.flash.set_cs(true);
        soc.flash.set_cs(false);
        assert_eq!(soc.flash.mem[0x1000..0x1002], [0xff, 0xff], "the old page program's bytes programmed");
    }

    #[test]
    fn no_reset_for_a_cpu0_that_ran_before_the_runner() {
        // the boot state is cpu0's before its first instruction: without it a reset would be half
        // one (the peripherals', cpu0 running on): none is done
        let (mut cpu, mut soc) = machine(&[0xf7, 0x9f], &[], false);
        cpu.step(&mut soc).unwrap();
        let mut ticked = false;
        cpu.regs[4] = 7;
        p33(&mut soc, 0x20, 0xa0, 0x10);
        run_blocks(&mut cpu, &mut soc, 1000, &mut ticked).unwrap();
        assert!(soc.resets == 0 && !soc.reset_due() && cpu.regs[4] == 7, "a reset");
        assert_eq!(run_blocks(&mut cpu, &mut soc, 1000, &mut ticked), Ok(1000), "cpu0 runs on");
    }

    #[test]
    fn probe_without_a_loop_changes_nothing() {
        // a store (the P33 port, RAM), then the counting timer word: the probe undoes the store
        let code = [STORE.as_slice(), &LOAD, &[0x60, 0xff, 0x00, 0x20, 0xf9, 0xff]].concat();
        for to in [crate::p33::P33::CON, RAM_BASE + 0x1000] {
            let (mut cpu, mut soc) = machine(&code, &[(1, 0x1080c + 544), (5, to + 128), (3, 0x11)], true);
            let before = (cpu.plain_state(), cpu.insn_count, soc.periph.cycles, soc.p33.snap(), soc.ram.read32(0x1000));
            assert_eq!(probe_loop(&mut cpu, &mut soc, 5000, 0), 0);
            assert_eq!(before, (cpu.plain_state(), cpu.insn_count, soc.periph.cycles, soc.p33.snap(), soc.ram.read32(0x1000)));
            assert_eq!((soc.loop_skip.probes, soc.loop_skip.hits, soc.ticks), (1, 0, 0));
        }
    }

    #[test]
    fn loop_with_side_effects_not_skipped() {
        // a timer word that counts its reads (`Soc::ticks`), a port pin written, a counter in RAM
        let load = |at: u32| [(1, at + 544)];
        let (a, soc) = run_both(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat(), &load(0x1080c), &[], 50_000);
        assert!(soc.loop_skip.probes > 0);
        assert_eq!((soc.loop_skip.hits, soc.ticks), (0, 25_000));
        assert_eq!(a.pc, XIP_BASE);
        let code = [STORE.as_slice(), &LOAD, &while_set(8)].concat();
        let (_, soc) = run_both(&code, &[(1, PA_IN + 544), (5, 0x50000 + 128), (3, 0)], &[], 50_000);
        assert!(soc.loop_skip.probes > 0);
        assert_eq!(soc.loop_skip.hits, 0);
        // a P33 transfer, then the counting timer word: the probe's transfer is undone
        let code = [STORE.as_slice(), &LOAD, &[0x60, 0xff, 0x00, 0x20, 0xf9, 0xff]].concat();
        let (_, soc) = run_both(&code, &[(1, 0x1080c + 544), (5, crate::p33::P33::CON + 128), (3, 0x11)], &[], 50_000);
        assert!(soc.loop_skip.probes > 0);
        assert_eq!(soc.loop_skip.hits, 0);
        // r3 = [r1 += 4]-style changes show in the core: `13 05` r3 = [r1++=4] polls on and on
        let code = [[0x13, 0x05].as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xf9, 0xff]].concat();
        let (_, soc) = run_both(&code, &[(1, RAM_BASE)], &[], 50_000);
        assert_eq!(soc.loop_skip.hits, 0);
    }

    /// RAM code: `13 05` r3 = [r1++=4], eight times, then `80 00` rts; the words it loads are 0.
    fn soc_with_loads() -> Soc {
        let mut soc = Soc::new(1 << 20, vec![0; 16]);
        for i in 0..8 {
            soc.write16(RAM_BASE + 2 * i, 0x0513);
        }
        soc.write16(RAM_BASE + 16, 0x0080);
        soc
    }

    fn core_at_ram(id: u32) -> Cpu {
        let mut c = Cpu::new(RAM_BASE);
        c.core_id = id;
        c.regs[1] = RAM_BASE + 0x100;
        c
    }

    /// FM1_STRICT: `n` instructions of `r0 += 1` from XIP (cold: a flash cache miss every 32 of
    /// them), then `goto -2`; the clock's ticks until the core running them is at the `goto`, on
    /// core 0 alone, or on core 1 with core 0 spinning
    fn strict_straight_line(n: usize, on_core1: bool) -> u64 {
        let line: Vec<u8> = std::iter::repeat_n([0xc0, 0x21], n).flatten().chain([0xf7, 0x9f]).collect();
        let code = if on_core1 { [&[0xf7, 0x9f][..], &line].concat() } else { line };
        let end = XIP_BASE + code.len() as u32 - 2;
        let (mut cpu, mut soc) = machine(&code, &[], false);
        cpu.cost_model = true;
        soc.periph.cycle_ticks = 8;
        soc.xip_cache = Some(crate::XipCache::default());
        let mut t = false;
        if !on_core1 {
            let c0 = soc.periph.cycles;
            while cpu.pc != end {
                run_blocks(&mut cpu, &mut soc, 1, &mut t).unwrap();
            }
            return soc.periph.cycles - c0;
        }
        soc.take_boot(&cpu);
        soc.write32(0x01c7_fff8, XIP_BASE + 2);
        soc.write32(0x10008, 8);
        let mut c1 = None;
        run_dual(&mut c1, &mut soc, 1, 1 << 20, false, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
        let c0 = soc.periph.cycles;
        while c1.as_ref().is_none_or(|c| c.pc != end) {
            run_dual(&mut c1, &mut soc, 1, 1 << 20, false, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
        }
        soc.periph.cycles - c0
    }

    #[test]
    fn strict_costs_core_1_as_core_0() {
        // the same code costs core 1 what it costs core 0, its cache misses included (core 1's
        // budget ran out mid-instruction and dropped the rest: a miss counted as what was left)
        let (c0, c1) = (strict_straight_line(15_000, false), strict_straight_line(15_000, true));
        let d = c1.abs_diff(c0) as f64 / c0 as f64;
        assert!(d < 0.02, "core 0 {c0} ticks, core 1 {c1} ({:+.1} %)", 100.0 * (c1 as f64 / c0 as f64 - 1.0));
    }

    #[test]
    fn release_forfeits_the_rest_of_its_4096() {
        // cpu0 releases cpu1 (0x10008 |= 8) with its `at`th instruction, then spins; cpu1 spins
        for at in [1251u32, 4096, 4097] {
            let mut code: Vec<u8> = std::iter::repeat_n(LOAD, at as usize - 1).flatten().collect();
            code.extend_from_slice(&STORE);
            let spin = code.len() as u32;
            code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
            let (mut cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 544), (5, 0x10008 + 128), (3, 8)], true);
            soc.write32(0x01c7_fff8, XIP_BASE + spin);
            let mut cpu1 = None;
            let mut pt = false;
            run_dual(&mut cpu1, &mut soc, 20_000, 1 << 20, false, |soc, k| run_blocks(&mut cpu, soc, k, &mut pt)).unwrap();
            assert!(cpu1.as_ref().is_some_and(|c| c.pc == XIP_BASE + spin));
            // cpu0 alone ran up to the release, then nothing up to the next multiple of 4096
            assert_eq!(cpu.insn_count, (at + 20_000 - at.div_ceil(4096) * 4096) as u64, "release at {at}");
        }
    }

    #[test]
    fn flaky_core1_misreads_loads_not_fetches_nor_core0() {
        let mut soc = soc_with_loads();
        soc.flaky_core1 = Some(FlakyCore1::new(1.0, 1));
        // core 1, stepped against the SoC (fm1-emu): every load misreads, the code still runs
        let mut c1 = core_at_ram(1);
        for _ in 0..8 {
            c1.step(&mut Core1Loads(&mut soc)).unwrap();
            assert_eq!(c1.regs[3], MISREAD_BIT);
        }
        assert_eq!(c1.pc, RAM_BASE + 16);
        // core 1 in blocks (fm1-live, the browser), the JIT asked for: the same
        let mut c1 = core_at_ram(1);
        c1.jit_on = true;
        let mut bus = Core1Bus { soc: &mut soc, budget: 1 << 20, until: None, spent: 0 };
        assert!(bus.jit_mem().is_none(), "a flaky core 1 runs interpreted");
        let mut n = 0;
        while c1.pc != RAM_BASE + 16 && n < 100 {
            n += match c1.run_fast(&mut bus, 8).unwrap() {
                (0, _) => {
                    c1.step(&mut bus).unwrap();
                    1
                }
                (k, _) => k,
            };
            assert_eq!(c1.regs[3], MISREAD_BIT);
        }
        assert_eq!(c1.regs[1], RAM_BASE + 0x120);
        assert_eq!(soc.flaky_core1.as_ref().unwrap().misreads, 16);
        // core 0 reads what is there
        let mut c0 = core_at_ram(0);
        for _ in 0..8 {
            c0.step(&mut soc).unwrap();
            assert_eq!(c0.regs[3], 0);
        }
        assert_eq!(soc.flaky_core1.as_ref().unwrap().loads, 16);
    }

    #[test]
    fn flaky_core1_only_in_ram() {
        let mut soc = Soc::new(1 << 20, 0x1234_5678u32.to_le_bytes().to_vec());
        soc.flaky_core1 = Some(FlakyCore1::new(1.0, 1));
        let mut bus = Core1Loads(&mut soc);
        assert_eq!(bus.read32(crate::XIP_BASE), 0x1234_5678, "flash is read right");
        assert_eq!(bus.read32(RAM_BASE), MISREAD_BIT);
        assert_eq!(bus.fetch32(RAM_BASE), 0, "an instruction fetch is right");
        assert_eq!(soc.flaky_core1.as_ref().unwrap().loads, 1);
    }

    #[test]
    fn core_1_polling_timer4_ends_its_run() {
        // the count stands still within core 1's run: a deadline loop on it gets nowhere before
        // the next run, and would spin through the whole budget (Frodhes' c1_pause)
        let mut soc = Soc::new(1 << 20, vec![0; 0x1000]);
        soc.periph.skip_idle = true;
        soc.write32(0x10800, 1);
        let c = soc.periph.cycles;
        let mut bus = Core1Bus { soc: &mut soc, budget: 1 << 20, until: None, spent: 0 };
        bus.read32(0x10804);
        bus.read32(0x10804);
        assert!(bus.budget > 1, "two reads are not a poll");
        bus.read32(0x10804);
        assert!(bus.budget <= 1, "the run goes on polling");
        assert_eq!(bus.soc.periph.cycles, c);
        // the next run (the clock moved on, `run_cpu1` took the poll) starts counting again
        assert!(std::mem::take(&mut bus.soc.periph.core1_polls));
        bus.soc.periph.cycles += 1000;
        bus.budget = 1 << 20;
        bus.read32(0x10804);
        assert!(bus.budget > 1);
    }

    #[test]
    fn good_core1_reads_what_is_there() {
        let mut soc = soc_with_loads();
        let mut c1 = core_at_ram(1);
        soc.write32(RAM_BASE + 0x100, 0xdead_beef);
        c1.step(&mut Core1Loads(&mut soc)).unwrap();
        assert_eq!(c1.regs[3], 0xdead_beef);
        assert!(Core1Bus { soc: &mut soc, budget: 1, until: None, spent: 0 }.jit_mem().is_some());
    }

    /// `run_both` with the JIT on or off and a setup for both, in uneven chunks; after every chunk
    /// equal in more: the core's whole state, the ADC, the pending latches, the timer word's reads,
    /// the first 16 KiB of RAM.
    fn run_both_jit(code: &[u8], regs: &[(usize, u32)], jit: bool, setup: &dyn Fn(&mut Soc), total: u32) -> (Cpu, Soc) {
        let (mut a, mut sa) = machine(code, regs, true);
        let (mut b, mut sb) = machine(code, regs, false);
        a.jit_on = jit;
        b.jit_on = jit;
        setup(&mut sa);
        setup(&mut sb);
        let (mut ta, mut tb) = (false, false);
        let mut done = 0u32;
        let mut x = 12345u32;
        while done < total {
            x = x.wrapping_mul(1103515245).wrapping_add(12345);
            let n = (1024 + (x >> 8) % 3000).min(total - done);
            assert_eq!(run_blocks(&mut a, &mut sa, n, &mut ta), Ok(n));
            assert_eq!(run_blocks(&mut b, &mut sb, n, &mut tb), Ok(n));
            done += n;
            assert_eq!((a.pc, a.regs, a.insn_count, ta, a.plain_state()), (b.pc, b.regs, b.insn_count, tb, b.plain_state()), "after {done}");
            assert_eq!(sa.periph.cycles, sb.periph.cycles, "after {done}");
            assert_eq!(sa.periph.adc_state(), sb.periph.adc_state(), "after {done}");
            assert_eq!(sa.p33.snap(), sb.p33.snap(), "after {done}");
            assert_eq!(sa.periph.any_pending(), sb.periph.any_pending(), "after {done}");
            assert_eq!(sa.ticks, sb.ticks, "after {done}");
            for w in (0..0x4000u32).step_by(4) {
                assert_eq!(sa.ram.read32(w), sb.ram.read32(w), "ram {w:#x} after {done}");
            }
        }
        assert_eq!(sb.loop_skip.probes, 0);
        (a, sa)
    }

    #[test]
    fn timer5_pending_poll_skipped_to_the_cycle() {
        // r2 = [0x10900] until bit 15 (T5 pending, ~29 k cycles a period), then ack ([0x10900] =
        // 0x4001), 200 loads and round again: a skip one round long or short shows as another pc
        let mut code = [LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x2c, 0xfb, 0xff], &STORE].concat();
        for _ in 0..200 {
            code.extend_from_slice(&LOAD);
        }
        let o = (-(code.len() as i32 + 6) / 2) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, o as u8, (o >> 8) as u8]);
        let regs = [(1, 0x10900 + 544), (5, 0x10900 + 128), (3, 0x4001)];
        let setup = |s: &mut Soc| {
            s.write32(0x10908, 731);
            s.write32(0x10900, 1);
        };
        for jit in [false, true] {
            let (_, soc) = run_both_jit(&code, &regs, jit, &setup, 3_000_000);
            assert!(soc.loop_skip.skipped > 1_000_000, "jit {jit}: {} skipped", soc.loop_skip.skipped);
        }
    }

    #[test]
    fn adc_poll_with_the_pot_moving_skipped_to_the_cycle() {
        // [0x13100] = 0x50 (a conversion, no IRQ), r2 = [0x13104], round again; the pot moves at
        // uneven times, so a skip past a move shows in r2
        let code = [STORE.as_slice(), &LOAD, &[0x60, 0xff, 0x00, 0x20, 0xf9, 0xff]].concat();
        let regs = [(1, 0x13104 + 544), (5, 0x13100 + 128), (3, 0x50)];
        let setup = |s: &mut Soc| {
            for i in 0..30u64 {
                s.periph.script.push_back((10_007 + i * 33_331 + i * i * 3, Action::Adc { ch: 0, value: (i * 37 % 1024) as u16 }));
            }
        };
        for jit in [false, true] {
            let (_, soc) = run_both_jit(&code, &regs, jit, &setup, 1_200_000);
            assert!(soc.loop_skip.skipped > 500_000, "jit {jit}: {} skipped", soc.loop_skip.skipped);
        }
    }

    #[test]
    fn adc_poll_of_a_pulled_up_row_converts_every_round() {
        // [0x13100] = 0x50 (ch 0 = row PA7, pulled up: every conversion moves the noise
        // generator), r2 = [0x13104], round again: no round repeats, and skip or not, the
        // generator ends where it does without the skip
        let code = [STORE.as_slice(), &LOAD, &[0x60, 0xff, 0x00, 0x20, 0xf9, 0xff]].concat();
        let regs = [(1, 0x13104 + 544), (5, 0x13100 + 128), (3, 0x50)];
        let setup = |s: &mut Soc| {
            s.write32(0x50008, 1 << 7);
            s.write32(0x50010, 1 << 7);
        };
        for jit in [false, true] {
            let (_, soc) = run_both_jit(&code, &regs, jit, &setup, 300_000);
            assert_eq!(soc.loop_skip.skipped, 0, "jit {jit}");
        }
    }

    #[test]
    fn failed_probe_undoes_the_adc_start() {
        // [0x13100] = 0x50, then the counting timer word (refused): the conversion is undone,
        // and the next event is where it was
        let code = [STORE.as_slice(), &LOAD, &[0x60, 0xff, 0x00, 0x20, 0xf9, 0xff]].concat();
        let (mut cpu, mut soc) = machine(&code, &[(1, 0x1080c + 544), (5, 0x13100 + 128), (3, 0x50)], true);
        soc.periph.next_due = soc.periph.cycles + 100_000;
        let before = (soc.periph.adc_state(), soc.periph.next_due, soc.periph.cycles, cpu.plain_state());
        assert_eq!(probe_loop(&mut cpu, &mut soc, 5000, 0), 0);
        assert_eq!(before, (soc.periph.adc_state(), soc.periph.next_due, soc.periph.cycles, cpu.plain_state()));
    }

    #[test]
    fn cpu0_polling_what_cpu1_stores_skipped_to_the_cycle() {
        // cpu1: 3000 loads, then [w] = 0x20, then spins. cpu0: polls w while bit 5 is clear, then
        // 200 loads, then spins. With the skip and without: the same after every run_dual.
        const W: u32 = RAM_BASE + 0x2000;
        let mut code = [LOAD.as_slice(), &[0x60, 0xff, 0x20, 0x20, 0xfb, 0xff]].concat();
        for _ in 0..200 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        let c1_at = code.len() as u32;
        for _ in 0..3000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&STORE);
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        let both = |skip: bool| {
            let (mut cpu, soc) = machine(&code, &[(1, W + 544)], skip);
            cpu.jit_on = true;
            let mut c1 = Cpu::new(XIP_BASE + c1_at);
            c1.core_id = 1;
            c1.jit_on = true;
            c1.regs[1] = RAM_BASE + 544;
            c1.regs[5] = W + 128;
            c1.regs[3] = 0x20;
            (cpu, soc, Some(c1))
        };
        let (mut a, mut sa, mut a1) = both(true);
        let (mut b, mut sb, mut b1) = both(false);
        let (mut ta, mut tb) = (false, false);
        for i in 0..60u32 {
            let n = 3000 + (i * 977) % 5000;
            run_dual(&mut a1, &mut sa, n, 1 << 20, true, |s, k| run_blocks(&mut a, s, k, &mut ta)).unwrap();
            run_dual(&mut b1, &mut sb, n, 1 << 20, true, |s, k| run_blocks(&mut b, s, k, &mut tb)).unwrap();
            assert_eq!((a.pc, a.regs, a.insn_count), (b.pc, b.regs, b.insn_count), "call {i}");
            let (x, y) = (a1.as_ref().unwrap(), b1.as_ref().unwrap());
            assert_eq!((x.pc, x.regs, x.insn_count), (y.pc, y.regs, y.insn_count), "cpu1, call {i}");
            assert_eq!(sa.periph.cycles, sb.periph.cycles, "call {i}");
        }
        assert!(sa.loop_skip.hits > 0);
    }

    /// cpu0 in a polling round too long to pay inside a slice (a store that leaves its word as it
    /// was, 300 loads, back), core 1 polling a word of its own, the pot moving at uneven times:
    /// with the skip and without, both cores and the clock the same after every run. Core 1
    /// quiet, the skip goes past the slices and takes most of the cycles; core 1 reading the
    /// word cpu0's round stores, it does not, and the runs are the same still.
    #[test]
    fn a_skip_goes_past_the_slice_only_while_core_1_polls_what_cpu0_leaves_alone() {
        const W: u32 = RAM_BASE + 0x2000;
        const MINE: u32 = RAM_BASE + 0x3000;
        let mut code = STORE.to_vec();
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(code.len() as i32 + 6) / 2) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        let c1_at = code.len() as u32;
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        for (c1_reads, past) in [(MINE, true), (W, false)] {
            let both = |skip: bool| {
                // cpu0: [W] = r3 (what it holds), and its loads from a word of its own
                let (mut cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544), (5, W + 128), (3, 0x20)], skip);
                soc.write32(W, 0x20);
                for i in 0..40u64 {
                    soc.periph.script.push_back((20_011 + i * 41_113 + i * i * 7, Action::Adc { ch: 0, value: (i * 53 % 1024) as u16 }));
                }
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = c1_reads + 544;
                (cpu, soc, Some(c1))
            };
            let (mut a, mut sa, mut a1) = both(true);
            let (mut b, mut sb, mut b1) = both(false);
            let (mut ta, mut tb) = (false, false);
            for i in 0..200u32 {
                let n = 3000 + (i * 977) % 9000;
                run_dual(&mut a1, &mut sa, n, 1 << 20, true, |s, k| run_blocks(&mut a, s, k, &mut ta)).unwrap();
                run_dual(&mut b1, &mut sb, n, 1 << 20, true, |s, k| run_blocks(&mut b, s, k, &mut tb)).unwrap();
                assert_eq!((a.pc, a.regs, a.insn_count, a.plain_state()), (b.pc, b.regs, b.insn_count, b.plain_state()), "past {past}, call {i}");
                let (x, y) = (a1.as_ref().unwrap(), b1.as_ref().unwrap());
                assert_eq!((x.pc, x.regs, x.insn_count, x.plain_state()), (y.pc, y.regs, y.insn_count, y.plain_state()), "past {past}: cpu1, call {i}");
                assert_eq!((sa.periph.cycles, sa.periph.adc_state()), (sb.periph.cycles, sb.periph.adc_state()), "past {past}, call {i}");
                assert_eq!(sa.read32(W), sb.read32(W));
            }
            assert_eq!(sb.loop_skip.probes, 0);
            let share = sa.loop_skip.skipped as f64 / sa.periph.cycles as f64;
            if past {
                assert!(share > 0.8, "core 1 quiet: {:.0}% of the cycles skipped", share * 100.0);
            } else {
                assert!(sa.loop_skip.hits > 0 && share < 0.5, "core 1 reads what cpu0 stores: {:.0}% skipped", share * 100.0);
            }
        }
    }

    /// Both cores of two machines, one with the loop skip, run in step: the same after every run.
    fn two_cores_with_the_skip_and_without(mut both: impl FnMut(bool) -> (Cpu, Soc, Option<Cpu>), calls: u32, why: &str) -> (Soc, Cpu) {
        let (mut a, mut sa, mut a1) = both(true);
        let (mut b, mut sb, mut b1) = both(false);
        let (mut ta, mut tb) = (false, false);
        for i in 0..calls {
            let n = 3000 + (i * 977) % 9000;
            run_dual(&mut a1, &mut sa, n, 1 << 20, true, |s, k| run_blocks(&mut a, s, k, &mut ta)).unwrap();
            run_dual(&mut b1, &mut sb, n, 1 << 20, true, |s, k| run_blocks(&mut b, s, k, &mut tb)).unwrap();
            assert_eq!((a.pc, a.regs, a.insn_count, a.plain_state()), (b.pc, b.regs, b.insn_count, b.plain_state()), "{why}, call {i}");
            let (x, y) = (a1.as_ref().unwrap(), b1.as_ref().unwrap());
            assert_eq!((x.pc, x.regs, x.insn_count, x.plain_state()), (y.pc, y.regs, y.insn_count, y.plain_state()), "{why}: cpu1, call {i}");
            assert_eq!((sa.periph.cycles, sa.periph.adc_state()), (sb.periph.cycles, sb.periph.adc_state()), "{why}, call {i}");
            let ram = |s: &Soc| (0..s.ram.len() as u32).step_by(4).fold(0u64, |h, w| (h ^ s.ram.read32(w) as u64).wrapping_mul(0x100_0000_01b3));
            assert_eq!(ram(&sa), ram(&sb), "{why}: the RAM, call {i}");
        }
        assert_eq!(sb.loop_skip.probes, 0);
        (sa, a1.unwrap())
    }

    /// A skip past the slices ends before the event that ends cpu0's polling, and core 1 then
    /// runs for the last slice's cycles, not for all that were skipped: cpu0 polls the MASTER pot
    /// (a conversion, 300 reads of it) while its bit 5 is set, then sets the word core 1 polls,
    /// and core 1 goes to work (4000 loads). Core 1 is where it is without the skip after every
    /// run; with the whole span's cycles it would be thousands of loads further.
    #[test]
    fn after_a_skip_past_the_slices_core_1_runs_for_the_last_slice_alone() {
        const Z: u32 = RAM_BASE + 0x3000;
        let mut code = STORE.to_vec();
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&while_set(code.len() as u32));
        // r5 = Z + 128; [r5-128] = r3; spin
        code.extend_from_slice(&[0xc5, 0xff]);
        code.extend_from_slice(&(Z + 128).to_le_bytes());
        code.extend_from_slice(&STORE);
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        let c1_at = code.len() as u32;
        // core 1: r2 = [Z]; while ((r2 & 0x10) == 0) again; then 4000 loads and a spin
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x10, 0x20, 0xfb, 0xff]].concat());
        let work_at = code.len() as u32;
        for _ in 0..4000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        for moves_at in [250_013u64, 300_500, 377_777] {
            let both = |skip: bool| {
                // cpu0: [0x13100] = 0x450 (a conversion of channel 4, the MASTER pot), r2 = [0x13104]
                let (mut cpu, mut soc) = machine(&code, &[(1, 0x13104 + 544), (5, 0x13100 + 128), (3, 0x450)], skip);
                soc.periph.apply(&Action::Adc { ch: 4, value: 0x30 });
                soc.periph.script.push_back((moves_at, Action::Adc { ch: 4, value: 0x50 }));
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = Z + 544;
                (cpu, soc, Some(c1))
            };
            let (soc, c1) = two_cores_with_the_skip_and_without(both, 60, "the pot moves");
            assert!(soc.loop_skip.skipped as u64 > moves_at / 2, "{} of the {moves_at} cycles before the move skipped", soc.loop_skip.skipped);
            assert!(c1.pc >= XIP_BASE + work_at, "core 1 went to work");
        }
    }

    /// Core 1 busy, then polling, then busy again, with cpu0 in a long polling round before and
    /// after: cpu0 polls W (300 loads) until core 1 sets it, then sets the word core 1 polls and
    /// goes round another 300 loads; core 1 works first (so many loads), sets W, polls its word,
    /// and works again once it is set. With core 1's first stretch of every length here (so that
    /// the looks at core 1 fall differently against cpu0 leaving its first loop), both cores are
    /// where they are without the skip after every run. (That a word of core 1's changed after
    /// it was found quiet keeps the skip in the slice is the probe's test, below.)
    #[test]
    fn core_1_from_work_to_polling_and_back_with_cpu0_polling_is_the_same_with_the_skip() {
        const W: u32 = RAM_BASE + 0x2000;
        const MINE: u32 = RAM_BASE + 0x3000;
        for first in (2000..9000).step_by(173) {
            let mut code = Vec::new();
            for _ in 0..300 {
                code.extend_from_slice(&LOAD);
            }
            // while ((r2 & 0x20) == 0) back to 0; r5 = MINE + 128; [MINE] = r3; 300 loads, round again
            let back = (-(code.len() as i32 + 6) / 2) as u16;
            code.extend_from_slice(&[0x60, 0xff, 0x20, 0x20, back as u8, (back >> 8) as u8]);
            code.extend_from_slice(&[0xc5, 0xff]);
            code.extend_from_slice(&(MINE + 128).to_le_bytes());
            code.extend_from_slice(&STORE);
            for _ in 0..300 {
                code.extend_from_slice(&LOAD);
            }
            let back = (-(300 * 4 + 6) / 2i32) as u16;
            code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
            let c1_at = code.len() as u32;
            // core 1: `first` loads; [W] = r3; r2 = [MINE] while its bit 5 is clear; 4000 loads; spin
            for _ in 0..first {
                code.extend_from_slice(&LOAD);
            }
            code.extend_from_slice(&STORE);
            code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x20, 0x20, 0xfb, 0xff]].concat());
            let work_at = code.len() as u32;
            for _ in 0..4000 {
                code.extend_from_slice(&LOAD);
            }
            code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
            let both = |skip: bool| {
                let (mut cpu, soc) = machine(&code, &[(1, W + 544), (5, 0), (3, 0x20)], skip);
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                c1.regs[5] = W + 128;
                c1.regs[3] = 0x20;
                (cpu, soc, Some(c1))
            };
            let (soc, c1) = two_cores_with_the_skip_and_without(both, 12, "core 1's word set");
            assert!(soc.loop_skip.hits > 0 && c1.pc >= XIP_BASE + work_at, "first {first}");
        }
    }

    /// What counts as core 1 quiet (`core1_quiet`), and that the look leaves core 1 and the RAM as
    /// they were: a round that polls a RAM word is, with the word noted; one that stores what the
    /// word held is; one that stores something else, reads a peripheral, does not come round in
    /// time, or comes round with its flags changed is not.
    #[test]
    fn core_1_is_quiet_in_a_round_that_leaves_everything_as_it_was() {
        const W: u32 = RAM_BASE + 0x2000;
        const MINE: u32 = RAM_BASE + 0x3000;
        let again = |len: usize| {
            let o = (-((len + 6) as i32) / 2) as u16;
            [0x60, 0xff, 0x00, 0x20, o as u8, (o >> 8) as u8]
        };
        let round = |body: &[&[u8]]| {
            let mut code = body.concat();
            code.extend_from_slice(&again(code.len()));
            code
        };
        let long: Vec<&[u8]> = (0..300).map(|_| LOAD.as_slice()).collect();
        // (r0 = r4 + 1 with r4 = r0 - 1: the registers as they were, the flags the sum's)
        let cases: [(&str, Vec<u8>, u32, u32, u32, bool); 7] = [
            ("polls a word", round(&[&LOAD]), MINE, 0x20, 0, true),
            ("stores what the word holds", round(&[&LOAD, &STORE]), MINE, 0x20, 0, true),
            ("stores something else", round(&[&LOAD, &STORE]), MINE, 0x21, 0, false),
            ("reads a peripheral", round(&[&LOAD]), 0x13104, 0x20, 0, false),
            ("stores to a peripheral", round(&[&LOAD, &STORE]), MINE, 0x20, 0x13100 + 128, false),
            ("300 loads a round", round(&long), MINE, 0x20, 0, false),
            ("comes round with other flags", round(&[&LOAD, &[0x48, 0x81]]), MINE, 0x20, 0, false),
        ];
        for (what, code, reads, r3, r5, quiet) in cases {
            let (_, mut soc) = machine(&code, &[], true);
            soc.write32(W, 0x20);
            soc.write32(MINE, 7);
            let mut c1 = Cpu::new(XIP_BASE);
            c1.core_id = 1;
            (c1.regs[1], c1.regs[3], c1.regs[5]) = (reads + 544, r3, if r5 == 0 { W + 128 } else { r5 });
            // (r2 as a round leaves it: a first run of the loop has been)
            (c1.regs[0], c1.regs[2], c1.regs[4]) = (10, soc.read32(reads), 9);
            c1.flags = 0xf;
            let before = (c1.plain_state(), c1.insn_count, soc.read32(W), soc.read32(MINE), soc.periph.adc_state(), soc.periph.cycles);
            core1_quiet(&mut c1, &mut soc, 5000);
            assert_eq!((c1.plain_state(), c1.insn_count, soc.read32(W), soc.read32(MINE), soc.periph.adc_state(), soc.periph.cycles), before, "{what}: undone");
            let ls = &soc.loop_skip;
            assert_eq!(ls.beyond > 0, quiet, "{what}");
            if quiet {
                // (its instructions: the 4-byte ones and the branch; the words: the one it loads,
                // and the one it stores, each with what it held)
                let stores = code.len() > 10;
                let words: &[(u32, u32)] = if stores { &[(MINE - RAM_BASE, 7), (W - RAM_BASE, 0x20)] } else { &[(MINE - RAM_BASE, 7)] };
                assert_eq!((ls.beyond, ls.c1_round, ls.c1_words.as_slice(), ls.c1_was), (5000, (code.len() as u32 - 6) / 4 + 1, words, (false, false, false)), "{what}");
            } else {
                assert!(ls.c1_words.is_empty(), "{what}");
            }
        }
        // asleep: quiet with nothing to read, and no round to count
        let (_, mut soc) = machine(&round(&[&LOAD]), &[], true);
        let mut c1 = Cpu::new(XIP_BASE);
        soc.cpu1_idle = true;
        core1_quiet(&mut c1, &mut soc, 4000);
        assert_eq!((soc.loop_skip.beyond, soc.loop_skip.c1_round, soc.loop_skip.c1_words.len(), soc.loop_skip.c1_was), (4000, 0, 0, (false, false, true)));
        // one that misreads its loads is quiet asleep, and never awake: a round of it draws from
        // the generator
        for (asleep, quiet) in [(true, true), (false, false)] {
            let (_, mut soc) = machine(&round(&[&LOAD]), &[], true);
            soc.write32(MINE, 7);
            soc.flaky_core1 = Some(crate::flaky::FlakyCore1::new(0.0, 1));
            soc.cpu1_idle = asleep;
            let mut c1 = Cpu::new(XIP_BASE);
            c1.core_id = 1;
            (c1.regs[1], c1.regs[2]) = (MINE + 544, 7);
            core1_quiet(&mut c1, &mut soc, 4000);
            assert_eq!(soc.loop_skip.beyond > 0, quiet, "misreading, asleep {asleep}");
        }
    }

    /// The probe's part of it: a round of cpu0's found with more than the slice allowed is skipped
    /// past the slice only while the words core 1's round read hold what they held, and cpu0's
    /// round stores to none of them.
    #[test]
    fn a_probe_skips_past_the_slice_only_with_core_1s_words_as_they_were() {
        const W: u32 = RAM_BASE + 0x2000;
        const MINE: u32 = RAM_BASE + 0x3000;
        // cpu0: [W] = r3 (what it holds), 300 loads of another word, round again
        let mut code = STORE.to_vec();
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(code.len() as i32 + 6) / 2) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        let run_as = |reads: &[(u32, u32)], beyond: u32, woken: bool| {
            let (mut cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544), (5, W + 128), (3, 0x20)], true);
            soc.write32(W, 0x20);
            soc.write32(MINE, 7);
            soc.periph.next_due = 1_000_000;
            soc.loop_skip.c1_words = reads.to_vec();
            soc.loop_skip.c1_was = core1_stands(&soc);
            if woken {
                soc.cpu1_idle = !soc.cpu1_idle; // (since the look)
            }
            (probe_loop(&mut cpu, &mut soc, 1024, beyond), soc.loop_skip.cut)
        };
        let run = |reads: &[(u32, u32)], beyond: u32| run_as(reads, beyond, false);
        let l = 302;
        let in_slice = 1024 / l * l;
        assert_eq!(run(&[], 0), (in_slice, true), "no word of the slice beyond: the slice's rounds, and cut short");
        assert_eq!(run(&[(MINE - RAM_BASE, 7)], 50_000).0, (1024 + 50_000) / l * l, "core 1's word as it was");
        assert_eq!(run(&[], 50_000).0, (1024 + 50_000) / l * l, "core 1 asleep: no word to hold");
        assert_eq!(run(&[(MINE - RAM_BASE, 8)], 50_000).0, in_slice, "core 1's word has changed");
        assert_eq!(run(&[(W - RAM_BASE, 0x20)], 50_000).0, in_slice, "core 1 reads the word cpu0's round stores");
        assert_eq!(run_as(&[], 50_000, true).0, in_slice, "core 1 is not asleep, held or awake as the look found it");
    }

    // ===== review262 experiments =====
    fn rv_pot_poll() -> Vec<u8> {
        let mut code = STORE.to_vec();
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&while_set(code.len() as u32));
        code
    }

    /// T1: core 1's round stores a word blindly (the value it held at the look); cpu0 changes the
    /// word after the look and then polls it.
    #[test]
    fn core_1_storing_a_word_it_does_not_read_and_the_word_changed_in_line() {
        const W: u32 = RAM_BASE + 0x2000;
        let mut code = rv_pot_poll();
        code.extend_from_slice(&imm32(5, W + 128));
        code.extend_from_slice(&STORE);
        code.extend_from_slice(&imm32(1, W + 544));
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x20, 0x20, 0xfb, 0xff]].concat());
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        let c1_at = code.len() as u32;
        code.extend_from_slice(&[STORE.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        let mut bad = vec![];
        for j in 0..80u64 {
            let moves_at = 250_013 + j * 29;
            let both = |skip: bool| {
                let (mut cpu, mut soc) = machine(&code, &[(1, 0x13104 + 544), (5, 0x13100 + 128), (3, 0x450)], skip);
                soc.periph.apply(&Action::Adc { ch: 4, value: 0x30 });
                soc.periph.script.push_back((moves_at, Action::Adc { ch: 4, value: 0x50 }));
                soc.write32(W, 0x20);
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[5] = W + 128;
                c1.regs[3] = 0x20;
                (cpu, soc, Some(c1))
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| two_cores_with_the_skip_and_without(both, 60, "blind store")));
            if r.is_err() {
                bad.push(moves_at);
            }
        }
        assert!(bad.is_empty(), "differs for {} of 80 event times: {bad:?}", bad.len());
    }

    /// T2: core 1 paused at the look; cpu0 resumes it after the look and then polls.
    #[test]
    fn core_1_resumed_in_line_after_a_look_that_found_it_held() {
        const MINE: u32 = RAM_BASE + 0x3000;
        let mut code = rv_pot_poll();
        code.extend_from_slice(&imm32(3, 8));
        code.extend_from_slice(&imm32(5, 0x1eee004 + 128));
        code.extend_from_slice(&STORE);
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(300 * 4 + 6) / 2i32) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        let c1_at = code.len() as u32;
        for _ in 0..60000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        let mut bad = vec![];
        for j in 0..80u64 {
            let moves_at = 250_013 + j * 29;
            let both = |skip: bool| {
                let (mut cpu, mut soc) = machine(&code, &[(1, 0x13104 + 544), (5, 0x13100 + 128), (3, 0x450)], skip);
                soc.periph.apply(&Action::Adc { ch: 4, value: 0x30 });
                soc.periph.script.push_back((moves_at, Action::Adc { ch: 4, value: 0x50 }));
                soc.paused[1] = true;
                soc.cpu1_released_once = true;
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                (cpu, soc, Some(c1))
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| two_cores_with_the_skip_and_without(both, 60, "resumed")));
            if r.is_err() {
                bad.push(moves_at);
            }
        }
        assert!(bad.is_empty(), "differs for {} of 80 event times: {bad:?}", bad.len());
    }

    /// T3: the PR's quiet case with a flaky core 1.
    #[test]
    fn a_misreading_core_1_draws_from_its_generator_as_without_the_skip() {
        const W: u32 = RAM_BASE + 0x2000;
        const MINE: u32 = RAM_BASE + 0x3000;
        let mut code = STORE.to_vec();
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(code.len() as i32 + 6) / 2) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        let c1_at = code.len() as u32;
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        for rate in [0.0, 0.02] {
            let mk = |skip: bool| {
                let (mut cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544), (5, W + 128), (3, 0x20)], skip);
                soc.write32(W, 0x20);
                soc.flaky_core1 = Some(FlakyCore1::new(rate, 7));
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                (cpu, soc, Some(c1))
            };
            let (mut a, mut sa, mut a1) = mk(true);
            let (mut b, mut sb, mut b1) = mk(false);
            let (mut ta, mut tb) = (false, false);
            let mut first = None;
            for i in 0..100u32 {
                let n = 3000 + (i * 977) % 9000;
                run_dual(&mut a1, &mut sa, n, 1 << 20, true, |s, k| run_blocks(&mut a, s, k, &mut ta)).unwrap();
                run_dual(&mut b1, &mut sb, n, 1 << 20, true, |s, k| run_blocks(&mut b, s, k, &mut tb)).unwrap();
                let (x, y) = (a1.as_ref().unwrap(), b1.as_ref().unwrap());
                let (fa, fb) = (sa.flaky_core1.as_ref().unwrap(), sb.flaky_core1.as_ref().unwrap());
                if first.is_none() && ((x.pc, x.regs, x.insn_count) != (y.pc, y.regs, y.insn_count) || (fa.loads, fa.misreads) != (fb.loads, fb.misreads)) {
                    first = Some((i, x.regs[2], y.regs[2], x.insn_count, y.insn_count, fa.loads, fb.loads, fa.misreads, fb.misreads));
                }
            }
            assert!(first.is_none(), "rate {rate}: skipped {} first difference (call, r2 a/b, insns a/b, loads a/b, misreads a/b) {first:?}", sa.loop_skip.skipped);
        }
    }

    /// T4: a watchdog reset in the last slice of a skip past the slices; core 1 released again.
    #[test]
    fn a_watchdog_reset_in_the_last_slice_of_a_skip_past_the_slices() {
        const MINE: u32 = RAM_BASE + 0x3000;
        // cpu0: 2000 loads, the release, then 300 loads round and round (never feeds)
        let mut code = vec![];
        for _ in 0..2000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&STORE);
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(300 * 4 + 6) / 2i32) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        let c1_at = code.len() as u32;
        code.extend_from_slice(&imm32(1, MINE + 544));
        for _ in 0..3000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        let both = |skip: bool| {
            let (mut cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544), (5, 0x10008 + 128), (3, 8)], skip);
            p33(&mut soc, 0x00, 0x80, 0x40);
            p33(&mut soc, 0x20, 0x80, 0x10);
            soc.write32(0x01c7_fff8, XIP_BASE + c1_at);
            cpu.jit_on = true;
            (cpu, soc, None)
        };
        let (soc, _) = two_cores_with_the_skip_and_without(both, 60, "watchdog reset");
        assert!(soc.resets >= 1 && soc.loop_skip.skipped > 100_000, "resets {} skipped {}", soc.resets, soc.loop_skip.skipped);
    }

    /// T6: the PR's untested branch: cpu0 ends its run early (a release latched) in the last
    /// slice after a skip past the slices.
    #[test]
    fn cpu0_releasing_core_1_in_the_last_slice_of_a_skip_past_the_slices() {
        const MINE: u32 = RAM_BASE + 0x3000;
        let mut code = rv_pot_poll();
        code.extend_from_slice(&imm32(3, 8));
        code.extend_from_slice(&imm32(5, 0x10008 + 128));
        code.extend_from_slice(&STORE);
        for _ in 0..5000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        let c1_at = code.len() as u32;
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        let mut early = 0;
        for j in 0..40u64 {
            let moves_at = 250_013 + j * 53;
            let both = |skip: bool| {
                let (mut cpu, mut soc) = machine(&code, &[(1, 0x13104 + 544), (5, 0x13100 + 128), (3, 0x450)], skip);
                soc.periph.apply(&Action::Adc { ch: 4, value: 0x30 });
                soc.periph.script.push_back((moves_at, Action::Adc { ch: 4, value: 0x50 }));
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                (cpu, soc, Some(c1))
            };
            let (soc, _) = two_cores_with_the_skip_and_without(both, 40, "release in the last slice");
            assert!(soc.cpu1_release);
            early += (soc.loop_skip.skipped > 200_000) as u32;
        }
        assert!(early > 0);
    }

    /// cpu0 polling (300 loads of the word r1 points at, round again) with a TIMER5 interrupt whose
    /// handler acknowledges it, stores r3 at [r5-128] and returns.
    fn rv_isr_machine(code: &[u8], isr_at: u32, prd: u32, regs: &[(usize, u32)], skip: bool) -> (Cpu, Soc) {
        let mut all = regs.to_vec();
        all.extend_from_slice(&[(6, 0x10900), (7, 0x4001)]);
        let (mut cpu, mut soc) = machine(code, &all, skip);
        soc.write32(0x1eef100 + 7 * 4, 0x3 << 28); // IRQ 63 (TIMER5) enabled, priority 1
        soc.write32(VEC_BASE + 4 * 63, XIP_BASE + isr_at);
        soc.write32(0x10908, prd);
        soc.write32(0x10900, 1);
        cpu.ie = true;
        cpu.sreg_store[0] |= 0x100;
        cpu.jit_on = true;
        (cpu, soc)
    }
    fn rv_isr_code() -> (Vec<u8>, u32) {
        let mut code = vec![];
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(300 * 4 + 6) / 2i32) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        let isr_at = code.len() as u32;
        code.extend_from_slice(&st(6, 7));
        code.extend_from_slice(&STORE);
        code.extend_from_slice(&[0x81, 0x00]);
        (code, isr_at)
    }

    /// T1b: core 1's round stores a word blindly; cpu0's interrupt handler stores another value
    /// there; cpu0's polling round reads the word.
    #[test]
    fn a_handler_changing_a_word_core_1_stores_without_reading() {
        const W: u32 = RAM_BASE + 0x2000;
        let (mut code, isr_at) = rv_isr_code();
        let c1_at = code.len() as u32;
        code.extend_from_slice(&[STORE.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        let mut bad = vec![];
        let mut isrs = 0;
        for prd in (3000..3400).step_by(20) {
            let both = |skip: bool| {
                let (cpu, mut soc) = rv_isr_machine(&code, isr_at, prd, &[(1, W + 544), (5, W + 128), (3, 0x450)], skip);
                soc.write32(W, 0x20);
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[5] = W + 128;
                c1.regs[3] = 0x20;
                (cpu, soc, Some(c1))
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| two_cores_with_the_skip_and_without(both, 100, "blind store, isr")));
            match r {
                Err(_) => bad.push(prd),
                Ok((soc, _)) => {
                    assert!(soc.loop_skip.skipped > 100_000, "skipped {}", soc.loop_skip.skipped);
                    isrs += 1;
                }
            }
        }
        assert!(bad.is_empty(), "differs for {} of 20 periods (same for {isrs}): {bad:?}", bad.len());
    }

    /// T2b: core 1 held at the look; cpu0's interrupt handler resumes it; cpu0 polls on.
    #[test]
    fn a_handler_resuming_a_core_1_the_look_found_held() {
        const MINE: u32 = RAM_BASE + 0x3000;
        let (mut code, isr_at) = rv_isr_code();
        let c1_at = code.len() as u32;
        for _ in 0..200000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        let mut bad = vec![];
        for prd in (3000..3400).step_by(20) {
            let both = |skip: bool| {
                let (cpu, mut soc) = rv_isr_machine(&code, isr_at, prd, &[(1, RAM_BASE + 0x1000 + 544), (5, 0x1eee004 + 128), (3, 8)], skip);
                soc.paused[1] = true;
                soc.cpu1_released_once = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                (cpu, soc, Some(c1))
            };
            let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| two_cores_with_the_skip_and_without(both, 100, "resumed by isr")));
            match r {
                Err(_) => bad.push(prd),
                Ok((soc, c1)) => assert!(soc.loop_skip.skipped > 10_000 && !soc.core_paused(1) && c1.insn_count > 1000, "skipped {} c1 {}", soc.loop_skip.skipped, c1.insn_count),
            }
        }
        assert!(bad.is_empty(), "differs for {} of 20 periods: {bad:?}", bad.len());
    }

    /// T5: a short remainder of a slice after a lock hand-over (injected: the runner's closure ends
    /// cpu0's run 100 instructions short of the slice with `waits[0]` set and the lock free, as
    /// when core 1 released it in its run), core 1 in a round of 201 instructions.
    #[test]
    fn what_is_left_of_a_slice_after_a_lock_wait_gets_no_look() {
        const MINE: u32 = RAM_BASE + 0x3000;
        let mut code = vec![];
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(300 * 4 + 6) / 2i32) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        let c1_at = code.len() as u32;
        for _ in 0..200 {
            code.extend_from_slice(&LOAD);
        }
        let back = (-(200 * 4 + 6) / 2i32) as u16;
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
        for inject in [false, true] {
            let mk = |skip: bool| {
                let (mut cpu, soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544)], skip);
                cpu.jit_on = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                (cpu, soc, Some(c1), false, false)
            };
            let mut ms = [mk(true), mk(false)];
            const X: u64 = 8192 * 5 + 924;
            let mut first = None;
            for call in 0..12 {
                for (cpu, soc, c1, t, fired) in ms.iter_mut() {
                    run_dual(c1, soc, 8192, 1 << 20, true, |s, k| {
                        if inject && !*fired && cpu.insn_count + k as u64 > X {
                            *fired = true;
                            s.loop_skip.beyond = 0;
                            let r = run_blocks(cpu, s, (X - cpu.insn_count) as u32, t);
                            s.waits[0] = Some(Wait::Lock);
                            // (and a look due at once, were one made before what is left of a slice)
                            (s.loop_skip.cut, s.loop_skip.next_try, s.loop_skip.c1_next, s.loop_skip.credit) = (true, 0, 0, CREDIT_MAX);
                            return r;
                        }
                        run_blocks(cpu, s, k, t)
                    })
                    .unwrap();
                }
                let st = |m: &(Cpu, Soc, Option<Cpu>, bool, bool)| {
                    let c1 = m.2.as_ref().unwrap();
                    (m.0.pc, m.0.insn_count, m.1.periph.cycles, c1.pc - XIP_BASE - c1_at, c1.insn_count, m.4)
                };
                if first.is_none() && st(&ms[0]) != st(&ms[1]) {
                    first = Some((call, st(&ms[0]), st(&ms[1])));
                }
            }
            eprintln!("inject {inject}: skipped {} of {}; first difference (call, with skip, without: cpu0 pc, insns, cycles, core 1 offset, insns, fired) {first:?}", ms[0].1.loop_skip.skipped, ms[0].1.periph.cycles);
            assert!(ms[0].1.loop_skip.skipped > 50_000);
            assert_eq!(first.is_some(), false, "inject {inject}");
        }
    }

    /// T7 (the watchdog across skips, one core, not new in this PR): the key that ends the feeding
    /// loop at every phase of the round; the resets' cycles with the skip and without.
    #[test]
    fn the_watchdog_resets_where_it_would_without_the_skip() {
        let setup = |soc: &mut Soc| {
            p33(soc, 0x00, 0x80, 0x40);
            p33(soc, 0x20, 0x80, 0x10);
        };
        let mut bad = vec![];
        for key_at in 2_000_003u64..2_000_043 {
            let mut resets = vec![];
            for (jit, skip) in [(false, false), (false, true), (true, false), (true, true)] {
                let (mut cpu, mut soc) = machine(&FEED, &[], skip);
                cpu.jit_on = jit;
                setup(&mut soc);
                soc.periph.script.push_back((key_at, Action::Key { id: KEY, down: true }));
                let (mut ticked, mut at) = (false, vec![]);
                while soc.periph.cycles < 3_000_000 {
                    run_blocks(&mut cpu, &mut soc, 7919, &mut ticked).unwrap();
                    if soc.resets as usize > at.len() {
                        at.push(soc.periph.cycles / 7919);
                    }
                }
                resets.push((at, soc.resets));
            }
            if resets.iter().any(|r| *r != resets[0]) {
                bad.push((key_at, resets));
            }
        }
        assert!(bad.is_empty(), "{} of 40: {:?}", bad.len(), &bad[..bad.len().min(3)]);
    }

    /// T9: random two-core machines: cpu0 polling with a TIMER5 handler that stores one word;
    /// core 1 in a random round of loads and stores over the same few words; random call lengths.
    #[test]
    fn six_hundred_random_two_core_machines_with_a_handler_are_the_same_with_the_skip() {
        let mut seed = 0x1234_5678_9abc_def1u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let word = |i: u64| RAM_BASE + 0x2000 + 0x100 * i as u32;
        let (mut same, mut explained, mut other) = (0, 0, vec![]);
        for case in 0..600 {
            let (a, b, c, x, y) = (rnd(4), rnd(4), rnd(4), rnd(4), rnd(4));
            let (bv, cv, xv) = (0x20 + rnd(2) as u32, 0x20 + rnd(2) as u32, 0x20 + rnd(2) as u32);
            let init: Vec<u32> = (0..4).map(|_| 0x20 + rnd(2) as u32).collect();
            let prd = 2000 + rnd(3000) as u32;
            let ops: Vec<u64> = (0..1 + rnd(5)).map(|_| rnd(3)).collect();
            let pad = rnd(40);
            let (mut code, isr_at) = rv_isr_code();
            let c1_at = code.len() as u32;
            let mut c1_code = vec![];
            for &op in &ops {
                match op {
                    0 => c1_code.extend_from_slice(&LOAD),
                    1 => c1_code.extend_from_slice(&STORE),
                    _ => c1_code.extend_from_slice(&st(6, 7)),
                }
            }
            for _ in 0..pad {
                c1_code.extend_from_slice(&LOAD);
            }
            let back = (-(c1_code.len() as i32 + 6) / 2) as u16;
            c1_code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
            code.extend_from_slice(&c1_code);
            let lens: Vec<u32> = (0..80).map(|_| 1 + rnd(30_000) as u32).collect();
            let mk = |skip: bool| {
                let (cpu, mut soc) = rv_isr_machine(&code, isr_at, prd, &[(1, word(y) + 544), (5, word(x) + 128), (3, xv)], skip);
                for i in 0..4 {
                    soc.write32(word(i), init[i as usize]);
                }
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                (c1.regs[1], c1.regs[5], c1.regs[3], c1.regs[6], c1.regs[7]) = (word(a) + 544, word(b) + 128, bv, word(c), cv);
                (cpu, soc, Some(c1), false)
            };
            let mut ms = [mk(true), mk(false)];
            let mut differs = false;
            for &n in &lens {
                for (cpu, soc, c1, t) in ms.iter_mut() {
                    run_dual(c1, soc, n, 1 << 20, true, |s, k| run_blocks(cpu, s, k, t)).unwrap();
                }
                let st = |m: &(Cpu, Soc, Option<Cpu>, bool)| {
                    let c1 = m.2.as_ref().unwrap();
                    (m.0.pc, m.0.regs, m.0.insn_count, m.0.plain_state(), c1.pc, c1.regs, c1.insn_count, c1.plain_state(), m.1.periph.cycles, (0..4).map(|i| m.1.ram.read32(word(i) - RAM_BASE)).collect::<Vec<_>>())
                };
                if st(&ms[0]) != st(&ms[1]) {
                    differs = true;
                    break;
                }
            }
            // what B1 predicts: the handler stores another value to a word core 1's round stores
            // before it reads it (or never reads)
            let mut blind = vec![];
            let mut read = vec![];
            for &op in &ops {
                match op {
                    0 => read.push(a),
                    1 if !read.contains(&b) => blind.push((b, bv)),
                    2 if !read.contains(&c) => blind.push((c, cv)),
                    _ => {}
                }
            }
            if pad > 0 {
                read.push(a);
            }
            let b1 = blind.iter().any(|&(w, v)| w == x && v != xv);
            if !differs {
                same += 1;
            } else if b1 {
                explained += 1;
            } else {
                other.push(case);
            }
        }
        assert!(explained == 0 && other.is_empty(), "{same} the same; {explained} differ where core 1 stores a word it does not read; others: {other:?}");
    }

    /// T10: core 1 asleep (or polling) with a TIMER5 interrupt of its own bank; cpu0 polling.
    #[test]
    fn core_1_woken_by_its_own_interrupt_after_skips_past_the_slices() {
        const MINE: u32 = RAM_BASE + 0x3000;
        for asleep in [true, false] {
            let mut code = vec![];
            for _ in 0..300 {
                code.extend_from_slice(&LOAD);
            }
            let back = (-(300 * 4 + 6) / 2i32) as u16;
            code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, back as u8, (back >> 8) as u8]);
            let c1_at = code.len() as u32;
            if asleep {
                code.extend_from_slice(&[0x01, 0x00, 0x60, 0xff, 0x00, 0x20, 0xfc, 0xff]);
            } else {
                code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
            }
            let isr_at = code.len() as u32;
            code.extend_from_slice(&st(6, 7));
            code.extend_from_slice(&add1(4));
            code.extend_from_slice(&[0x81, 0x00]);
            let mut total = 0;
            for prd in (1500..2500).step_by(37) {
                let both = |skip: bool| {
                    let (mut cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544)], skip);
                    soc.write32(0x1eef300 + 7 * 4, 0x3 << 28); // TIMER5 in core 1's bank only
                    soc.write32(VEC_BASE + 4 * 63, XIP_BASE + isr_at);
                    soc.write32(0x10908, prd);
                    soc.write32(0x10900, 1);
                    cpu.jit_on = true;
                    let mut c1 = Cpu::new(XIP_BASE + c1_at);
                    c1.core_id = 1;
                    c1.jit_on = true;
                    c1.ie = true;
                    c1.sreg_store[0] |= 0x100;
                    (c1.regs[1], c1.regs[6], c1.regs[7]) = (MINE + 544, 0x10900, 0x4001);
                    (cpu, soc, Some(c1))
                };
                let (soc, c1) = two_cores_with_the_skip_and_without(both, 100, "core 1's interrupt");
                assert!(c1.regs[4] > 3 && soc.loop_skip.skipped * 2 > soc.periph.cycles, "asleep {asleep}: {} interrupts, {} of {} skipped", c1.regs[4], soc.loop_skip.skipped, soc.periph.cycles);
                assert_eq!(soc.cpu1_idle, asleep);
                total += c1.regs[4];
            }
            eprintln!("asleep {asleep}: the same over 28 periods, {total} interrupts taken by core 1");
        }
    }

    /// A chip reset drops what a skip past the slice kept for core 1's run: core 1 is held
    /// again, and its first run after the next release is not that slice's.
    #[test]
    fn a_chip_reset_drops_what_a_skip_past_the_slice_kept_for_core_1() {
        let (mut cpu, mut soc) = machine(&[0x20, 0x00].repeat(8), &[], true);
        let mut t = false;
        run_blocks(&mut cpu, &mut soc, 1, &mut t).unwrap(); // (the boot state taken)
        soc.loop_skip.passed = Some((1234, 3, 100));
        soc.reset_req = Some(crate::p33::P33::RST_SOFT);
        run_blocks(&mut cpu, &mut soc, 4, &mut t).unwrap();
        assert_eq!((soc.resets, soc.loop_skip.passed), (1, None));
    }


    // ===== review262b: the second reading of the fixes =====

    /// `if ((r2 & 0) == 0) goto` back over `len` bytes of body: round again, always.
    fn again(len: usize) -> [u8; 6] {
        let o = (-((len + 6) as i32) / 2) as u16;
        [0x60, 0xff, 0x00, 0x20, o as u8, (o >> 8) as u8]
    }

    /// cpu0 polling (`loads` loads of the word r1 points at, round again) with a TIMER5 handler that
    /// acknowledges, runs `pad` loads, then `body`, and returns. A handler of some hundred
    /// instructions is cut by a slice's end often: the look before the next slice is then made with
    /// cpu0 inside the handler, and the probe that follows it in that slice comes after `body`.
    fn isr_code(loads: usize, pad: usize, body: &[u8]) -> (Vec<u8>, u32) {
        let mut code = vec![];
        for _ in 0..loads {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&again(loads * 4));
        let isr_at = code.len() as u32;
        code.extend_from_slice(&st(6, 7));
        for _ in 0..pad {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(body);
        code.extend_from_slice(&[0x81, 0x00]);
        (code, isr_at)
    }

    /// Both machines run in step (as `two_cores_with_the_skip_and_without`), a difference reported
    /// instead of asserted; Ok: the machine with the skip.
    fn same(mut both: impl FnMut(bool) -> (Cpu, Soc, Option<Cpu>), lens: &[u32]) -> Result<Soc, String> {
        let (mut a, mut sa, mut a1) = both(true);
        let (mut b, mut sb, mut b1) = both(false);
        let (mut ta, mut tb) = (false, false);
        for (i, &n) in lens.iter().enumerate() {
            run_dual(&mut a1, &mut sa, n, 1 << 20, true, |s, k| run_blocks(&mut a, s, k, &mut ta)).unwrap();
            run_dual(&mut b1, &mut sb, n, 1 << 20, true, |s, k| run_blocks(&mut b, s, k, &mut tb)).unwrap();
            let st = |c: &Cpu, c1: &Option<Cpu>, s: &Soc| {
                let c1 = c1.as_ref().map(|x| (x.pc, x.regs, x.insn_count, x.plain_state()));
                let ram = (0..s.ram.len() as u32).step_by(4).fold(0u64, |h, w| (h ^ s.ram.read32(w) as u64).wrapping_mul(0x100_0000_01b3));
                (c.pc, c.regs, c.insn_count, c.plain_state(), c1, s.periph.cycles, s.paused, s.cpu1_idle, s.lock_owner, s.resets, ram)
            };
            let (x, y) = (st(&a, &a1, &sa), st(&b, &b1, &sb));
            if x != y {
                let c1 = |v: &Option<(u32, [u32; 16], u64, Option<PlainState>)>| v.map(|v| (v.0, v.2));
                return Err(format!("call {i}: cpu0 pc/insns {:#x}/{} vs {:#x}/{}, core 1 pc/insns {:x?} vs {:x?}, cycles {} vs {}, ram same {}", x.0, x.2, y.0, y.2, c1(&x.4), c1(&y.4), x.5, y.5, x.10 == y.10));
            }
        }
        assert_eq!(sb.loop_skip.probes, 0);
        Ok(sa)
    }
    fn lens(calls: u32) -> Vec<u32> {
        (0..calls).map(|i| 3000 + (i * 977) % 9000).collect()
    }

    /// Fix 1, end to end (kills: `QuietBus::store` not noting the word). Core 1's round stores a
    /// word without loading it (the value it holds); cpu0's handler, 400 loads long, stores another
    /// value there at its end; cpu0's round polls the word. Where a slice ends inside the handler,
    /// the look comes before the handler's store and the probe after it.
    #[test]
    fn a_long_handler_changing_a_word_core_1_stores_blindly() {
        const W: u32 = RAM_BASE + 0x2000;
        let (mut code, isr_at) = isr_code(300, 400, &STORE);
        let c1_at = code.len() as u32;
        code.extend_from_slice(&[STORE.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        let (mut bad, mut skipped) = (vec![], 0);
        for prd in (3000..3400).step_by(20) {
            let both = |skip: bool| {
                let (cpu, mut soc) = rv_isr_machine(&code, isr_at, prd, &[(1, W + 544), (5, W + 128), (3, 0x450)], skip);
                soc.write32(W, 0x20);
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[5] = W + 128;
                c1.regs[3] = 0x20;
                (cpu, soc, Some(c1))
            };
            match same(both, &lens(100)) {
                Err(e) => bad.push((prd, e)),
                Ok(soc) => skipped += soc.loop_skip.skipped,
            }
        }
        assert!(bad.is_empty(), "differs for {} of 20 periods: {:?}", bad.len(), &bad[..bad.len().min(2)]);
        assert!(skipped > 1_000_000, "skipped {skipped}");
    }

    /// Fix 2, end to end, both ways (kills: `core1_stands(soc) == ls.c1_was` taken out of the
    /// probe). Core 1 held at the look and resumed by the handler's last instructions; and core 1
    /// polling at the look and held by them.
    #[test]
    fn a_long_handler_resuming_or_holding_core_1_after_the_look() {
        const MINE: u32 = RAM_BASE + 0x3000;
        for resume in [true, false] {
            let body = [imm32(4, if resume { 8 } else { 4 }), st(0, 4).to_vec()].concat();
            let (mut code, isr_at) = isr_code(300, 400, &body);
            let c1_at = code.len() as u32;
            if resume {
                for _ in 0..200000 {
                    code.extend_from_slice(&LOAD);
                }
                code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
            } else {
                code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
            }
            let mut bad = vec![];
            for prd in (3000..3400).step_by(20) {
                let both = |skip: bool| {
                    let (cpu, mut soc) = rv_isr_machine(&code, isr_at, prd, &[(1, RAM_BASE + 0x1000 + 544), (0, 0x1eee004)], skip);
                    soc.paused[1] = resume;
                    soc.cpu1_released_once = true;
                    let mut c1 = Cpu::new(XIP_BASE + c1_at);
                    c1.core_id = 1;
                    c1.jit_on = true;
                    c1.regs[1] = MINE + 544;
                    (cpu, soc, Some(c1))
                };
                match same(both, &lens(100)) {
                    Err(e) => bad.push((prd, e)),
                    Ok(soc) => assert!(soc.loop_skip.skipped > 10_000 && soc.core_paused(1) != resume, "skipped {}", soc.loop_skip.skipped),
                }
            }
            assert!(bad.is_empty(), "resume {resume}: differs for {} of 20 periods: {:?}", bad.len(), &bad[..bad.len().min(2)]);
        }
    }

    /// Fix 5, without injection (kills: `k == SLICE` taken out of the look's condition). Core 1
    /// holds the hardware lock through `work` instructions, releases it and polls in a round of 201;
    /// cpu0 polls in a round of 51 (its skips inside a slice pay, so its probes do not back off) and
    /// its TIMER5 handler takes the lock. The first interrupt (cycle 9600, in the slice that begins
    /// when the first look's wait is over, so no look is made before that slice) finds the lock
    /// held: core 1 runs to its `lockclr`, and what is left of the slice is cpu0's, with core 1
    /// polling. Where that is less than core 1's round, its run after it ends inside the round.
    #[test]
    fn what_is_left_of_a_slice_after_a_real_lock_wait_gets_no_look() {
        const MINE: u32 = RAM_BASE + 0x3000;
        let body = [LOCKSET, LOCKCLR].concat();
        let (code0, isr_at) = isr_code(50, 0, &body);
        let (mut bad, mut waited, mut short) = (vec![], 0, 0);
        for work in (9650..10300).step_by(13) {
            let mut code = code0.clone();
            let c1_at = code.len() as u32;
            for _ in 0..work {
                code.extend_from_slice(&NOP);
            }
            code.extend_from_slice(&LOCKCLR);
            let poll_at = code.len() as u32;
            for _ in 0..200 {
                code.extend_from_slice(&LOAD);
            }
            code.extend_from_slice(&again(800));
            let both = |skip: bool| {
                let (cpu, mut soc) = rv_isr_machine(&code, isr_at, 240, &[(1, RAM_BASE + 0x1000 + 544)], skip);
                soc.lock_owner = Some(1);
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                (cpu, soc, Some(c1))
            };
            // (the scenario is the one meant: without the skip, core 1 gets the lock's hand-over in
            // the slice of the first interrupt and is polling at that call's end)
            let (mut b, mut sb, mut b1) = both(false);
            let mut tb = false;
            run_dual(&mut b1, &mut sb, 8192, 1 << 20, true, |s, k| run_blocks(&mut b, s, k, &mut tb)).unwrap();
            assert!(sb.lock_owner == Some(1), "work {work}: the lock still held after 8192");
            let mut ks = vec![];
            run_dual(&mut b1, &mut sb, 8192, 1 << 20, true, |s, k| {
                ks.push(k);
                run_blocks(&mut b, s, k, &mut tb)
            })
            .unwrap();
            let left = ks.iter().copied().filter(|&k| k != SLICE).min();
            waited += left.is_some() as u32;
            short += left.is_some_and(|k| k < 201) as u32;
            assert!(sb.lock_owner.is_none() && b1.as_ref().unwrap().pc >= XIP_BASE + poll_at, "work {work}: core 1 polls after the hand-over");
            if let Err(e) = same(both, &[8192; 6]) {
                bad.push((work, left, e));
            }
        }
        assert!(waited >= 20 && short >= 5, "{waited} machines with a hand-over inside a slice, {short} with less than core 1's round left of it");
        assert!(bad.is_empty(), "differs for {} of 50: {:?}", bad.len(), &bad[..bad.len().min(3)]);
    }

    /// The probe's rule that cpu0's rounds store to none of core 1's words, end to end (kills:
    /// `!ls.log.iter().any(..)` taken out). Both cores take and free the same byte lock in their
    /// rounds (`testset; ifeq goto` back; the word cleared). Each round leaves the byte as it was,
    /// and a look made while cpu0 does not hold it finds core 1 quiet; but a slice that ends with
    /// cpu0 holding it has core 1 spin instead of going round.
    #[test]
    fn both_cores_taking_one_byte_lock_in_their_rounds() {
        let cpu0 = [&testset(2)[..], &IFEQ_BACK, &[NOP; 30].concat(), &st(1, 0), &[NOP; 60].concat(), &goto_r(6)].concat();
        let c1_at = cpu0.len() as u32;
        let code = [&cpu0[..], &testset(2), &IFEQ_BACK, &[NOP; 20].concat(), &st(1, 0), &goto_r(6)].concat();
        let both = |skip: bool| {
            let (mut cpu, soc) = machine(&code, &[(1, WORD), (2, WORD), (6, XIP_BASE)], skip);
            cpu.jit_on = true;
            let mut c1 = Cpu::new(XIP_BASE + c1_at);
            c1.core_id = 1;
            c1.jit_on = true;
            (c1.regs[1], c1.regs[2], c1.regs[6]) = (WORD, WORD, XIP_BASE + c1_at);
            (cpu, soc, Some(c1))
        };
        let soc = same(both, &lens(200)).unwrap();
        assert!(soc.loop_skip.hits > 10, "cpu0's round found {} times", soc.loop_skip.hits);
    }

    const RB_CASES: u32 = 100;

    /// Random two-core machines with a handler long enough to be cut by a slice's end, whose last
    /// instructions store to the words core 1's round uses, hold core 1 or resume it; core 1 in a
    /// random round, asleep, busy first, or held from the start.
    #[test]
    fn random_two_core_machines_with_long_handlers() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let word = |i: u64| RAM_BASE + 0x2000 + 0x100 * i as u32;
        let (mut bad, mut skipped, mut past) = (vec![], 0u64, 0);
        for case in 0..RB_CASES {
            let (a, b, c, y) = (rnd(4), rnd(4), rnd(4), rnd(4));
            let (bv, cv) = (0x20 + rnd(2) as u32, 0x20 + rnd(2) as u32);
            let init: Vec<u32> = (0..4).map(|_| 0x20 + rnd(2) as u32).collect();
            let prd = 150 + rnd(900) as u32;
            let mut body = vec![];
            for _ in 0..rnd(4) {
                match rnd(5) {
                    0 | 1 => body.extend_from_slice(&[imm32(5, word(rnd(4)) + 128), imm32(3, 0x20 + rnd(2) as u32), STORE.to_vec()].concat()),
                    2 => body.extend_from_slice(&[imm32(4, 4), st(0, 4).to_vec()].concat()),
                    3 => body.extend_from_slice(&[imm32(4, 8), st(0, 4).to_vec()].concat()),
                    _ => body.extend_from_slice(&LOAD),
                }
            }
            let (mut code, isr_at) = isr_code(20 + rnd(300) as usize, rnd(600) as usize, &body);
            let shape = rnd(6);
            let c1_at = code.len() as u32;
            if shape == 2 {
                for _ in 0..rnd(40_000) {
                    code.extend_from_slice(&NOP);
                }
            }
            let mut c1_code = vec![];
            if shape == 1 {
                c1_code.extend_from_slice(&[0x01, 0x00]);
            }
            for _ in 0..1 + rnd(5) {
                match rnd(3) {
                    0 => c1_code.extend_from_slice(&LOAD),
                    1 => c1_code.extend_from_slice(&STORE),
                    _ => c1_code.extend_from_slice(&st(6, 7)),
                }
            }
            for _ in 0..rnd(3) * rnd(120) {
                c1_code.extend_from_slice(&LOAD);
            }
            c1_code.extend_from_slice(&again(c1_code.len()));
            code.extend_from_slice(&c1_code);
            let lens: Vec<u32> = (0..60).map(|_| 1 + rnd(30_000) as u32).collect();
            let both = |skip: bool| {
                let (cpu, mut soc) = rv_isr_machine(&code, isr_at, prd, &[(1, word(y) + 544), (0, 0x1eee004)], skip);
                for i in 0..4 {
                    soc.write32(word(i), init[i as usize]);
                }
                soc.paused[1] = shape == 3;
                soc.cpu1_released_once = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                (c1.regs[1], c1.regs[5], c1.regs[3], c1.regs[6], c1.regs[7]) = (word(a) + 544, word(b) + 128, bv, word(c), cv);
                (cpu, soc, Some(c1))
            };
            match same(both, &lens) {
                Err(e) => bad.push((case, shape, e)),
                Ok(soc) => {
                    skipped += soc.loop_skip.skipped;
                    past += (soc.loop_skip.skipped * 2 > soc.periph.cycles) as u32;
                }
            }
        }
        eprintln!("rb random: {} differ of {RB_CASES}; {past} machines with more than half their cycles skipped; {skipped} cycles skipped in all", bad.len());
        assert!(bad.is_empty(), "{} differ: {:?}", bad.len(), &bad[..bad.len().min(3)]);
        assert!(past > RB_CASES / 15);
    }

    /// Rules of the look that no scenario here reaches (kills: `idle` or `hw_lock` not ending the
    /// dry run in `QuietBus`; the second word of an unaligned store not noted): core 1 standing
    /// before an `idle` (it would sleep) or a `lockset` is not quiet, and a word store at +2 notes
    /// both words it reaches into.
    #[test]
    fn core_1_before_an_idle_or_a_lock_is_not_quiet_and_an_unaligned_store_notes_both_words() {
        const W: u32 = RAM_BASE + 0x2000;
        let look = |body: &[u8], r5: u32| {
            let code = [body, &again(body.len())].concat();
            let (_, mut soc) = machine(&code, &[], true);
            let mut c1 = Cpu::new(XIP_BASE);
            c1.core_id = 1;
            (c1.regs[5], c1.regs[3]) = (r5, 0);
            core1_quiet(&mut c1, &mut soc, 5000);
            assert!(!soc.cpu1_idle && soc.lock_owner.is_none() && c1.pc == XIP_BASE, "undone");
            (soc.loop_skip.beyond > 0, soc.loop_skip.c1_words.clone())
        };
        assert!(!look(&[0x01, 0x00], 0).0, "before an idle");
        assert!(!look(&[LOCKSET, LOCKCLR].concat(), 0).0, "before a lockset");
        assert_eq!(look(&STORE, W + 2 + 128), (true, vec![(W - RAM_BASE, 0), (W + 4 - RAM_BASE, 0)]), "a word stored at +2");
    }


    // (these two use the helpers of tests_passing_at_33120ac.rs: again, isr_code, same, lens)

    /// NOT a rule of the PR at 33120ac (fails there): cpu0 held (C0_CON bit 2) after the look. Its
    /// handler holds cpu0 itself; the hold is acted on at the next slice (`run_dual`), so cpu0 runs
    /// the slice out, back in its polling round, and a skip past the slice runs it through slices
    /// in which it would have stood still.
    #[test]
    fn cpu0_held_after_the_look() {
        const MINE: u32 = RAM_BASE + 0x3000;
        let body = [imm32(4, 4), st(0, 4).to_vec()].concat();
        let (mut code, isr_at) = isr_code(300, 400, &body);
        let c1_at = code.len() as u32;
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat());
        let mut bad = vec![];
        for prd in (3000..3400).step_by(20) {
            let both = |skip: bool| {
                let (cpu, mut soc) = rv_isr_machine(&code, isr_at, prd, &[(1, RAM_BASE + 0x1000 + 544), (0, 0x1eee000)], skip);
                soc.cpu1_released_once = true;
                let mut c1 = Cpu::new(XIP_BASE + c1_at);
                c1.core_id = 1;
                c1.jit_on = true;
                c1.regs[1] = MINE + 544;
                (cpu, soc, Some(c1))
            };
            match same(both, &lens(100)) {
                Err(e) => bad.push((prd, e)),
                Ok(soc) => assert!(soc.core_paused(0)),
            }
        }
        assert!(bad.is_empty(), "differs for {} of 20 periods: {:?}", bad.len(), &bad[..bad.len().min(2)]);
    }


    /// NOT a rule of the PR at 33120ac (fails there): a word core 1's round loads through the XIP
    /// window is not checked again at the skip. Injected: the word is changed between the look and
    /// the probe (the runner's closure, at the first slice of a call, in both machines; on the chip,
    /// cpu0 programming the flash in the part of a slice it runs before its probe: inside a handler
    /// or a `rep` the slice's end cut, which is where `rb_a_long_handler_*` reach the look).
    #[test]
    fn a_flash_word_core_1_polls_changed_between_the_look_and_the_probe() {
        let mut code = vec![];
        for _ in 0..300 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&again(1200));
        let c1_at = code.len() as u32;
        // core 1: r2 = [flash word]; while ((r2 & 0x20) == 0) again; then 4000 loads and a spin
        code.extend_from_slice(&[LOAD.as_slice(), &[0x60, 0xff, 0x20, 0x20, 0xfb, 0xff]].concat());
        for _ in 0..4000 {
            code.extend_from_slice(&LOAD);
        }
        code.extend_from_slice(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff]);
        while code.len() % 4 != 0 {
            code.push(0);
        }
        let data_at = code.len();
        code.extend_from_slice(&[0; 8]);
        let mk = |skip: bool| {
            let (mut cpu, soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544)], skip);
            cpu.jit_on = true;
            let mut c1 = Cpu::new(XIP_BASE + c1_at);
            c1.core_id = 1;
            c1.jit_on = true;
            c1.regs[1] = XIP_BASE + data_at as u32 + 544;
            (cpu, soc, Some(c1), false)
        };
        let mut ms = [mk(true), mk(false)];
        let mut first = None;
        for call in 0..8 {
            for (cpu, soc, c1, t) in ms.iter_mut() {
                let mut inject = call == 4;
                run_dual(c1, soc, 8192, 1 << 20, true, |s, k| {
                    if std::mem::take(&mut inject) {
                        s.xip[data_at] = 0x20;
                    }
                    run_blocks(cpu, s, k, t)
                })
                .unwrap();
            }
            let st = |m: &(Cpu, Soc, Option<Cpu>, bool)| {
                let c1 = m.2.as_ref().unwrap();
                (m.0.pc, m.0.insn_count, m.1.periph.cycles, c1.pc - XIP_BASE - c1_at, c1.insn_count)
            };
            if first.is_none() && st(&ms[0]) != st(&ms[1]) {
                first = Some((call, st(&ms[0]), st(&ms[1])));
            }
        }
        assert!(ms[0].1.loop_skip.skipped > 30_000);
        assert!(first.is_none(), "first difference (call; with the skip, without: cpu0 pc, insns, cycles, core 1 offset, insns) {first:?}");
    }

    #[test]
    fn pure_reads_change_nothing_and_hold_still() {
        // every address `pure_read` takes, on both boards with every timer, the OS tick and the ADC
        // running: the same word 777 cycles later (no event between), and no counter, random
        // generator or unknown-access log moved. A new peripheral word that counts or clears on
        // read and is taken by mistake fails here.
        for board in [crate::Board::Fm1, crate::Board::Smk37] {
            let mut soc = Soc::new(1 << 20, vec![0; 0x1000]);
            soc.set_board(board);
            soc.write32(0x10800, 1);
            soc.write32(0x10804, 0);
            soc.write32(0x10908, 60_000);
            soc.write32(0x10900, 1);
            soc.write32(0x1eef0f4, 2_400_000);
            soc.write32(0x1eef0ec, 1);
            for i in 0..4u32 {
                soc.write32(0x10408 + 0x100 * i, 50_000);
                soc.write32(0x10400 + 0x100 * i, 1);
            }
            soc.write32(0x12e20, 256);
            soc.write32(0x12e00, 0x800);
            soc.write32(0x13100, 0x50);
            soc.advance(0);
            soc.periph.cycles += 1000;
            let mut bad = Vec::new();
            for (lo, hi) in [(0x10000u32, 0x60000u32), (0x1eee000, 0x1eee300), (0x1eef000, 0x1eef400)] {
                for at in (lo..hi).step_by(4) {
                    if !soc.pure_read(at) {
                        continue;
                    }
                    let before = (soc.ticks, soc.unknown_log.len(), soc.rand);
                    let v1 = soc.read32(at);
                    soc.periph.cycles += 777;
                    let v2 = soc.read32(at);
                    soc.periph.cycles -= 777;
                    if v1 != v2 || before != (soc.ticks, soc.unknown_log.len(), soc.rand) {
                        bad.push((at, v1, v2));
                    }
                }
            }
            assert!(bad.is_empty(), "{board:?}: {bad:x?}");
        }
    }

    #[test]
    fn a_second_release_with_core_1_running_latches_nothing() {
        // 0x10008 bit 3 set (core 1 starts), cleared and set again: no second release is latched.
        // (Nothing would take it with core 1 running, and run_blocks would break after every
        // run_fast return: cpu0 one instruction a slice, its time nearly stopped.)
        let (mut cpu, mut soc) = machine(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff], &[], true);
        soc.write32(0x01C7_FFF8, XIP_BASE);
        soc.write32(0x10008, 8);
        let (mut c1, mut t) = (None, false);
        run_dual(&mut c1, &mut soc, 8192, 1 << 20, false, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
        assert!(c1.is_some() && !soc.cpu1_release, "core 1 started, the release taken");
        soc.write32(0x10008, 0);
        soc.write32(0x10008, 8);
        assert!(!soc.cpu1_release, "a second release latched");
        let before = cpu.insn_count;
        for _ in 0..4 {
            run_dual(&mut c1, &mut soc, 8192, 1 << 20, false, |s, k| run_blocks(&mut cpu, s, k, &mut t)).unwrap();
        }
        assert!(cpu.insn_count - before >= 4 * 8000, "cpu0 ran {} in 4 calls of 8192", cpu.insn_count - before);
    }

    #[test]
    fn latched_release_in_the_dual_phase_stops_cpu0_where_it_would_without_the_skip() {
        // cpu1 already runs and the firmware sets 0x10008 bit 3 again (0 -> 1): `cpu1_release`
        // is latched and nothing takes it, so run_blocks breaks after every run_fast return.
        // cpu0 polls a RAM word from RAM code a step at a time: a probe must not run on past
        // such a break. (A latch only the first release makes now: `a_second_release_...`.)
        let both = |skip: bool| {
            let (_, mut soc) = machine(&[0x60, 0xff, 0x00, 0x20, 0xfd, 0xff], &[], skip);
            soc.ram.load(0x8000, &[LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xf9, 0xff]].concat());
            let mut cpu = Cpu::new(RAM_BASE + 0x8000);
            cpu.no_ram_blocks = true;
            cpu.regs[1] = RAM_BASE + 0x100 + 544;
            let mut c1 = Cpu::new(XIP_BASE);
            c1.core_id = 1;
            soc.write32(0x10008, 0);
            soc.write32(0x10008, 8);
            assert!(soc.cpu1_release);
            (cpu, soc, Some(c1))
        };
        let (mut a, mut sa, mut a1) = both(true);
        let (mut b, mut sb, mut b1) = both(false);
        let (mut ta, mut tb) = (false, false);
        for i in 0..20 {
            run_dual(&mut a1, &mut sa, 8192, 1 << 20, false, |s, k| run_blocks(&mut a, s, k, &mut ta)).unwrap();
            run_dual(&mut b1, &mut sb, 8192, 1 << 20, false, |s, k| run_blocks(&mut b, s, k, &mut tb)).unwrap();
            assert_eq!((a.pc, a.insn_count, sa.periph.cycles), (b.pc, b.insn_count, sb.periph.cycles), "call {i}");
        }
    }

    #[test]
    fn a_chip_reset_clears_the_hw_units() {
        // the FFT / vector unit, the EQ and the sample-rate converter with a job done and their
        // registers set: after a reset they read as at power-on (JL_FFT's CON 0, not the 0x10100
        // it reads between jobs), the EQ's RAM as the firmware left it, and their jobs still count
        let code = [0x20u8, 0x00].repeat(32);
        let (mut cpu, mut soc) = machine(&code, &[], false);
        let mut t = false;
        run_blocks(&mut cpu, &mut soc, 1, &mut t).unwrap(); // (the boot state taken)
        let d = RAM_BASE + 0x100;
        soc.write32(d, (64 << 16) | 2); // a 64-point real FFT
        soc.write32(d + 4, RAM_BASE + 0x1000);
        soc.write32(d + 8, RAM_BASE + 0x2000);
        soc.write32(0x1ee0404, d);
        soc.write32(0x1ee0408, 0x1234);
        soc.write32(0x1ee0400, (1 << 8) | (1 << 6) | 1);
        soc.write32(crate::hweq::RAM + 4, 0x3f80_0000);
        soc.write32(crate::hweq::BASE + 0x10, RAM_BASE + 0x3000);
        soc.write32(crate::hweq::BASE + 0x14, RAM_BASE + 0x3800);
        soc.write32(crate::hweq::BASE, 1);
        soc.write32(crate::hwsrc::BASE + 4, 48_000 << 16 | 44_100);
        soc.write32(crate::hwsrc::BASE + 0x20, RAM_BASE + 0x4000);
        soc.write32(crate::hwsrc::BASE, 8);
        soc.periph.cycles += 1_000_000;
        assert_eq!(soc.read32(0x1ee0400), 0x1_0180, "JL_FFT: a job done");
        assert_eq!(soc.read32(crate::hweq::BASE), 0x8000_0000, "JL_EQ: a run done");
        assert_eq!(soc.read32(crate::hwsrc::BASE), 0x80, "JL_SRC: a run done");
        soc.reset_req = Some(crate::p33::P33::RST_SOFT);
        run_blocks(&mut cpu, &mut soc, 8, &mut t).unwrap();
        assert_eq!(soc.resets, 1);
        assert_eq!((soc.read32(0x1ee0400), soc.read32(0x1ee0404), soc.read32(0x1ee0408)), (0, 0, 0));
        assert_eq!((soc.read32(crate::hweq::BASE), soc.read32(crate::hweq::BASE + 0x10), soc.read32(crate::hweq::BASE + 0x14)), (0, 0, 0));
        assert_eq!((soc.read32(crate::hwsrc::BASE), soc.read32(crate::hwsrc::BASE + 4), soc.read32(crate::hwsrc::BASE + 0x20)), (0, 0, 0));
        assert_eq!(soc.read32(crate::hweq::RAM + 4), 0x3f80_0000, "the EQ's RAM stays, as RAM does");
        assert_eq!((soc.hwdsp.jobs, soc.hweq.runs, soc.hwsrc.runs), (1, 1, 1));
    }

    #[test]
    fn core_1s_time_past_a_runs_cap_is_counted() {
        // core 1 busy (`r5 += 1; goto r6` back to it: never where it started): a run it is due more
        // than 2^20 instructions of runs 2^20, and the rest is counted as dropped
        let code = [&add1(5)[..], &goto_r(6)].concat();
        let busy = |soc: &mut Soc, cycles: u64| {
            let mut c1 = Cpu::new(XIP_BASE);
            c1.core_id = 1;
            c1.regs[6] = XIP_BASE;
            let ran = run_cpu1(&mut c1, soc, cycles, None).unwrap();
            assert_eq!(c1.regs[5] as u64, c1.insn_count.div_ceil(2), "it ran them");
            ran
        };
        let (_, mut soc) = machine(&code, &[], false);
        assert_eq!((busy(&mut soc, 1 << 20), soc.core1_dropped), (1 << 20, 0), "all of a run of 2^20");
        assert_eq!((busy(&mut soc, (1 << 20) + 5000), soc.core1_dropped), (1 << 20, 5000));
        assert_eq!((busy(&mut soc, 3 << 20), soc.core1_dropped), (1 << 20, 5000 + (2 << 20)), "it adds up");
        // a core 1 on the spot (`goto -2`) ends its run where it started: it gave up the rest
        // itself, nothing was cut
        let (_, mut soc) = machine(&[0xf7, 0x9f], &[], false);
        let mut c1 = Cpu::new(XIP_BASE);
        c1.core_id = 1;
        assert!(run_cpu1(&mut c1, &mut soc, 3 << 20, None).unwrap() < 1024);
        assert_eq!(soc.core1_dropped, 0);
    }

    #[test]
    fn a_probe_leaves_a_round_outside_the_pc_limits_to_the_block_loop() {
        // a round that leaves the PC limits (XIP alone here) for code in RAM and comes back: the
        // block loop sets the guard's cause where the block out there is entered. A probe steps,
        // which checks no limits: it must not run such a round, let alone skip its repeats.
        let code = [LOAD.as_slice(), &goto_r(6)].concat();
        let both = |skip: bool| {
            let (cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544), (6, RAM_BASE + 0x8000), (7, XIP_BASE)], skip);
            soc.ram.load(0x8000, &[&NOP[..], &goto_r(7)].concat());
            pc_limits(&mut soc, XIP_BASE, XIP_BASE + 0xfff);
            (cpu, soc, false)
        };
        let (mut a, mut b) = (both(true), both(false));
        for i in 0..8 {
            let ran = [&mut a, &mut b].map(|(cpu, soc, t)| run_blocks(cpu, soc, 8192, t).unwrap());
            assert_eq!(ran[0], ran[1], "call {i}");
            assert_eq!((a.0.pc, a.0.insn_count, a.1.periph.cycles, a.1.dbg_cause), (b.0.pc, b.0.insn_count, b.1.periph.cycles, b.1.dbg_cause), "call {i}");
        }
        assert_eq!(b.1.dbg_cause, 1 << 12, "the round does leave the limits");
        assert!(a.1.loop_skip.probes > 0 && a.1.loop_skip.hits == 0, "probed, and left alone");
    }

    #[test]
    fn no_probe_on_the_strict_clock() {
        // a loop a probe finds; with the flash cache, the cost model or strict alignment on
        // (FM1_STRICT's parts) none is made, whether or not the runner switched the skip off
        let code = [LOAD.as_slice(), &[0x60, 0xff, 0x00, 0x20, 0xfb, 0xff]].concat();
        let probes = |set: fn(&mut Cpu, &mut Soc)| {
            let (mut cpu, mut soc) = machine(&code, &[(1, RAM_BASE + 0x1000 + 544)], true);
            set(&mut cpu, &mut soc);
            let mut t = false;
            run_blocks(&mut cpu, &mut soc, 100_000, &mut t).unwrap();
            (soc.loop_skip.probes, soc.loop_skip.hits)
        };
        assert!(probes(|_, _| {}).1 > 0, "found and skipped on the plain clock");
        assert_eq!(probes(|_, s| s.xip_cache = Some(crate::XipCache::default())), (0, 0));
        assert_eq!(probes(|c, _| c.cost_model = true), (0, 0));
        assert_eq!(probes(|_, s| s.strict_align = true), (0, 0));
    }
}

#[cfg(test)]
mod machine_tests {
    use super::*;
    use crate::periph::Action;
    use crate::{Board, XIP_BASE, XIP_FLASH_OFFSET};

    /// A package booted as the front ends each had it written out before `Machine` (fm1-live's
    /// lines; the page's and the plugin's were these without the strict clock and `sfc_boot`): the
    /// oracle for `Machine`'s boot.
    fn by_hand(pkg: &[u8], jit: bool, strict: bool, sfc: bool) -> (Cpu, Soc) {
        let st = stock_from_package(pkg, None).unwrap();
        let mut soc = Soc::new(1 << 20, st.xip.clone());
        soc.set_flash_part(FlashPart::P25q80);
        soc.periph.cycle_ticks = if strict { 8 } else { 1 };
        soc.periph.hz = 240 * 1_000_000 * soc.periph.cycle_ticks;
        soc.strict_align = strict;
        if strict {
            soc.loop_skip.enabled = false;
            soc.xip_cache = Some(XipCache::default());
        }
        soc.periph.skip_idle = true;
        let mut cpu = Cpu::new(st.entry);
        cpu.jit_on = jit && !strict;
        cpu.cost_model = strict;
        cpu.user = true;
        let params = RAM_BASE + 0x7fc00;
        soc.write32(params, params + 0x40);
        cpu.regs[0] = stock_boot(&mut soc, &st.flash, params, st.board);
        if sfc {
            soc.sfc_boot(st.key, st.app_end);
        }
        (cpu, soc)
    }

    /// FM-1 SID's package (in the tree as a submodule: skipped where that is not checked out, but
    /// not in CI, which checks it out and must not pass on nothing), booted and run through
    /// `Machine` and by hand, with the JIT and interpreted, with the chip key and without, and on
    /// the strict clock: the same machine after the same chunks, to the last byte of RAM and audio.
    #[test]
    fn a_package_boots_and_runs_as_the_recipe_written_out() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fm1-sid/web/sidplayer.fwsc");
        let pkg = match std::fs::read(path) {
            Ok(p) => p,
            Err(_) if std::env::var_os("CI").is_none() => return eprintln!("no fm1-sid/web/sidplayer.fwsc: skipped"),
            Err(e) => panic!("{path}: {e}"),
        };
        let flash = stock_from_package(&pkg, None).unwrap().flash;
        // (the JIT, the strict clock, the chip key, emulated ms)
        let runs = [(true, false, true, 600), (true, false, false, 600), (false, false, true, 600), (false, false, false, 600)];
        for (jit, strict, sfc, ms) in runs.into_iter().chain([(false, true, true, 60)]) {
            let what = format!("jit {jit}, strict {strict}, sfc {sfc}");
            let mut m = Machine::from_package(&pkg, None, &Options { jit, strict, sfc, ..Options::default() }).unwrap();
            let (mut cpu, mut soc) = by_hand(&pkg, jit, strict, sfc);
            assert!(m.flash_base() == &flash[..] && m.changed_sectors().is_empty(), "{what}: the base is the package's chip");
            for s in [&mut m.soc, &mut soc] {
                let at = s.periph.cycle_of_ms(ms / 2);
                s.periph.script.push_back((at, Action::Key { id: 12, down: true }));
            }
            let (mut c1, mut tick) = (None, false);
            while soc.periph.ms() < ms {
                m.run(20_000).unwrap();
                let jit = cpu.jit_on;
                run_dual(&mut c1, &mut soc, 20_000, 1 << 20, jit, |s, k| run_blocks(&mut cpu, s, k, &mut tick)).unwrap();
            }
            assert_eq!(m.soc.periph.cycles, soc.periph.cycles, "{what}");
            assert_eq!((m.cpu.pc, m.cpu.regs, m.cpu.sp, m.cpu.insn_count), (cpu.pc, cpu.regs, cpu.sp, cpu.insn_count), "{what}");
            assert_eq!((m.cpu1.is_some(), m.halted(), m.soc.resets), (c1.is_some(), None, soc.resets), "{what}");
            assert!(m.soc.periph.audio == soc.periph.audio, "{what}: the audio");
            assert!(strict || m.soc.periph.audio.len() > 20_000, "{what}: {} samples", m.soc.periph.audio.len());
            assert!(m.soc.periph.keys_down[12] && soc.periph.keys_down[12], "{what}: the scripted key");
            assert!(m.soc.flash.mem == soc.flash.mem && m.soc.xip == soc.xip, "{what}: the chip, the window");
            assert!(m.soc.lcd.fb == soc.lcd.fb, "{what}: the screen");
            assert!((0..1 << 20).step_by(4).all(|a| m.soc.ram.read32(a) == soc.ram.read32(a)), "{what}: RAM");
        }
    }

    /// A machine whose chip (0xaa) and installed window (0x55) differ, as a scrambled package's
    /// do; its app area ends at flash 0x7000.
    fn blank(o: &Options) -> Machine {
        let st = Stock { xip: vec![0x55; 0x80000], flash: vec![0xaa; FLASH_SIZE], entry: XIP_BASE + 0x120, board: Board::Fm1,
                         identity: String::new(), key: 0x980f, app_end: 0x7000, usr: None, usr_layout: UsrLayout::FM1 };
        Machine::from_stock(st, o)
    }

    #[test]
    fn the_options_set_the_chip_and_cpu0() {
        let m = Machine::from_image(vec![0; 64], XIP_BASE, &Options::default());
        assert_eq!((m.soc.periph.hz, m.soc.periph.cycle_ticks, m.soc.periph.skip_idle), (240_000_000, 1, true));
        assert!(m.cpu.user && !m.cpu.jit_on && !m.cpu.cost_model && !m.soc.strict_align && m.soc.xip_cache.is_none());
        assert_eq!((m.cpu.pc, m.cpu.regs[0], m.soc.ram.read32(BOOT_PARAMS - RAM_BASE)), (XIP_BASE, BOOT_PARAMS, BOOT_PARAMS + 0x40));
        assert!(m.flash_base().iter().all(|&b| b == 0xff) && m.usr.is_none() && m.cpu1.is_none() && m.halted().is_none());
        assert_eq!((m.soc.ram.len(), m.soc.board, m.soc.flash.jedec), (RAM_SIZE, Board::Fm1, FlashPart::P25q80.jedec()));
        // the strict clock: eighths of a cycle and the interpreter only, whatever was asked
        let o = Options { mhz: 120, ram_size: 2 << 20, jit: true, skip_idle: false, user: false, strict: true, lcd_timed: true,
                          flash_part: FlashPart::Uc25hq80, cpu1_survives: true, flaky_core1: Some((0.5, 7)), sfc: false };
        let m = Machine::from_image(vec![0; 64], XIP_BASE, &o);
        assert_eq!((m.soc.periph.hz, m.soc.periph.cycle_ticks, m.soc.periph.skip_idle), (960_000_000, 8, false));
        assert!(!m.cpu.jit_on && m.cpu.cost_model && m.soc.strict_align && m.soc.xip_cache.is_some() && !m.soc.loop_skip.enabled);
        assert!(!m.cpu.user && m.soc.lcd_timed && m.soc.cpu1_survives && m.soc.flaky_core1.is_some());
        assert_eq!((m.soc.ram.len(), m.soc.flash.jedec), (2 << 20, FlashPart::Uc25hq80.jedec()));
        let m = Machine::from_image(vec![0; 64], XIP_BASE, &Options { jit: true, ..Options::default() });
        assert!(m.cpu.jit_on);
        // a package's boot: its chip, the SPL's parameters in place of the empty pair
        let m = blank(&Options::default());
        assert!(m.flash_base().iter().all(|&b| b == 0xaa) && m.soc.flash.mem == m.flash_base());
        assert_eq!((m.cpu.pc, m.cpu.regs[0], m.soc.ram.read32(BOOT_PARAMS - RAM_BASE)), (XIP_BASE + 0x120, BOOT_PARAMS, BOOT_PARAMS + 24));
    }

    #[test]
    fn a_run_that_cannot_go_on_halts_with_its_reason_and_runs_no_more() {
        let mut m = Machine::from_image(vec![0xff; 0x1000], XIP_BASE + 0x120, &Options::default()); // (no instruction)
        let why = m.run(100).unwrap_err();
        assert!(why.contains("UnknownInstruction") && why.contains("0x02000120"), "{why}");
        assert_eq!(m.halted(), Some(&why[..]));
        let was = (m.soc.periph.cycles, m.cpu.insn_count, m.cpu.pc);
        assert_eq!(m.run(100), Err(why.clone()));
        assert_eq!((m.soc.periph.cycles, m.cpu.insn_count, m.cpu.pc), was, "it ran no more");
        m.halt("a panic".into());
        assert_eq!(m.halted(), Some(&why[..]), "the first reason stays");
        // halted from outside (a front end that caught its own failure around a run)
        let mut m = Machine::from_image([0x20, 0x00].repeat(64), XIP_BASE, &Options::default()); // csync x 64
        m.run(8).unwrap();
        assert_eq!((m.cpu.insn_count, m.halted()), (8, None));
        m.halt("the emulator failed".into());
        assert_eq!(m.run(8), Err("the emulator failed".into()));
        assert_eq!(m.cpu.insn_count, 8);
    }

    #[test]
    fn a_tick_spent_on_the_next_instruction_is_carried_to_the_next_run() {
        // cpu0 stops short where it finds a lock core 1 holds (`Soc::waits`, set by hand here); a key
        // came due there (cycle 5), so the tick of the instruction it stopped before is spent
        let boot = || {
            let mut m = Machine::from_image([0x20, 0x00].repeat(64), XIP_BASE, &Options::default()); // csync x 64
            m.soc.periph.script.push_back((5, Action::Key { id: 12, down: true }));
            m.soc.waits[0] = Some(Wait::Lock);
            m
        };
        let (mut m, mut hand, mut tick) = (boot(), boot(), false);
        m.run(32).unwrap();
        run_dual(&mut None, &mut hand.soc, 32, RAM_SIZE, false, |s, k| run_blocks(&mut hand.cpu, s, k, &mut tick)).unwrap();
        assert!(m.pending_tick && tick);
        assert_eq!((m.cpu.insn_count, m.soc.periph.cycles), (4, 5));
        assert_eq!((hand.cpu.insn_count, hand.soc.periph.cycles), (4, 5));
        // the next run does not tick again for its first instruction: a cycle an instruction, as before
        (m.soc.waits[0], hand.soc.waits[0]) = (None, None);
        m.run(8).unwrap();
        run_dual(&mut None, &mut hand.soc, 8, RAM_SIZE, false, |s, k| run_blocks(&mut hand.cpu, s, k, &mut tick)).unwrap();
        assert_eq!((m.cpu.insn_count, m.soc.periph.cycles, m.pending_tick), (12, 12, false));
        assert_eq!((hand.cpu.insn_count, hand.soc.periph.cycles, tick), (12, 12, false));
        assert!(m.soc.periph.keys_down[12]);
    }

    #[test]
    fn a_restored_sector_replaces_its_whole_sector_in_the_window() {
        let mut m = blank(&Options::default());
        // one byte is not the chip's; the others are the chip's, which the window does not show
        let mut saved = vec![0xaa; SECTOR];
        saved[0] = 0x12;
        m.restore_sectors(&[(0x74000, &saved)]).unwrap();
        assert_eq!(m.soc.read32(0x0207_0000), 0xaaaa_aa12);
        assert_eq!(m.soc.read32(0x0207_0ffc), 0xaaaa_aaaa, "also where the saved byte is the chip's");
        assert_eq!(m.soc.read32(0x0207_1000), 0x5555_5555, "the next sector as installed");
        assert_eq!((m.soc.flash.mem[0x74000], m.flash_base()[0x74000], m.soc.flash.revision), (0x12, 0xaa, 1));
        // a sector that is all the chip's is written through as well, and is not a change
        m.restore_sectors(&[(0x75000, &[0xaa; SECTOR])]).unwrap();
        assert_eq!((m.soc.read32(0x0207_1000), m.soc.flash.revision), (0xaaaa_aaaa, 2));
        assert_eq!(m.changed_sectors(), vec![(0x74000, saved)]);
    }

    #[test]
    fn a_restored_sector_reads_as_the_firmwares_own_erase_and_program_left_it() {
        let (mut live, mut restored) = (blank(&Options::default()), blank(&Options::default()));
        // write enable, sector erase at 0x74000, write enable, page program of two bytes there
        for cmd in [&[0x06][..], &[0x20, 0x07, 0x40, 0x00], &[0x06], &[0x02, 0x07, 0x40, 0x00, 0x12, 0x34]] {
            live.soc.write32(0x500c0, 0); // PD0 low: chip select
            for &b in cmd {
                live.soc.write32(crate::spiflash::SPI0_BASE + 8, b as u32);
            }
            live.soc.write32(0x500c0, 1);
        }
        let saved = live.changed_sectors();
        assert_eq!((saved.len(), saved[0].0, &saved[0].1[..4]), (1, 0x74000, &[0x12, 0x34, 0xff, 0xff][..]));
        restored.restore_sectors(&[(saved[0].0, &saved[0].1)]).unwrap();
        assert!(restored.soc.flash.mem == live.soc.flash.mem && restored.changed_sectors() == saved);
        for a in (0x0207_0000..0x0207_2000).step_by(4) {
            assert_eq!(restored.soc.read32(a), live.soc.read32(a), "XIP at {a:#x}");
        }
        assert_eq!((live.soc.read32(0x0207_0000), live.soc.read32(0x0207_1000)), (0xffff_3412, 0x5555_5555));
    }

    #[test]
    fn an_invalid_restore_writes_nothing() {
        let mut m = blank(&Options::default());
        let (good, short) = (vec![0u8; SECTOR], vec![0u8; 10]);
        // not on a sector, past the chip, not a sector long, a sector twice (after one that is fine)
        for bad in [vec![(1, &good[..])], vec![(1 << 20, &good[..])], vec![(0, &short[..])], vec![(0x1000, &good[..]), (7, &good[..])],
                    vec![(0, &good[..]), (0x1000, &good[..]), (0, &good[..])]] {
            assert!(m.restore_sectors(&bad).is_err());
            assert!(m.soc.flash.mem == m.flash_base() && m.soc.flash.revision == 0 && m.changed_sectors().is_empty());
            assert_eq!(m.soc.read32(XIP_BASE), 0x5555_5555);
        }
        m.restore_sectors(&[(0, &good), (0xff000, &good)]).unwrap();
        assert_eq!(m.changed_sectors(), vec![(0, good.clone()), (0xff000, good)]);
    }

    #[test]
    fn a_bank_goes_over_the_flash_as_it_is_and_the_base_stays_the_booted_chip() {
        let mut m = blank(&Options::default());
        let bank = vec![0x23; 4096];
        assert!(m.load_syx(&bank).is_err() && m.changed_sectors().is_empty(), "no patch area in this package");
        m.usr = Some(0xe0000);
        m.restore_sectors(&[(0x74000, &[0x17; SECTOR])]).unwrap();
        let mut expected = m.soc.flash.mem.clone();
        fwsc::usr_load_syx(&mut expected, 0xe0000, UsrLayout::FM1, &bank, 0).unwrap();
        m.load_syx(&bank).unwrap();
        assert!(m.soc.flash.mem == expected && expected != m.flash_base());
        assert_eq!(m.soc.read32(XIP_BASE), 0x5555_5555, "the installed code stays in the window");
        assert_eq!(m.soc.flash.mem[0x74000], 0x17, "over the restored flash, not in its place");
        assert!(m.flash_base().iter().all(|&b| b == 0xaa));
        let changed: Vec<u32> = m.changed_sectors().iter().map(|s| s.0).collect();
        assert!(changed[0] == 0x74000 && changed.len() > 1 && changed[1..].iter().all(|&at| at >= 0xe0000), "{changed:x?}");
        assert!(m.load_syx(&[1, 2, 3]).is_err());
        assert!(m.soc.flash.mem == expected, "what is not a bank writes nothing");
    }

    #[test]
    fn with_the_chip_key_a_restored_sector_of_the_app_area_shows_decrypted() {
        // a sector as an updater stores it, scrambled for flash 0x5000 (fwsc::unscramble's cipher, its
        // own inverse): restored there, below the app area's end (`blank`: 0x7000), and at 0x9000
        let plain: Vec<u8> = (0..SECTOR as u32).map(|i| (i * 7 + 3) as u8).collect();
        let mut stored = plain.clone();
        for blk in (0..SECTOR).step_by(32) {
            fwsc::unmask(&mut stored[blk..blk + 32], 0x980f ^ ((0x5000 + blk - XIP_FLASH_OFFSET) >> 2) as u16);
        }
        for sfc in [true, false] {
            let mut m = blank(&Options { sfc, ..Options::default() });
            assert_eq!(m.soc.read8(0x40300), if sfc { 3 } else { 0 }, "SFCENC as the loader leaves it, or as the chip starts");
            m.restore_sectors(&[(0x5000, &stored), (0x9000, &stored)]).unwrap();
            assert_eq!(m.soc.xip[0x1000..0x2000] == plain[..], sfc, "the app area: decrypted with the key, as stored without");
            assert!(m.soc.xip[0x5000..0x6000] == stored[..], "past the app area: as stored");
            assert!(m.soc.flash.mem[0x5000..0x6000] == stored[..], "the chip holds what was saved");
        }
    }
}
