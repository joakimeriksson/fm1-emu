//! Experiment (FM1_THREADED_CORE1): cpu1 on a worker thread, a slice behind cpu0.
//!
//! cpu0 runs slice i+1 while the worker runs cpu1 for the cycles slice i took. The worker
//! reads and writes RAM directly (its compiled code does already); everything else it would
//! do through the SoC (peripherals, stores to words marked as code, byte accesses, which
//! carry `testset`, the hardware lock, `idle`, its interrupts) is a request that the main
//! thread carries out through `Core1Bus` between cpu0's blocks (`service`). Only the main
//! thread touches the SoC; the worker touches only RAM and its own core. The interleaving of
//! the cores is no longer the sequential runner's, so output is not byte-identical to it.

use crate::machine::Core1Bus;
use crate::{Soc, RAM_BASE, VEC_BASE};
use fm1_core::{Bus, Cpu, JitMem};
use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::*};
use std::sync::Arc;

/// FM1_PAR_LAG: how many cycles cpu1 may fall behind cpu0 before cpu0 waits for it (default
/// `lag_short` for slices under `LONG_SLICE`, else 4 slices of `slice`; 0: a slice, as at first).
/// While its run goes on, cpu0's slices are owed to it and handed over together with the next
/// run, so bursts of work on cpu1 do not stall cpu0.
pub fn lag(slice: u32) -> u64 {
    static V: std::sync::LazyLock<Option<u64>> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_PAR_LAG").ok().and_then(|v| v.parse().ok())
    });
    V.unwrap_or_else(|| if slice < LONG_SLICE { lag_short() } else { 4 * slice as u64 })
}

/// Slices of at least this many instructions (FM1_SLICE) keep a lag of 4 slices (`lag`).
pub const LONG_SLICE: u32 = 8192;

/// FM1_PAR_LAG_SHORT (default `LAG_SHORT_SLICES`, 131072 cycles, 0.55 ms at 240 MHz):
/// `lag` for short slices only (long ones keep their 4 slices). Not exact: a larger value lets
/// cpu0 run further ahead of cpu1's worker before it waits.
fn lag_short() -> u64 {
    static V: std::sync::LazyLock<Option<u64>> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_PAR_LAG_SHORT").ok().and_then(|v| v.parse().ok())
    });
    V.unwrap_or_else(|| match LAG_SHORT_DEFAULT.load(Relaxed) {
        0 => LAG_SHORT_SLICES,
        v => v,
    })
}

/// (an external engine, docs/core-speedups.md S4) The default of `lag_short` when FM1_PAR_LAG_SHORT is not set, for a
/// front end to choose (0: `LAG_SHORT_SLICES`). The new engine sets a tighter bound: with core 0
/// as fast as it runs there, core 1's worker falls up to the whole lag behind in guest time, and
/// Melodee 1.6.1 (FreeRTOS SMP) then misses audio refills (Mac, played notes, 8 s: 131072 → 237,
/// 65536 → 13, 32768 and below → 0).
pub static LAG_SHORT_DEFAULT: AtomicU64 = AtomicU64::new(0);

/// The default lag with short slices. A firmware that idles between 49 kHz matrix-scan interrupts
/// skips ~4,900 cycles at a time, more than 4 of the 1024-instruction slices, so with 4 slices of
/// lag cpu0 waited for the worker at nearly every interrupt. This value left the output unchanged
/// in the tests; 1 << 20 changed it audibly.
const LAG_SHORT_SLICES: u64 = 131_072;

/// FM1_PAR_STATS: count and time the worker's runs, printed when it ends.
fn stats() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("FM1_PAR_STATS").is_some());
    *V
}

/// FM1_PAR_SPIN=1 (default off): the main thread never yields its CPU while it waits for
/// the worker's run to end (`Par::finish`), it spins. By default it calls `sched_yield` after
/// 20,000 turns, which lets whatever else is runnable on its CPU have a time slice while the
/// worker may be done within microseconds. For a front end that gives the two threads a CPU each.
/// It changes when the main thread runs, not what it does.
fn spin_only() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_PAR_SPIN").is_ok_and(|v| v != "0"));
    *V
}

pub fn enabled() -> bool {
    static V: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("FM1_THREADED_CORE1").is_some_and(|v| !v.is_empty() && v != "0"));
    *V
}

/// Called first thing on the worker thread, if a front end set it: the Brick port pins the
/// thread to a core and raises its priority there (FM1_CORE1_CPU, FM1_NICE).
pub static WORKER_START: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

#[derive(Clone, Copy, Debug)]
enum Req {
    Read { w: u8, a: u32 },
    Write { w: u8, a: u32, v: u32 },
    Fetch { a: u32 },
    HwLock { set: bool },
    Spin { a: u32 },
    IrqWindow,
    Idle,
    Illegal,
    CodeMark { lo: u32, hi: u32 },
    /// `run_cpu1`'s checks before a run: may cpu1 run at all?
    Start,
    /// the interrupt pending for cpu1 and its handler
    TakeIrq,
}

#[derive(Clone, Copy, Default)]
struct Resp {
    v: u64,
    /// `Core1Bus` cut its budget: the run ends after this instruction
    cut: bool,
    /// cpu1 now waits for a lock cpu0 holds (`Soc::waits[1]`)
    wait: bool,
    polls: bool,
    idle: bool,
    reset: bool,
}

/// the cycles of a worker run held at a time by `spin::hold` before it looks again
const SPIN_PIECE: u64 = 4096;

const IDLE: u32 = 0;
const JOB: u32 = 1;
const DONE: u32 = 2;
const EXIT: u32 = 3;

/// (an external engine, docs/core-speedups.md S4) A front end's own executor for core 1 on the worker (the new
/// engine): `run(ctx, cpu, bus, budget)` as `Cpu::run_fast` (instructions run, a tick due). With
/// one, the worker runs `run_job_eng`: the same jobs, probes, interrupts and spin holds, core 1's
/// code on the runner.
pub type Runner = fn(usize, &mut Cpu, &mut ParBus<'_>, u32) -> Result<(u32, bool), fm1_core::CoreError>;

#[derive(Clone, Copy)]
struct Job {
    cpu: *mut Cpu,
    /// `Par::runner` when the job was handed over
    runner: Option<(Runner, usize)>,
    cycles: u64,
    mem: JitMem,
    code_writes: *const u64,
    /// what TIMER5's count and the tick counter read now: the clock stands still while cpu1
    /// runs (`Core1Bus`), so the worker reads these itself (a core 1 may poll both)
    t5: u32,
    tick: u32,
    /// how many new idle probes the run may start (`machine::core1_rearms_for`)
    rearms: u32,
    /// a probing stretch runs on past interpreted blocks while the worker has nothing to
    /// look at (`ParBus::stretch_looks`)
    through: bool,
}

/// FM1_CORE1_THROUGH (1 or `all` on, default off): the worker's probing
/// stretches do not come back to `run_job` after every interpreted block. `run_job` looks at four
/// things between `run_fast` calls: a pending interrupt (`irq1`), the flags a request's answer
/// sets, the probe's registers when the pc is back at its start, and the probe window's end. The
/// stretch still returns for each of them, at the same block boundary, so the worker decides the
/// same things at the same places; it only makes ~5 times fewer calls. The same for every
/// firmware. Not the default: on the Mac, threaded, played notes, it made two firmwares whose
/// core 1 polls in a round `run_cpu1`'s probe stops at slower (108 -> 128 and 154 -> 173 host
/// ms a guest second), while one that polls between its jobs ran faster with it.
fn through_on() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_CORE1_THROUGH").is_ok_and(|v| !v.is_empty() && v != "0"));
    *V
}

/// FM1_CORE1_LAZY_IO (default on, 0 off; with `FM1_CORE1_THROUGH` only): in a probing stretch, compiled code left at the next block's entry after every helper
/// call (a load from TIMER5's count or the tick counter, which the worker answers itself; an op
/// run by the executor), only for the stretch to find that it need not return (`stretch_looks`)
/// and enter the code again: 145,000 times a guest second under played notes. The helpers now
/// ask the bus first (`Bus::stretch_io`), with the same question: was a request made since the
/// call began, or is an interrupt published for core 1? `run_job` therefore still gets every
/// stretch back for the reasons it did. What moves is when the published interrupt is seen: at
/// a helper's return or the stretch's next return, no longer also at the first block entry after
/// a helper.
fn lazy_io_on() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_CORE1_LAZY_IO").map_or(true, |v| v != "0"));
    *V
}

pub struct Shared {
    state: AtomicU32,
    job: UnsafeCell<Option<Job>>,
    result: UnsafeCell<Result<u64, String>>,
    req_pending: AtomicBool,
    /// the worker sleeps (`park_timeout`) between jobs: `start` unparks it
    sleeping: AtomicBool,
    req: UnsafeCell<Req>,
    resp: UnsafeCell<Resp>,
    /// an interrupt is pending for cpu1 (published by the main thread)
    irq1: AtomicBool,
    any_pending: AtomicBool,
    pub requests: AtomicU64,
    jobs: AtomicU64,
    zero: AtomicU64,
    ran: AtomicU64,
    wait_ns: AtomicU64,
    work_ns: AtomicU64,
    /// (FM1_PAR_STATS) how the worker's runs ended, and the instructions of each kind:
    /// [loop found, timer poll, wait/idle/reset, budget spent] x [runs, instructions]; then
    /// probes armed, instructions run probing, instructions run busy
    ends: [AtomicU64; 11],
    /// (FM1_PAR_STATS) `run_fast` calls of the worker: all, as a stretch, that ran nothing (a step)
    calls: [AtomicU64; 3],
    /// (FM1_PAR_STATS) `Par::finish_for` by reason: calls, calls that found the worker
    /// still running, ns
    why: [[AtomicU64; 3]; 5],
}
// SAFETY: the cells are handed over by `state` and `req_pending` (acquire / release): one side
// at a time owns each.
unsafe impl Sync for Shared {}
unsafe impl Send for Shared {}

struct SendPtr(Arc<Shared>);
unsafe impl Send for SendPtr {}

pub struct Par {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    busy: bool,
    /// cycles cpu0 ran that cpu1 is still owed (`lag`), carried to the next `run_threaded`
    pub owed: u64,
    /// (for a front end's log; no effect on the run) how the main thread waited in
    /// `finish`: calls that had a run to wait for, spin-loop turns, `yield_now` calls, and the
    /// time of every 31st call in ns (the clock twice a slice is too dear: times 31 is the estimate)
    pub waits: [u64; 4],
    /// core 1's executor on the worker (None: upstream's `run_fast`, its JIT)
    pub runner: Option<(Runner, usize)>,
}

impl Par {
    pub fn new() -> Par {
        let shared = Arc::new(Shared {
            state: AtomicU32::new(IDLE),
            job: UnsafeCell::new(None),
            result: UnsafeCell::new(Ok(0)),
            req_pending: AtomicBool::new(false),
            sleeping: AtomicBool::new(false),
            req: UnsafeCell::new(Req::Start),
            resp: UnsafeCell::new(Resp::default()),
            irq1: AtomicBool::new(false),
            any_pending: AtomicBool::new(false),
            requests: AtomicU64::new(0),
            jobs: AtomicU64::new(0), zero: AtomicU64::new(0), ran: AtomicU64::new(0),
            wait_ns: AtomicU64::new(0), work_ns: AtomicU64::new(0),
            ends: Default::default(),
            calls: Default::default(),
            why: Default::default(),
        });
        let worker = SendPtr(shared.clone());
        let thread = std::thread::Builder::new()
            .name("fm1-core1".into())
            .spawn(move || {
                let worker = worker;
                if let Some(f) = WORKER_START.get() {
                    f();
                }
                work(&worker.0)
            })
            .expect("core 1 thread");
        Par { shared, thread: Some(thread), busy: false, owed: 0, waits: [0; 4], runner: None }
    }

    /// Is a run of cpu1 handed over and not yet finished (`finish` would wait)?
    pub fn running(&self) -> bool {
        self.busy && self.shared.state.load(Acquire) != DONE
    }

    /// Hand the worker cpu1's next run. The caller keeps its hands off `cpu` and the RAM's
    /// code marks until `finish`.
    pub fn start(&mut self, soc: &mut Soc, cpu: &mut Cpu, cycles: u64) {
        debug_assert!(!self.busy);
        if cycles == 0 {
            return;
        }
        // `run_cpu1`'s checks, here where the SoC is to hand
        if soc.core_paused(1) || soc.reset_due() || soc.cpu1_fault.is_some() {
            return;
        }
        if soc.cpu1_idle {
            if soc.periph.any_pending() && soc.pending_irq_for(1).is_some() {
                soc.cpu1_idle = false;
            } else {
                return;
            }
        }
        publish(&self.shared, soc);
        let mem = soc.jit_mem().expect("RAM");
        let t5 = soc.periph.read(0x10904).unwrap_or(0);
        let tick = soc.periph.read(0x1eef0f0).unwrap_or(0);
        let job = Job { cpu, runner: self.runner, cycles, mem, code_writes: &soc.ram.code_writes, t5, tick, rearms: crate::machine::core1_rearms_for(soc), through: through_on() };
        // SAFETY: the worker is idle (state IDLE or DONE, taken by `finish`)
        unsafe { *self.shared.job.get() = Some(job) };
        soc.par_shared = Arc::as_ptr(&self.shared) as usize;
        self.shared.state.store(JOB, SeqCst);
        // a worker that went to sleep waiting: wake it (its `sleeping` and this `state`
        // are both SeqCst, so one of the two sides sees the other's)
        if self.shared.sleeping.load(SeqCst) {
            if let Some(t) = self.thread.as_ref() {
                t.thread().unpark();
            }
        }
        self.busy = true;
    }

    /// Wait for the run in progress, carrying out its requests meanwhile.
    pub fn finish(&mut self, soc: &mut Soc) -> Result<u64, String> {
        self.finish_for(soc, 0)
    }

    /// `finish`, with the caller's reason for `FM1_PAR_STATS`'s `par waits` line: 0 the run
    /// call's end, 1 cpu1 too far behind (`lag`), 2 the worker had ended, 3 cpu0 stopped short of
    /// its slice, 4 cpu0 spins on a lock cpu1 holds.
    pub fn finish_for(&mut self, soc: &mut Soc, why: usize) -> Result<u64, String> {
        if !self.busy {
            return Ok(0);
        }
        if stats() {
            let blocked = self.shared.state.load(Acquire) != DONE;
            self.shared.why[why][0].fetch_add(1, Relaxed);
            self.shared.why[why][1].fetch_add(blocked as u64, Relaxed);
            let t = std::time::Instant::now();
            let r = self.finish_in(soc);
            self.shared.why[why][2].fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
            return r;
        }
        self.finish_in(soc)
    }

    fn finish_in(&mut self, soc: &mut Soc) -> Result<u64, String> {
        // (the time only for FM1_PAR_STATS: reading the clock twice a slice was 3% of the run)
        let sampled = self.waits[0] % 31 == 0;
        self.waits[0] += 1;
        let t = (stats() || sampled).then(std::time::Instant::now);
        let mut spins = 0u32;
        let (mut turns, mut yields) = (0u64, 0u64);
        loop {
            if self.shared.state.load(Acquire) == DONE {
                break;
            }
            if self.shared.req_pending.load(Acquire) {
                serve(&self.shared, soc);
                spins = 0;
                continue;
            }
            spins += 1;
            if spins < 20_000 || spin_only() {
                turns += 1;
                std::hint::spin_loop();
            } else {
                yields += 1;
                std::thread::yield_now();
            }
        }
        self.waits[1] += turns;
        self.waits[2] += yields;
        if let Some(t) = t {
            let ns = t.elapsed().as_nanos() as u64;
            if stats() {
                self.shared.wait_ns.fetch_add(ns, Relaxed);
            }
            if sampled {
                self.waits[3] += ns;
            }
        }
        self.busy = false;
        self.shared.state.store(IDLE, Relaxed);
        soc.par_shared = 0;
        // SAFETY: DONE hands the result over
        std::mem::replace(unsafe { &mut *self.shared.result.get() }, Ok(0))
    }

    /// Does cpu1 make so many requests that the worker costs more than it saves (a core 1 that
    /// polls a timer, say)? Judged once enough runs have been made; then for good.
    pub fn unprofitable(&mut self) -> bool {
        let jobs = self.shared.jobs.load(Relaxed);
        let requests = self.shared.requests.load(Relaxed);
        jobs >= 20_000 && requests * 4 > jobs
    }
}

impl Default for Par {
    fn default() -> Self {
        Par::new()
    }
}

impl Drop for Par {
    fn drop(&mut self) {
        if stats() {
            let g = |a: &AtomicU64| a.load(Relaxed);
            let s = &self.shared;
            eprintln!("par: jobs {} (not run {}), cycles run {}, requests {}, main waited {:.3} s, worker busy {:.3} s",
                g(&s.jobs), g(&s.zero), g(&s.ran), g(&s.requests), g(&s.wait_ns) as f64 / 1e9, g(&s.work_ns) as f64 / 1e9);
            let e: Vec<u64> = s.ends.iter().map(g).collect();
            eprintln!("par ends: loop found {} runs {} insns, timer poll {} / {}, wait-idle-reset {} / {}, budget {} / {}; probes armed {}, insns probing {}, busy {}",
                e[0], e[1], e[2], e[3], e[4], e[5], e[6], e[7], e[8], e[9], e[10]);
            let w: Vec<String> = ["call end", "lag", "worker done", "short slice", "lock"].iter().zip(&s.why).map(|(n, w)| format!("{n} {} (blocked {}, {:.3} s)", g(&w[0]), g(&w[1]), g(&w[2]) as f64 / 1e9)).collect();
            eprintln!("par waits: {}", w.join(", "));
            eprintln!("par calls: run_fast {} (as a stretch {}), single steps {}", g(&s.calls[0]), g(&s.calls[1]), g(&s.calls[2]));
        }
        // (a run in progress has been finished by `Machine::run`)
        self.shared.state.store(EXIT, SeqCst);
        if let Some(t) = self.thread.as_ref() {
            t.thread().unpark();
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn publish(shared: &Shared, soc: &Soc) {
    let any = soc.periph.any_pending();
    shared.any_pending.store(any, Relaxed);
    shared.irq1.store(any && soc.pending_irq_for(1).is_some(), Relaxed);
}

/// (for the new engine) The address of the worker's request flag (a byte, set while a request
/// waits for `service`), 0 when no worker runs: translated code polls it.
pub fn req_flag(soc: &Soc) -> usize {
    let p = soc.par_shared;
    if p == 0 {
        return 0;
    }
    // SAFETY: as `service`
    let shared = unsafe { &*(p as *const Shared) };
    &shared.req_pending as *const AtomicBool as usize
}

/// Between cpu0's blocks: carry out the worker's request, if it made one.
#[inline]
pub fn service(soc: &mut Soc) {
    let p = soc.par_shared;
    if p != 0 {
        // SAFETY: set by `Par::start` from a live Arc, cleared by `finish` before it can go
        let shared = unsafe { &*(p as *const Shared) };
        if shared.req_pending.load(Acquire) {
            fm1_core::cnt::bump(fm1_core::cnt::SERVICE);
            serve(shared, soc);
        } else {
            publish(shared, soc);
        }
    }
}

fn serve(shared: &Shared, soc: &mut Soc) {
    // SAFETY: req_pending hands the request over
    let req = unsafe { *shared.req.get() };
    shared.requests.fetch_add(1, Relaxed);
    let mut r = Resp::default();
    const BIG: u64 = 1 << 40;
    {
        let mut bus = Core1Bus { soc: &mut *soc, budget: BIG, until: None, spent: 0 };
        match req {
            Req::Read { w: 1, a } => r.v = bus.read8(a) as u64,
            Req::Read { w: 2, a } => r.v = bus.read16(a) as u64,
            Req::Read { a, .. } => r.v = bus.read32(a) as u64,
            Req::Write { w: 1, a, v } => bus.write8(a, v as u8),
            Req::Write { w: 2, a, v } => bus.write16(a, v as u16),
            Req::Write { a, v, .. } => bus.write32(a, v),
            Req::Fetch { a } => r.v = bus.fetch32(a) as u64,
            Req::HwLock { set } => r.v = bus.hw_lock(1, set) as u64,
            Req::Spin { a } => bus.spin(1, a),
            Req::IrqWindow => bus.irq_window(),
            Req::Idle => bus.idle(1),
            Req::Illegal => r.v = bus.illegal(1) as u64,
            Req::CodeMark { lo, hi } => bus.code_mark(lo, hi),
            Req::Start => {}
            Req::TakeIrq => {}
        }
        r.cut = bus.budget < BIG;
    }
    match req {
        Req::Start => {
            let mut run = !(soc.core_paused(1) || soc.reset_due() || soc.cpu1_fault.is_some());
            if run && soc.cpu1_idle {
                if soc.periph.any_pending() && soc.pending_irq_for(1).is_some() {
                    soc.cpu1_idle = false;
                } else {
                    run = false;
                }
            }
            r.v = run as u64;
        }
        Req::TakeIrq => {
            let irq = if soc.periph.any_pending() { soc.pending_irq_for(1) } else { None };
            r.v = match irq {
                Some((irq, prio)) => 1 << 63 | (prio as u64) << 40 | (irq as u64) << 32 | soc.read32(VEC_BASE + 4 * irq as u32) as u64,
                None => 0,
            };
        }
        _ => {}
    }
    r.wait = soc.waits[1].take().is_some();
    r.cut |= r.wait;
    r.polls = std::mem::take(&mut soc.periph.core1_polls);
    r.idle = soc.cpu1_idle;
    r.reset = soc.reset_due();
    publish(shared, soc);
    // SAFETY: the worker waits for req_pending to fall before it reads this
    unsafe { *shared.resp.get() = r };
    shared.req_pending.store(false, Release);
}

/// FM1_CORE1_SLEEP_US: how long the worker spins for a job before it sleeps until one is
/// handed over (default 300 µs; 0 never sleeps: it spins, then yields, as before)
fn sleep_after() -> Option<std::time::Duration> {
    static V: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let us = *V.get_or_init(|| std::env::var("FM1_CORE1_SLEEP_US").ok().and_then(|v| v.parse().ok()).unwrap_or(300));
    (us > 0).then(|| std::time::Duration::from_micros(us))
}

fn work(shared: &Shared) {
    let mut spins = 0u32;
    let sleep = sleep_after();
    let mut since: Option<std::time::Instant> = None;
    loop {
        match shared.state.load(Acquire) {
            JOB => {
                spins = 0;
                since = None;
                // SAFETY: JOB hands the job over
                let job = unsafe { (*shared.job.get()).take().expect("job") };
                let t = stats().then(std::time::Instant::now);
                let r = run_job(shared, job);
                if let Some(t) = t {
                    shared.work_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
                }
                shared.jobs.fetch_add(1, Relaxed);
                match &r { Ok(0) => { shared.zero.fetch_add(1, Relaxed); } Ok(k) => { shared.ran.fetch_add(*k, Relaxed); } _ => {} }
                unsafe { *shared.result.get() = r };
                shared.state.store(DONE, Release);
            }
            EXIT => {
                if stats() {
                    let (held, probes, hits) = crate::spin::stats();
                    eprintln!("par spin (worker): held {held} cycles, probes {probes}, rounds found {hits}");
                }
                return;
            }
            _ => {
                spins += 1;
                if let Some(d) = sleep {
                    // (the clock every 256 turns: spin up to `d`, then sleep until `start`)
                    if spins % 256 == 0 {
                        let t0 = *since.get_or_insert_with(std::time::Instant::now);
                        if t0.elapsed() >= d {
                            shared.sleeping.store(true, SeqCst);
                            let st = shared.state.load(SeqCst);
                            if st != JOB && st != EXIT {
                                std::thread::park_timeout(std::time::Duration::from_millis(50));
                            }
                            shared.sleeping.store(false, SeqCst);
                            since = None;
                            spins = 0;
                            continue;
                        }
                    }
                    std::hint::spin_loop();
                } else if spins < 50_000 {
                    std::hint::spin_loop();
                } else {
                    std::thread::yield_now();
                }
            }
        }
    }
}

/// The worker's view of the SoC: RAM directly, the rest by request.
/// `Cpu::warm_apply` for core 1 when the worker runs it: built from the SoC as core 1
/// sees it (`Core1Bus`: the same code reads, memory map and code marks), compiled for the worker's
/// bus.
pub(crate) fn warm_core1(c1: &mut Cpu, soc: &mut Soc, list: &[fm1_core::warm::Entry]) -> fm1_core::warm::Stats {
    let mut bus = Core1Bus { soc, budget: 1 << 20, until: None, spent: 0 };
    c1.warm_apply::<Core1Bus<'_>, ParBus<'static>>(&mut bus, list)
}

/// The worker's bus (pub for a `Runner`).
pub struct ParBus<'a> {
    shared: &'a Shared,
    /// ticks this bus has let pass in the job (`tick`, `add_ticks`): a clock for a runner
    pub clk: u64,
    /// a runner's probe for a polling loop in this call: (pc, registers, sp, instructions
    /// it may take); the runner compares at its checkpoints whose target is that pc and sets
    /// `probe_end`: PROBE_FOUND (back with the same registers: it left), PROBE_FAILED (back with
    /// others: no longer probing), PROBE_EXPIRED (not back in time)
    pub probe: Option<(u32, [u32; 16], u32, u64)>,
    pub probe_end: u8,
    mem: JitMem,
    t5: u32,
    tick: u32,
    code_writes: *const u64,
    budget: u64,
    /// flags from requests since the last chunk
    wait: bool,
    polls: bool,
    idle: bool,
    reset: bool,
    /// `Job::through`, and whether a request was made since the last `run_fast` call began
    through: bool,
    asked: bool,
    /// `through`, and FM1_CORE1_LAZY_IO not 0: compiled code's helpers set `stop_io`
    /// only when the stretch would return for it (`stretch_io`)
    lazy_io: bool,
}

pub const PROBE_FOUND: u8 = 1;
pub const PROBE_FAILED: u8 = 2;
pub const PROBE_EXPIRED: u8 = 3;

impl ParBus<'_> {
    /// (for a runner) Ticks left before the run must look (`Bus::tick` is due at 0).
    pub fn budget(&self) -> u64 {
        self.budget
    }
    pub fn set_budget(&mut self, b: u64) {
        self.budget = b;
    }
    /// An interrupt pending for core 1, as the main thread last published it.
    pub fn irq1(&self) -> bool {
        self.shared.irq1.load(Relaxed)
    }
    /// Any interrupt source pending (before enables), as last published.
    pub fn any_pending(&self) -> bool {
        self.shared.any_pending.load(Relaxed)
    }
    /// A request's answer ends the job (`run_job`'s checks after a call): a lock to wait for,
    /// idle, a reset, a timer poll.
    pub fn must_end(&self) -> bool {
        self.wait || self.idle || self.reset || self.polls
    }
    /// A lock core 0 holds that core 1 now waits for.
    pub fn lock_wait(&self) -> bool {
        self.wait
    }
    /// The code-write count of the RAM (the main thread's), now.
    pub fn writes_now(&self) -> u64 {
        // SAFETY: as `code_writes`
        unsafe { std::ptr::read_volatile(self.code_writes) }
    }
    fn ask(&mut self, req: Req) -> u64 {
        self.asked = true;
        // SAFETY: the main thread reads it only once req_pending is set
        unsafe { *self.shared.req.get() = req };
        self.shared.req_pending.store(true, Release);
        let mut spins = 0u32;
        while self.shared.req_pending.load(Acquire) {
            spins += 1;
            if spins < 100_000 {
                std::hint::spin_loop();
            } else {
                std::thread::yield_now();
            }
        }
        let r = unsafe { *self.shared.resp.get() };
        if r.cut {
            self.budget = self.budget.min(1);
        }
        self.wait |= r.wait;
        self.polls |= r.polls;
        self.idle |= r.idle;
        self.reset |= r.reset;
        r.v
    }
    #[inline(always)]
    fn ram_off(&self, a: u32, n: u32) -> Option<usize> {
        let o = a.wrapping_sub(RAM_BASE);
        (o as u64 + n as u64 <= self.mem.ram_len as u64).then_some(o as usize)
    }
    /// The offset of an n-byte access in SRAM2 (`JitMem::ram2`, when given), read and
    /// written here directly as compiled code does: plain memory, racy as the RAM's reads.
    #[inline(always)]
    fn ram2_off(&self, a: u32, n: u32) -> Option<usize> {
        let o = a.wrapping_sub(self.mem.ram2_base);
        (!self.mem.ram2.is_null() && o as u64 + n as u64 <= self.mem.ram2_len as u64).then_some(o as usize)
    }
    #[inline(always)]
    fn code_at(&self, o: usize) -> bool {
        // SAFETY: the RAM's code marks, one byte per word (`Ram::code_ptr`)
        unsafe { *self.mem.ram_code.add(o >> 2) != 0 }
    }
}

impl Bus for ParBus<'_> {
    fn read8(&mut self, a: u32) -> u8 {
        match self.ram_off(a, 1) {
            // SAFETY: inside the RAM (a racy read, as compiled code's)
            Some(o) => unsafe { self.mem.ram.add(o).read_volatile() },
            // SAFETY: inside SRAM2
            None if let Some(o) = self.ram2_off(a, 1) => unsafe { self.mem.ram2.add(o).read_volatile() },
            None => self.ask(Req::Read { w: 1, a }) as u8,
        }
    }
    fn test_set8(&mut self, a: u32) -> u8 {
        match self.ram_off(a, 1) {
            // atomic against cpu0's (`Soc::test_set8`)
            // SAFETY: inside the RAM
            Some(o) if !self.code_at(o) => unsafe { std::sync::atomic::AtomicU8::from_ptr(self.mem.ram.add(o)).swap(0xff, AcqRel) },
            _ => {
                let old = self.ask(Req::Read { w: 1, a }) as u8;
                self.ask(Req::Write { w: 1, a, v: 0xff });
                old
            }
        }
    }
    fn read16(&mut self, a: u32) -> u16 {
        match self.ram_off(a, 2) {
            Some(o) => unsafe { (self.mem.ram.add(o) as *const u16).read_unaligned() },
            // (the halfword at a & !1, as the Soc's read16)
            None if let Some(o) = self.ram2_off(a & !1, 2) => unsafe { (self.mem.ram2.add(o) as *const u16).read_unaligned() },
            None => self.ask(Req::Read { w: 2, a }) as u16,
        }
    }
    fn read32(&mut self, a: u32) -> u32 {
        match self.ram_off(a, 4) {
            Some(o) => unsafe { (self.mem.ram.add(o) as *const u32).read_unaligned() },
            None if let Some(o) = self.ram2_off(a, 4) => unsafe { (self.mem.ram2.add(o) as *const u32).read_unaligned() },
            None if a == 0x10904 => self.t5,
            None if a == 0x1eef0f0 => self.tick,
            None => self.ask(Req::Read { w: 4, a }) as u32,
        }
    }
    fn fetch32(&mut self, a: u32) -> u32 {
        if let Some(o) = self.ram_off(a, 4) {
            return unsafe { (self.mem.ram.add(o) as *const u32).read_unaligned() };
        }
        let x = a.wrapping_sub(self.mem.xip_base);
        if x as u64 + 4 <= self.mem.xip_len as u64 {
            return unsafe { (self.mem.xip.add(x as usize) as *const u32).read_unaligned() };
        }
        self.ask(Req::Fetch { a }) as u32
    }
    fn write8(&mut self, a: u32, v: u8) {
        self.ask(Req::Write { w: 1, a, v: v as u32 });
    }
    fn write16(&mut self, a: u32, v: u16) {
        match self.ram_off(a, 2) {
            Some(o) if !self.code_at(o) => unsafe { (self.mem.ram.add(o) as *mut u16).write_unaligned(v) },
            None if let Some(o) = self.ram2_off(a & !1, 2) => unsafe { (self.mem.ram2.add(o) as *mut u16).write_unaligned(v) },
            _ => {
                self.ask(Req::Write { w: 2, a, v: v as u32 });
            }
        }
    }
    fn write32(&mut self, a: u32, v: u32) {
        match self.ram_off(a, 4) {
            Some(o) if !self.code_at(o) => unsafe { (self.mem.ram.add(o) as *mut u32).write_unaligned(v) },
            None if let Some(o) = self.ram2_off(a, 4) => unsafe { (self.mem.ram2.add(o) as *mut u32).write_unaligned(v) },
            // (TIMER5's count ignores writes: `Periph::write`)
            None if a == 0x10904 => {}
            _ => {
                self.ask(Req::Write { w: 4, a, v });
            }
        }
    }
    fn tick(&mut self) -> bool {
        self.clk += 1;
        self.budget = self.budget.saturating_sub(1);
        self.budget == 0
    }
    fn irq_pending(&self) -> bool {
        self.shared.any_pending.load(Relaxed)
    }
    fn jit_mem(&mut self) -> Option<JitMem> {
        Some(self.mem)
    }
    fn code_writes(&self) -> Option<u64> {
        // SAFETY: the main thread's counter; a torn read cannot happen for an aligned u64 here
        Some(unsafe { std::ptr::read_volatile(self.code_writes) })
    }
    fn code_mark(&mut self, lo: u32, hi: u32) {
        self.ask(Req::CodeMark { lo, hi });
    }
    fn tick_room(&self) -> u64 {
        self.budget.saturating_sub(1)
    }
    fn add_ticks(&mut self, n: u64) {
        self.clk += n;
        self.budget = self.budget.saturating_sub(n);
    }
    fn hw_lock(&mut self, _core: u32, set: bool) -> bool {
        self.ask(Req::HwLock { set }) != 0
    }
    fn spin(&mut self, _core: u32, addr: u32) {
        self.ask(Req::Spin { a: addr });
    }
    fn irq_window(&mut self) {
        if self.shared.any_pending.load(Relaxed) {
            self.ask(Req::IrqWindow);
        }
    }
    fn service(&mut self) {
        self.budget = self.budget.min(1);
    }
    fn idle(&mut self, _core: u32) {
        self.ask(Req::Idle);
        self.budget = self.budget.min(1);
    }
    fn illegal(&mut self, _core: u32) -> bool {
        self.budget = self.budget.min(1);
        self.ask(Req::Illegal) != 0
    }
    fn next_tick_due(&self) -> bool {
        self.budget <= 1
    }
    fn stretch_looks(&mut self) -> bool {
        !self.through || self.asked || self.shared.irq1.load(Relaxed)
    }
    fn stretch_io(&mut self) -> bool {
        !self.lazy_io || self.asked || self.shared.irq1.load(Relaxed)
    }
    fn jit_stretch_inline() -> bool {
        crate::sram2_inline()
    }
}

/// `run_cpu1` and `run_cpu1_in` for the worker (no `until`, no cost model: neither runs here).
fn run_job(shared: &Shared, job: Job) -> Result<u64, String> {
    if let Some(r) = job.runner {
        return run_job_eng(shared, job, r);
    }
    // SAFETY: the main thread leaves cpu1 alone until DONE
    let c1 = unsafe { &mut *job.cpu };
    let mut bus = ParBus {
        shared, clk: 0, probe: None, probe_end: 0, mem: job.mem, t5: job.t5, tick: job.tick, code_writes: job.code_writes, budget: 0,
        wait: false, polls: false, idle: false, reset: false, through: job.through, asked: false,
        lazy_io: job.through && lazy_io_on(),
    };
    let mut probe = (c1.pc, c1.regs, c1.sp);
    c1.probe[..16].copy_from_slice(&c1.regs);
    c1.probe[16] = c1.sp;
    let cycles = job.cycles;
    let budget = cycles.min(1 << 20);
    let mut left = budget;
    // (probing for a polling loop, as `run_cpu1_in` does, with its new probes: a core 1 may
    // poll between jobs; 0 turns it off)
    static PROBE: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_PAR_PROBE").ok().and_then(|v| v.parse().ok()).unwrap_or(512)
    });
    let mut probing = *PROBE;
    let mut rearms = 0u32;
    let mut spin_looked = false;
    let st = stats();
    let (mut n_probing, mut n_busy, mut end) = (0u64, 0u64, 3usize);
    // SAFETY: the RAM, for the spin hold (racy reads, as compiled code's)
    let ram = unsafe { std::slice::from_raw_parts(job.mem.ram as *const u8, job.mem.ram_len as usize) };
    // SAFETY: the XIP image, read-only while the machine runs
    let xip = unsafe { std::slice::from_raw_parts(job.mem.xip as *const u8, job.mem.xip_len as usize) };
    while left > 0 {
        if probing == 0 && *PROBE > 0 && rearms < job.rearms && left > 512
            && c1.rep_end == 0 && c1.pair_pending.is_none() && c1.pred_skips.is_empty() && c1.hold_irq == 0
        {
            probe = (c1.pc, c1.regs, c1.sp);
            c1.probe[..16].copy_from_slice(&c1.regs);
            c1.probe[16] = c1.sp;
            probing = *PROBE;
            rearms += 1;
        }
        let mut irq = false;
        if shared.irq1.load(Relaxed) {
            let v = bus.ask(Req::TakeIrq);
            if v >> 63 != 0 {
                irq = true;
                let prio = (v >> 40) as u8;
                if c1.irq_ready(prio) {
                    c1.interrupt(v as u32, prio);
                }
            }
        }
        if !irq {
            // (FM1_C1_SPIN) a spin with nothing to do: held, a piece at a time (core 0 runs
            // meanwhile and may post a job; each piece looks again)
            let ran = if crate::spin::on() && !spin_looked {
                let k = crate::spin::hold(c1, ram, job.mem.ram_base, xip, job.mem.xip_base, left.min(SPIN_PIECE));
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
        let stretch = probing > 0 && !irq && c1.jit_on && c1.stop_checks;
        let busy = if probing > 0 { 0 } else { left.min(crate::machine::core1_chunk()) };
        let was_probing = probing > 0;
        let span = if stretch { probing.min(left) + fm1_core::STRETCH_ROOM as u64 } else { busy };
        bus.budget = span.max(64) + 1;
        let chunk = if stretch || probing == 0 { span } else { c1.block_len_to(&mut bus, probe.0).max(1) as u64 };
        if stretch {
            c1.stop_pc = probe.0;
            c1.stop_io = 0;
        }
        bus.asked = false;
        let k = c1.run_fast(&mut bus, chunk as u32);
        c1.stop_pc = 0;
        if st {
            shared.calls[0].fetch_add(1, Relaxed);
            shared.calls[1].fetch_add(stretch as u64, Relaxed);
            shared.calls[2].fetch_add(matches!(k, Ok((0, _))) as u64, Relaxed);
        }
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
        if st {
            if was_probing { n_probing += k } else { n_busy += k }
        }
        left = left.saturating_sub(k);
        probing = probing.saturating_sub(k);
        if std::mem::take(&mut bus.wait) || bus.reset || bus.idle {
            end = 2;
            break;
        }
        if std::mem::take(&mut bus.polls) {
            end = 1;
            break;
        }
        if c1.pc == probe.0 && c1.sp == probe.2 && c1.regs == probe.1 {
            end = 0;
            break;
        }
    }
    if st {
        shared.ends[2 * end].fetch_add(1, Relaxed);
        shared.ends[2 * end + 1].fetch_add(budget - left, Relaxed);
        shared.ends[8].fetch_add(1 + rearms as u64, Relaxed);
        shared.ends[9].fetch_add(n_probing, Relaxed);
        shared.ends[10].fetch_add(n_busy, Relaxed);
    }
    Ok(budget - left)
}

/// (an external engine, docs/core-speedups.md S4) FM1_ENG_C1_CHUNK: the ticks a busy call of the runner may run
/// before the job looks again (default 2048; core 1's interrupts do not wait for it: the runner
/// leaves at its next checkpoint when one is pending and core 1 takes interrupts).
fn eng_chunk() -> u64 {
    static V: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_ENG_C1_CHUNK").ok().and_then(|v| v.parse().ok()).filter(|&v| v >= 64).unwrap_or(2048)
    });
    *V
}

/// `run_job` with core 1's code on a runner (the new engine): the same job, the same
/// interrupts (between calls, `TakeIrq`), spin holds and ends. Probing (`FM1_PAR_PROBE`, as
/// `run_job`): the runner compares at its checkpoints (loop edges, calls, returns) whose target
/// is the probe's pc (`ParBus::probe`, `Ctx::probe_pc` in its code), and leaves when it is back
/// with the same registers. A probe covers one call; the job probes again from where the next
/// call starts (`FM1_CORE1_REARM` times), as `run_job` does after its busy chunks.
fn run_job_eng(shared: &Shared, job: Job, (run, ctx): (Runner, usize)) -> Result<u64, String> {
    // SAFETY: the main thread leaves cpu1 alone until DONE
    let c1 = unsafe { &mut *job.cpu };
    let mut bus = ParBus {
        shared, clk: 0, probe: None, probe_end: 0, mem: job.mem, t5: job.t5, tick: job.tick, code_writes: job.code_writes, budget: 0,
        wait: false, polls: false, idle: false, reset: false, through: false, asked: false, lazy_io: false,
    };
    static PROBE: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        std::env::var("FM1_PAR_PROBE").ok().and_then(|v| v.parse().ok()).unwrap_or(512)
    });
    let mut probe = (c1.pc, c1.regs, c1.sp);
    let budget = job.cycles.min(1 << 20);
    let mut left = budget;
    let mut probing = *PROBE;
    let mut rearms = 0u32;
    let mut spin_looked = false;
    let st = stats();
    let (mut n_probing, mut n_busy, mut end) = (0u64, 0u64, 3usize);
    // SAFETY: as `run_job`
    let ram = unsafe { std::slice::from_raw_parts(job.mem.ram as *const u8, job.mem.ram_len as usize) };
    let xip = unsafe { std::slice::from_raw_parts(job.mem.xip as *const u8, job.mem.xip_len as usize) };
    while left > 0 {
        if probing == 0 && *PROBE > 0 && rearms < job.rearms && left > 512
            && c1.rep_end == 0 && c1.pair_pending.is_none() && c1.pred_skips.is_empty() && c1.hold_irq == 0
        {
            probe = (c1.pc, c1.regs, c1.sp);
            probing = *PROBE;
            rearms += 1;
        }
        let mut irq = false;
        if shared.irq1.load(Relaxed) {
            let v = bus.ask(Req::TakeIrq);
            if v >> 63 != 0 {
                irq = true;
                let prio = (v >> 40) as u8;
                if c1.irq_ready(prio) {
                    c1.interrupt(v as u32, prio);
                }
            }
        }
        if !irq {
            let ran = if crate::spin::on() && !spin_looked {
                let k = crate::spin::hold(c1, ram, job.mem.ram_base, xip, job.mem.xip_base, left.min(SPIN_PIECE));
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
        let was_probing = probing > 0;
        let span = left.min(eng_chunk());
        bus.budget = left.max(64) + 1;
        bus.asked = false;
        bus.probe = was_probing.then_some((probe.0, probe.1, probe.2, probing));
        bus.probe_end = 0;
        let k = run(ctx, c1, &mut bus, span as u32);
        bus.probe = None;
        if st {
            shared.calls[0].fetch_add(1, Relaxed);
            shared.calls[1].fetch_add(was_probing as u64, Relaxed);
            shared.calls[2].fetch_add(matches!(k, Ok((0, _))) as u64, Relaxed);
        }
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
        if st {
            if was_probing { n_probing += k } else { n_busy += k }
        }
        left = left.saturating_sub(k);
        // (a probe covers one call: found, back with other registers, or not back)
        probing = 0;
        if std::mem::take(&mut bus.wait) || bus.reset || bus.idle {
            end = 2;
            break;
        }
        if std::mem::take(&mut bus.polls) {
            end = 1;
            break;
        }
        if bus.probe_end == PROBE_FOUND || c1.pc == probe.0 && c1.sp == probe.2 && c1.regs == probe.1 {
            end = 0;
            break;
        }
    }
    if st {
        shared.ends[2 * end].fetch_add(1, Relaxed);
        shared.ends[2 * end + 1].fetch_add(budget - left, Relaxed);
        shared.ends[8].fetch_add(1 + rearms as u64, Relaxed);
        shared.ends[9].fetch_add(n_probing, Relaxed);
        shared.ends[10].fetch_add(n_busy, Relaxed);
    }
    Ok(budget - left)
}
