//! WebAssembly JIT for the blocks of micro-ops `Cpu::run_fast` interprets: the wasm32 build's
//! counterpart of jit.rs, with the same rules and the interpreter as the oracle (the two must
//! leave the same machine state; like the AArch64 JIT it leaves the add / subtract flags alone:
//! a producer whose flags a later instruction reads stays on the careful path).
//!
//! A hot block becomes a region: the block and the blocks reachable from it over fixed edges
//! (fall-through, branch, goto and call targets), compiled together as one function in a small
//! wasm module of its own (blocks average three or four instructions: one call per block cost
//! as much as the interpreter saved). The module imports the emulator's memory and the three
//! helpers as functions, and exports `run(cpu, ctx, limit, start) -> instructions`; any block of
//! the region can be the start, and inside it a `loop` + `br_table` dispatches from block to
//! block. The host (JavaScript) compiles it synchronously, hands it the helpers out of the
//! emulator's exported function table and puts `run` into that table (`fm1_jit_compile`, see
//! web/jit.js); Rust then calls it through that table index, so running compiled code involves
//! no JavaScript at all. Nor does the generated code's way back into Rust: the helpers are the
//! emulator's own functions, called directly (not through the table: `module` says why).
//!
//! Timing is kept exact as in jit.rs: a block runs only when all its ticks fit before anything
//! is due; RAM / XIP accesses are inline (as are the register ops, the FPU's included: wasm's own
//! f32 instructions, see `fop_inline`), anything else goes through a helper that first brings
//! the clock to that instruction's tick, and when the next tick is due after it (a peripheral
//! write, an idle skip) the code leaves right after the instruction. Within a region every block
//! first checks that its instructions still fit the call's limit (as jit.rs's chained bodies
//! do); edges out of the region, computed jumps and returns go back to `run_fast`.

use crate::{Base, Bus, Cond, Cpu, Fast, JitMem, Op, RmwOp};
use std::mem::offset_of;
use std::sync::atomic::{AtomicU32, Ordering};

#[link(wasm_import_module = "env")]
extern "C" {
    /// Compile a module and install its `run` in the function table: the table index, 0 on
    /// failure. The module imports the three helpers as functions (`env.h_read`, `h_write`,
    /// `h_op`): the host takes them from the table at these indices.
    fn fm1_jit_compile(bytes: *const u8, len: usize, h_read: u32, h_write: u32, h_op: u32) -> u32;
}

/// Compiles still allowed (the host refills it: compiling in the audio thread must not hold up a
/// quantum for long; a block that finds none left stays interpreted and tries again later).
pub static COMPILE_BUDGET: AtomicU32 = AtomicU32::new(u32::MAX);

/// Runs of a block before it is compiled.
const HOT: u32 = 32;

/// Most blocks / instructions in one region (Safari's top tier skips very large functions).
pub(crate) const REGION_BLOCKS: usize = 96;
pub(crate) const REGION_OPS: usize = 1152;

#[derive(Clone, Copy)]
enum Entry {
    Cold(u32),
    /// table index of the region's function, this block's index in it, the region's number
    In(u32, u32, u32),
    No,
}

/// JIT state kept in the Cpu (per block id).
pub struct Jit {
    state: Vec<Entry>,
    /// Per region: its blocks over RAM, and the bus's count of code-word writes when they were
    /// last all found current (`Cpu::wasm_region_ok`); a region found stale is dropped.
    pub(crate) rinfo: Vec<(Box<[usize]>, u64)>,
    pub regions: u32,
    pub bytes: usize,
    /// the largest region module
    pub bytes_max: usize,
    /// regions dropped for RAM code that changed, and resets (the block table rebuilt)
    pub drops: u32,
    pub resets: u32,
    /// blocks compiled into regions, all told (with the copies: a block reachable from several
    /// hot blocks is in each one's region)
    pub blocks: u32,
    /// compile the checks of a runner's stretch at each block's entry (`Cpu::stop_checks`:
    /// core 1, whose runner probes for polling loops)
    pub(crate) stops: bool,
    /// per block that begins a rep loop's body: the loop compiled whole (`rep_entry`)
    reps: std::collections::HashMap<usize, RepLoop>,
    /// Direct-mapped by pc: (pc, function, start index, region), what `lookup` found there last.
    /// Most regions end on a pc whose region is known, and `Cpu::run_fast` goes from region to
    /// region through this without a round of its loop.
    cache: Box<[(u32, u32, u32, u32)]>,
}

/// A rep loop's compiled body with its countdown (`Jit::rep_entry`), for the body that ends at `end`.
#[derive(Clone, Copy)]
struct RepLoop {
    end: u32,
    code: Entry,
}

/// `Jit::cache`'s region number of one that is always current.
const ALWAYS: u32 = u32::MAX;

/// Entries of `Jit::cache` (a power of two).
const CACHE: usize = 1 << 12;

impl std::fmt::Debug for Jit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Jit(wasm, {} regions, {} bytes)", self.regions, self.bytes)
    }
}

impl Jit {
    /// (`_profile`: as `jit::Jit::new` takes it, so `Cpu::run_fast` makes either the same way.
    /// Here a region's helper calls count themselves when the core profiles as the region is
    /// compiled: `install`.)
    pub fn new(_profile: bool) -> Option<Jit> {
        Some(Jit { state: Vec::new(), rinfo: Vec::new(), regions: 0, bytes: 0, bytes_max: 0, drops: 0, resets: 0, blocks: 0, stops: false, reps: Default::default(), cache: vec![(0, 0, 0, 0); CACHE].into_boxed_slice() })
    }

    fn at(&mut self, id: usize) -> &mut Entry {
        if self.state.len() <= id {
            self.state.resize(id + 1, Entry::Cold(0));
        }
        &mut self.state[id]
    }

    /// The compiled code at `pc`, if `lookup` found it there (an empty entry has no function:
    /// table index 0 is never a region's, so pc 0 cannot match one).
    #[inline]
    pub(crate) fn cached(&self, pc: u32) -> Option<(u32, u32, u32)> {
        let (p, f, k, r) = self.cache[(pc >> 1) as usize & (CACHE - 1)];
        (p == pc && f != 0).then_some((f, k, r))
    }

    /// Block `id`'s compiled code (function, start index, region); else counts the run, and true
    /// says the block just became hot (form its region and `install` it, or `refuse`).
    pub(crate) fn lookup(&mut self, id: usize, pc: u32) -> (Option<(u32, u32, u32)>, bool) {
        match *self.at(id) {
            Entry::In(f, k, r) => {
                // (a region without RAM blocks is always current: none to check)
                let check = if self.rinfo[r as usize].0.is_empty() { ALWAYS } else { r };
                self.cache[(pc >> 1) as usize & (CACHE - 1)] = (pc, f, k, check);
                (Some((f, k, r)), false)
            }
            Entry::No => (None, false),
            Entry::Cold(c) if c + 1 < HOT => {
                *self.at(id) = Entry::Cold(c + 1);
                (None, false)
            }
            Entry::Cold(_) => (None, COMPILE_BUDGET.load(Ordering::Relaxed) > 0),
        }
    }

    /// Did block `id` never run through the loop (no visit counted)? Reachable from a hot block,
    /// such a block is left out of its region (`Cpu::wasm_region`): it is likely cold.
    pub(crate) fn never_ran(&self, id: usize) -> bool {
        matches!(self.state.get(id), None | Some(Entry::Cold(0)))
    }

    /// Is block `id` compiled already (in some region)?
    pub(crate) fn compiled(&self, id: usize) -> bool {
        matches!(self.state.get(id), Some(Entry::In(..)))
    }

    /// Compile a region (blocks with their ids; the first is the hot one) and install it: every
    /// block not yet in a region gets this one. `ver`: the bus's count of code-word writes, its
    /// RAM blocks having just been found current. False: it could not be compiled.
    pub(crate) fn install<B: Bus>(&mut self, blocks: &[(usize, u32, Vec<crate::BOp>)], swaps: &[(Fast, Fast, u8)], mem: &JitMem, ver: u64, profile: bool) -> bool {
        COMPILE_BUDGET.fetch_sub(1, Ordering::Relaxed);
        let m = compile::<B>(blocks, swaps, mem, self.stops, profile);
        let [r, w, o] = helpers::<B>(profile);
        // SAFETY: a plain byte slice; the host copies it before returning
        let f = unsafe { fm1_jit_compile(m.as_ptr(), m.len(), r, w, o) };
        if f == 0 {
            return false;
        }
        self.regions += 1;
        self.bytes += m.len();
        self.bytes_max = self.bytes_max.max(m.len());
        self.blocks += blocks.len() as u32;
        let r = self.rinfo.len() as u32;
        let ram = blocks.iter().filter(|b| !(0x0200_0000..0x0400_0000).contains(&b.1)).map(|b| b.0).collect();
        self.rinfo.push((ram, ver));
        for (k, (id, ..)) in blocks.iter().enumerate() {
            if !matches!(*self.at(*id), Entry::In(..)) {
                *self.at(*id) = Entry::In(f, k as u32, r);
            }
        }
        true
    }

    /// The rep loop whose body begins at pc0, block `id` (`ops`: the block's), and ends at `end`,
    /// compiled once it is hot (as `jit::Jit::rep_entry`): its function and region number (`ram`:
    /// the block is over RAM, just found current, `ver` the count of code-word writes).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn rep_entry<B: Bus>(&mut self, id: usize, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], pc0: u32, end: u32, mem: &JitMem, ver: u64, profile: bool) -> Option<(u32, u32)> {
        let e = self.reps.entry(id).or_insert(RepLoop { end, code: Entry::Cold(0) });
        if e.end != end {
            *e = RepLoop { end, code: Entry::Cold(0) };
        }
        match &mut e.code {
            Entry::In(f, _, r) => return Some((*f, *r)),
            Entry::No => return None,
            Entry::Cold(c) => {
                *c += 1;
                if *c < HOT || COMPILE_BUDGET.load(Ordering::Relaxed) == 0 {
                    return None;
                }
            }
        }
        let mut pc = pc0;
        let k = ops.iter().take_while(|o| { let go = pc < end; if go { pc += o.len as u32 }; go }).count();
        let body = &ops[..k];
        let plain = |o: &crate::BOp| match o.fast {
            Fast::Swap { idx } => !swaps[idx as usize].1.may_jump(),
            _ => !o.careful && !o.fast.may_jump(),
        };
        let mut code = Entry::No;
        let body = if k > 0 && pc == end && !body[k - 1].glue && body.iter().all(plain) { crate::rep_body(body, swaps) } else { None };
        if let Some(body) = body {
            COMPILE_BUDGET.fetch_sub(1, Ordering::Relaxed);
            let m = compile_rep::<B>(&body, swaps, pc0, mem, profile);
            let [r, w, o] = helpers::<B>(profile);
            // SAFETY: a plain byte slice; the host copies it before returning
            let f = unsafe { fm1_jit_compile(m.as_ptr(), m.len(), r, w, o) };
            if f != 0 {
                self.regions += 1;
                self.bytes += m.len();
                let ram: Vec<usize> = if (0x0200_0000..0x0400_0000).contains(&pc0) { vec![] } else { vec![id] };
                code = Entry::In(f, 0, self.rinfo.len() as u32);
                self.rinfo.push((ram.into(), ver));
            }
        }
        self.reps.insert(id, RepLoop { end, code });
        match code { Entry::In(f, _, r) => Some((f, r)), _ => None }
    }

    /// Region `r` ran from RAM that has changed: its blocks are hot again, to be compiled anew.
    pub(crate) fn drop_region(&mut self, r: u32) {
        self.drops += 1;
        for e in self.state.iter_mut() {
            if matches!(*e, Entry::In(_, _, q) if q == r) {
                *e = Entry::Cold(0);
            }
        }
        self.reps.retain(|_, l| !matches!(l.code, Entry::In(_, _, q) if q == r));
        self.rinfo[r as usize].0 = Box::new([]);
        for e in self.cache.iter_mut().filter(|e| e.3 == r) {
            *e = (0, 0, 0, 0);
        }
    }

    /// Blocks compiled now (each counted once, whatever regions hold a copy).
    pub fn compiled_blocks(&self) -> u32 {
        self.state.iter().filter(|e| matches!(e, Entry::In(..))).count() as u32
    }

    /// Block `id` stays interpreted.
    pub(crate) fn refuse(&mut self, id: usize) {
        *self.at(id) = Entry::No;
    }

    /// Forget every compiled block (the block table was rebuilt; the table slots stay in use).
    pub fn reset(&mut self) {
        self.resets += 1;
        self.state.clear();
        self.rinfo.clear();
        self.reps.clear();
        self.cache.fill((0, 0, 0, 0));
    }
}

/// Per-call context the helpers use (field offsets are used by generated code).
#[repr(C)]
pub struct Ctx {
    cpu: *mut Cpu,
    bus: *mut (),
    /// ticks of instruction `idx` = idx + extra (0: the first one was ticked by the caller)
    extra: u32,
    /// ticks already applied to the bus
    synced: u32,
    /// the next tick is due: leave after this instruction
    brk: u32,
    /// after a swapped pair: an interrupt is pending (0 no, 1 yes, 2 not known since a helper ran)
    irq: u32,
    /// it stopped after a swapped pair with an interrupt pending (`run_fast` stops there too)
    stop: u32,
    /// left inside an if-else block's then-part: its skip (then end, else end, then start), for
    /// `run` to put in `Cpu::pred_skips` as the interpreter has it there (0: none)
    pred: [u32; 3],
    /// profiling (`Jit::profile`): why the code left (`Gen::reason`), and its loads and stores
    /// by path (RAM, XIP, bus; RAM store, code-word store, bus store)
    reason: u32,
    hist: [u32; 6],
}

impl Cpu {
    #[cold]
    fn profile_exit(&mut self, ctx: &mut Ctx, k: u32) {
        let r = (ctx.reason as usize).min(self.exit_hist.len() - 1);
        self.exit_hist[r] += 1;
        self.exit_insns[r] += k as u64;
        ctx.reason = 0;
        for (h, c) in self.mem_hist.iter_mut().zip(std::mem::take(&mut ctx.hist)) {
            *h += c as u64;
        }
    }
}

/// Run compiled code: returns the instructions executed, and whether it stopped after a swapped
/// pair with an interrupt pending; cpu.pc is set. At most `cap`
/// instructions, as far as whole blocks go (the caller's budget, as the interpreter keeps it).
///
/// # Safety
/// `f` and `start` must be a region's as `Jit::lookup` or `Jit::cached` gives them (or a module
/// the host just installed), compiled for this bus type and memory map.
///
/// `chain`: then straight on to the region at the pc it left at, while one is known there
/// (`Jit::cached`) and nothing the caller looks at between two calls has come up: a tick due, code
/// written, an interrupt after a swapped pair, a pair or then-part left open, a stretch's stop. The
/// regions run share one `Ctx`: their ticks are paid at the end, or at a helper, as in one region.
/// (A round of `run_fast`'s loop for each was a fifth of the time in the browser.)
pub(crate) unsafe fn run<B: Bus>(f: u32, start: u32, cpu: &mut Cpu, bus: &mut B, extra: u32, cap: u32, chain: bool) -> (u32, bool) {
    // instructions this call may run: their ticks ((k - 1) + extra) must all fit tick_room
    let limit = (bus.tick_room() + 1).saturating_sub(extra as u64).min(1 << 30).min(cap as u64) as u32;
    let mut ctx = Ctx { cpu: cpu as *mut Cpu, bus: bus as *mut B as *mut (), extra, synced: 0, brk: 0, irq: 2, stop: 0, pred: [0; 3], reason: 0, hist: [0; 6] };
    type Code = extern "C" fn(*mut Cpu, *mut Ctx, u32, u32) -> u32;
    // SAFETY: on wasm32 a function pointer is its index in the function table, where the host
    // installed this block's `run` with exactly this signature
    let code: Code = unsafe { std::mem::transmute(f as usize) };
    let mut k = code(cpu as *mut Cpu, &mut ctx, limit, start);
    if cpu.profile {
        cpu.profile_exit(&mut ctx, k);
    }
    if chain && k > 0 {
        let (mut limit, mut synced) = (limit, 0);
        while ctx.brk | ctx.stop | ctx.pred[0] | cpu.hold_irq as u32 == 0 {
            if ctx.synced != synced {
                // a helper ran: it may have brought the next event nearer
                synced = ctx.synced;
                limit = (bus.tick_room() + 1 + synced as u64).saturating_sub(extra as u64).min(1 << 30).min(cap as u64) as u32;
            }
            if k >= limit {
                break;
            }
            // a stretch: not where the runner wants a look, nor into a block that may hold its stop
            // pc (none is as long as this: 33 ops and a then-part of as many, 12 bytes at most each)
            if cpu.stop_pc != 0 && (cpu.stop_io != 0 || k + crate::STRETCH_ROOM >= cap || cpu.stop_pc.wrapping_sub(cpu.pc) < 1024) {
                break;
            }
            let Some((f, at, r)) = cpu.wjit.as_ref().and_then(|j| j.cached(cpu.pc)) else { break };
            if r != ALWAYS && !cpu.wasm_region_ok(bus, r) {
                break;
            }
            // SAFETY: as above
            let code: Code = unsafe { std::mem::transmute(f as usize) };
            ctx.extra = extra + k;
            let more = code(cpu as *mut Cpu, &mut ctx, limit - k, at);
            if cpu.profile {
                cpu.profile_exit(&mut ctx, more);
            }
            if more == 0 {
                break; // (its first block does not fit)
            }
            k += more;
        }
    }
    if ctx.pred[0] != 0 {
        let (te, ee, ts) = (ctx.pred[0], ctx.pred[1], ctx.pred[2]);
        cpu.pred_skips.retain(|&(t, _, _)| t != te);
        cpu.pred_skips.push((te, ee, ts));
    }
    if k > 0 {
        // the ticks of the instructions run, less those the helpers applied already
        let need = (k - 1) + extra;
        if need > ctx.synced {
            bus.add_ticks((need - ctx.synced) as u64);
        }
    }
    (k, ctx.stop != 0)
}

// ------------------------------------------------------------------ helpers called from generated code

unsafe fn sync<B: Bus>(ctx: &mut Ctx, bus: &mut B, idx: u32) {
    let need = idx + ctx.extra;
    if need > ctx.synced {
        bus.add_ticks((need - ctx.synced) as u64);
        ctx.synced = need;
    }
}

/// A helper reached the bus: a runner's stretch (`Cpu::stop_pc`) wants a look (as jit.rs).
fn stop_io(ctx: &mut Ctx) {
    // SAFETY: ctx.cpu is the live Cpu `run` was given.
    let cpu = unsafe { &mut *ctx.cpu };
    if cpu.stop_pc != 0 {
        cpu.stop_io = 1;
    }
}

extern "C" fn h_read<B: Bus>(ctx: *mut Ctx, addr: u32, idx: u32, w: u32) -> u32 {
    // SAFETY: ctx is the live context `run` passed in; the bus pointer is the caller's &mut B.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    unsafe { sync(ctx, bus, idx) };
    stop_io(ctx);
    ctx.irq = 2;
    let v = match w {
        1 => bus.read8(addr) as u32,
        2 => bus.read16(addr) as u32,
        _ => bus.read32(addr),
    };
    if bus.next_tick_due() {
        ctx.brk = 1;
    }
    v
}

extern "C" fn h_write<B: Bus>(ctx: *mut Ctx, addr: u32, v: u32, idx: u32, w: u32) {
    // SAFETY: as h_read.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    unsafe { sync(ctx, bus, idx) };
    stop_io(ctx);
    ctx.irq = 2;
    let code = bus.code_writes();
    match w {
        1 => bus.write8(addr, v as u8),
        2 => bus.write16(addr, v as u16),
        _ => bus.write32(addr, v),
    }
    // (a write to a word of RAM code: this region may include what it changed, so leave; the
    // next entry checks the region against memory)
    if bus.next_tick_due() || bus.code_writes() != code {
        ctx.brk = 1;
    }
}

/// Any op through the interpreter's own executor: bit 32 = jumped (target in the low word).
// PROF: count the call (`Cpu::jit_helpers`); chosen when compiling, so code compiled without
// profiling pays nothing for it (an unconditional call cost 10-12% on AMB / TRIBE)
extern "C" fn h_op<B: Bus, const PROF: bool>(ctx: *mut Ctx, op: *const Fast, idx: u32, next_pc: u32) -> u64 {
    // SAFETY: as h_read; `op` points at a leaked, immutable Fast.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    let cpu = unsafe { &mut *ctx.cpu };
    if let Fast::Swap { .. } = unsafe { *op } {
        // (`Gen::pair_end`: after a swapped pair, as jit.rs's `h_pair`: leave if the next tick is
        // due, code was written or an interrupt is pending; the last stops `run_fast` too)
        let p = bus.irq_pending();
        (ctx.irq, ctx.stop) = (p as u32, p as u32);
        return (ctx.brk != 0 || p) as u64;
    }
    unsafe { sync(ctx, bus, idx) };
    stop_io(ctx);
    ctx.irq = 2;
    if PROF {
        cpu.profile_helper(unsafe { &*op });
    }
    let code = bus.code_writes();
    let j = cpu.exec_fast(bus, unsafe { *op }, next_pc);
    if let Fast::SetIe { on: true } = unsafe { *op } {
        ctx.irq = bus.irq_pending() as u32;
    }
    // (a store of the op's to a word of RAM code: leave, as after `h_write`'s)
    if bus.next_tick_due() || bus.code_writes() != code {
        ctx.brk = 1;
    }
    match j {
        Some(t) => (1u64 << 32) | t as u64,
        None => 0,
    }
}

// ------------------------------------------------------------------ wasm encoding

fn uleb(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

fn sleb(out: &mut Vec<u8>, mut v: i64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if (v == 0 && b & 0x40 == 0) || (v == -1 && b & 0x40 != 0) {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}

// opcodes
const BLOCK: u8 = 0x02;
const LOOP: u8 = 0x03;
const IF: u8 = 0x04;
const ELSE: u8 = 0x05;
const END: u8 = 0x0b;
const BR: u8 = 0x0c;
const BR_IF: u8 = 0x0d;
const BR_TABLE: u8 = 0x0e;
const RETURN: u8 = 0x0f;
const CALL: u8 = 0x10;
const DROP: u8 = 0x1a;
const LOCAL_GET: u8 = 0x20;
const LOCAL_SET: u8 = 0x21;
const LOCAL_TEE: u8 = 0x22;
const I32_LOAD: u8 = 0x28;
const I32_LOAD8_S: u8 = 0x2c;
const I32_LOAD8_U: u8 = 0x2d;
const I32_LOAD16_S: u8 = 0x2e;
const I32_LOAD16_U: u8 = 0x2f;
const I32_STORE: u8 = 0x36;
const I32_STORE8: u8 = 0x3a;
const I32_STORE16: u8 = 0x3b;
const I32_CONST: u8 = 0x41;
const I32_EQZ: u8 = 0x45;
const I32_EQ: u8 = 0x46;
const I32_NE: u8 = 0x47;
const I32_LT_S: u8 = 0x48;
const I32_LT_U: u8 = 0x49;
const I32_GT_S: u8 = 0x4a;
const I32_GT_U: u8 = 0x4b;
const I32_LE_S: u8 = 0x4c;
const I32_LE_U: u8 = 0x4d;
const I32_GE_S: u8 = 0x4e;
const I32_GE_U: u8 = 0x4f;
const F32_EQ: u8 = 0x5b;
const F32_NE: u8 = 0x5c;
const F32_LT: u8 = 0x5d;
const F32_GT: u8 = 0x5e;
const F32_LE: u8 = 0x5f;
const F32_GE: u8 = 0x60;
const I32_ADD: u8 = 0x6a;
const I32_SUB: u8 = 0x6b;
const I32_MUL: u8 = 0x6c;
const I32_DIV_S: u8 = 0x6d;
const I32_DIV_U: u8 = 0x6e;
const I32_REM_S: u8 = 0x6f;
const I32_REM_U: u8 = 0x70;
const I32_CLZ: u8 = 0x67;
const I32_AND: u8 = 0x71;
const I32_OR: u8 = 0x72;
const I32_XOR: u8 = 0x73;
const I32_SHL: u8 = 0x74;
const I32_SHR_S: u8 = 0x75;
const I32_SHR_U: u8 = 0x76;
const I32_WRAP_I64: u8 = 0xa7;
const I64_SHR_U: u8 = 0x88;
const I64_CONST: u8 = 0x42;
const I64_EQZ: u8 = 0x50;
const I64_NE: u8 = 0x52;
const I64_ADD: u8 = 0x7c;
const I64_SUB: u8 = 0x7d;
const I64_MUL: u8 = 0x7e;
const I64_SHL: u8 = 0x86;
const I64_OR: u8 = 0x84;
const I64_SHR_S: u8 = 0x87;
const I64_EXTEND_I32_S: u8 = 0xac;
const I64_EXTEND_I32_U: u8 = 0xad;
const F32_REINTERPRET_I32: u8 = 0xbe;
const I32_REINTERPRET_F32: u8 = 0xbc;
const SELECT: u8 = 0x1b;
const F32_CEIL: u8 = 0x8d;
const F32_FLOOR: u8 = 0x8e;
const F32_TRUNC: u8 = 0x8f;
const F32_NEAREST: u8 = 0x90;
const F32_ADD: u8 = 0x92;
const F32_SUB: u8 = 0x93;
const F32_MUL: u8 = 0x94;
const F32_DIV: u8 = 0x95;
const F32_CONVERT_I32_S: u8 = 0xb2;
const F32_CONVERT_I32_U: u8 = 0xb3;
/// the `0xfc` prefix of the saturating conversions: i32.trunc_sat_f32_s is 0, i32.trunc_sat_f32_u 1
const FC_PREFIX: u8 = 0xfc;
const I32_EXTEND8_S: u8 = 0xc0;
const I32_EXTEND16_S: u8 = 0xc1;
const VOID: u8 = 0x40;
const T_I32: u8 = 0x7f;
const T_I64: u8 = 0x7e;
const T_F32: u8 = 0x7d;

// function types of the module: run, and the helpers as Rust exports them
const TY_RUN: u32 = 0;
const TY_READ: u32 = 1;
const TY_WRITE: u32 = 2;
const TY_OP: u32 = 3;
/// the module's imported helpers, functions 0..3; `run` is function 3
const F_READ: u32 = 0;
const F_WRITE: u32 = 1;
const F_OP: u32 = 2;
const F_RUN: u32 = 3;

// locals: params cpu, ctx, limit, start; then i32 temporaries, the instructions done in this call
// before the current block, the block to run next, one i64, and two f32 (the FPU's fmin / fmax)
const L_CPU: u32 = 0;
const L_CTX: u32 = 1;
const L_LIMIT: u32 = 2;
const L_START: u32 = 3;
const L_A: u32 = 4;
const L_B: u32 = 5;
const L_ADDR: u32 = 6;
const L_VAL: u32 = 7;
const L_OFF: u32 = 8;
const L_DONE: u32 = 9;
const L_CUR: u32 = 10;
const L_OPRES: u32 = 11;
const L_FA: u32 = 12;
const L_FB: u32 = 13;
/// a block's probe points: the stop pc when it lies inside the block (`block`), else 0
const L_STOPI: u32 = 14;
/// the guest registers held (`Gen::held`)
const L_REG: u32 = 15;
/// `Ctx::brk` as the last helper left it: 0 past a check, so an op that stayed in RAM goes by the
/// next one without a look.
const L_BRK: u32 = 32;

fn off_reg(r: u8) -> u32 {
    (offset_of!(Cpu, regs) + 4 * (r & 15) as usize) as u32
}
fn off_sp() -> u32 {
    offset_of!(Cpu, sp) as u32
}
fn off_rets() -> u32 {
    offset_of!(Cpu, rets) as u32
}
fn off_flags() -> u32 {
    offset_of!(Cpu, flags) as u32
}
fn off_rep_count() -> u32 {
    offset_of!(Cpu, rep_count) as u32
}
fn off_rep_end() -> u32 {
    offset_of!(Cpu, rep_end) as u32
}
fn off_pc() -> u32 {
    offset_of!(Cpu, pc) as u32
}
fn off_stop_pc() -> u32 {
    offset_of!(Cpu, stop_pc) as u32
}
fn off_probe(i: u32) -> u32 {
    offset_of!(Cpu, probe) as u32 + 4 * i
}
fn off_stop_io() -> u32 {
    offset_of!(Cpu, stop_io) as u32
}
fn off_hold() -> u32 {
    offset_of!(Cpu, hold_irq) as u32
}
const OFF_BRK: u32 = offset_of!(Ctx, brk) as u32;
const OFF_IRQ: u32 = offset_of!(Ctx, irq) as u32;
const OFF_PRED: u32 = offset_of!(Ctx, pred) as u32;
const OFF_REASON: u32 = offset_of!(Ctx, reason) as u32;
const OFF_HIST: u32 = offset_of!(Ctx, hist) as u32;

/// Exit reasons the code records when profiling (`Cpu::exit_hist`): the block does not fit the
/// limit; a stretch's stop pc; its `stop_io` or room; a goto out of the region; a return, a
/// table branch, a helper's jump to a block outside it; the next tick due after a bus op, and
/// the same inside a then-part.
pub const EXIT_NAMES: [&str; 10] = ["none", "limit", "stop", "stop_io", "goto_out", "rts_out", "tb_out", "op_out", "brk", "brk_pred"];

struct Gen<'a> {
    c: Vec<u8>,
    /// the bus's memory map (`Bus::jit_mem`) as the module holds it: the pointers, bases and
    /// lengths all as constants in its code, so none of them may change, nor the memory move,
    /// while a Cpu with regions compiled on that bus runs on it
    mem: &'a JitMem,
    /// `Cpu::swaps`: the pairs of the `Fast::Swap` ops
    swaps: &'a [(Fast, Fast, u8)],
    /// the region's blocks by start pc -> index
    index: std::collections::HashMap<u32, u32>,
    /// the same as a table in memory for jumps to a pc known only at run time (`jump_local`):
    /// its address and mask; (pc, index) pairs at ((pc >> 1) & mask) * 8, collision-free
    table: Option<(u32, u32)>,
    /// emitting an if-else block's then-part: its skip (then end, else end, then start)
    pred: Option<(u32, u32, u32)>,
    /// the block being emitted, the region's size, and the `if`s open inside the block's code
    cur: u32,
    n: u32,
    nest: u32,
    /// the stretch's stop checks at each block's entry (`Jit::stops`)
    stops: bool,
    /// record the exit reason and the memory paths (`Jit::profile`)
    prof: bool,
    /// Where the guest registers are: a local each (`L_REG` + r). `back` (a region that loops):
    /// all through the module, the ones it uses (`used`, a bit each) loaded as it is entered
    /// (`finish`); one written (`wrote`) goes to its local alone, and to memory at the way out, the
    /// one place every exit goes through; an op of the executor's gets its registers stored before
    /// and loaded after. Else (one that is soon left again: a load and a store of each on every
    /// way through would cost more than they save; and core 1's code, whose checks of a runner's
    /// stop look at memory) from their first use in a block to its end (`held`), a store going to
    /// memory too.
    back: bool,
    /// (bit 16: sp)
    used: u32,
    wrote: u32,
    held: u32,
    /// the ifs open where the block's straight line runs: code inside another one may not run,
    /// so what it loads is not held after it
    line: u32,
    /// the block being emitted is a wasm loop of its own (it branches to itself)
    own_loop: bool,
}

impl Gen<'_> {
    fn op(&mut self, b: u8) {
        self.c.push(b);
    }
    fn get(&mut self, l: u32) {
        self.c.push(LOCAL_GET);
        uleb(&mut self.c, l as u64);
    }
    fn set(&mut self, l: u32) {
        self.c.push(LOCAL_SET);
        uleb(&mut self.c, l as u64);
    }
    fn tee(&mut self, l: u32) {
        self.c.push(LOCAL_TEE);
        uleb(&mut self.c, l as u64);
    }
    fn i32c(&mut self, v: u32) {
        self.c.push(I32_CONST);
        sleb(&mut self.c, v as i32 as i64);
    }
    /// an access through a pointer that is not the Cpu's (`Ctx`, the guest's memory, a table)
    fn raw_mem_op(&mut self, op: u8, align: u32, off: u32) {
        self.c.push(op);
        uleb(&mut self.c, align as u64);
        uleb(&mut self.c, off as u64);
    }
    /// an access to a field of the Cpu (its address on the stack)
    fn mem_op(&mut self, op: u8, align: u32, off: u32) {
        // (a store to a guest register: to its local, `back`)
        let r = if off == off_sp() { 16 } else { off.wrapping_sub(off_reg(0)) / 4 };
        if op == I32_STORE && r <= 16 {
            self.used |= 1 << r;
            self.wrote |= 1 << r;
            if self.back {
                self.set(L_REG + r);
                self.op(DROP); // (the Cpu's address)
                return;
            }
            self.tee(L_REG + r);
            if self.nest == self.line {
                self.held |= 1 << r;
            }
        }
        self.raw_mem_op(op, align, off);
    }
    /// push the guest register r
    fn ld_reg(&mut self, r: u8) {
        self.ld_held(r as u32 & 15, off_reg(r));
    }
    /// push register r (16: sp), at `off` in the Cpu
    fn ld_held(&mut self, r: u32, off: u32) {
        self.used |= 1 << r;
        if self.back || self.held >> r & 1 != 0 {
            return self.get(L_REG + r);
        }
        self.get(L_CPU);
        self.raw_mem_op(I32_LOAD, 2, off);
        if self.nest == self.line {
            self.tee(L_REG + r);
            self.held |= 1 << r;
        }
    }
    /// The registers of `mask`: their locals to memory, or from it.
    fn regs(&mut self, mask: u32, store: bool) {
        for r in (0..17u8).filter(|r| mask >> r & 1 != 0) {
            let off = if r == 16 { off_sp() } else { off_reg(r) };
            self.get(L_CPU);
            if store {
                self.get(L_REG + r as u32);
                self.raw_mem_op(I32_STORE, 2, off);
            } else {
                self.raw_mem_op(I32_LOAD, 2, off);
                self.set(L_REG + r as u32);
            }
        }
    }
    /// Leave: with the instructions done, on the stack.
    fn leave(&mut self) {
        if !self.back {
            return self.op(RETURN);
        }
        // to the end of the block around it all (`finish`): past the loop
        self.set(L_DONE);
        self.op(BR);
        uleb(&mut self.c, (self.n - self.cur + self.nest) as u64);
    }
    /// The module around the code emitted (a loop that never falls through): the registers it
    /// uses loaded before it and, `back`, the ones it writes stored on the way out.
    fn finish(mut self) -> Vec<u8> {
        let code = std::mem::take(&mut self.c);
        if self.back {
            self.regs(self.used, false);
        }
        self.op(BLOCK);
        self.op(VOID);
        self.c.extend_from_slice(&code);
        self.op(0x00); // unreachable
        self.op(END);
        if self.back {
            self.regs(self.wrote, true);
        }
        self.get(L_DONE);
        self.op(END);
        module(&self.c)
    }
    /// guest register d = local l
    fn st_reg_from(&mut self, d: u8, l: u32) {
        self.get(L_CPU);
        self.get(l);
        self.mem_op(I32_STORE, 2, off_reg(d));
    }
    fn ld_field(&mut self, off: u32) {
        if off == off_sp() {
            return self.ld_held(16, off);
        }
        self.get(L_CPU);
        self.mem_op(I32_LOAD, 2, off);
    }
    fn st_field_from(&mut self, off: u32, l: u32) {
        self.get(L_CPU);
        self.get(l);
        self.mem_op(I32_STORE, 2, off);
    }
    /// push done + count
    fn done_plus(&mut self, count: u32) {
        self.get(L_DONE);
        if count != 0 {
            self.i32c(count);
            self.op(I32_ADD);
        }
    }
    /// leave with pc = imm, `count` instructions of this block done
    fn exit_imm(&mut self, pc: u32, count: u32) {
        self.get(L_CPU);
        self.i32c(pc);
        self.mem_op(I32_STORE, 2, off_pc());
        self.done_plus(count);
        self.leave();
    }
    /// leave with pc = local l
    fn exit_local(&mut self, l: u32, count: u32) {
        self.st_field_from(off_pc(), l);
        self.done_plus(count);
        self.leave();
    }
    /// continue at the pc in local l (a return, a pc popped, a table branch, a helper's jump):
    /// the region's block there, found in its table, else back to Rust. (Every such jump used
    /// to leave: X0X went back to the dispatcher every 15 instructions.)
    fn jump_local(&mut self, l: u32, count: u32, reason: u32) {
        if let Some((table, mask)) = self.table {
            // L_OFF = the entry's offset; its pc there: continue at its block
            self.get(l);
            self.i32c(1);
            self.op(I32_SHR_U);
            self.i32c(mask);
            self.op(I32_AND);
            self.i32c(3);
            self.op(I32_SHL);
            self.set(L_OFF);
            self.get(L_OFF);
            self.mem_op(I32_LOAD, 2, table);
            self.get(l);
            self.op(I32_EQ);
            self.if_();
            self.get(L_OFF);
            self.mem_op(I32_LOAD, 2, table + 4);
            self.set(L_CUR);
            self.done_plus(count);
            self.set(L_DONE);
            // to the dispatch loop, as `goto`
            self.op(BR);
            uleb(&mut self.c, (self.n - 1 - self.cur + self.nest) as u64);
            self.end();
        }
        self.reason(reason);
        self.exit_local(l, count);
    }
    /// continue at a fixed pc, `count` instructions of this block done: the region's block there,
    /// else back to Rust. `last`: at the very end of the block's code (the next block's code
    /// follows, so going there is falling through)
    fn goto(&mut self, pc: u32, count: u32, last: bool) {
        let Some(&k) = self.index.get(&pc) else {
            self.reason(4);
            self.exit_imm(pc, count);
            return;
        };
        self.done_plus(count);
        self.set(L_DONE);
        if last && self.nest == self.own_loop as u32 && k == self.cur + 1 {
            return;
        }
        if k == self.cur && self.own_loop {
            self.op(BR);
            uleb(&mut self.c, self.nest as u64 - 1);
            return;
        }
        if k > self.cur {
            // a later block: its `block` is still open here, and its code follows that block's
            // end, so a branch to it lands there directly (through the ifs open in this code),
            // without the round through the loop and the table
            self.op(BR);
            uleb(&mut self.c, (k - self.cur - 1 + self.nest) as u64);
            return;
        }
        self.i32c(k);
        self.set(L_CUR);
        // to the dispatch loop: past the blocks still open after this one's code, and the ifs
        self.op(BR);
        uleb(&mut self.c, (self.n - 1 - self.cur + self.nest) as u64);
    }
    fn if_(&mut self) {
        self.op(IF);
        self.op(VOID);
        self.nest += 1;
    }
    /// `if (result i32)`
    fn if_i32(&mut self) {
        self.op(IF);
        self.op(T_I32);
        self.nest += 1;
    }
    /// clamp local a, signed, into lo..=hi (`Un`'s sat16)
    fn clamp(&mut self, lo: i32, hi: i32) {
        self.i32c(hi as u32);
        self.get(L_A);
        self.get(L_A);
        self.i32c(hi as u32);
        self.op(I32_GT_S);
        self.op(SELECT);
        self.set(L_B);
        self.i32c(lo as u32);
        self.get(L_B);
        self.get(L_B);
        self.i32c(lo as u32);
        self.op(I32_LT_S);
        self.op(SELECT);
    }
    fn end(&mut self) {
        self.op(END);
        self.nest -= 1;
    }
    /// profiling: ctx.reason = r (before an exit)
    fn reason(&mut self, r: u32) {
        if self.prof {
            self.get(L_CTX);
            self.i32c(r);
            self.raw_mem_op(I32_STORE, 2, OFF_REASON);
        }
    }
    /// profiling: ctx.hist[i] += 1
    fn count(&mut self, i: u32) {
        if self.prof {
            self.get(L_CTX);
            self.get(L_CTX);
            self.raw_mem_op(I32_LOAD, 2, OFF_HIST + 4 * i);
            self.i32c(1);
            self.op(I32_ADD);
            self.raw_mem_op(I32_STORE, 2, OFF_HIST + 4 * i);
        }
    }
    /// push the helpers' instruction index of op i of this block
    fn idx(&mut self, i: u32) {
        self.done_plus(i);
    }
    /// call one of the module's imported helpers (`module`: functions 0..3); L_BRK after it
    fn call(&mut self, f: u32) {
        self.op(CALL);
        uleb(&mut self.c, f as u64);
        self.get(L_CTX);
        self.raw_mem_op(I32_LOAD, 2, OFF_BRK);
        self.set(L_BRK);
    }
    /// Before instruction `ins` of a block with probe points, at pc: if that is the stop (`L_STOPI`),
    /// the runner's checks between its calls, as at a block's entry: the registers and sp as when
    /// its probe began leave (polling with nothing to do); a helper that reached the bus
    /// (`stop_io`) or less than `STRETCH_ROOM` of the limit left leaves too; else on. (A stop
    /// inside a block left before it, and the lap went on from a block of its own: DUELL's core
    /// 1, two-instruction blocks, came back to Rust 4 times a lap.)
    fn probe_point(&mut self, pc: u32, ins: u32) {
        self.get(L_STOPI);
        self.i32c(pc);
        self.op(I32_EQ);
        self.if_();
        // the registers against the probe's, a word at a time (a loop: unrolled, 17 tests at
        // each point made Bubba Machine's regions a third bigger), then sp; all equal: leave
        self.op(BLOCK);
        self.op(VOID);
        self.i32c(0);
        self.set(L_A);
        self.op(LOOP);
        self.op(VOID);
        for off in [off_reg(0), off_probe(0)] {
            self.get(L_CPU);
            self.get(L_A);
            self.op(I32_ADD);
            self.mem_op(I32_LOAD, 2, off);
        }
        self.op(I32_NE);
        self.op(BR_IF);
        uleb(&mut self.c, 1); // (out of the block: they differ)
        self.get(L_A);
        self.i32c(4);
        self.op(I32_ADD);
        self.tee(L_A);
        self.i32c(64);
        self.op(I32_LT_U);
        self.op(BR_IF);
        uleb(&mut self.c, 0); // (round the loop)
        self.op(END);
        self.ld_field(off_sp());
        self.ld_field(off_probe(16));
        self.op(I32_NE);
        self.op(BR_IF);
        uleb(&mut self.c, 0);
        self.reason(2);
        self.exit_imm(pc, ins);
        self.op(END);
        self.ld_field(off_stop_io());
        self.done_plus(ins + crate::STRETCH_ROOM);
        self.get(L_LIMIT);
        self.op(I32_GE_U);
        self.op(I32_OR);
        self.if_();
        self.reason(3);
        self.exit_imm(pc, ins);
        self.end();
        self.end();
    }
    /// After an op that may have called the bus: leave if the next tick is due (and, between a
    /// glued pair's two instructions, keep interrupts back until the second has run).
    fn check_brk(&mut self, next_pc: u32, count: u32, hold: bool) {
        self.get(L_BRK);
        self.if_();
        if hold {
            self.get(L_CPU);
            self.i32c(1);
            self.mem_op(I32_STORE, 2, off_hold());
        }
        self.reason(if self.pred.is_some() { 9 } else { 8 });
        match self.pred {
            // inside an if-else block's then-part: at its end the skip is taken (as `finish`),
            // before it the skip goes with the exit (`run` puts it in pred_skips)
            Some((te, ee, _)) if next_pc == te => self.exit_imm(ee, count),
            Some((te, ee, ts)) => {
                self.get(L_CTX);
                self.i32c(te);
                self.raw_mem_op(I32_STORE, 2, OFF_PRED);
                self.get(L_CTX);
                self.i32c(ee);
                self.raw_mem_op(I32_STORE, 2, OFF_PRED + 4);
                self.get(L_CTX);
                self.i32c(ts);
                self.raw_mem_op(I32_STORE, 2, OFF_PRED + 8);
                self.exit_imm(next_pc, count);
            }
            None => self.exit_imm(next_pc, count),
        }
        self.end();
        self.i32c(0);
        self.set(L_BRK);
    }

    /// After a swapped pair: leave if the next tick is due (or code was written) or an interrupt
    /// is pending, as the careful path stops there. Nothing to call while neither `Ctx::brk` nor
    /// `Ctx::irq` is set (none pending, known since the last helper).
    fn pair_end(&mut self, next_pc: u32, count: u32) {
        static PAIR_END: Fast = Fast::Swap { idx: 0 };
        self.get(L_CTX);
        self.raw_mem_op(I32_LOAD, 2, OFF_IRQ);
        self.get(L_BRK);
        self.op(I32_OR);
        self.if_();
        self.get(L_CTX);
        self.i32c(&PAIR_END as *const Fast as u32);
        self.i32c(0);
        self.i32c(0);
        self.call(F_OP);
        self.op(I32_WRAP_I64);
        self.if_();
        self.reason(8);
        self.exit_imm(next_pc, count);
        self.end();
        self.end();
    }
    fn i64c(&mut self, v: i64) {
        self.op(I64_CONST);
        sleb(&mut self.c, v);
    }
    /// push the register pair p, 64 bits (the low register at the lower address)
    fn ld_pair(&mut self, p: u8) {
        self.ld_reg(2 * p);
        self.op(I64_EXTEND_I32_U);
        self.ld_reg(2 * p + 1);
        self.op(I64_EXTEND_I32_U);
        self.i64c(32);
        self.op(I64_SHL);
        self.op(I64_OR);
    }
    /// the register pair p = the 64 bits on the stack
    fn st_pair(&mut self, p: u8) {
        self.set(L_OPRES);
        for (r, shift) in [(2 * p, 0), (2 * p + 1, 32)] {
            self.get(L_CPU);
            self.get(L_OPRES);
            if shift != 0 {
                self.i64c(shift);
                self.op(I64_SHR_U);
            }
            self.op(I32_WRAP_I64);
            self.mem_op(I32_STORE, 2, off_reg(r));
        }
    }
    /// local val = local a + local b + the carry on the stack (0 or 1); `flags`: and cpu.flags
    /// from it, `add_flags`'s (N 8, Z 4, C 2, V 1)
    fn add_carry(&mut self, flags: bool) {
        self.get(L_A);
        self.get(L_B);
        self.op(I32_ADD);
        self.op(I32_ADD);
        self.set(L_VAL);
        if !flags {
            return;
        }
        self.get(L_CPU);
        // N
        self.get(L_VAL);
        self.i32c(31);
        self.op(I32_SHR_U);
        self.i32c(3);
        self.op(I32_SHL);
        // Z
        self.get(L_VAL);
        self.op(I32_EQZ);
        self.i32c(2);
        self.op(I32_SHL);
        self.op(I32_OR);
        // C: the carry out of bit 31, (a & b) | ((a | b) & !r)
        self.get(L_A);
        self.get(L_B);
        self.op(I32_AND);
        self.get(L_A);
        self.get(L_B);
        self.op(I32_OR);
        self.get(L_VAL);
        self.i32c(u32::MAX);
        self.op(I32_XOR);
        self.op(I32_AND);
        self.op(I32_OR);
        self.i32c(31);
        self.op(I32_SHR_U);
        self.i32c(1);
        self.op(I32_SHL);
        self.op(I32_OR);
        // V
        self.get(L_A);
        self.get(L_VAL);
        self.op(I32_XOR);
        self.get(L_B);
        self.get(L_VAL);
        self.op(I32_XOR);
        self.op(I32_AND);
        self.i32c(31);
        self.op(I32_SHR_U);
        self.op(I32_OR);
        self.mem_op(I32_STORE, 2, off_flags());
    }
    /// local b = !local b
    fn not_b(&mut self) {
        self.get(L_B);
        self.i32c(u32::MAX);
        self.op(I32_XOR);
        self.set(L_B);
    }

    /// push alu(op, local a, local b)
    fn alu(&mut self, op: Op) {
        match op {
            Op::RSub => {
                self.get(L_B);
                self.get(L_A);
                self.op(I32_SUB);
                return;
            }
            Op::AndNot => {
                self.get(L_A);
                self.get(L_B);
                self.i32c(u32::MAX);
                self.op(I32_XOR);
                self.op(I32_AND);
                return;
            }
            // the count is b's low 8 bits, and 32 and up shift everything out (`shift32`); wasm
            // takes it mod 32, so a larger count gives 0, or for >>> shifts by 31
            Op::Shl | Op::Shr => {
                self.get(L_A);
                self.get(L_B);
                self.op(if matches!(op, Op::Shl) { I32_SHL } else { I32_SHR_U });
                self.i32c(0);
                self.get(L_B);
                self.i32c(0xff);
                self.op(I32_AND);
                self.i32c(32);
                self.op(I32_LT_U);
                self.op(SELECT);
                return;
            }
            Op::Sar => {
                self.get(L_A);
                self.get(L_B);
                self.i32c(0xff);
                self.op(I32_AND);
                self.i32c(31);
                self.get(L_B);
                self.i32c(0xff);
                self.op(I32_AND);
                self.i32c(31);
                self.op(I32_LT_U);
                self.op(SELECT);
                self.op(I32_SHR_S);
                return;
            }
            _ => {}
        }
        self.get(L_A);
        self.get(L_B);
        self.op(match op {
            Op::Add => I32_ADD,
            Op::Sub => I32_SUB,
            Op::And => I32_AND,
            Op::Or => I32_OR,
            Op::Xor => I32_XOR,
            Op::Mul => I32_MUL,
            Op::RSub | Op::AndNot | Op::Shl | Op::Shr | Op::Sar => unreachable!(),
        });
    }
    /// local b = an A4 / BitBr right-hand side: rk 0 register, 1 immediate, 2 `1 << reg`
    fn rhs(&mut self, rk: u8, rv: u32) {
        match rk {
            0 => self.ld_reg(rv as u8),
            1 => self.i32c(rv),
            _ => {
                self.i32c(1);
                self.ld_reg(rv as u8);
                self.op(I32_SHL);
            }
        }
        self.set(L_B);
    }
    /// push the compare of locals a and b
    fn cmp(&mut self, c: Cond) {
        let float = c.is_float();
        self.get(L_A);
        if float {
            self.op(F32_REINTERPRET_I32);
        }
        self.get(L_B);
        if float {
            self.op(F32_REINTERPRET_I32);
        }
        let (op, negate) = match c {
            Cond::Eq => (I32_EQ, false),
            Cond::Ne => (I32_NE, false),
            Cond::LtU => (I32_LT_U, false),
            Cond::GtU => (I32_GT_U, false),
            Cond::LeU => (I32_LE_U, false),
            Cond::GeU => (I32_GE_U, false),
            Cond::LtS => (I32_LT_S, false),
            Cond::GtS => (I32_GT_S, false),
            Cond::LeS => (I32_LE_S, false),
            Cond::GeS => (I32_GE_S, false),
            // as `fcond`: the unordered forms are the negations
            Cond::FEq => (F32_EQ, false),
            Cond::FUne => (F32_NE, false),
            Cond::FLt => (F32_LT, false),
            Cond::FUge => (F32_LT, true),
            Cond::FLe => (F32_LE, false),
            Cond::FUgt => (F32_LE, true),
            Cond::FGe => (F32_GE, false),
            Cond::FUlt => (F32_GE, true),
            Cond::FGt => (F32_GT, false),
            Cond::FUle => (F32_GT, true),
        };
        self.op(op);
        if negate {
            self.op(I32_EQZ);
        }
    }

    /// A window a power of two long at a multiple of that (the RAM: 1 MiB at 0x01c00000): local
    /// off = the address's offset in it, and on the stack whether it lies inside and aligned
    /// (one that is not goes to the bus, which knows). False: another window, nothing done.
    fn one_test(&mut self, base: u32, len: u32, w: u8) -> bool {
        if !len.is_power_of_two() || len < 4096 || !base.is_multiple_of(len) {
            return false;
        }
        self.get(L_ADDR);
        self.i32c(base);
        self.op(I32_XOR);
        self.tee(L_OFF);
        self.i32c(!(len - 1) | (w as u32 - 1));
        self.op(I32_AND);
        self.op(I32_EQZ);
        true
    }

    /// local val = load(w, signed) at guest address local addr: inline RAM / XIP (the Soc's fast
    /// paths: the word or halfword must lie inside), else the bus.
    fn load(&mut self, w: u8, signed: bool, idx: u32) {
        let mem = *self.mem;
        let ld = match (w, signed) {
            (4, _) => I32_LOAD,
            (2, false) => I32_LOAD16_U,
            (2, true) => I32_LOAD16_S,
            (1, false) => I32_LOAD8_U,
            _ => I32_LOAD8_S,
        };
        let align = match w { 4 => 2, 2 => 1, _ => 0 };
        for (gbase, len, host) in [(mem.ram_base, mem.ram_len, mem.ram as u32), (mem.xip_base, mem.xip_len, mem.xip as u32)] {
            if self.one_test(gbase, len, w) {
                self.if_();
                self.count(if gbase == mem.ram_base { 0 } else { 1 });
                self.get(L_OFF);
                self.raw_mem_op(ld, align, host);
                self.set(L_VAL);
                self.op(ELSE);
                continue;
            }
            self.get(L_ADDR);
            self.i32c(gbase);
            self.op(I32_SUB);
            if w == 2 {
                self.i32c(!1u32); // a halfword is the one at addr & !1 (Soc read16)
                self.op(I32_AND);
            }
            self.tee(L_OFF);
            // (a window shorter than the access holds none of it: no offset is below the 0 the
            // length less the width then gives. `<=` there let offset 0 in, to read past the
            // window's end, or at the null base of a window that is not there)
            self.i32c(len.saturating_sub(w as u32));
            self.op(if len < w as u32 { I32_LT_U } else { I32_LE_U });
            self.if_();
            self.count(if gbase == mem.ram_base { 0 } else { 1 });
            self.get(L_OFF);
            self.raw_mem_op(ld, align, host);
            self.set(L_VAL);
            self.op(ELSE);
        }
        self.count(2);
        self.get(L_CTX);
        self.get(L_ADDR);
        self.idx(idx);
        self.i32c(w as u32);
        self.call(F_READ);
        match (w, signed) {
            (2, true) => self.op(I32_EXTEND16_S),
            (1, true) => self.op(I32_EXTEND8_S),
            _ => {}
        }
        self.set(L_VAL);
        self.end();
        self.end();
    }

    /// store(w) of local val at guest address local addr: inline RAM, else the bus (and so is a
    /// store to a word of RAM code: the bus counts it, see `Bus::code_writes`).
    fn store(&mut self, w: u8, idx: u32) {
        let mem = *self.mem;
        if !self.one_test(mem.ram_base, mem.ram_len, w) {
            self.get(L_ADDR);
            self.i32c(mem.ram_base);
            self.op(I32_SUB);
            self.tee(L_OFF);
            // (RAM shorter than the access: none of it inline, as `load`)
            self.i32c(mem.ram_len.saturating_sub(w as u32));
            self.op(if mem.ram_len < w as u32 { I32_LT_U } else { I32_LE_U });
            if w == 2 {
                // an odd halfword goes the Soc's merging way
                self.get(L_ADDR);
                self.i32c(1);
                self.op(I32_AND);
                self.op(I32_EQZ);
                self.op(I32_AND);
            }
        }
        self.if_();
        if mem.ram_code.is_null() {
            // (a bus without code flags: no word is one, as the native JITs take it; a load
            // at the null table would read whatever lies at the offset's quarter)
            self.i32c(1);
        } else {
            self.get(L_OFF);
            self.i32c(2);
            self.op(I32_SHR_U);
            self.raw_mem_op(I32_LOAD8_U, 0, mem.ram_code as u32);
            self.op(I32_EQZ);
        }
        self.if_();
        self.count(3);
        self.get(L_OFF);
        self.get(L_VAL);
        match w {
            4 => self.raw_mem_op(I32_STORE, 2, mem.ram as u32),
            2 => self.raw_mem_op(I32_STORE16, 1, mem.ram as u32),
            _ => self.raw_mem_op(I32_STORE8, 0, mem.ram as u32),
        }
        self.op(ELSE);
        self.count(4);
        self.store_bus(w, idx);
        self.end();
        self.op(ELSE);
        self.count(5);
        self.store_bus(w, idx);
        self.end();
    }

    /// the bus's write of local val at local addr
    fn store_bus(&mut self, w: u8, idx: u32) {
        self.get(L_CTX);
        self.get(L_ADDR);
        self.get(L_VAL);
        self.idx(idx);
        self.i32c(w as u32);
        self.call(F_WRITE);
    }

    /// local addr = base + off
    fn addr(&mut self, b: Base, off: u32) {
        match b {
            Base::Reg(r) => self.ld_reg(r),
            Base::Sp => self.ld_field(off_sp()),
        }
        if off != 0 {
            self.i32c(off);
            self.op(I32_ADD);
        }
        self.set(L_ADDR);
    }
}

/// The helpers' indices in the function table (the host imports them into a region's module:
/// `fm1_jit_compile`), as a region compiled with `profile` calls them.
fn helpers<B: Bus>(profile: bool) -> [u32; 3] {
    [
        h_read::<B> as *const () as usize as u32,
        h_write::<B> as *const () as usize as u32,
        if profile { h_op::<B, true> as *const () as usize as u32 } else { h_op::<B, false> as *const () as usize as u32 },
    ]
}

/// The module for a region: blocks (id, start pc, plain micro-ops and swapped pairs), the hot one
/// first.
fn compile<B: Bus>(blocks: &[(usize, u32, Vec<crate::BOp>)], swaps: &[(Fast, Fast, u8)], mem: &JitMem, stops: bool, prof: bool) -> Vec<u8> {
    let n = blocks.len() as u32;
    let mut g = Gen {
        c: Vec::with_capacity(64 * blocks.iter().map(|b| b.2.len()).sum::<usize>()),
        mem,
        swaps,
        index: blocks.iter().enumerate().map(|(k, b)| (b.1, k as u32)).collect(),
        table: jump_table(blocks),
        pred: None,
        cur: 0,
        n,
        nest: 0,
        stops,
        prof,
        back: !stops && blocks.iter().any(|b| loops(b.1, &b.2)),
        used: 0,
        wrote: 0,
        held: 0,
        line: 0,
        own_loop: false,
    };
    // loop { block_{n-1} { .. block_0 { br_table cur } code_0 } code_1 .. } code_{n-1} }: a br
    // to depth k from the innermost block lands on code_k; code_k reaches the loop through the
    // n - 1 - k blocks still open
    g.get(L_START);
    g.set(L_CUR);
    g.op(LOOP);
    g.op(VOID);
    for _ in 0..n {
        g.op(BLOCK);
        g.op(VOID);
    }
    g.get(L_CUR);
    g.op(BR_TABLE);
    uleb(&mut g.c, n as u64);
    for k in 0..n {
        uleb(&mut g.c, k as u64);
    }
    uleb(&mut g.c, (n - 1) as u64);
    for (k, (_, pc0, ops)) in blocks.iter().enumerate() {
        g.op(END);
        g.cur = k as u32;
        g.nest = 0;
        g.own_loop = branch_to(ops) == Some(*pc0);
        if g.own_loop {
            g.op(LOOP);
            g.op(VOID);
            g.nest = 1;
        }
        (g.line, g.held) = (g.nest, 0);
        block::<B>(&mut g, *pc0, ops);
        if g.own_loop {
            g.end(); // (off its end: into the next block's code)
        }
    }
    g.op(END); // loop
    g.finish()
}

/// Where the branch that ends a block from pc0 may go (a call: None, it comes back).
fn branch_to(ops: &[crate::BOp]) -> Option<u32> {
    match ops.last()?.fast {
        Fast::BrI { target, .. } | Fast::BrIEq { target, .. } | Fast::BrINe { target, .. } | Fast::BrR { target, .. }
        | Fast::BitBr { target, .. } | Fast::DecBr { target, .. } | Fast::Goto { target } => Some(target),
        _ => None,
    }
}

/// Does the block end in a branch back, to its own start or before it: a loop?
fn loops(pc0: u32, ops: &[crate::BOp]) -> bool {
    branch_to(ops).is_some_and(|t| t == pc0)
}

/// The code of one block of a region.
fn block<B: Bus>(g: &mut Gen<'_>, pc0: u32, ops: &[crate::BOp]) {
    // the whole block must fit the call's limit, else back to Rust before running any of it
    g.done_plus(insns(ops));
    g.get(L_LIMIT);
    g.op(I32_GT_U);
    g.if_();
    g.reason(1);
    g.exit_imm(pc0, 0);
    g.end();
    // a block whose instructions after the first can each be where a runner's call ends: plain
    // ops (no glued pair, pair head or if-else block), outside a then-part
    let probe_ok = g.stops && (2..=PROBE_OPS).contains(&ops.len()) && g.pred.is_none()
        && ops.iter().all(|o| !o.glue && !o.pair_head && !matches!(o.fast, Fast::IfBlk { has_else: true, .. }));
    if probe_ok {
        g.i32c(0);
        g.set(L_STOPI);
    }
    // a runner's stretch (`Cpu::stop_pc`), as jit.rs compiles it: past the call's first block,
    // leave before a block that holds the stop pc, once a helper reached the bus (`stop_io`),
    // or with less than `STRETCH_ROOM` of the limit left (the runner's checks come at the
    // block's entry, where the interpreter would make them)
    if g.stops {
        let bytes: u32 = ops.iter().map(|o| o.len as u32).sum();
        g.get(L_DONE);
        g.if_();
        g.ld_field(off_stop_pc());
        g.tee(L_VAL);
        g.if_();
        // back at the stop pc, this block's start: the runner's own test, made here. The
        // registers and sp as when its probe began is polling with nothing to do: leave (the
        // runner stops the core). Else the lap goes on: the runner would only call again with
        // the same stretch (DUELL's core 1 came back every 7 instructions, 150 M times in 12 s).
        g.get(L_VAL);
        g.i32c(pc0);
        g.op(I32_EQ);
        g.if_();
        for r in 0..16u8 {
            g.ld_field(off_reg(r));
            g.ld_field(off_probe(r as u32));
            g.op(I32_EQ);
            if r > 0 {
                g.op(I32_AND);
            }
        }
        g.ld_field(off_sp());
        g.ld_field(off_probe(16));
        g.op(I32_EQ);
        g.op(I32_AND);
        g.if_();
        g.reason(2);
        g.exit_imm(pc0, 0);
        g.end();
        g.op(ELSE);
        // the stop pc inside the block, past its start: leave before it, or, where the block has
        // probe points, run to it and make the runner's checks there (`probe_point`)
        g.get(L_VAL);
        g.i32c(pc0);
        g.op(I32_SUB);
        g.i32c(bytes);
        g.op(I32_LT_U);
        g.if_();
        if probe_ok {
            g.get(L_VAL);
            g.set(L_STOPI);
        } else {
            g.reason(2);
            g.exit_imm(pc0, 0);
        }
        g.end();
        g.end();
        // a helper reached the bus, or less than `STRETCH_ROOM` of the limit left
        g.ld_field(off_stop_io());
        g.get(L_DONE);
        g.i32c(crate::STRETCH_ROOM);
        g.op(I32_ADD);
        g.get(L_LIMIT);
        g.op(I32_GE_U);
        g.op(I32_OR);
        g.if_();
        g.reason(3);
        g.exit_imm(pc0, 0);
        g.end();
        g.end();
        g.end();
    }

    if probe_ok {
        // the copy for a stop pc inside the block (`L_STOPI` set above): with the runner's
        // checks before each instruction after the first; the block as ever otherwise
        g.get(L_STOPI);
        g.if_();
        block_ops::<B>(g, pc0, ops, true, false);
        g.end();
    }
    block_ops::<B>(g, pc0, ops, false, false);
}

/// The longest block with probe points (`block`): each point is a test of every register, and
/// the copy doubles the block, which made Bubba Machine's regions 60-80% bigger, and slower in a
/// wasm engine, with no copy for its longer blocks. Short blocks are where a stop inside one
/// costs most: a lap of them is a few instructions (DUELL's core 1: two-instruction blocks).
const PROBE_OPS: usize = 4;

/// The ops of a block from pc0 and its way out; `probe`: with the runner's checks at the stop
/// pc (`Gen::probe_point`) before each instruction after the first.
/// `rep`: a rep loop's body (`compile_rep`): no way out at its end, where the countdown comes; true
/// says its last op may have used the bus, unlooked at.
fn block_ops<B: Bus>(g: &mut Gen<'_>, pc0: u32, ops: &[crate::BOp], probe: bool, rep: bool) -> bool {
    let mut pc = pc0;
    let mut ended = false;
    let mut last_bus = false;
    let total = insns(ops);
    let mut done = 0u32;
    // each op with the pc and index of its instruction; a swapped pair as its two, the second
    // first (the pair rule's result: jit.rs's `emit_ops`)
    let steps: Vec<(crate::BOp, u32, u32, Pair)> = ops.iter().flat_map(|op| {
        let (at, idx) = (pc, done);
        pc += op.len as u32;
        if let Fast::Swap { idx: s } = op.fast {
            done += 2;
            let (head, tail, hlen) = g.swaps[s as usize];
            let part = |fast, len| crate::BOp { fast, len, careful: false, pair_head: false, glue: false, flags: false };
            vec![(part(tail, op.len - hlen), at + hlen as u32, idx + 1, Pair::Second), (part(head, hlen), at, idx, Pair::Head(pc))]
        } else {
            done += 1;
            vec![(*op, at, idx, Pair::No)]
        }
    }).collect();
    for (op, at, idx, pair) in &steps {
        let idx = *idx;
        pc = *at;
        if probe && idx > 0 {
            g.probe_point(pc, idx);
        }
        let next_pc = pc + op.len as u32;
        let count = idx + 1;
        let mut bus_used = false;
        match op.fast {
            // its flags are read later: the interpreter's executor, which sets them
            f if op.flags => bus_used = flags_op(g, f, idx, next_pc, count),
            Fast::Nop => {}
            // (with its flags always: in a rep loop its next lap reads the carry, which the scan for
            // a later reader does not see)
            Fast::AddC { d, a, b, sub } => addc(g, d, a, b, sub, true),
            // the saturating add and subtract: on overflow the end the first operand's sign is on
            Fast::Raw { route: 39, raw } => {
                let sub = raw & 0x8_0000 != 0;
                g.ld_reg((raw >> 20) as u8 & 15);
                g.set(L_A);
                g.ld_reg((raw >> 24) as u8 & 15);
                g.set(L_B);
                g.get(L_A);
                g.get(L_B);
                g.op(if sub { I32_SUB } else { I32_ADD });
                g.set(L_VAL);
                g.get(L_CPU);
                g.get(L_A);
                g.i32c(31);
                g.op(I32_SHR_S);
                g.i32c(0x7fff_ffff);
                g.op(I32_XOR);
                g.get(L_VAL);
                g.get(L_A);
                g.get(L_VAL);
                g.op(I32_XOR);
                g.get(L_B);
                g.get(if sub { L_A } else { L_VAL });
                g.op(I32_XOR);
                g.op(I32_AND);
                g.i32c(0);
                g.op(I32_LT_S);
                g.op(SELECT);
                g.mem_op(I32_STORE, 2, off_reg((raw >> 28) as u8));
            }
            Fast::Raw { route: 21, raw } if pair_op(g, raw) => {}
            Fast::MovI { d, v } => {
                g.get(L_CPU);
                g.i32c(v);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::Mov { d, s } => {
                g.get(L_CPU);
                g.ld_reg(s);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::AddRI { d, s, v } => {
                g.get(L_CPU);
                g.ld_reg(s);
                g.i32c(v);
                g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::ShlI { d, s, n } | Fast::SarI { d, s, n } => {
                g.get(L_CPU);
                g.ld_reg(s);
                g.i32c(n as u32 & 31);
                g.op(if matches!(op.fast, Fast::ShlI { .. }) { I32_SHL } else { I32_SHR_S });
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::Alu3 { d, a, b, op } => {
                g.ld_reg(a);
                g.set(L_A);
                g.ld_reg(b);
                g.set(L_B);
                g.get(L_CPU);
                g.alu(op);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::Alu3I { d, a, v, op } => {
                g.ld_reg(a);
                g.set(L_A);
                g.i32c(v);
                g.set(L_B);
                g.get(L_CPU);
                g.alu(op);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::Alu2 { d, b, op } => {
                g.ld_reg(d);
                g.set(L_A);
                g.ld_reg(b);
                g.set(L_B);
                g.get(L_CPU);
                g.alu(op);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::Alu2I { d, v, op } => {
                g.ld_reg(d);
                g.set(L_A);
                g.i32c(v);
                g.set(L_B);
                g.get(L_CPU);
                g.alu(op);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::A4 { d, s, op, rk, rv } => {
                g.rhs(rk, rv);
                g.ld_reg(s);
                g.set(L_A);
                g.get(L_CPU);
                g.alu(op);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::MemA4 { b, off, op, rk, rv } => {
                // [R + off] = [R + off] op rhs: one read and one write, as the interpreter
                g.rhs(rk, rv);
                g.addr(Base::Reg(b), off as u32);
                g.load(4, false, idx);
                g.get(L_VAL);
                g.set(L_A);
                g.alu(op);
                g.set(L_VAL);
                g.store(4, idx);
                bus_used = true;
            }
            Fast::BitExt { d, s, p, l, signed } => {
                let (p, l) = (p as u32 & 31, l as u32 & 31);
                g.get(L_CPU);
                g.ld_reg(s);
                g.i32c(p);
                g.op(I32_SHR_U);
                // (a width of 0 gives 0, `bit_extract`)
                if signed && l != 0 {
                    g.i32c(32 - l);
                    g.op(I32_SHL);
                    g.i32c(32 - l);
                    g.op(I32_SHR_S);
                } else {
                    g.i32c((1u32 << l).wrapping_sub(1));
                    g.op(I32_AND);
                }
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::BitIns { d, s, p, l } => {
                // (a width of 0 changes nothing, `bit_insert`)
                let (p, l) = (p as u32 & 31, l as u32 & 31);
                let mask = (1u32 << l).wrapping_sub(1);
                g.get(L_CPU);
                g.ld_reg(d);
                g.i32c(!(mask << p));
                g.op(I32_AND);
                g.ld_reg(s);
                g.i32c(mask);
                g.op(I32_AND);
                g.i32c(p);
                g.op(I32_SHL);
                g.op(I32_OR);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::SetIe { on: false } => {
                // `cli` (`sti` goes through the helper: it opens the bus's interrupt window)
                g.get(L_CPU);
                g.i32c(0);
                g.mem_op(I32_STORE8, 0, offset_of!(Cpu, ie) as u32);
            }
            Fast::SetIe { on: true } if !g.stops => {
                // `sti` opens the bus's interrupt window: nothing to do while none is pending,
                // known since the last helper (`Ctx::irq`; time stands still in between), and most
                // follow another `sti`, a critical section's end. (Not in core 1's code: there it
                // ends a runner's stretch, `stop_io`.)
                static STI: Fast = Fast::SetIe { on: true };
                g.get(L_CPU);
                g.i32c(1);
                g.mem_op(I32_STORE8, 0, offset_of!(Cpu, ie) as u32);
                g.get(L_CTX);
                g.raw_mem_op(I32_LOAD, 2, OFF_IRQ);
                g.if_();
                g.get(L_CTX);
                g.i32c(&STI as *const Fast as u32);
                g.idx(idx);
                g.i32c(next_pc);
                g.call(F_OP);
                g.op(DROP);
                g.end();
                bus_used = true;
            }
            Fast::Mov2 { dh, dl, sh, sl } => {
                // both read before either is written
                g.ld_reg(sh);
                g.set(L_A);
                g.ld_reg(sl);
                g.set(L_B);
                g.st_reg_from(dh, L_A);
                g.st_reg_from(dl, L_B);
            }
            Fast::Mov2I { dh, dl, v } => {
                g.get(L_CPU);
                g.i32c(v);
                g.mem_op(I32_STORE, 2, off_reg(dl));
                g.get(L_CPU);
                g.i32c(((v as i32) >> 31) as u32);
                g.mem_op(I32_STORE, 2, off_reg(dh));
            }
            Fast::Ext { d, s, part, signed } => {
                g.get(L_CPU);
                g.ld_reg(s);
                match (part, signed) {
                    (0, false) => {
                        g.i32c(0xff);
                        g.op(I32_AND);
                    }
                    (0, true) => g.op(I32_EXTEND8_S),
                    (1, false) => {
                        g.i32c(0xffff);
                        g.op(I32_AND);
                    }
                    (1, true) => g.op(I32_EXTEND16_S),
                    (_, false) => {
                        g.i32c(16);
                        g.op(I32_SHR_U);
                    }
                    (_, true) => {
                        g.i32c(16);
                        g.op(I32_SHR_S);
                    }
                }
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::MinMax { d, a, b, kind } => {
                g.ld_reg(a);
                g.set(L_A);
                g.ld_reg(b);
                g.set(L_B);
                g.get(L_CPU);
                g.get(L_A);
                g.get(L_B);
                g.get(L_A);
                g.get(L_B);
                // select(a, b, a OP b): smin a <s b, smax a >s b, umin a <u b, umax a >u b
                g.op(match kind { 0 => I32_LT_S, 1 => I32_GT_S, 2 => I32_LT_U, _ => I32_GT_U });
                g.op(SELECT);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            // ---- the FPU (fm1-isa's fpu.rs, the interpreter's `fpu`), as wasm's own f32 ops,
            // which are the IEEE single precision Rust's are in this build: + - * / as they
            // are (NaN payloads included: the engine's own instructions make them for both);
            // fmin / fmax as LLVM expands Rust's `f32::min` / `max` for wasm (a NaN
            // operand yields the other one, equal operands yield b; wasm's f32.min would
            // propagate the NaN); the conversions as the `as` casts: trunc_sat saturates and
            // sends a NaN to 0, the rounding done first by nearest / ceil / floor (trunc_sat
            // truncates by itself). The multiply-accumulates 7 / 8 stay with the executor, as in
            // jit.rs. (`fop_selftest` checks each against the executor in the engine at hand.)
            Fast::FOp { d, a, b, op } if fop_inline(op) => {
                let k = op >> 4;
                let to_int = op & 0xf == 0xf && k < 8;
                g.get(L_CPU);
                match op {
                    0..=3 => {
                        // (+ and * take b first: LLVM commuted them in the interpreter's build,
                        // and when both operands are NaNs the engine passes the first one's on;
                        // `fop_selftest` tells when a build changes that)
                        let (first, second) = if op & 1 == 0 { (b, a) } else { (a, b) };
                        g.ld_reg(first);
                        g.op(F32_REINTERPRET_I32);
                        g.ld_reg(second);
                        g.op(F32_REINTERPRET_I32);
                        g.op(match op { 0 => F32_ADD, 1 => F32_SUB, 2 => F32_MUL, _ => F32_DIV });
                    }
                    0x8f | 0x9f => {
                        g.ld_reg(a);
                        g.op(if op == 0x8f { F32_CONVERT_I32_S } else { F32_CONVERT_I32_U });
                    }
                    _ => {
                        g.ld_reg(a);
                        g.op(F32_REINTERPRET_I32);
                        match k & 3 {
                            0 => g.op(F32_NEAREST),
                            1 if !to_int => g.op(F32_TRUNC),
                            1 => {}
                            2 => g.op(F32_CEIL),
                            _ => g.op(F32_FLOOR),
                        }
                        if to_int {
                            g.op(FC_PREFIX);
                            g.op(if k < 4 { 0 } else { 1 });
                        }
                    }
                }
                if !to_int {
                    g.op(I32_REINTERPRET_F32);
                }
                // NaNs as `fpu` has them: arithmetic gives 0x7f800001, ftof the input's sign |
                // 0x7fc00000, ftoi / ftou the range's end on the input's side
                if !matches!(op, 0x8f | 0x9f) {
                    g.set(L_A);
                    match op {
                        0..=3 => g.i32c(0x7f80_0001),
                        _ if !to_int => {
                            g.ld_reg(a);
                            g.i32c(0x8000_0000);
                            g.op(I32_AND);
                            g.i32c(0x7fc0_0000);
                            g.op(I32_OR);
                        }
                        _ => {
                            g.ld_reg(a);
                            g.i32c(31);
                            g.op(I32_SHR_S);
                            g.i32c(if k < 4 { 0x7fff_ffff } else { u32::MAX });
                            g.op(I32_XOR);
                        }
                    }
                    g.get(L_A);
                    // the NaN test: on the result for arithmetic, on the input otherwise
                    if matches!(op, 0..=3) { g.get(L_A); } else { g.ld_reg(a); }
                    g.i32c(0x7fff_ffff);
                    g.op(I32_AND);
                    g.i32c(0x7f80_0000);
                    g.op(I32_GT_U);
                    g.op(SELECT);
                }
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::SpAdd { v } => {
                g.get(L_CPU);
                g.ld_field(off_sp());
                g.i32c(v);
                g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_sp());
            }
            Fast::SpFromR { s } => {
                g.get(L_CPU);
                g.ld_reg(s);
                g.mem_op(I32_STORE, 2, off_sp());
            }
            Fast::RFromSp { d, v } => {
                g.get(L_CPU);
                g.ld_field(off_sp());
                g.i32c(v);
                g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_reg(d));
            }
            Fast::Ld { d, b, off, w, signed } => {
                g.addr(b, off);
                g.load(w, signed, idx);
                g.st_reg_from(d, L_VAL);
                bus_used = true;
            }
            Fast::LdW { d, b, off } => {
                g.addr(Base::Reg(b), off);
                g.load(4, false, idx);
                g.st_reg_from(d, L_VAL);
                bus_used = true;
            }
            Fast::LdWSp { d, off } => {
                g.addr(Base::Sp, off);
                g.load(4, false, idx);
                g.st_reg_from(d, L_VAL);
                bus_used = true;
            }
            Fast::LdBu { d, b, off } => {
                g.addr(Base::Reg(b), off);
                g.load(1, false, idx);
                g.st_reg_from(d, L_VAL);
                bus_used = true;
            }
            Fast::St { s, b, off, w } => {
                g.addr(b, off);
                g.ld_reg(s);
                g.set(L_VAL);
                g.store(w, idx);
                bus_used = true;
            }
            Fast::StW { s, b, off } => {
                g.addr(Base::Reg(b), off);
                g.ld_reg(s);
                g.set(L_VAL);
                g.store(4, idx);
                bus_used = true;
            }
            Fast::StWSp { s, off } => {
                g.addr(Base::Sp, off);
                g.ld_reg(s);
                g.set(L_VAL);
                g.store(4, idx);
                bus_used = true;
            }
            Fast::LdIdx { d, b, i, sh, w, signed } => {
                g.ld_reg(b);
                g.ld_reg(i);
                if sh != 0 {
                    g.i32c(sh as u32);
                    g.op(I32_SHL);
                }
                g.op(I32_ADD);
                g.set(L_ADDR);
                g.load(w, signed, idx);
                g.st_reg_from(d, L_VAL);
                bus_used = true;
            }
            Fast::StIdx { s, b, i, sh, w } => {
                g.ld_reg(b);
                g.ld_reg(i);
                if sh != 0 {
                    g.i32c(sh as u32);
                    g.op(I32_SHL);
                }
                g.op(I32_ADD);
                g.set(L_ADDR);
                g.ld_reg(s);
                g.set(L_VAL);
                g.store(w, idx);
                bus_used = true;
            }
            Fast::LdPre { d, b, i, w, signed, inc } => {
                // b = b + inc (a register's, or the immediate), then d = [b]: the base first, as
                // exec_fast (d may be b: the load wins)
                g.get(L_CPU);
                g.ld_reg(b);
                if i < 16 {
                    g.ld_reg(i);
                } else {
                    g.i32c(inc);
                }
                g.op(I32_ADD);
                g.tee(L_ADDR);
                g.mem_op(I32_STORE, 2, off_reg(b));
                g.load(w, signed, idx);
                g.st_reg_from(d, L_VAL);
                bus_used = true;
            }
            Fast::StPre { s, b, i, w, inc } => {
                // b = b + inc, then [b] = s (s read after the base moved: it may be b, as exec_fast)
                g.get(L_CPU);
                g.ld_reg(b);
                if i < 16 {
                    g.ld_reg(i);
                } else {
                    g.i32c(inc);
                }
                g.op(I32_ADD);
                g.tee(L_ADDR);
                g.mem_op(I32_STORE, 2, off_reg(b));
                g.ld_reg(s);
                g.set(L_VAL);
                g.store(w, idx);
                bus_used = true;
            }
            Fast::LdPair { p, b, off } => {
                // the address before either load (a pair that holds the base overwrites it)
                g.addr(b, off);
                g.get(L_ADDR);
                g.set(L_B);
                g.load(4, false, idx);
                g.st_reg_from(2 * (p & 7), L_VAL);
                g.get(L_B);
                g.i32c(4);
                g.op(I32_ADD);
                g.set(L_ADDR);
                g.load(4, false, idx);
                g.st_reg_from(2 * (p & 7) + 1, L_VAL);
                bus_used = true;
            }
            Fast::StPair { p, b, off } => {
                g.addr(b, off);
                g.get(L_ADDR);
                g.set(L_B);
                g.ld_reg(2 * (p & 7));
                g.set(L_VAL);
                g.store(4, idx);
                g.get(L_B);
                g.i32c(4);
                g.op(I32_ADD);
                g.set(L_ADDR);
                g.ld_reg(2 * (p & 7) + 1);
                g.set(L_VAL);
                g.store(4, idx);
                bus_used = true;
            }
            Fast::Un { d, s, k } => {
                g.ld_reg(s);
                g.set(L_A);
                match k {
                    0 => {
                        g.get(L_A);
                        g.i32c(u32::MAX);
                        g.op(I32_XOR);
                    }
                    1 => {
                        g.i32c(0);
                        g.get(L_A);
                        g.op(I32_SUB);
                    }
                    2 => {
                        // |x| = (x ^ m) - m, m = x >> 31; saturating: the minimum gives the maximum
                        // (^ its own sign)
                        g.get(L_A);
                        g.i32c(31);
                        g.op(I32_SHR_S);
                        g.set(L_B);
                        g.get(L_A);
                        g.get(L_B);
                        g.op(I32_XOR);
                        g.get(L_B);
                        g.op(I32_SUB);
                        g.set(L_A);
                        g.get(L_A);
                        g.get(L_A);
                        g.i32c(31);
                        g.op(I32_SHR_S);
                        g.op(I32_XOR);
                    }
                    3 => {
                        // rev8: the bytes reversed
                        g.get(L_A);
                        g.i32c(24);
                        g.op(I32_SHL);
                        g.get(L_A);
                        g.i32c(0xff00);
                        g.op(I32_AND);
                        g.i32c(8);
                        g.op(I32_SHL);
                        g.op(I32_OR);
                        g.get(L_A);
                        g.i32c(8);
                        g.op(I32_SHR_U);
                        g.i32c(0xff00);
                        g.op(I32_AND);
                        g.op(I32_OR);
                        g.get(L_A);
                        g.i32c(24);
                        g.op(I32_SHR_U);
                        g.op(I32_OR);
                    }
                    4 => {
                        g.get(L_A);
                        g.op(I32_CLZ);
                    }
                    5 => g.clamp(-32768, 32767),
                    // sat16 (u): an unsigned value into 0..65535
                    _ => {
                        g.i32c(65535);
                        g.get(L_A);
                        g.get(L_A);
                        g.i32c(65535);
                        g.op(I32_GT_U);
                        g.op(SELECT);
                    }
                }
                g.set(L_VAL);
                g.st_reg_from(d, L_VAL);
            }
            Fast::Div { d, a, b, k } => {
                // by zero: 0, as exec_fast (the chip's result); the signed quotient of the minimum
                // by -1 wraps there, where wasm's div_s traps: 0 - a instead (rem_s gives 0, as Rust)
                g.ld_reg(a);
                g.set(L_A);
                g.ld_reg(b);
                g.set(L_B);
                g.get(L_B);
                g.op(I32_EQZ);
                g.if_i32();
                g.i32c(0);
                g.op(ELSE);
                match k {
                    0 => {
                        g.get(L_B);
                        g.i32c(u32::MAX);
                        g.op(I32_EQ);
                        g.if_i32();
                        g.i32c(0);
                        g.get(L_A);
                        g.op(I32_SUB);
                        g.op(ELSE);
                        g.get(L_A);
                        g.get(L_B);
                        g.op(I32_DIV_S);
                        g.end();
                    }
                    1 => {
                        g.get(L_A);
                        g.get(L_B);
                        g.op(I32_DIV_U);
                    }
                    2 => {
                        g.get(L_A);
                        g.get(L_B);
                        g.op(I32_REM_S);
                    }
                    _ => {
                        g.get(L_A);
                        g.get(L_B);
                        g.op(I32_REM_U);
                    }
                }
                g.end();
                g.set(L_VAL);
                g.st_reg_from(d, L_VAL);
            }
            Fast::LdPost { d, b, w, signed, inc } => {
                // d = [b]; then b = b + inc (b read after the load, as exec_fast)
                g.ld_reg(b);
                g.set(L_ADDR);
                g.load(w, signed, idx);
                g.st_reg_from(d, L_VAL);
                g.get(L_CPU);
                g.ld_reg(b);
                g.i32c(inc);
                g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_reg(b));
                bus_used = true;
            }
            Fast::StPost { s, b, w, inc } => {
                g.ld_reg(b);
                g.set(L_ADDR);
                g.ld_reg(s);
                g.set(L_VAL);
                g.store(w, idx);
                g.get(L_CPU);
                g.ld_reg(b);
                g.i32c(inc);
                g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_reg(b));
                bus_used = true;
            }
            Fast::Rmw { b, w, op: rop, off, v } => {
                g.addr(Base::Reg(b), off);
                if !matches!(rop, RmwOp::Mov) {
                    g.load(w, false, idx);
                    g.get(L_VAL);
                    g.i32c(v);
                    g.op(match rop {
                        RmwOp::Or => I32_OR,
                        RmwOp::And => I32_AND,
                        RmwOp::Xor => I32_XOR,
                        RmwOp::Add => I32_ADD,
                        RmwOp::Sub => I32_SUB,
                        RmwOp::Mov => unreachable!(),
                    });
                } else {
                    g.i32c(v);
                }
                g.set(L_VAL);
                g.store(w, idx);
                bus_used = true;
            }
            Fast::PushRet => {
                // sp -= 4; [sp] = rets
                g.ld_field(off_sp());
                g.i32c(4);
                g.op(I32_SUB);
                g.set(L_ADDR);
                g.st_field_from(off_sp(), L_ADDR);
                g.ld_field(off_rets());
                g.set(L_VAL);
                g.store(4, idx);
                bus_used = true;
            }
            Fast::PopRet => {
                // pc = [sp]; sp += 4
                g.ld_field(off_sp());
                g.set(L_ADDR);
                g.load(4, false, idx);
                g.get(L_CPU);
                g.get(L_ADDR);
                g.i32c(4);
                g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_sp());
                g.jump_local(L_VAL, count, 5);
                ended = true;
            }
            Fast::PushRets { n } => {
                // a function's prologue, as the interpreter: rets, then r_top .. r_bot, each at
                // sp -= 4 (a helper call between them sees the same sp)
                let n = n as i32;
                let (top, bot) = (n.max(3), n.min(4));
                for r in std::iter::once(-1i32).chain((bot..=top).rev()) {
                    g.ld_field(off_sp());
                    g.i32c(4);
                    g.op(I32_SUB);
                    g.set(L_ADDR);
                    g.st_field_from(off_sp(), L_ADDR);
                    if r < 0 {
                        g.ld_field(off_rets());
                    } else {
                        g.ld_reg(r as u8);
                    }
                    g.set(L_VAL);
                    g.store(4, idx);
                }
                bus_used = true;
            }
            Fast::PopPc { n } => {
                // its epilogue: r_bot .. r_top = [sp++] each, then pc = [sp++]
                let n = n as i32;
                let (top, bot) = (n.max(3), n.min(4));
                for r in bot..=top {
                    g.ld_field(off_sp());
                    g.set(L_ADDR);
                    g.load(4, false, idx);
                    g.st_reg_from(r as u8, L_VAL);
                    g.get(L_CPU);
                    g.get(L_ADDR);
                    g.i32c(4);
                    g.op(I32_ADD);
                    g.mem_op(I32_STORE, 2, off_sp());
                }
                g.ld_field(off_sp());
                g.set(L_ADDR);
                g.load(4, false, idx);
                g.get(L_CPU);
                g.get(L_ADDR);
                g.i32c(4);
                g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_sp());
                g.jump_local(L_VAL, count, 5);
                ended = true;
            }
            Fast::BrI { a, v, cond, target } => {
                g.ld_reg(a);
                g.set(L_A);
                g.i32c(v);
                g.set(L_B);
                g.cmp(cond);
                g.if_();
                g.goto(target, count, false);
                g.end();
            }
            Fast::BrIEq { a, v, target } | Fast::BrINe { a, v, target } => {
                g.ld_reg(a);
                g.i32c(v);
                g.op(if matches!(op.fast, Fast::BrIEq { .. }) { I32_EQ } else { I32_NE });
                g.if_();
                g.goto(target, count, false);
                g.end();
            }
            Fast::BrR { a, b, cond, target } => {
                g.ld_reg(a);
                g.set(L_A);
                g.ld_reg(b);
                g.set(L_B);
                g.cmp(cond);
                g.if_();
                g.goto(target, count, false);
                g.end();
            }
            Fast::BitBr { r, mk, ne, mv, target } => {
                g.rhs(mk, mv);
                g.ld_reg(r);
                g.get(L_B);
                g.op(I32_AND);
                if !ne {
                    g.op(I32_EQZ);
                }
                g.if_();
                g.goto(target, count, false);
                g.end();
            }
            Fast::DecBr { r, cond, v, target } => {
                g.ld_reg(r);
                g.i32c(1);
                g.op(I32_SUB);
                g.set(L_A);
                g.st_reg_from(r, L_A);
                g.i32c(v);
                g.set(L_B);
                g.cmp(cond);
                g.if_();
                g.goto(target, count, false);
                g.end();
            }
            Fast::IfBlk { a, rk, fam, alt, has_else: true, rv, then_d, else_d } if g.pred.is_none() => {
                // the region brought its then-part along (`Cpu::wasm_region`): the rest of this
                // block's ops. Not taken: on at the else part. Taken: the then-part, then past
                // the else part (the interpreter's pred_skips, kept by check_brk on an exit)
                let then_end = next_pc.wrapping_add(then_d as u32);
                let else_end = then_end.wrapping_add(else_d as u32);
                g.rhs(rk, rv);
                g.ld_reg(a);
                g.set(L_A);
                if fam == 2 {
                    g.get(L_A);
                    g.get(L_B);
                    g.op(I32_AND);
                    g.i32c(0);
                    g.op(I32_NE);
                    g.i32c(alt as u32);
                    g.op(I32_EQ);
                } else if fam < 8 {
                    g.get(L_A);
                    g.get(L_B);
                    g.op(match fam { 0 => I32_EQ, 1 => I32_GE_U, 4 => I32_GT_U, 5 => I32_GE_S, _ => I32_GT_S });
                    if alt {
                        g.op(I32_EQZ);
                    }
                } else {
                    // a float condition (`cmp_cond`'s `fcond`), as the branches compile it
                    g.cmp(crate::cond_of_fam(fam as u64, alt));
                }
                g.op(I32_EQZ);
                g.if_();
                g.goto(then_end, count, false);
                g.end();
                if count == total {
                    // an empty then-part
                    g.goto(else_end, count, true);
                    ended = true;
                    break;
                }
                g.pred = Some((then_end, else_end, next_pc));
                pc = next_pc;
                continue;
            }
            Fast::IfBlk { a, rk, fam, alt, has_else: false, rv, then_d, .. } => {
                // taken: the then-part follows; not taken: skip it
                g.rhs(rk, rv);
                g.ld_reg(a);
                g.set(L_A);
                if fam == 2 {
                    g.get(L_A);
                    g.get(L_B);
                    g.op(I32_AND);
                    g.i32c(0);
                    g.op(I32_NE);
                    g.i32c(alt as u32);
                    g.op(I32_EQ);
                } else if fam < 8 {
                    g.get(L_A);
                    g.get(L_B);
                    g.op(match fam { 0 => I32_EQ, 1 => I32_GE_U, 4 => I32_GT_U, 5 => I32_GE_S, _ => I32_GT_S });
                    if alt {
                        g.op(I32_EQZ);
                    }
                } else {
                    // a float condition (`cmp_cond`'s `fcond`), as the branches compile it
                    g.cmp(crate::cond_of_fam(fam as u64, alt));
                }
                g.op(I32_EQZ);
                g.if_();
                g.goto(next_pc.wrapping_add(then_d as u32), count, false);
                g.end();
            }
            Fast::Goto { target } => {
                g.goto(target, count, true);
                ended = true;
            }
            Fast::Call { target } => {
                g.get(L_CPU);
                g.i32c(next_pc);
                g.mem_op(I32_STORE, 2, off_rets());
                g.goto(target, count, true);
                ended = true;
            }
            Fast::PopRets => {
                g.ld_field(off_sp()); g.set(L_ADDR);
                g.load(4, false, idx);
                g.get(L_CPU); g.get(L_VAL); g.i32c(crate::RETS_MASK); g.op(I32_AND); g.mem_op(I32_STORE, 2, off_rets());
                g.get(L_CPU); g.get(L_ADDR); g.i32c(4); g.op(I32_ADD);
                g.mem_op(I32_STORE, 2, off_sp());
                bus_used = true;
            }
            Fast::Tb { r, half } => {
                g.ld_reg(r); g.i32c(next_pc); g.op(I32_ADD); g.set(L_ADDR);
                g.load(if half { 2 } else { 1 }, false, idx);
                g.get(L_VAL); g.i32c(1); g.op(I32_SHL); g.i32c(next_pc); g.op(I32_ADD);
                g.set(L_VAL); g.jump_local(L_VAL, count, 6);
                ended = true;
            }
            Fast::Rts => {
                g.ld_field(off_rets());
                g.set(L_VAL);
                g.jump_local(L_VAL, count, 5);
                ended = true;
            }
            // ---- everything else: the interpreter's executor for this one op
            other => bus_used = exec_op(g, other, idx, next_pc, count),
        }
        if ended {
            break;
        }
        match *pair {
            Pair::Second => {
                last_bus = bus_used;
                pc = next_pc;
                continue;
            }
            Pair::Head(end) => {
                if rep {
                    // (inside a rep loop nothing stops after a pair but a tick that is due)
                    if last_bus && idx + 2 < total {
                        g.check_brk(end, idx + 2, false);
                    }
                } else {
                    g.pair_end(end, idx + 2);
                }
                pc = end;
                continue;
            }
            Pair::No => {}
        }
        last_bus = bus_used;
        if bus_used && !op.fast.may_jump() && !(rep && count == total) {
            g.check_brk(next_pc, count, op.glue);
        }
        pc = next_pc;
        if let Some((te, ee, _)) = g.pred.filter(|&(te, _, _)| next_pc == te) {
            // the then-part's end: past the else part
            let _ = te;
            g.pred = None;
            g.goto(ee, count, true);
            ended = true;
            break;
        }
        if op.fast.may_jump() {
            // (the block's last op): it fell through
            g.goto(next_pc, count, true);
            ended = true;
            break;
        }
    }
    if !ended && !rep {
        // fell off the end of the prefix
        g.goto(pc, total, true);
    }
    last_bus
}

/// A step of `block_ops`: an op, or an instruction of a swapped pair (the second runs first; the
/// head with the pc after the pair).
#[derive(Clone, Copy)]
enum Pair {
    No,
    Second,
    Head(u32),
}

/// Instructions in these ops (a swapped pair is two).
fn insns(ops: &[crate::BOp]) -> u32 {
    ops.iter().map(|o| if matches!(o.fast, Fast::Swap { .. }) { 2 } else { 1 }).sum()
}

/// The module for a rep loop whose body is `ops` from pc0 (`Jit::rep_entry`), entered at the body's
/// start with the loop in progress: laps while they fit the limit, each counted down as `finish`
/// does. It leaves inside a lap (a tick due), at a lap's start, or with the loop done.
fn compile_rep<B: Bus>(ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], pc0: u32, mem: &JitMem, prof: bool) -> Vec<u8> {
    let total = insns(ops);
    let end = pc0 + ops.iter().map(|o| o.len as u32).sum::<u32>();
    let mut g = Gen { c: Vec::with_capacity(64 * ops.len()), mem, swaps, index: Default::default(), table: None, pred: None, cur: 0, n: 1, nest: 0, stops: false, prof, back: true, used: 0, wrote: 0, held: 0, line: 0, own_loop: false };
    g.op(LOOP);
    g.op(VOID);
    g.done_plus(total);
    g.get(L_LIMIT);
    g.op(I32_GT_U);
    g.if_();
    g.reason(1);
    g.exit_imm(pc0, 0);
    g.end();
    let last_bus = block_ops::<B>(&mut g, pc0, ops, false, true);
    g.done_plus(total);
    g.set(L_DONE);
    g.get(L_CPU);
    g.ld_field(off_rep_count());
    g.i32c(u32::MAX);
    g.op(I32_ADD);
    g.tee(L_A);
    g.mem_op(I32_STORE, 2, off_rep_count());
    g.get(L_A);
    g.op(I32_EQZ);
    g.if_();
    g.st_field_from(off_rep_end(), L_A); // (0)
    g.exit_imm(end, 0);
    g.end();
    if last_bus {
        g.check_brk(pc0, 0, false);
    }
    g.op(BR);
    uleb(&mut g.c, 0);
    g.op(END);
    g.finish()
}

/// An op whose flags a later instruction reads (`BOp::flags`): the adds and subtracts here, anything
/// else through the executor; true: it may have used the bus.
fn flags_op(g: &mut Gen<'_>, fast: Fast, idx: u32, next_pc: u32, count: u32) -> bool {
    let (d, a, rk, rv, op) = match fast {
        Fast::Alu3 { d, a, b, op } => (d, a, 0, b as u32, op),
        Fast::Alu3I { d, a, v, op } => (d, a, 1, v, op),
        Fast::Alu2 { d, b, op } => (d, d, 0, b as u32, op),
        Fast::Alu2I { d, v, op } => (d, d, 1, v, op),
        Fast::AddRI { d, s, v } => (d, s, 1, v, Op::Add),
        Fast::A4 { d, s, op, rk, rv } => (d, s, rk, rv, op),
        Fast::AddC { d, a, b, sub } => {
            addc(g, d, a, b, sub, true);
            return false;
        }
        _ => return exec_op(g, fast, idx, next_pc, count),
    };
    if !matches!(op, Op::Add | Op::Sub) {
        return exec_op(g, fast, idx, next_pc, count);
    }
    g.rhs(rk, rv);
    g.ld_reg(a);
    g.set(L_A);
    let sub = matches!(op, Op::Sub);
    if sub {
        g.not_b();
    }
    g.i32c(sub as u32);
    g.add_carry(true);
    g.st_reg_from(d, L_VAL);
    false
}

/// rD = rA + rB + c, or rA - rB - !c; `flags`: and the flags after it.
fn addc(g: &mut Gen<'_>, d: u8, a: u8, b: u8, sub: bool, flags: bool) {
    g.ld_reg(a);
    g.set(L_A);
    g.ld_reg(b);
    g.set(L_B);
    if sub {
        g.not_b();
    }
    g.ld_field(off_flags());
    g.i32c(1);
    g.op(I32_SHR_U);
    g.i32c(1);
    g.op(I32_AND);
    g.add_carry(flags);
    g.st_reg_from(d, L_VAL);
}

/// The 64-bit pair op `raw` (route 21) without its flags, where it has code of its own.
fn pair_op(g: &mut Gen<'_>, raw: u32) -> bool {
    let (p, q) = (((raw >> 29) & 7) as u8, ((raw >> 21) & 7) as u8);
    let (a, b) = (((raw >> 20) & 0xf) as u8, ((raw >> 24) & 0xf) as u8);
    let n = (raw >> 16) & 0xf | ((raw >> 24) & 3) << 4;
    match raw & 0xff {
        0xf8 | 0xfc | 0xfe => {
            let ext = if (raw >> 28) & 1 != 0 { I64_EXTEND_I32_S } else { I64_EXTEND_I32_U };
            if raw & 0xff != 0xf8 {
                g.ld_pair(p);
            }
            g.ld_reg(a);
            g.op(ext);
            g.ld_reg(b);
            g.op(ext);
            g.op(I64_MUL);
            match raw & 0xff {
                0xf8 => {}
                0xfc => g.op(I64_ADD),
                _ => g.op(I64_SUB),
            }
            g.st_pair(p);
        }
        // (a count of 0 is 64, op 1 the saturating shift: the executor's)
        0xd0 if n != 0 && (raw >> 26) & 3 != 1 => {
            g.ld_pair(p);
            g.i64c(n as i64);
            g.op(match (raw >> 26) & 3 { 0 => I64_SHL, 2 => I64_SHR_U, _ => I64_SHR_S });
            g.st_pair(p);
        }
        0xde => {
            // the pair shifted and saturated into one register
            let signed = raw & 0x0800_0000 != 0;
            g.get(L_CPU);
            g.ld_pair(q);
            g.i64c(n as i64);
            g.op(if signed { I64_SHR_S } else { I64_SHR_U });
            g.set(L_OPRES);
            if signed {
                g.get(L_OPRES);
                g.i64c(63);
                g.op(I64_SHR_S);
                g.op(I32_WRAP_I64);
                g.i32c(0x7fff_ffff);
                g.op(I32_XOR);
            } else {
                g.i32c(u32::MAX);
            }
            g.get(L_OPRES);
            g.op(I32_WRAP_I64);
            g.get(L_OPRES);
            g.op(I32_WRAP_I64);
            g.op(if signed { I64_EXTEND_I32_S } else { I64_EXTEND_I32_U });
            g.get(L_OPRES);
            g.op(I64_NE);
            g.op(SELECT);
            g.mem_op(I32_STORE, 2, off_reg((raw >> 28) as u8));
        }
        _ => return false,
    }
    true
}

/// An op through the interpreter's executor (`h_op`), its flags set; true: it may have used the bus.
fn exec_op(g: &mut Gen<'_>, other: Fast, idx: u32, next_pc: u32, count: u32) -> bool {
    let p: &'static Fast = Box::leak(Box::new(other));
    // (one it writes is stored before too: it may leave it as it is)
    // (sp too: `regs_rw` does not tell)
    let (reads, writes) = other.regs_rw().map_or((u32::MAX, u32::MAX), |(r, w)| (r as u32 | 1 << 16, w as u32 | 1 << 16));
    let (reads, writes) = (reads & 0x1_ffff, writes & 0x1_ffff);
    if g.back {
        g.regs(reads | writes, true);
    }
    g.used |= reads | writes;
    g.wrote |= writes;
    g.get(L_CTX);
    g.i32c(p as *const Fast as u32);
    g.idx(idx);
    g.i32c(next_pc);
    g.call(F_OP);
    g.c.push(LOCAL_SET);
    uleb(&mut g.c, L_OPRES as u64);
    if g.back {
        g.regs(writes, false);
    }
    g.held &= !writes;
    g.c.push(LOCAL_GET);
    uleb(&mut g.c, L_OPRES as u64);
    g.c.push(I64_CONST);
    sleb(&mut g.c, 32);
    g.op(I64_SHR_U);
    g.op(I64_EQZ);
    g.op(I32_EQZ);
    g.if_();
    g.get(L_OPRES);
    g.op(I32_WRAP_I64);
    g.set(L_VAL);
    g.jump_local(L_VAL, count, 7);
    g.end();
    true
}

/// The FPU ops `block` computes inline: the binary + - * / fmin fmax, the conversions ftoi /
/// ftou in every rounding, itof, utof, and ftof in every rounding (fm1-isa's fpu.rs). Not the
/// multiply-accumulates 7 / 8 (the executor, as jit.rs), nor an op the table does not decode.
fn fop_inline(op: u8) -> bool {
    // (fmin / fmax, `fminmax`, go through the interpreter)
    matches!(op, 0..=3 | 0x0f | 0x1f | 0x2f | 0x3f | 0x4f | 0x5f | 0x6f | 0x7f | 0x8f | 0x9f | 0xcf | 0xdf | 0xef | 0xff)
}

static mut SELFTEST_DETAIL: String = String::new();

/// 16 bytes of RAM at 0x0200_0000 holding the instruction under test (the interpreter decodes
/// and runs it from there: `run_fast`), nothing else (the self-tests)
struct NoBus([u8; 16]);
impl Bus for NoBus {
    fn read8(&mut self, a: u32) -> u8 { self.0.get(a.wrapping_sub(0x0200_0000) as usize).copied().unwrap_or(0) }
    fn read16(&mut self, a: u32) -> u16 { self.read8(a) as u16 | (self.read8(a + 1) as u16) << 8 }
    fn read32(&mut self, a: u32) -> u32 { self.read16(a) as u32 | (self.read16(a + 2) as u32) << 16 }
    fn write8(&mut self, _: u32, _: u8) {}
    fn write16(&mut self, _: u32, _: u16) {}
    fn write32(&mut self, _: u32, _: u32) {}
    fn tick_room(&self) -> u64 { 1 << 40 }
}
fn no_mem() -> JitMem {
    JitMem { ram: std::ptr::null_mut(), ram_base: 0, ram_len: 0, ram_code: std::ptr::null(), xip: std::ptr::null(), xip_base: 0, xip_len: 0 }
}

/// The integer ops computed inline since the float ones (`Un`, `Div`), the shifts by a register
/// (its low 8 bits: 32 and up shift everything out) and the bit fields (`BitExt` / `BitIns`, with
/// a width of 0 among them) against the executor: every kind on the edge values (zero, the signs,
/// the extremes, the halfword bounds, shift counts about 32 and 256) and random words, four
/// register choices. The mismatches, 0 when all agree; the detail follows
/// `fop_selftest`'s in `SELFTEST_DETAIL`.
pub fn int_selftest() -> u32 {
    let mem = no_mem();
    let specials: [u32; 28] = [0, 1, 2, 3, 0xffff_ffff, 0xffff_fffe, 0x8000_0000, 0x7fff_ffff, 0x8000_0001, 0x7fff_fffe,
        0x8000, 0x7fff, 0xffff, 0x1_0000, 0xffff_8000, 0xffff_7fff, 0xffff_0000, 0x0102_0304, 0x8070_6050, 0x00ff_ff00,
        0xdead_beef, 10, 0xffff_fff6, 7, 0xffff_fff9, 0x4000_0000, 0xc000_0000, 0x12345678];
    let specials: Vec<u32> = specials.iter().copied().chain([31, 32, 33, 63, 255, 256, 0x1_0020, 0xffff_ff1f]).collect();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u32 };
    let n = specials.len();
    let (mut fails, mut bus) = (0u32, NoBus([0; 16]));
    let mut seen: Vec<String> = Vec::new();
    let mut fail = |what: String, x: u32, y: u32, msg: String| {
        fails += 1;
        if !seen.contains(&what) {
            seen.push(what.clone());
            unsafe { SELFTEST_DETAIL += &format!("{what} a {x:08x} b {y:08x}: {msg}\n"); }
        }
    };
    let mut ops = Vec::new();
    for (d, a, b) in [(0u8, 1u8, 2u8), (1, 1, 2), (0, 1, 1), (2, 1, 2)] {
        for k in 0..7u8 {
            ops.push(Fast::Un { d, s: a, k });
        }
        for k in 0..4u8 {
            ops.push(Fast::Div { d, a, b, k });
        }
        for op in [Op::Shl, Op::Shr, Op::Sar] {
            ops.push(Fast::Alu3 { d, a, b, op });
            ops.push(Fast::A4 { d, s: a, op, rk: 0, rv: b as u32 });
        }
        for (p, l) in [(0u8, 0u8), (7, 0), (31, 0), (0, 1), (0, 8), (4, 12), (16, 16), (31, 1), (1, 31)] {
            ops.push(Fast::BitExt { d, s: a, p, l, signed: false });
            ops.push(Fast::BitExt { d, s: a, p, l, signed: true });
            ops.push(Fast::BitIns { d, s: a, p, l });
        }
        // the saturating add and subtract, add and subtract with carry
        for sub in [false, true] {
            ops.push(Fast::Raw { route: 39, raw: (d as u32) << 28 | (b as u32) << 24 | (a as u32) << 20 | (sub as u32) << 19 });
            ops.push(Fast::AddC { d, a, b, sub });
        }
    }
    // the 64-bit pair ops (`pair_op`), in any registers
    for low in [0xd0u32, 0xde, 0xf8, 0xfc, 0xfe] {
        for _ in 0..12 {
            ops.push(Fast::Raw { route: 21, raw: rnd() & 0xffff_0000 | 0xe100 | low });
        }
    }
    let plain = ops.len();
    // ops whose flags are read later (`flags_op`)
    for (d, a, b) in [(0u8, 1u8, 2u8), (1, 1, 2), (0, 1, 1), (2, 1, 2)] {
        for op in [Op::Add, Op::Sub, Op::And, Op::Shl] {
            ops.push(Fast::Alu3 { d, a, b, op });
            ops.push(Fast::Alu2 { d, b, op });
            ops.push(Fast::Alu3I { d, a, v: 0x8000_0000, op });
            ops.push(Fast::A4 { d, s: a, op, rk: 2, rv: b as u32 });
        }
        ops.push(Fast::AddRI { d, s: a, v: 0xffff_fffc });
        ops.push(Fast::AddC { d, a, b, sub: false });
        ops.push(Fast::AddC { d, a, b, sub: true });
    }
    for (o, fast) in ops.into_iter().enumerate() {
        let flags = o >= plain;
        let bop = crate::BOp { fast, len: 2, careful: false, pair_head: false, glue: false, flags };
        let m = compile::<NoBus>(&[(0, 0x0200_0000, vec![bop])], &[], &mem, false, false);
        let [r, w, o] = helpers::<NoBus>(false);
        // SAFETY: a plain byte slice; the host copies it before returning
        let f = unsafe { fm1_jit_compile(m.as_ptr(), m.len(), r, w, o) };
        if f == 0 {
            fail(format!("{fast:?}"), 0, 0, "the host could not compile the module".to_owned());
            continue;
        }
        for i in 0..n * n + 256 {
            let (x, y) = if i < n * n { (specials[i / n], specials[i % n]) } else { (rnd(), rnd()) };
            let mut cpu = Cpu::new(0x0200_0000);
            for r in &mut cpu.regs { *r = rnd(); }
            cpu.regs[1] = x;
            cpu.regs[2] = y;
            let mut want = Cpu::new(0x0200_0000);
            cpu.flags = rnd() & 15;
            (want.regs, want.flags) = (cpu.regs, cpu.flags);
            want.exec_fast(&mut bus, fast, 0x0200_0002);
            want.pc = 0x0200_0002;
            // SAFETY: `f` is the module just installed, built for NoBus
            let k = unsafe { run::<NoBus>(f, 0, &mut cpu, &mut bus, 0, 1 << 20, false) }.0;
            if k != 1 || cpu.regs != want.regs || cpu.pc != want.pc || (flags && cpu.flags != want.flags) {
                let d = match fast {
                    Fast::Un { d, .. } | Fast::Div { d, .. } | Fast::Alu3 { d, .. } | Fast::A4 { d, .. }
                    | Fast::BitExt { d, .. } | Fast::BitIns { d, .. } => d as usize,
                    _ => 0,
                };
                fail(format!("{fast:?}"), x, y, format!("ran {k}, r{d} {:08x} flags {:x}, the executor {:08x} {:x}", cpu.regs[d], cpu.flags, want.regs[d], want.flags));
            }
        }
    }
    fails + exits_selftest()
}

/// The mismatches `fop_selftest` and `int_selftest` found, the first of each op and register
/// choice, one per line (empty: none).
#[allow(static_mut_refs)]
pub fn fop_selftest_detail() -> &'static str {
    unsafe { SELFTEST_DETAIL.as_str() }
}

/// Every FPU op the generated code computes inline, against the interpreter in the engine at
/// hand (web/jit.test.mjs calls it through `fm1_jit_selftest`): each op alone in a block, on
/// every pair of the special values (NaNs with payloads, quiet and signalling, both zeros,
/// denormals, infinities, the integers' bounds, halves) and on random words, must leave the
/// registers and pc the executor leaves, and so must the interpreter proper (`run_fast` on the
/// instruction word); into a fresh register, into a source register, with both sources the same
/// register, and into the second source. The mismatches (`fop_selftest_detail` describes the
/// first of each op and register choice); a module the host could not compile counts as one.
#[allow(static_mut_refs)]
pub fn fop_selftest() -> u32 {
    let mem = no_mem();
    let specials: Vec<u32> = [0.0f32, -0.0, 1.0, -1.0, 0.5, -0.5, 1.5, -1.5, 2.5, -2.5, 0.49999997, 3.25, -7.75, 1e-3, 65536.25,
        8388607.5, 16777216.0, 123456.7, 2147483520.0, 2147483648.0, -2147483648.0, -2147483904.0, 4294967040.0, 4294967296.0,
        3e9, -3e9, 1e-40, -1e-40, f32::MIN_POSITIVE, f32::MAX, f32::MIN, f32::INFINITY, f32::NEG_INFINITY, f32::NAN, -f32::NAN]
        .iter().map(|f| f.to_bits())
        .chain([1u32, 0x8000_0001, 0x007f_ffff, 0x7f80_0001, 0xff80_0001, 0x7fc1_2345, 0xffc0_0001, 0x7fff_ffff, 0xffff_ffff])
        .collect();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u32 };
    let n = specials.len();
    let (mut fails, mut bus) = (0u32, NoBus([0; 16]));
    unsafe { SELFTEST_DETAIL.clear(); }
    // (per op and register choice: the mismatches, the first described)
    let mut seen: Vec<(u8, u8, u8, u8)> = Vec::new();
    let mut fail = |op: u8, d: u8, a: u8, b: u8, x: u32, y: u32, msg: String| {
        fails += 1;
        if !seen.contains(&(op, d, a, b)) {
            seen.push((op, d, a, b));
            unsafe { SELFTEST_DETAIL += &format!("op {op:02x} (d {d} a {a} b {b}) a {x:08x} b {y:08x}: {msg}\n"); }
        }
    };
    for op in (0..=0xffu8).filter(|&op| fop_inline(op)) {
        for (d, a, b) in [(0u8, 1u8, 2u8), (1, 1, 2), (0, 1, 1), (2, 1, 2)] {
            let fast = Fast::FOp { d, a, b, op };
            let bop = crate::BOp { fast, len: 4, careful: false, pair_head: false, glue: false, flags: false };
            // the instruction word (fm1-isa's fpu.rs): `3f e5 b2 b3`, binary b2 = a << 4 | op,
            // b3 = d << 4 | b; unary b2 = op, b3 = d << 4 | a
            let (b2, b3) = if op <= 6 { (a << 4 | op, d << 4 | b) } else { (op, d << 4 | a) };
            bus.0 = [0; 16];
            bus.0[..4].copy_from_slice(&[0x3f, 0xe5, b2, b3]);
            let m = compile::<NoBus>(&[(0, 0x0200_0000, vec![bop])], &[], &mem, false, false);
            let [r, w, o] = helpers::<NoBus>(false);
            // SAFETY: a plain byte slice; the host copies it before returning
            let f = unsafe { fm1_jit_compile(m.as_ptr(), m.len(), r, w, o) };
            if f == 0 {
                fail(op, d, a, b, 0, 0, "the host could not compile the module".to_owned());
                continue;
            }
            let binary = op <= 6;
            let cases = if binary { n * n } else { n } + 256;
            for i in 0..cases {
                let (x, y) = if i < n * n && binary { (specials[i / n], specials[i % n]) }
                    else if i < n { (specials[i], rnd()) }
                    else { (rnd(), rnd()) };
                let mut cpu = Cpu::new(0x0200_0000);
                for r in &mut cpu.regs { *r = rnd(); }
                cpu.regs[1] = x;
                cpu.regs[2] = y;
                let init = cpu.regs;
                // the oracle: the executor as the helper calls it; and, for the first register
                // choice, the interpreter proper, which decodes the word from the bus and runs
                // it in `run_fast`'s loop (its own copy of the float code: the two must agree
                // with each other too, NaN payloads included)
                let mut want = Cpu::new(0x0200_0000);
                want.regs = cpu.regs;
                want.exec_fast(&mut bus, fast, 0x0200_0004);
                want.pc = 0x0200_0004;
                // SAFETY: `f` is the module just installed, built for NoBus
                let k = unsafe { run::<NoBus>(f, 0, &mut cpu, &mut bus, 0, 1 << 20, false) }.0;
                let r = (d & 15) as usize;
                if k != 1 || cpu.regs != want.regs || cpu.pc != want.pc {
                    fail(op, d, a, b, x, y, format!("ran {k}, r{r} {:08x}, the executor {:08x}", cpu.regs[r], want.regs[r]));
                    continue;
                }
                if (d, a, b) != (0, 1, 2) {
                    continue;
                }
                let mut want2 = Cpu::new(0x0200_0000);
                want2.regs = init;
                let ran = want2.run_fast(&mut bus, 1).ok().map(|r| r.0);
                if ran != Some(1) || want2.regs != want.regs || want2.pc != want.pc {
                    fail(op, d, a, b, x, y, format!("the interpreter ran {ran:?}, r{r} {:08x} at pc {:08x}, the executor {:08x}", want2.regs[r], want2.pc, want.regs[r]));
                }
            }
        }
    }
    fails
}

/// The self-tests' RAM: 64 bytes at `Probe::RAM` with a code flag per word, and a count of the
/// writes to flagged words (`Bus::code_writes`); 8 bytes of XIP at `Probe::XIP`. Every read
/// through the bus gives `0xbb` bytes and no write through it lands, so a test tells an inline
/// access from one that took the bus.
struct Probe { ram: [u8; 64], xip: [u8; 8], code: [u8; 17], writes: u64, stores: u32 }
impl Probe {
    const RAM: u32 = 0x0100_0000;
    const XIP: u32 = 0x0300_0000;
    fn new() -> Self { Probe { ram: [0x11; 64], xip: [0x22; 8], code: [0; 17], writes: 0, stores: 0 } }
    fn wrote(&mut self, a: u32) {
        self.stores += 1;
        if self.code.get((a.wrapping_sub(Self::RAM) >> 2) as usize).is_some_and(|&f| f != 0) {
            self.writes += 1;
        }
    }
    /// (the inline windows: the first `len` bytes of the RAM, the first `xip` of the XIP; a
    /// test may take the flags away: `JitMem::ram_code` null)
    fn mem(&mut self, len: u32, xip: u32) -> JitMem {
        JitMem { ram: self.ram.as_mut_ptr(), ram_base: Self::RAM, ram_len: len, ram_code: self.code.as_ptr(), xip: self.xip.as_ptr(), xip_base: Self::XIP, xip_len: xip }
    }
}
impl Bus for Probe {
    fn read8(&mut self, _: u32) -> u8 { 0xbb }
    fn read16(&mut self, _: u32) -> u16 { 0xbbbb }
    fn read32(&mut self, _: u32) -> u32 { 0xbbbb_bbbb }
    fn write8(&mut self, a: u32, _: u8) { self.wrote(a) }
    fn write16(&mut self, a: u32, _: u16) { self.wrote(a) }
    fn write32(&mut self, a: u32, _: u32) { self.wrote(a) }
    fn tick_room(&self) -> u64 { 1 << 40 }
    fn next_tick_due(&self) -> bool { false }
    fn code_writes(&self) -> Option<u64> { Some(self.writes) }
}

/// Where compiled code leaves, in the engine at hand (`int_selftest` adds its count): a store
/// through the executor's helper to a word of RAM code ends the run after its instruction, as
/// one through `h_write` does, and to any other word does not; a return to a pc that is no
/// block's goes back to Rust (to 1 too: no free slot of the jump table holds its own pc), to a
/// block of the region goes on there; a load or store at the base of an inline window shorter
/// than it takes the bus, of one just long enough is made in place. The mismatches, described
/// in `SELFTEST_DETAIL`. And a rep loop's flags from lap to lap.
#[allow(static_mut_refs)]
fn exits_selftest() -> u32 {
    let mut fails = 0u32;
    let mut check = |ok: bool, what: String| {
        if !ok {
            fails += 1;
            unsafe { SELFTEST_DETAIL += &format!("{what}\n"); }
        }
    };
    let bop = |fast| crate::BOp { fast, len: 2, careful: false, pair_head: false, glue: false, flags: false };
    let build = |blocks: &[(usize, u32, Vec<crate::BOp>)], mem: &JitMem| {
        let m = compile::<Probe>(blocks, &[], mem, false, false);
        let [r, w, o] = helpers::<Probe>(false);
        // SAFETY: a plain byte slice; the host copies it before returning
        unsafe { fm1_jit_compile(m.as_ptr(), m.len(), r, w, o) }
    };
    const PC: u32 = 0x0200_0000;
    // `w[r2 ++= r3] = r1` (the executor's: no code of its own here), then `r4 = 99`
    for flagged in [false, true] {
        let mut bus = Probe::new();
        bus.code[2] = flagged as u8;
        let mem = bus.mem(64, 0);
        let f = build(&[(0, PC, vec![bop(Fast::StPostR { s: 1, b: 2, i: 3, w: 4 }), bop(Fast::MovI { d: 4, v: 99 })])], &mem);
        let mut cpu = Cpu::new(PC);
        (cpu.regs[1], cpu.regs[2], cpu.regs[3]) = (0x1234, Probe::RAM + 8, 4);
        // SAFETY: `f` is the module just installed (0: the host could not), built for Probe
        let k = if f == 0 { 0 } else { unsafe { run::<Probe>(f, 0, &mut cpu, &mut bus, 0, 1 << 20, false) }.0 };
        let want = if flagged { (1, PC + 2, 0) } else { (2, PC + 4, 99) };
        check((k, cpu.pc, cpu.regs[4]) == want && cpu.regs[2] == Probe::RAM + 12 && bus.stores == 1,
            format!("a helper's store to a {} word: ran {k} to pc {:08x}, r4 {}, {} stores", if flagged { "code" } else { "data" }, cpu.pc, cpu.regs[4], bus.stores));
    }
    // `rts` at PC + 2, `r4 = 99` at PC + 4 (the table's slots 1 and 2 of 8: slot 0, where pc 0
    // and 1 are looked up, is free)
    for size in [8usize, 64, 4096] {
        check((0..size).all(|h| ((jump_free(h) >> 1) as usize & (size - 1)) != h), format!("a free slot of {size} holds a pc of its own"));
    }
    let mut bus = Probe::new();
    let mem = bus.mem(64, 0);
    let f = build(&[(0, PC + 2, vec![bop(Fast::Rts)]), (1, PC + 4, vec![bop(Fast::MovI { d: 4, v: 99 })])], &mem);
    for (rets, want) in [(1, (1, 1, 0)), (0, (1, 0, 0)), (2, (1, 2, 0)), (PC, (1, PC, 0)), (PC + 4, (2, PC + 6, 99))] {
        let mut cpu = Cpu::new(PC + 2);
        cpu.rets = rets;
        // SAFETY: as above
        let k = if f == 0 { 0 } else { unsafe { run::<Probe>(f, 0, &mut cpu, &mut bus, 0, 1 << 20, false) }.0 };
        check((k, cpu.pc, cpu.regs[4]) == want, format!("a return to {rets:08x}: ran {k} to pc {:08x}, r4 {}", cpu.pc, cpu.regs[4]));
    }
    // `r0 = [r2]`, `r0 = [r3]`, `[r2] = r1`: r2 the RAM's base, r3 the XIP's, the windows one
    // byte short of the access, then just long enough
    for w in [1u8, 2, 4] {
        let all = u32::MAX >> (32 - 8 * w as u32);
        for (len, inline, flags) in [(w as u32 - 1, false, true), (w as u32, true, true), (w as u32, true, false)] {
            let mut bus = Probe::new();
            let mut mem = bus.mem(len, len);
            if !flags {
                mem.ram_code = std::ptr::null();
            }
            let ops = [Fast::Ld { d: 0, b: Base::Reg(2), off: 0, w, signed: false }, Fast::Ld { d: 0, b: Base::Reg(3), off: 0, w, signed: false },
                Fast::St { s: 1, b: Base::Reg(2), off: 0, w }];
            let mut got = [0u32; 3];
            for (fast, g) in ops.into_iter().zip(&mut got) {
                let f = build(&[(0, PC, vec![bop(fast)])], &mem);
                let mut cpu = Cpu::new(PC);
                (cpu.regs[1], cpu.regs[2], cpu.regs[3]) = (0x4433_2211, Probe::RAM, Probe::XIP);
                // SAFETY: as above
                let k = if f == 0 { 0 } else { unsafe { run::<Probe>(f, 0, &mut cpu, &mut bus, 0, 1 << 20, false) }.0 };
                check(k == 1, format!("{fast:?} with windows of {len}: ran {k}"));
                *g = cpu.regs[0];
            }
            let stored = u32::from_le_bytes([bus.ram[0], bus.ram[1], bus.ram[2], bus.ram[3]]);
            let want = if inline { (all & 0x1111_1111, all & 0x2222_2222, (0x1111_1111 & !all) | (0x4433_2211 & all), 0) } else { (all & 0xbbbb_bbbb, all & 0xbbbb_bbbb, 0x1111_1111, 1) };
            check((got[0], got[1], stored, bus.stores) == want,
                format!("windows of {len}, {w} wide: loads {:08x} {:08x}, RAM {stored:08x} after {} stores through the bus", got[0], got[1], bus.stores));
        }
    }
    // a rep loop compiled whole whose carry add takes the carry of its last lap's last op
    // (`rep_body`): `r0 = r2 + r0 + c`, then the add, against the executor lap by lap
    let carry = Fast::AddC { d: 0, a: 2, b: 0, sub: false };
    for last in [Fast::Alu2 { d: 3, b: 3, op: Op::Add }, Fast::Alu2I { d: 3, v: 0x7000_0000, op: Op::Sub }, Fast::ShlI { d: 3, s: 3, n: 1 }] {
        let mut bus = Probe::new();
        let mem = bus.mem(64, 0);
        let body = crate::rep_body(&[bop(carry), bop(last)], &[]).expect("no swapped pair");
        let m = compile_rep::<Probe>(&body, &[], PC, &mem, false);
        let [r, w, o] = helpers::<Probe>(false);
        // SAFETY: a plain byte slice; the host copies it before returning
        let f = unsafe { fm1_jit_compile(m.as_ptr(), m.len(), r, w, o) };
        let mut cpu = Cpu::new(PC);
        (cpu.regs[2], cpu.regs[3]) = (0x9000_0001, 0xb6d5_a5a5);
        let mut want = cpu.regs;
        {
            let mut by_op = Cpu::new(PC);
            by_op.regs = want;
            for _ in 0..20 {
                by_op.exec_fast(&mut bus, carry, PC + 2);
                by_op.exec_fast(&mut bus, last, PC + 4);
            }
            want = by_op.regs;
        }
        (cpu.rep_start, cpu.rep_end, cpu.rep_reg, cpu.rep_count) = (PC, PC + 4, None, 20);
        // SAFETY: as above
        let k = if f == 0 { 0 } else { unsafe { run::<Probe>(f, 0, &mut cpu, &mut bus, 0, 1 << 20, false) }.0 };
        check((k, cpu.pc, cpu.rep_end) == (40, PC + 4, 0) && cpu.regs == want,
            format!("20 laps of a carry add and {last:?}: ran {k} to pc {:08x}, r0 {:08x}, the executor {:08x}", cpu.pc, cpu.regs[0], want[0]));
    }
    fails
}

/// The pc a free slot `h` of a region's jump table holds: one of another slot (h ^ 1), so no
/// pc looked up there matches it, as `jit::itab_empty`'s. (A pc no block starts at, such as 1,
/// still matches a guest that jumps there, through a trashed rets or a null pointer's field:
/// it went on in the region's code instead of back to Rust.)
fn jump_free(h: usize) -> u32 {
    ((h as u32) ^ 1) << 1
}

/// A region's blocks as a table for `Gen::jump_local`: the smallest power-of-two size (at least
/// twice the blocks) where (pc >> 1) & mask sets them all apart. Free slots hold `jump_free`'s
/// pc. Lives as long as the program (as the regions' code does).
fn jump_table(blocks: &[(usize, u32, Vec<crate::BOp>)]) -> Option<(u32, u32)> {
    let mut size = (2 * blocks.len()).next_power_of_two().max(8);
    while size <= 4096 {
        let mask = size as u32 - 1;
        let mut t: Vec<u32> = (0..size).flat_map(|h| [jump_free(h), 0]).collect();
        let fits = blocks.iter().enumerate().all(|(k, b)| {
            let h = ((b.1 >> 1) & mask) as usize;
            let free = t[2 * h] == jump_free(h);
            t[2 * h] = b.1;
            t[2 * h + 1] = k as u32;
            free
        });
        if fits {
            let t: &'static [u32] = Box::leak(t.into_boxed_slice());
            return Some((t.as_ptr() as usize as u32, mask));
        }
        size *= 2;
    }
    None
}

/// The whole module around one function body.
fn module(body: &[u8]) -> Vec<u8> {
    let mut m = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
    let section = |m: &mut Vec<u8>, id: u8, content: &[u8]| {
        m.push(id);
        uleb(m, content.len() as u64);
        m.extend_from_slice(content);
    };
    let name = |v: &mut Vec<u8>, s: &str| {
        uleb(v, s.len() as u64);
        v.extend_from_slice(s.as_bytes());
    };
    // types: run(i32 x4) -> i32; read(i32 x4) -> i32; write(i32 x5); op(i32 x4) -> i64
    let types: [(&[u8], &[u8]); 4] = [(&[T_I32; 4], &[T_I32]), (&[T_I32; 4], &[T_I32]), (&[T_I32; 5], &[]), (&[T_I32; 4], &[T_I64])];
    let mut t = Vec::new();
    uleb(&mut t, types.len() as u64);
    for (p, r) in types {
        t.push(0x60);
        uleb(&mut t, p.len() as u64);
        t.extend_from_slice(p);
        uleb(&mut t, r.len() as u64);
        t.extend_from_slice(r);
    }
    section(&mut m, 1, &t);
    // imports: env.memory, and the helpers as functions (not the emulator's table: a module
    // that imports a table of thousands of regions gets a dispatch table of its own in V8,
    // copied at each instantiation and updated at each grow and set: with 7500 regions, 40%
    // of Bubba Machine's time and 4 GB of heap in a minute)
    let mut im = Vec::new();
    uleb(&mut im, 4);
    name(&mut im, "env");
    name(&mut im, "memory");
    im.extend_from_slice(&[0x02, 0x00, 0x00]);
    for (n, ty) in [("h_read", TY_READ), ("h_write", TY_WRITE), ("h_op", TY_OP)] {
        name(&mut im, "env");
        name(&mut im, n);
        im.extend_from_slice(&[0x00, ty as u8]);
    }
    section(&mut m, 2, &im);
    section(&mut m, 3, &[1, TY_RUN as u8]);
    let mut ex = Vec::new();
    uleb(&mut ex, 1);
    name(&mut ex, "run");
    ex.extend_from_slice(&[0x00, F_RUN as u8]);
    section(&mut m, 7, &ex);
    // code: locals a, b, addr, val, off, done, cur (i32), the op result (i64), fa, fb (f32),
    // the probe points' stop, the 16 guest registers and sp, brk (i32)
    let mut f = Vec::new();
    f.extend_from_slice(&[4, 7, T_I32, 1, T_I64, 2, T_F32, 19, T_I32]);
    f.extend_from_slice(body);
    let mut code = Vec::new();
    uleb(&mut code, 1);
    uleb(&mut code, f.len() as u64);
    code.extend_from_slice(&f);
    section(&mut m, 10, &code);
    m
}
