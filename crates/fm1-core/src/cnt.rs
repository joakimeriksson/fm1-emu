//! Diagnostics for the key-scan period's cost (docs/core-speedups.md, C13).
//!
//! `--cfg fm1_state`: core 0's phase in a global (`PHASE`), for a sampling profiler to read.
//! `--cfg fm1_count`: per-thread event counters, split by that phase (implies the phase).
//! Without either, every function here is empty.

/// Phases: 0 other work, 1 a key-scan period (the SPI2 interrupt, IRQ 37, taken from `idle` until the next
/// `idle`), 2 waiting (from an `idle` until the next interrupt is taken).
pub const OTHER: u8 = 0;
pub const SCAN: u8 = 1;
pub const WAIT: u8 = 2;

#[cfg(any(fm1_state, fm1_count))]
pub static PHASE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

#[inline(always)]
pub fn phase() -> u8 {
    #[cfg(any(fm1_state, fm1_count))]
    return PHASE.load(std::sync::atomic::Ordering::Relaxed);
    #[cfg(not(any(fm1_state, fm1_count)))]
    0
}

#[inline(always)]
pub fn set_phase(_p: u8) {
    #[cfg(any(fm1_state, fm1_count))]
    PHASE.store(_p, std::sync::atomic::Ordering::Relaxed);
}

/// Event ids.
pub const LOOP: usize = 0; // run_blocks iterations
pub const ADV: usize = 1; // advance after a due tick
pub const TAKE: usize = 2; // interrupts taken
pub const RUNFAST: usize = 3; // run_fast calls
pub const BLOCKAT: usize = 4; // block_at lookups in run_fast
pub const JITRUN: usize = 5; // entries into compiled code
pub const JITINS: usize = 6; // instructions run in compiled code
pub const STEP: usize = 7; // cpu.step from run_blocks (instruction without a micro-op)
pub const HREAD: usize = 8; // compiled code's peripheral read helper
pub const HWRITE: usize = 9; // and write helper
pub const HOP: usize = 10; // h_op (an op through the executor)
pub const HSTI: usize = 11;
pub const SLOWR: usize = 12; // Soc reads off the fast paths
pub const SLOWW: usize = 13; // Soc writes off the fast paths
pub const IDLE: usize = 14; // core 0 `idle`
pub const BODYAT: usize = 15; // jit_body_at after a return to Rust
pub const LINK: usize = 16; // chain links made
pub const RF_DUE: usize = 17; // run_fast returned: tick due
pub const RF_BUDGET: usize = 18; // returned: budget used
pub const RF_ZERO: usize = 19; // returned 0 (needs step)
pub const PERIODS: usize = 20; // key-scan periods
pub const INTERP_INS: usize = 21; // instructions run_fast ran (compiled or interpreted)
pub const SERVICE: usize = 22; // par::service calls that served core 1
pub const RF_OTHER: usize = 23; // returned for another reason (no block, pc trip, stop, ...)
pub const PENDING: usize = 24; // pending_irq lookups in cpu0_between
pub const RUNCALLS: usize = 25; // run_blocks calls
pub const SKIPCYC: usize = 26; // cycles skipped by idle
pub const RTI: usize = 27; // rti executed (any path)
pub const N: usize = 32;
pub const NAMES: [&str; N] = [
    "loop", "advance", "take", "run_fast", "block_at", "jit_run", "jit_insns", "step", "h_read", "h_write", "h_op", "h_sti", "slow_read",
    "slow_write", "idle", "jit_body_at", "link", "rf_due", "rf_budget", "rf_zero", "periods", "rf_insns", "service", "rf_other", "pending",
    "run_calls", "idle_skip_cycles", "rti", "-", "-", "-", "-",
];

#[cfg(fm1_count)]
thread_local! {
    static C: [[std::cell::Cell<u64>; N]; 3] = Default::default();
}

#[inline(always)]
pub fn add(_i: usize, _n: u64) {
    #[cfg(fm1_count)]
    C.with(|c| {
        let c = &c[phase() as usize % 3][_i];
        c.set(c.get() + _n)
    });
}

#[inline(always)]
pub fn bump(i: usize) {
    add(i, 1)
}

/// This thread's counters, [phase][event].
pub fn take() -> [[u64; N]; 3] {
    #[allow(unused_mut)]
    let mut out = [[0u64; N]; 3];
    #[cfg(fm1_count)]
    C.with(|c| {
        for p in 0..3 {
            for i in 0..N {
                out[p][i] = c[p][i].replace(0);
            }
        }
    });
    out
}

pub fn enabled() -> bool {
    cfg!(fm1_count)
}

#[cfg(fm1_count)]
thread_local! {
    static TRACE: std::cell::RefCell<(usize, Vec<(u8, &'static str, u64)>)> = const { std::cell::RefCell::new((0, Vec::new())) };
}

/// A trace event (`--cfg fm1_count`, after `trace_start`): this thread's next `n` events.
#[inline(always)]
pub fn ev(_tag: &'static str, _v: u64) {
    #[cfg(fm1_count)]
    TRACE.with(|t| {
        let mut t = t.borrow_mut();
        if t.1.len() < t.0 {
            let p = phase();
            t.1.push((p, _tag, _v));
        }
    });
}

pub fn trace_start(_n: usize) {
    #[cfg(fm1_count)]
    TRACE.with(|t| *t.borrow_mut() = (_n, Vec::with_capacity(_n)));
}

pub fn trace_take() -> Vec<(u8, &'static str, u64)> {
    #[cfg(fm1_count)]
    return TRACE.with(|t| std::mem::take(&mut t.borrow_mut().1));
    #[cfg(not(fm1_count))]
    Vec::new()
}

// Dynamic histograms by category and op kind (`--cfg fm1_count`): which ops run where
// (interpreted plain, careful, through `h_op`). Keyed by the op's variant; the name is made once.
#[cfg(fm1_count)]
thread_local! {
    static HIST: std::cell::RefCell<std::collections::HashMap<(&'static str, u64), (String, u64)>> = Default::default();
}

#[inline(always)]
pub fn hist<T: std::fmt::Debug>(_cat: &'static str, _key: u64, _what: &T) {
    #[cfg(fm1_count)]
    HIST.with(|h| {
        let mut h = h.borrow_mut();
        let e = h.entry((_cat, _key)).or_insert_with(|| {
            let s = format!("{_what:?}");
            let n = if s.starts_with("Raw") { s.split(',').next().unwrap_or("").to_owned() } else { s.split([' ', '{', '(']).next().unwrap_or("").to_owned() };
            (n, 0)
        });
        e.1 += 1;
    });
}

/// This thread's histograms: (category, name, count), cleared.
pub fn hist_take() -> Vec<(&'static str, String, u64)> {
    #[cfg(fm1_count)]
    return HIST.with(|h| h.borrow_mut().drain().map(|((c, _), (n, k))| (c, n, k)).collect());
    #[cfg(not(fm1_count))]
    Vec::new()
}

/// The histogram key of a value's variant (and a Raw op's route: the caller's `extra`).
pub fn key_of<T>(_v: &T, extra: u64) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    std::mem::discriminant(_v).hash(&mut h);
    extra.hash(&mut h);
    h.finish()
}
