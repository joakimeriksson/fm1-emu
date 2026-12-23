//! Native JIT for the blocks of micro-ops `Cpu::run_fast` interprets (after esp32sim's
//! xtensa-lx7 JIT): AArch64 code (here), x86-64 code (jit/x64.rs: the same plan, though not op for op, see its head). A compiled block is the block's plain prefix (up to the first op that needs
//! the careful path) as native code, with the interpreter as the oracle: the two must leave
//! bit-identical machine state.
//!
//! Timing is kept exact the same way the interpreter does it. A block runs as native code only
//! when no tick inside it can be due (`Bus::tick_room`). Before any access that leaves the
//! inline RAM / XIP fast paths, the helper brings the clock to that instruction's tick; after
//! it, if the next tick would be due (a peripheral write, an idle skip), the block exits right
//! after the instruction, where the interpreter would have stopped as well.
//!
//! Blocks chain: an exit to a fixed pc jumps through a slot straight into the next block's
//! compiled body once that block is compiled (Rust fills the slot the first time the exit
//! returns there). An exit to a computed pc (a return, `call R` / `goto R`, a table jump, a pop
//! into pc) looks the pc up in a direct-mapped table of compiled bodies (`Jit::itab`) and jumps
//! there when it is found (a body goes in when it compiles, and again when an exit to it came
//! back to Rust after another took its entry). Every body first checks that its instructions still fit the call's
//! tick limit, so the chain never runs past a due tick; the helpers sync the clock with the
//! running instruction count, so timing stays exact across the chain.
//!
//! AArch64 register plan (AAPCS64 callee-saved, so helpers may be called freely):
//!   x19 = &Cpu, x20 = &Ctx, x21 = RAM host base, x22 = XIP host base,
//!   w23 / w24 = values kept across a helper call within one instruction, x25 = code flags,
//!   w26 = instructions done in this call before the current block, w27 = the limit
//!   (instructions this call may run). Guest registers, sp and rets stay in the Cpu struct;
//!   pc is stored at exit.

#[cfg(target_arch = "aarch64")]
use crate::jit_a64::{Asm, Cond as AC, Label, Reg, SP, ZR};
#[cfg(target_arch = "aarch64")]
use crate::{Base, Cond, Op, RmwOp};
use crate::{Bus, Cpu, Fast};
#[cfg(not(windows))]
use std::ffi::c_int;
use std::ffi::c_void;

#[cfg(target_arch = "x86_64")]
mod x64;
#[cfg(target_arch = "x86_64")]
use x64::compile;

/// Host view of the guest memory the inline paths read and write directly (`Bus::jit_mem`).
/// What a bus that gives one promises a Cpu that compiles code on it, for as long as the two
/// run together: `ram` is `ram_len` bytes to read and write and `xip` `xip_len` bytes to read
/// (a length of 0: no such window, its pointer is never used), neither moving nor going while a
/// call of `Cpu::run_fast` lasts; `ram_code`, unless null, a byte for each 4 bytes of RAM (a
/// store reads the one of the word it starts in; null only on a bus whose `code_writes` is
/// None: with no flags every store is inline and none is counted, and the wasm regions take
/// the count alone as proof that their RAM code is unchanged); the bases and lengths the same in every
/// answer (compiled code holds them as constants). Compiled code reads and writes those bytes
/// itself, between the bus's own accesses, never during one.
/// (The wasm JIT holds the pointers as constants too, jit_wasm.rs: there they never change.)
#[derive(Clone, Copy, Debug)]
pub struct JitMem {
    pub ram: *mut u8,
    pub ram_base: u32,
    pub ram_len: u32,
    /// RAM code-word flags: stores to watched words must pass through the bus.
    pub ram_code: *const u8,
    pub xip: *const u8,
    pub xip_base: u32,
    pub xip_len: u32,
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
    /// `Bus::irq_pending` as last seen: 0 no, 1 yes, 2 not known (at entry, and after any
    /// helper: only the bus changes it). A swapped pair stops after itself while one is pending,
    /// as the careful path does after a pair (`h_pair`). (After brk: one 64-bit load sees both.)
    irq: u32,
    /// the chain slot of the exit taken back to Rust (null: not a chainable exit)
    slot: *mut u64,
    /// the bus's count of code-word writes at entry, as RAM guards compare it (`RamGuard::ver`;
    /// u64::MAX - 1: the bus keeps none). It stays the count while compiled code runs: a write
    /// to a code word sets brk, and the code leaves right after that instruction.
    ver: u64,
    /// it left after a swapped pair with an interrupt pending: `run_fast` stops there too
    stop: u32,
    /// inside a then-part or rep loop: a pair does not stop for an interrupt (`h_pair`)
    inside: u32,
    /// it left inside an if-else block's then-part: its (end, else part's end, start), for
    /// `Cpu::pred_skips` (0: not)
    pred: [u32; 3],
    code_version: Option<u64>,
}
const OFF_BRK: u32 = 24;
const OFF_SLOT: u32 = 32;
const OFF_VER: u32 = 40;
const OFF_PRED: u32 = 56;
const _: () = assert!(std::mem::offset_of!(Ctx, pred) == OFF_PRED as usize);
const _: () = assert!(std::mem::offset_of!(Ctx, ver) == OFF_VER as usize);
const _: () = assert!(std::mem::offset_of!(Ctx, brk) == OFF_BRK as usize);
const _: () = assert!(std::mem::offset_of!(Ctx, irq) == OFF_BRK as usize + 4);
const _: () = assert!(std::mem::offset_of!(Ctx, slot) == OFF_SLOT as usize);

// ------------------------------------------------------------------ executable memory
// macOS (Apple silicon): a MAP_JIT mapping, writable or executable per thread, toggled around a
// write. Linux and Android (the same kernel interface): a plain read-write-execute mapping (a
// hardened kernel that refuses one, SELinux's execmem, leaves the interpreter running: `new`
// gives None). That gives up W^X there: a stray write into the code cache would be executable
// (an mprotect toggle around each write would keep it, at a system call per compiled block).
// Both flush the instruction cache for what was written on AArch64. (Code is only appended, so a
// missing flush would seldom show: the tests cannot prove it. Tested on Apple silicon's cores and
// a Tensor G2's (Cortex-X1, A78, A55), which need the instruction side, CTR_EL0.DIC = 0, but not
// the data side, IDC = 1; older Cortex-A cores such as a Raspberry Pi 4's need both.) x86-64
// keeps instruction fetch coherent with stores itself: nothing to flush. Windows: VirtualAlloc's
// read-write-execute pages (after luginf's fork, issue #3), W^X given up as on Linux.
#[cfg(not(windows))]
extern "C" {
    fn mmap(addr: *mut c_void, len: usize, prot: c_int, flags: c_int, fd: c_int, off: i64) -> *mut c_void;
    fn munmap(addr: *mut c_void, len: usize) -> c_int;
}
#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn VirtualAlloc(addr: *mut c_void, len: usize, alloc_type: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(addr: *mut c_void, len: usize, free_type: u32) -> i32;
}
#[cfg(windows)]
const MEM_COMMIT_RESERVE: u32 = 0x1000 | 0x2000;
#[cfg(windows)]
const MEM_RELEASE: u32 = 0x8000;
#[cfg(windows)]
const PAGE_EXECUTE_READWRITE: u32 = 0x40;
#[cfg(target_os = "macos")]
extern "C" {
    fn pthread_jit_write_protect_np(enabled: c_int);
    fn sys_icache_invalidate(start: *mut c_void, len: usize);
}
#[cfg(target_os = "macos")]
const MAP_FLAGS: c_int = 0x0002 | 0x1000 | 0x0800; // PRIVATE | ANON | JIT
#[cfg(any(target_os = "linux", target_os = "android"))]
const MAP_FLAGS: c_int = 0x02 | 0x20; // PRIVATE | ANONYMOUS

/// Make freshly written code visible to instruction fetch (what `__clear_cache` does on
/// AArch64): clean the data cache lines to the point of unification, invalidate the instruction
/// cache lines, then synchronise. Line sizes from CTR_EL0.
#[cfg(all(any(target_os = "linux", target_os = "android"), target_arch = "aarch64"))]
unsafe fn flush_icache(start: *const u8, len: usize) {
    let ctr: u64;
    core::arch::asm!("mrs {}, ctr_el0", out(reg) ctr, options(nomem, nostack));
    let dline = 4usize << ((ctr >> 16) & 0xf);
    let iline = 4usize << (ctr & 0xf);
    let (a, end) = (start as usize, start as usize + len);
    let mut p = a & !(dline - 1);
    while p < end {
        core::arch::asm!("dc cvau, {}", in(reg) p, options(nostack));
        p += dline;
    }
    core::arch::asm!("dsb ish", options(nostack));
    let mut p = a & !(iline - 1);
    while p < end {
        core::arch::asm!("ic ivau, {}", in(reg) p, options(nostack));
        p += iline;
    }
    core::arch::asm!("dsb ish", "isb", options(nostack));
}

pub struct CodeCache {
    base: *mut u8,
    size: usize,
    used: usize,
}

impl CodeCache {
    pub fn new(size: usize) -> Option<CodeCache> {
        // SAFETY: anonymous mapping chosen by the OS; failure is checked.
        #[cfg(not(windows))]
        let p = unsafe { mmap(std::ptr::null_mut(), size, 7, MAP_FLAGS, -1, 0) };
        // SAFETY: fresh pages chosen by the OS; failure (null) is checked.
        #[cfg(windows)]
        let p = unsafe { VirtualAlloc(std::ptr::null_mut(), size, MEM_COMMIT_RESERVE, PAGE_EXECUTE_READWRITE) };
        if p as isize == -1 || p.is_null() {
            return None;
        }
        Some(CodeCache { base: p as *mut u8, size, used: 0 })
    }

    fn write(&mut self, code: &[u8]) -> Option<*const u8> {
        let bytes = code.len();
        if self.used + bytes > self.size {
            return None;
        }
        // SAFETY: the range is inside the owned mapping; write protection is lifted only around
        // the copy, and the instruction cache is invalidated for exactly that range.
        unsafe {
            let dst = self.base.add(self.used);
            #[cfg(target_os = "macos")]
            {
                pthread_jit_write_protect_np(0);
                std::ptr::copy_nonoverlapping(code.as_ptr(), dst, bytes);
                pthread_jit_write_protect_np(1);
                sys_icache_invalidate(dst as *mut c_void, bytes);
            }
            #[cfg(any(target_os = "linux", target_os = "android"))]
            {
                std::ptr::copy_nonoverlapping(code.as_ptr(), dst, bytes);
                #[cfg(target_arch = "aarch64")]
                flush_icache(dst, bytes);
            }
            #[cfg(windows)]
            std::ptr::copy_nonoverlapping(code.as_ptr(), dst, bytes);
            self.used += bytes;
            Some(dst as *const u8)
        }
    }
}

// The mapping goes with the cache (a Cpu's: a machine made anew for each firmware would keep 64 MB
// of address space, on Windows of commit charge too, per core and boot): whole, as each system
// gives one back (munmap of its range, the MAP_JIT one on macOS as any other; VirtualFree of the
// base with MEM_RELEASE and no length).
impl Drop for CodeCache {
    fn drop(&mut self) {
        // SAFETY: base and size are the mapping `new` made, and no code in it runs or is referred
        // to any more: compiled code is entered only through the Jit that owns this cache.
        unsafe {
            #[cfg(not(windows))]
            munmap(self.base as *mut c_void, self.size);
            #[cfg(windows)]
            VirtualFree(self.base as *mut c_void, 0, MEM_RELEASE);
        }
    }
}

/// JIT state kept in the Cpu.
pub struct Jit {
    cache: CodeCache,
    /// per block: runs counted until hot, then the compiled entry (or a failure)
    state: Vec<Entry>,
    // Boxes keep addresses embedded in generated code stable until cache reset.
    #[allow(clippy::vec_box)]
    guards: Vec<Box<RamGuard>>,
    kept: Kept,
    /// compile helper calls that count themselves (`Cpu::profile` when the JIT was made)
    profile: bool,
    /// computed jumps' targets: pc -> compiled body, direct-mapped by pc (`Gen::ind`); a body
    /// is entered from it as from a chain slot (it checks the limit and its RAM snapshot)
    itab: Box<[ITab]>,
    /// compile the checks for `Cpu::stop_pc` / `stop_io` at each body's entry (`Cpu::stop_checks`)
    pub(crate) stops: bool,
    /// per block that begins a rep loop's body: the loop compiled whole (`rep_entry`)
    reps: std::collections::HashMap<usize, RepLoop>,
}

/// A rep loop's compiled body with its countdown (`Jit::rep_entry`), for the body that ends at `end`.
#[derive(Clone, Copy)]
struct RepLoop {
    end: u32,
    code: RepCode,
}
#[derive(Clone, Copy)]
enum RepCode {
    Cold(u32),
    Code(*const u8),
    No,
}

/// What generated code holds the address of besides its RAM guards, kept as long as the code
/// is: until `Jit::reset`, after which none of the code before it is entered again (its entries,
/// the table and the chains into it are all forgotten or lie in it), or the Jit's end. (Boxes:
/// the addresses stay while the lists grow.)
#[derive(Default)]
#[allow(clippy::vec_box)]
struct Kept {
    /// the op of each call of the executor's helper (`h_op`'s argument)
    ops: Vec<Box<Fast>>,
    /// x86-64: each chain exit's slot (`link`)
    #[cfg(target_arch = "x86_64")]
    slots: Vec<Box<u64>>,
}

impl Kept {
    fn op(&mut self, op: Fast) -> *const Fast {
        self.ops.push(Box::new(op));
        &**self.ops.last().unwrap()
    }
    #[cfg(target_arch = "x86_64")]
    fn slot(&mut self) -> *mut u64 {
        self.slots.push(Box::new(0));
        self.slots.last_mut().unwrap().as_mut()
    }
}

/// An `itab` entry (generated code reads it: pc at 0, body at 8).
#[repr(C)]
#[derive(Clone, Copy)]
struct ITab {
    pc: u32,
    _pad: u32,
    body: u64,
}
const ITAB_BITS: u32 = 14;
const _: () = assert!(std::mem::size_of::<ITab>() == 16);

/// Empty entry i: its tag is a pc of another entry, so no computed target matches it (a tag no
/// instruction starts at, such as all ones, still matches a guest that jumps there: through an
/// erased-flash pointer or a trashed rets, into body 0).
fn itab_empty(i: usize) -> ITab {
    ITab { pc: ((i as u32) ^ 1) << 1, _pad: 0, body: 0 }
}

/// The `itab` entry of pc (generated code computes the same: `Gen::ind`).
fn itab_slot(pc: u32) -> usize {
    ((pc >> 1) & ((1 << ITAB_BITS) - 1)) as usize
}

#[derive(Clone, Copy)]
enum Entry {
    Cold(u32),
    /// the prefix, and the one to run inside a then-part or rep loop (`Prefix::inside_ok`; when
    /// the prefix takes in an if-else block, the ops before it, compiled on their own)
    Code(Prefix, Option<Prefix>),
    No,
}

/// A block's compiled prefix.
#[derive(Clone, Copy)]
pub(crate) struct Prefix {
    /// the function Rust calls (`run`)
    pub code: *const u8,
    /// the chain target
    body: *const u8,
    /// instructions in it (a swapped pair is two)
    pub insns: u32,
    /// the pc after its last instruction
    pub end: u32,
    /// it may run inside a then-part or rep loop (`Cpu::prefix_inside`): no glued pair whose
    /// head may use the bus (compiled code could leave between the two), no if-else block
    inside_ok: bool,
    /// it is its block whole, no then-part in tow: a runner's stretch may run on from it
    /// (`Cpu::stop_pc`)
    pub whole: bool,
}

// SAFETY: the code cache and the compiled entries are owned by one Cpu and only used by the
// thread that runs it; moving the Cpu (with them) to another thread is fine.
unsafe impl Send for Jit {}

impl std::fmt::Debug for Jit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Jit({} bytes, {} blocks)", self.cache.used, self.state.len())
    }
}

/// Runs of a block before it is compiled.
const HOT: u32 = 32;

impl Jit {
    pub fn new(profile: bool) -> Option<Jit> {
        // (the mapping first: a host that refuses it gets None before anything else is made)
        let cache = CodeCache::new(64 << 20)?;
        let itab = (0..1 << ITAB_BITS).map(itab_empty).collect();
        Some(Jit { cache, state: Vec::new(), guards: Vec::new(), kept: Kept::default(), profile, itab, stops: false, reps: Default::default() })
    }

    /// The dispatch result for a block that no longer needs warmup or compilation.
    #[inline]
    pub(crate) fn cached_entry(&self, id: usize, inside: bool) -> Option<Option<Prefix>> {
        match self.state.get(id)? {
            Entry::Code(p, q) => Some(if inside { *q } else { Some(*p) }),
            Entry::No => Some(None),
            Entry::Cold(_) => None,
        }
    }

    #[inline]
    pub(crate) fn lists_pc(&self, pc: u32) -> bool {
        let entry = &self.itab[itab_slot(pc)];
        entry.pc == pc && entry.body != 0
    }

    /// Will `entry` compile block `id` on its next call? (Then `Cpu::then_of` looks for the
    /// then-part of an if-else block that ends it.)
    pub(crate) fn compiles_next(&self, id: usize) -> bool {
        match self.state.get(id) {
            None => HOT <= 1,
            Some(Entry::Cold(c)) => c + 1 >= HOT,
            _ => false,
        }
    }

    /// The compiled code of block `id`, compiling it once it is hot. `swaps`: `Cpu::swaps`, the
    /// pairs of its `Fast::Swap` ops. `then`: the block ends in an if-else block and this is its
    /// then-part (plain ops, `Cpu::then_part`): the prefix may take both in. `table`: a body over
    /// RAM may go in the computed jumps' table (what `Cpu::jit_body_at` asks of a chain target:
    /// the bus counts code writes and compiled stores see the code flags).
    /// `inside`: the prefix to run inside a then-part or rep loop (`Prefix::inside_ok`), if any.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn entry<B: Bus>(&mut self, id: usize, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: Option<&[crate::BOp]>, pc0: u32, mem: &JitMem, table: bool, inside: bool) -> Option<Prefix> {
        if self.state.len() <= id {
            self.state.resize(id + 1, Entry::Cold(0));
        }
        match self.state[id] {
            Entry::Code(p, q) => if inside { q } else { Some(p) },
            Entry::No => None,
            Entry::Cold(c) if c + 1 < HOT => {
                self.state[id] = Entry::Cold(c + 1);
                None
            }
            Entry::Cold(_) => {
                // the plain prefix; a swapped pair joins it unless its second instruction jumps
                let plen = ops
                    .iter()
                    .take_while(|o| match o.fast {
                        Fast::Swap { idx } => !swaps[idx as usize].1.may_jump(),
                        _ => !o.careful,
                    })
                    .count();
                // an if-else block ending it (careful: interpreted, else) with its then-part
                let then = then.filter(|_| plen + 1 == ops.len() && matches!(ops[plen].fast, Fast::IfBlk { has_else: true, .. }) && !ops[plen].pair_head);
                let with_if = then.is_some();
                let plen = plen + with_if as usize;
                let whole = plen == ops.len() && !with_if;
                let e = match self.compile_prefix::<B>(&ops[..plen], swaps, then.unwrap_or(&[]), pc0, mem, table, true, whole) {
                    None => Entry::No,
                    Some(p) if !with_if => Entry::Code(p, Some(p).filter(|p| p.inside_ok)),
                    // (the ops before the if-else block, for runs inside a construct)
                    Some(p) => Entry::Code(p, self.compile_prefix::<B>(&ops[..plen - 1], swaps, &[], pc0, mem, false, false, false).filter(|q| q.inside_ok)),
                };
                self.state[id] = e;
                match e {
                    Entry::Code(p, q) => if inside { q } else { Some(p) },
                    _ => None,
                }
            }
        }
    }

    /// Compile `ops` (and an if-else block's then-part, `then`) starting at pc0. `table`: a body
    /// over RAM may go in the computed jumps' table; `listed`: it goes there at all (the block's
    /// own prefix: a pc has one body there).
    #[allow(clippy::too_many_arguments)]
    fn compile_prefix<B: Bus>(&mut self, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: &[crate::BOp], pc0: u32, mem: &JitMem, table: bool, listed: bool, whole: bool) -> Option<Prefix> {
        if ops.is_empty() {
            return None;
        }
        let itab = self.itab.as_ptr() as u64;
        let stops = self.stops.then_some(whole);
        let (code, body) = compile::<B>(ops, swaps, then, pc0, mem, &mut self.guards, &mut self.kept, self.profile, itab, stops)?;
        let p = self.cache.write(&code)?;
        // SAFETY: body is a byte offset inside the code just written
        let body = unsafe { p.add(body) };
        if listed && (table || (0x0200_0000..0x0400_0000).contains(&pc0)) {
            self.itab[itab_slot(pc0)] = ITab { pc: pc0, _pad: 0, body: body as u64 };
        }
        Some(Prefix {
            code: p,
            body,
            insns: insns(ops) + then.len() as u32,
            end: pc0 + ops.iter().map(|o| o.len as u32).sum::<u32>(),
            inside_ok: !ops.iter().any(|o| (o.glue && !o.fast.quiet()) || (o.careful && !matches!(o.fast, Fast::Swap { .. }))),
            whole,
        })
    }

    /// The rep loop whose body begins at pc0, block `id` (`ops`: the block's), and ends at `end`,
    /// compiled once it is hot: the whole loop, from the body's first instruction, counting down
    /// `Cpu::rep_count` as `finish` does. Only a body that runs straight through: every op plain or
    /// a swapped pair, none a jump, the last ending at `end` exactly.
    pub(crate) fn rep_entry<B: Bus>(&mut self, id: usize, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], pc0: u32, end: u32, mem: &JitMem) -> Option<*const u8> {
        let e = self.reps.entry(id).or_insert(RepLoop { end, code: RepCode::Cold(0) });
        if e.end != end {
            *e = RepLoop { end, code: RepCode::Cold(0) };
        }
        match &mut e.code {
            RepCode::Code(p) => return Some(*p),
            RepCode::No => return None,
            RepCode::Cold(c) => {
                *c += 1;
                if *c < HOT {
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
        let code = if k > 0 && pc == end && !body[k - 1].glue && body.iter().all(plain) {
            crate::rep_body(body, swaps)
                .and_then(|body| compile_rep::<B>(&body, swaps, pc0, mem, &mut self.guards, &mut self.kept, self.profile, self.itab.as_ptr() as u64))
                .and_then(|c| self.cache.write(&c))
        } else {
            None
        };
        self.reps.insert(id, RepLoop { end, code: code.map_or(RepCode::No, RepCode::Code) });
        code
    }

    /// List `body`, compiled at pc, in the computed jumps' table again: a later body on the same
    /// entry took its place, and an exit from compiled code just landed on it (the table is
    /// filled when a body compiles; without this a hot return target, once evicted by a cold
    /// one, went back to Rust for good).
    pub(crate) fn relist(&mut self, pc: u32, body: *const u8) {
        self.itab[itab_slot(pc)] = ITab { pc, _pad: 0, body: body as u64 };
    }

    /// The chain target of block `id`, if it is compiled.
    pub(crate) fn body(&self, id: usize) -> Option<*const u8> {
        match self.state.get(id) {
            Some(Entry::Code(p, _)) => Some(p.body),
            _ => None,
        }
    }

    /// Forget every compiled block (the block table was rebuilt).
    pub fn reset(&mut self) {
        self.state.clear();
        self.cache.used = 0;
        self.guards.clear();
        self.kept = Kept::default();
        self.reps.clear();
        self.itab.iter_mut().enumerate().for_each(|(i, e)| *e = itab_empty(i));
    }
}

/// Link a chain exit (`Ctx::slot`, as `run` returned it) to `body`, the compiled block it leads
/// to: the exit then goes straight in. AArch64: the slot is the exit's own branch instruction,
/// patched into `b body` (the code cache is one 64 MB mapping, within a `b`'s reach); x86-64:
/// a word the exit's code loads and jumps through.
///
/// # Safety
/// `slot` must be a chain exit of code in this JIT's cache (non-null), `body` a compiled body.
pub(crate) unsafe fn link(slot: *mut u64, body: *const u8) {
    #[cfg(target_arch = "aarch64")]
    {
        let site = slot as *mut u32;
        let off = (body as isize - site as isize) / 4;
        assert!((-(1 << 25)..(1 << 25)).contains(&off), "chain target out of a branch's reach");
        let insn = 0x1400_0000u32 | (off as u32) & 0x03ff_ffff;
        #[cfg(target_os = "macos")]
        {
            pthread_jit_write_protect_np(0);
            site.write_volatile(insn);
            pthread_jit_write_protect_np(1);
            sys_icache_invalidate(site as *mut c_void, 4);
        }
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            site.write_volatile(insn);
            flush_icache(site as *const u8, 4);
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "android")))]
        site.write_volatile(insn); // (as CodeCache::write: no flush on the other systems)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        *slot = body as u64;
    }
}

/// Run compiled code: returns the instructions executed, the chain slot of the exit taken (or
/// null), and whether it stopped after a swapped pair with an interrupt pending (where
/// `run_fast` stops too); cpu.pc is set. `inside`: inside a then-part or rep loop (the careful
/// path does not stop after a pair there, so neither does compiled code).
///
/// # Safety
/// `code` must come from `Jit::entry` for this bus type and the memory `mem` describes.
pub(crate) unsafe fn run<B: Bus>(code: *const u8, cpu: &mut Cpu, bus: &mut B, mem: &JitMem, extra: u32, cap: u32, inside: bool) -> (u32, *mut u64, bool) {
    // instructions this call may run: their ticks ((k - 1) + extra) must all fit tick_room
    let limit = (bus.tick_room() + 1).saturating_sub(extra as u64).min(1 << 30).min(cap as u64) as u32;
    let mut ctx = Ctx {
        cpu: cpu as *mut Cpu,
        bus: bus as *mut B as *mut (),
        extra,
        synced: 0,
        brk: 0,
        irq: 2,
        slot: std::ptr::null_mut(),
        ver: bus.code_writes().unwrap_or(u64::MAX - 1),
        stop: 0,
        inside: inside as u32,
        pred: [0; 3],
        code_version: bus.code_writes(),
    };
    let f: CodeFn = unsafe { std::mem::transmute(code) };
    let k = f(cpu as *mut Cpu, &mut ctx, mem.ram, mem.xip, limit, mem.ram_code);
    if ctx.pred[0] != 0 {
        // (as the if-else op put it there)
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
    (k, ctx.slot, ctx.stop != 0)
}

// ------------------------------------------------------------------ helpers called from generated code

// The generated code's calling convention, for its entry and the helpers it calls: the host's C
// one, except on x86-64, where it is System V everywhere (on Windows too, so jit/x64.rs has one
// register plan; Rust saves what Win64 would want kept around the call into it).
#[cfg(target_arch = "x86_64")]
type CodeFn = extern "sysv64" fn(*mut Cpu, *mut Ctx, *mut u8, *const u8, u32, *const u8) -> u32;
#[cfg(not(target_arch = "x86_64"))]
type CodeFn = extern "C" fn(*mut Cpu, *mut Ctx, *mut u8, *const u8, u32, *const u8) -> u32;
macro_rules! code_abi {
    ($(#[$m:meta])* fn $($rest:tt)*) => {
        #[cfg(target_arch = "x86_64")]
        $(#[$m])* extern "sysv64" fn $($rest)*
        #[cfg(not(target_arch = "x86_64"))]
        $(#[$m])* extern "C" fn $($rest)*
    };
}

unsafe fn sync<B: Bus>(ctx: &mut Ctx, bus: &mut B, idx: u32) {
    let need = idx + ctx.extra;
    if need > ctx.synced {
        bus.add_ticks((need - ctx.synced) as u64);
        ctx.synced = need;
    }
}

code_abi! {
fn h_read<B: Bus>(ctx: *mut Ctx, addr: u32, idx: u32, w: u32) -> u32 {
    // SAFETY: ctx is the live context `run` passed in; the bus pointer is the caller's &mut B.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    unsafe { sync(ctx, bus, idx) };
    stop_io(ctx);
    let v = match w {
        1 => bus.read8(addr) as u32,
        2 => bus.read16(addr) as u32,
        _ => bus.read32(addr),
    };
    if bus.next_tick_due() || bus.code_writes() != ctx.code_version {
        ctx.brk = 1;
    }
    ctx.irq = 2;
    v
}
}

code_abi! {
fn h_write<B: Bus>(ctx: *mut Ctx, addr: u32, v: u32, idx: u32, w: u32) {
    // SAFETY: as h_read.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    unsafe { sync(ctx, bus, idx) };
    stop_io(ctx);
    match w {
        1 => bus.write8(addr, v as u8),
        2 => bus.write16(addr, v as u16),
        _ => bus.write32(addr, v),
    }
    if bus.next_tick_due() || bus.code_writes() != ctx.code_version {
        ctx.brk = 1;
    }
    ctx.irq = 2;
}
}

code_abi! {
/// `h_write` of W bytes (the AArch64 code's: its calls pass no more than x0-x3).
#[cfg(target_arch = "aarch64")]
fn h_write_w<B: Bus, const W: u32>(ctx: *mut Ctx, addr: u32, v: u32, idx: u32) {
    h_write::<B>(ctx, addr, v, idx, W)
}
}

// PROF: count the call (`Cpu::jit_helpers`); chosen when compiling, so code compiled without
// profiling pays nothing for it
code_abi! {
/// Any op through the interpreter's own executor: bit 32 = jumped (target in the low word).
fn h_op<B: Bus, const PROF: bool>(ctx: *mut Ctx, op: *const Fast, idx: u32, next_pc: u32) -> u64 {
    // SAFETY: as h_read; `op` points at a Fast the Jit keeps unchanged as long as this code (`Kept`).
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    let cpu = unsafe { &mut *ctx.cpu };
    unsafe { sync(ctx, bus, idx) };
    if cpu.stop_pc != 0 {
        cpu.stop_io = 1;
    }
    if PROF {
        cpu.profile_helper(unsafe { &*op });
    }
    let j = cpu.exec_fast(bus, unsafe { *op }, next_pc);
    if bus.next_tick_due() || bus.code_writes() != ctx.code_version {
        ctx.brk = 1;
    }
    ctx.irq = 2;
    match j {
        Some(t) => (1u64 << 32) | t as u64,
        None => 0,
    }
}
}

code_abi! {
/// `h_op` for a `Fast::quiet` op (`cli`, `R = icfg`): CPU state only, so as for an op compiled
/// inline, no ticks to sync first and nothing due after (it cannot change either).
fn h_op_quiet<const PROF: bool>(ctx: *mut Ctx, op: *const Fast, _idx: u32, _next_pc: u32) -> u64 {
    // SAFETY: as h_op.
    let ctx = unsafe { &mut *ctx };
    let cpu = unsafe { &mut *ctx.cpu };
    if PROF {
        cpu.profile_helper(unsafe { &*op });
    }
    cpu.exec_quiet(unsafe { *op });
    0
}
}

code_abi! {
/// `sti` (`Fast::SetIe { on: true }`): `h_op`'s work for it without the executor's dispatch. It
/// opens the bus's interrupt window, so the ticks are synced first and brk checked after.
/// (PROF: as `h_op`'s. The AArch64 code's: jit/x64.rs has `sti` through `h_op`.)
#[cfg(target_arch = "aarch64")]
fn h_sti<B: Bus, const PROF: bool>(ctx: *mut Ctx, idx: u32) {
    // SAFETY: as h_op.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    let cpu = unsafe { &mut *ctx.cpu };
    unsafe { sync(ctx, bus, idx) };
    if cpu.stop_pc != 0 {
        cpu.stop_io = 1;
    }
    if PROF {
        cpu.profile_helper(&Fast::SetIe { on: true });
    }
    cpu.ie = true;
    bus.irq_window();
    if bus.next_tick_due() || bus.code_writes() != ctx.code_version {
        ctx.brk = 1;
    }
    ctx.irq = 2;
}
}

code_abi! {
/// After a swapped pair whose brk or `Ctx::irq` is set: leave (1) if the next tick is due (or
/// code was written) or an interrupt is pending; the latter also stops `run_fast` there.
fn h_pair<B: Bus>(ctx: *mut Ctx) -> u32 {
    // SAFETY: as h_read.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    if ctx.inside != 0 {
        // (the construct goes on after the pair: interrupts wait)
        ctx.irq = 0;
        return ctx.brk;
    }
    let p = bus.irq_pending();
    ctx.irq = p as u32;
    ctx.stop = p as u32;
    (ctx.brk != 0 || p) as u32
}
}

/// Instructions in a compiled prefix (a swapped pair is two).
fn insns(ops: &[crate::BOp]) -> u32 {
    ops.iter().map(|o| if matches!(o.fast, Fast::Swap { .. }) { 2 } else { 1 }).sum()
}

/// The helper compiled code calls for an op it has no code of its own for: `h_op`, or for a
/// quiet one `h_op_quiet` (the same arguments and result).
fn op_helper<B: Bus>(op: &Fast, profile: bool) -> u64 {
    match (op.quiet(), profile) {
        (true, true) => h_op_quiet::<true> as *const () as u64,
        (true, false) => h_op_quiet::<false> as *const () as u64,
        (false, true) => h_op::<B, true> as *const () as u64,
        (false, false) => h_op::<B, false> as *const () as u64,
    }
}

// Each RAM body owns an immutable snapshot. Even an old incoming chain remains safe
// after its block has been rebuilt: it must validate the code it actually executes.
#[repr(C)]
struct RamGuard {
    /// the bus's count of code-word writes when the snapshot was last found current (u64::MAX:
    /// never, or the bus keeps none): while `Ctx::ver` is the same, compiled code enters
    /// without calling `h_ram_ok` (generated code reads it: offset 0)
    ver: u64,
    pc: u32,
    bytes: Box<[u8]>,
}
const _: () = assert!(std::mem::offset_of!(RamGuard, ver) == 0);

impl RamGuard {
    fn new(pc: u32, bytes: Box<[u8]>) -> RamGuard {
        RamGuard { ver: u64::MAX, pc, bytes }
    }
}

code_abi! {
/// A RAM body's guard when its count is not `Ctx::ver`: is the snapshot what memory holds?
fn h_ram_ok<B: Bus>(ctx: *mut Ctx, guard: *mut RamGuard) -> u32 {
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    let guard = unsafe { &mut *guard };
    let version = bus.code_writes();
    let valid = crate::ram_code(bus, guard.pc)
        .is_some_and(|now| now.len() >= guard.bytes.len() && now[..guard.bytes.len()] == *guard.bytes);
    if valid {
        guard.ver = version.unwrap_or(u64::MAX);
    }
    valid as u32
}
}

// ------------------------------------------------------------------ code generation (AArch64)

// The register plan: the guest's sixteen registers and its sp live in host registers (`HOST`,
// `HSP`) all through compiled code, from the way in (`prologue`) to the way out (`epilogue`), and
// from block to block. Memory (`Cpu`) has them where Rust runs: a helper that reads or sets them
// (`call_cpu`) gets them all written and loaded again, any other (`call`) just the ones the host's
// calling convention lets it change. w0-w3, w9 and w10 are scratch.
#[cfg(target_arch = "aarch64")]
const CPU: Reg = 19;
#[cfg(target_arch = "aarch64")]
const RAM: Reg = 21;
#[cfg(target_arch = "aarch64")]
const FLAGS: Reg = 25;
/// Instructions this call may still run: a block takes all of its own off as it begins.
#[cfg(target_arch = "aarch64")]
const LEFT: Reg = 26;
#[cfg(target_arch = "aarch64")]
const CTX: Reg = 27;
/// Two values kept within an op, across its helper calls too (`call` saves them).
#[cfg(target_arch = "aarch64")]
const KEEP: Reg = 11;
#[cfg(target_arch = "aarch64")]
const KEEP2: Reg = 12;
/// The host register of each guest register (4-8, 13-17 and 30: a call may change them).
#[cfg(target_arch = "aarch64")]
const HOST: [Reg; 16] = [4, 5, 6, 7, 8, 13, 14, 15, 16, 17, 20, 22, 23, 24, 28, 29];
/// The host register of the guest's sp.
#[cfg(target_arch = "aarch64")]
const HSP: Reg = 30;
/// The guest registers a call may change (an even number of them, from r0 up).
#[cfg(target_arch = "aarch64")]
const CALLER: u8 = 10;
#[cfg(target_arch = "aarch64")]
const FRAME: i32 = 112;
/// In the frame: the call's limit; a probe copy's stop, the index of the instruction at the stop
/// pc (`emit_ops`); KEEP and KEEP2 over a call.
#[cfg(target_arch = "aarch64")]
const SLOT_LIMIT: u32 = 96;
#[cfg(target_arch = "aarch64")]
const SLOT_STOPI: u32 = 100;
#[cfg(target_arch = "aarch64")]
const SLOT_KEEP: u32 = 104;

/// What comes after an op that may have used the bus (`Gen::after`): leave at next_pc, `count`
/// instructions of the block done, if the next tick is due or code was written.
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
struct After {
    next_pc: u32,
    count: u32,
    /// instructions left in the block (`Gen::rest`)
    rest: u32,
    /// between a glued pair's two instructions: interrupts wait for the second
    hold: bool,
    /// inside an if-else block's then-part: its skip (te, ee, ts)
    pred: Option<(u32, u32, u32)>,
}

#[cfg(target_arch = "aarch64")]
type Cold<'a> = Box<dyn FnOnce(&mut Gen<'a>)>;

#[cfg(target_arch = "aarch64")]
struct Gen<'a> {
    a: Asm,
    mem: &'a JitMem,
    exit: Label,
    h_read: u64,
    /// (of 1, 2, 4 bytes)
    h_write: [u64; 3],
    h_pair: u64,
    /// `Jit::itab`'s address
    itab: u64,
    kept: &'a mut Kept,
    /// the runner's stop checks are compiled (`Jit::stops`)
    stops: bool,
    /// instructions taken off `LEFT` so far where this code runs: the block's, past its entry
    taken: u32,
    /// the check after the op being emitted, for the op's last access to make on its slow path
    /// only (inline RAM and XIP cannot make it leave); `checked`: it did
    after: Option<After>,
    checked: bool,
    /// code out of the straight line, emitted after it (`Gen::colds`)
    cold: Vec<Cold<'a>>,
    /// emitting a probe copy (`emit_ops`): the block's instructions
    probe_copy: Option<u32>,
}

fn off_reg(r: u8) -> u32 {
    (std::mem::offset_of!(Cpu, regs) + 4 * (r & 15) as usize) as u32
}
fn off_sp() -> u32 {
    std::mem::offset_of!(Cpu, sp) as u32
}
fn off_rets() -> u32 {
    std::mem::offset_of!(Cpu, rets) as u32
}
/// A runner's stop is set (`Cpu::stop_pc`): this access may reach a peripheral.
fn stop_io(ctx: &mut Ctx) {
    // SAFETY: ctx.cpu is the live Cpu `run` was given.
    let cpu = unsafe { &mut *ctx.cpu };
    if cpu.stop_pc != 0 {
        cpu.stop_io = 1;
    }
}
#[cfg(target_arch = "aarch64")]
fn off_ie() -> u32 {
    std::mem::offset_of!(Cpu, ie) as u32
}
fn off_probe(i: u32) -> u32 {
    std::mem::offset_of!(Cpu, probe) as u32 + 4 * i
}
fn off_stop_pc() -> u32 {
    std::mem::offset_of!(Cpu, stop_pc) as u32
}
fn off_stop_io() -> u32 {
    std::mem::offset_of!(Cpu, stop_io) as u32
}
fn off_stop_rest() -> u32 {
    std::mem::offset_of!(Cpu, stop_rest) as u32
}
fn off_hold() -> u32 {
    std::mem::offset_of!(Cpu, hold_irq) as u32
}
#[cfg(target_arch = "aarch64")]
fn off_flags() -> u32 {
    std::mem::offset_of!(Cpu, flags) as u32
}
#[cfg(target_arch = "aarch64")]
fn off_rep_count() -> u32 {
    std::mem::offset_of!(Cpu, rep_count) as u32
}
#[cfg(target_arch = "aarch64")]
fn off_rep_end() -> u32 {
    std::mem::offset_of!(Cpu, rep_end) as u32
}
fn off_pc() -> u32 {
    std::mem::offset_of!(Cpu, pc) as u32
}

#[cfg(target_arch = "aarch64")]
fn acond(c: Cond) -> AC {
    match c {
        Cond::Eq => AC::Eq,
        Cond::Ne => AC::Ne,
        Cond::LtU => AC::Lo,
        Cond::GtU => AC::Hi,
        Cond::LeU => AC::Ls,
        Cond::GeU => AC::Hs,
        Cond::LtS => AC::Lt,
        Cond::GtS => AC::Gt,
        Cond::LeS => AC::Le,
        Cond::GeS => AC::Ge,
        // after fcmp: less N, equal ZC, greater C, unordered CV
        Cond::FEq => AC::Eq,
        Cond::FUne => AC::Ne,
        Cond::FLt => AC::Mi,
        Cond::FUge => AC::Pl,
        Cond::FLe => AC::Ls,
        Cond::FUgt => AC::Hi,
        Cond::FGe => AC::Ge,
        Cond::FUlt => AC::Lt,
        Cond::FGt => AC::Gt,
        Cond::FUle => AC::Le,
    }
}

#[cfg(target_arch = "aarch64")]
impl<'a> Gen<'a> {
    /// flags for a compare of w(x) with w(y): integer, or as two floats
    fn cmp(&mut self, float: bool, x: Reg, y: Reg) {
        if float {
            self.a.fmov_s_w(0, x);
            self.a.fmov_s_w(1, y);
            self.a.fcmp(0, 1);
        } else {
            self.a.cmp(x, y);
        }
    }
    /// w = guest register r
    fn ld_reg(&mut self, w: Reg, r: u8) {
        self.a.mov(w, HOST[r as usize & 15]);
    }
    /// guest register r = w
    fn st_reg(&mut self, w: Reg, r: u8) {
        self.a.mov(HOST[r as usize & 15], w);
    }
    /// Guest registers `from..to` (even numbers) and, with all of them, sp: to memory, or from it.
    /// (x9 clobbered)
    fn regs(&mut self, from: u8, to: u8, store: bool) {
        self.a.add_imm_x(9, CPU, off_reg(0));
        for r in (from as usize..to as usize).step_by(2) {
            if store {
                self.a.stp_w(HOST[r], HOST[r + 1], 9, 4 * r as i32);
            } else {
                self.a.ldp_w(HOST[r], HOST[r + 1], 9, 4 * r as i32);
            }
        }
        if store { self.a.str(HSP, CPU, off_sp()) } else { self.a.ldr(HSP, CPU, off_sp()) }
    }
    /// w = the instructions done by this call and `count` of this block (its entry taken off
    /// `LEFT`, `taken`).
    fn done(&mut self, w: Reg, count: u32) {
        self.a.ldr(w, SP, SLOT_LIMIT);
        self.a.sub(w, w, LEFT);
        self.add_imm(w, w, count.wrapping_sub(self.taken));
    }
    /// Emit `f` out of the straight line, after the block.
    fn cold(&mut self, f: impl FnOnce(&mut Gen<'a>) + 'static) {
        let (taken, probe_copy) = (self.taken, self.probe_copy);
        self.cold.push(Box::new(move |g| {
            (g.taken, g.probe_copy) = (taken, probe_copy);
            f(g)
        }));
    }
    /// The code out of line so far (which may add more).
    fn colds(&mut self) {
        while !self.cold.is_empty() {
            for f in std::mem::take(&mut self.cold) {
                f(self);
            }
        }
    }
    /// Take the block's `n` instructions off `LEFT`; back to Rust at pc before any of it when
    /// they do not all fit.
    fn take(&mut self, n: u32, pc: u32) {
        let over = self.a.label();
        self.a.subs_imm(LEFT, LEFT, n);
        self.a.b_cond(AC::Lo, over);
        self.taken = n;
        self.cold(move |g| {
            g.a.bind(over);
            g.exit_imm(pc, 0);
        });
    }
    /// w(dst) = w(src) + imm (any 32-bit immediate)
    fn add_imm(&mut self, dst: Reg, src: Reg, imm: u32) {
        if imm == 0 {
            if dst != src {
                self.a.mov(dst, src);
            }
        } else if imm < 4096 {
            self.a.add_imm(dst, src, imm);
        } else if imm.wrapping_neg() < 4096 {
            self.a.sub_imm(dst, src, imm.wrapping_neg());
        } else {
            self.a.mov32(9, imm);
            self.a.add(dst, src, 9);
        }
    }
    /// w(d) = op(w(x), w(y)); (w2, w3 clobbered: x and y may be any other)
    fn alu3(&mut self, op: Op, d: Reg, x: Reg, y: Reg) {
        let a = &mut self.a;
        match op {
            Op::Add => a.add(d, x, y),
            Op::Sub => a.sub(d, x, y),
            Op::RSub => a.sub(d, y, x),
            Op::And => a.and(d, x, y),
            Op::AndNot => a.bic(d, x, y),
            Op::Or => a.orr(d, x, y),
            Op::Xor => a.eor(d, x, y),
            Op::Mul => a.mul(d, x, y),
            // the count is y's low 8 bits, and 32 and up shift everything out (`shift32`);
            // lslv/lsrv/asrv take it mod 32, so a larger count gives 0, or for >>> shifts by 31
            Op::Shl | Op::Shr => {
                a.and_mask(2, y, 8, 0);
                if matches!(op, Op::Shl) { a.lslv(3, x, 2) } else { a.lsrv(3, x, 2) }
                a.cmp_imm(2, 31);
                a.csel(d, 3, ZR, AC::Ls);
            }
            Op::Sar => {
                a.and_mask(2, y, 8, 0);
                a.movz(3, 31, 0);
                a.cmp_imm(2, 31);
                a.csel(2, 2, 3, AC::Ls);
                a.asrv(d, x, 2);
            }
        }
    }
    /// w(d) = op(w(x), v) (w1-w3 clobbered)
    fn alu_imm(&mut self, op: Op, d: Reg, x: Reg, v: u32) {
        let n = v & 0xff;
        match op {
            Op::Add => self.add_imm(d, x, v),
            Op::Sub => self.add_imm(d, x, v.wrapping_neg()),
            Op::Shl | Op::Shr if n > 31 => self.a.movz(d, 0, 0),
            Op::Shl => self.a.lsl_imm(d, x, n),
            Op::Shr => self.a.lsr_imm(d, x, n),
            Op::Sar => self.a.asr_imm(d, x, n.min(31)),
            Op::And if v != 0 && v != u32::MAX && (v >> v.trailing_zeros()).wrapping_add(1).is_power_of_two() =>
                self.a.and_mask(d, x, v.count_ones(), v.trailing_zeros()),
            _ => {
                self.a.mov32(1, v);
                self.alu3(op, d, x, 1);
            }
        }
    }
    /// flags for a compare of w(x) with v (w1 clobbered)
    fn cmp_imm(&mut self, x: Reg, v: u32) {
        if v < 4096 {
            self.a.cmp_imm(x, v);
        } else {
            self.a.mov32(1, v);
            self.a.cmp(x, 1);
        }
    }
    /// An A4/BitBr right-hand side: rk 0 register, 1 immediate, 2 `1 << reg`; the register it is
    /// in (a guest register's own, or w1)
    fn rhs(&mut self, rk: u8, rv: u32) -> Reg {
        match rk {
            0 => return HOST[rv as usize & 15],
            1 => self.a.mov32(1, rv),
            _ => {
                self.a.movz(1, 1, 0);
                self.a.lslv(1, 1, HOST[rv as usize & 15]);
            }
        }
        1
    }
    /// Call a helper that leaves the guest's registers alone (the host's convention lets it change
    /// some of their host registers, and KEEP and KEEP2). Its arguments are in x0-x3.
    fn call(&mut self, f: u64) {
        self.call_with(f, CALLER, CALLER);
    }
    /// Call a helper that may read or set any guest register: all of them in memory.
    fn call_cpu(&mut self, f: u64) {
        self.call_with(f, 16, 16);
    }
    fn call_with(&mut self, f: u64, save: u8, load: u8) {
        self.a.str(KEEP, SP, SLOT_KEEP);
        self.a.str(KEEP2, SP, SLOT_KEEP + 4);
        self.regs(0, save, true);
        self.a.ldr_lit_x(9, f);
        self.a.blr(9);
        self.regs(0, load, false);
        self.a.ldr(KEEP, SP, SLOT_KEEP);
        self.a.ldr(KEEP2, SP, SLOT_KEEP + 4);
    }
    /// The guest's flags = the host's, just set.
    fn save_flags(&mut self) {
        self.a.mrs_nzcv(9);
        self.a.lsr_imm(9, 9, 28);
        self.a.str(9, CPU, off_flags());
    }
    /// Entry from Rust (`run`); chained blocks enter past it.
    fn prologue(&mut self) {
        self.a.stp_pre(29, 30, SP, -FRAME);
        self.a.stp(CPU, 20, SP, 16);
        self.a.stp(RAM, 22, SP, 32);
        self.a.stp(23, 24, SP, 48);
        self.a.stp(FLAGS, LEFT, SP, 64);
        self.a.stp(CTX, 28, SP, 80);
        self.a.mov_x(CPU, 0);
        self.a.mov_x(CTX, 1);
        self.a.mov_x(RAM, 2);
        self.a.mov(LEFT, 4);
        self.a.str(4, SP, SLOT_LIMIT);
        self.a.mov_x(FLAGS, 5);
        self.regs(0, 16, false);
    }
    /// The way back to Rust from every exit (w0 = the instructions done).
    fn epilogue(&mut self) {
        self.a.bind(self.exit);
        self.regs(0, 16, true);
        self.a.ldp(CTX, 28, SP, 80);
        self.a.ldp(FLAGS, LEFT, SP, 64);
        self.a.ldp(23, 24, SP, 48);
        self.a.ldp(RAM, 22, SP, 32);
        self.a.ldp(CPU, 20, SP, 16);
        self.a.ldp_post(29, 30, SP, FRAME);
        self.a.ret();
    }
    /// Leave with pc = imm, `count` instructions of this block done.
    fn exit_imm(&mut self, pc: u32, count: u32) {
        self.a.mov32(9, pc);
        self.a.str(9, CPU, off_pc());
        self.done(0, count);
        self.a.b(self.exit);
    }
    /// `LEFT` as `count` instructions of this block leave it (it began by taking them all).
    fn settle(&mut self, count: u32) {
        if count != self.taken {
            self.add_imm(LEFT, LEFT, self.taken.wrapping_sub(count));
        }
    }
    /// Continue at a fixed pc: straight into its compiled body when the slot holds one,
    /// else back to Rust, which fills the slot once that block is compiled.
    /// (AArch64: the "slot" is the branch itself, `b` to the exit code out of line until
    /// `link` patches it into `b body`: one direct branch instead of a slot load and a branch
    /// through a register, on every block's way out)
    fn chain(&mut self, pc: u32, count: u32) {
        let (site, back) = (self.a.label(), self.a.label());
        self.settle(count);
        self.a.bind(site);
        self.a.b(back);
        self.cold(move |g| {
            g.a.bind(back);
            g.a.adr(10, site);
            g.a.str_x(10, CTX, OFF_SLOT);
            g.taken = 0;
            g.exit_imm(pc, 0);
        });
    }
    /// Continue at pc = w(reg), a computed target: straight into its compiled body when the
    /// table holds one for that pc, else back to Rust.
    fn ind(&mut self, reg: Reg, count: u32) {
        self.ind_brk(reg, count, false);
    }
    /// `ind` after an instruction that may have used the bus (`brk`): first leave if the next
    /// tick is due (or a code word was written), as `check_brk` does.
    fn ind_brk(&mut self, reg: Reg, count: u32, brk: bool) {
        let back = self.a.label();
        if reg != 0 {
            self.a.mov(0, reg);
        }
        self.settle(count);
        if brk {
            self.a.ldr(9, CTX, OFF_BRK);
            self.a.cbnz(9, back);
        }
        self.a.ubfx(10, 0, 1, ITAB_BITS);
        self.a.ldr_lit_x(2, self.itab);
        self.a.add_x_lsl(2, 2, 10, 4);
        self.a.ldp(3, 9, 2, 0);
        self.a.cmp(3, 0);
        self.a.b_cond(AC::Ne, back);
        self.a.br(9);
        self.cold(move |g| {
            g.a.bind(back);
            g.a.str(0, CPU, off_pc());
            g.taken = 0;
            g.done(0, 0);
            g.a.b(g.exit);
        });
    }

    /// Where an inline access to the guest's RAM goes: w3 = its offset, or on to `miss`. With the
    /// RAM a power of two long and at a multiple of that (the FM-1's: 1 MiB at 0x01c00000), one
    /// test finds the address inside and aligned (w: 2 or 4 not aligned: the bus knows).
    fn ram_offset(&mut self, addr: Reg, w: u8, store: bool, miss: Label) {
        let (base, len) = (self.mem.ram_base, self.mem.ram_len);
        if len.is_power_of_two() && len >= 4096 && base.is_multiple_of(len) && base != 0 && (base >> base.trailing_zeros()).wrapping_add(1).is_power_of_two() {
            self.a.eor_mask(3, addr, base.count_ones(), base.trailing_zeros());
            self.a.tst_mask_wrapped(3, len.trailing_zeros(), (w as u32).trailing_zeros());
            self.a.b_cond(AC::Ne, miss);
            return;
        }
        if store && w == 2 {
            // an odd halfword goes the Soc's merging way
            self.a.tst_mask(addr, 1, 0);
            self.a.b_cond(AC::Ne, miss);
        }
        self.window_offset(addr, base, len, w, miss);
    }
    /// w3 = the offset of an access at w(addr) in the window of `len` bytes at `base`, else on to
    /// `miss`: the word holding it must lie inside (as the Soc's fast paths)
    fn window_offset(&mut self, addr: Reg, base: u32, len: u32, w: u8, miss: Label) {
        self.a.mov32(2, base);
        self.a.sub(3, addr, 2);
        if w == 2 {
            self.a.mov32(2, !1u32);
            self.a.and(3, 3, 2); // a halfword is the one at addr & !1 (Soc read16)
        }
        // (a window shorter than the access holds none of it: every offset is at or above
        // the 0 the length less the width then gives. `>` there let offset 0 in, to read
        // past the window's end, or through the null base of a window that is not there)
        self.a.mov32(2, len.saturating_sub(w as u32));
        self.a.cmp(3, 2);
        self.a.b_cond(if len < w as u32 { AC::Hs } else { AC::Hi }, miss);
    }
    /// w(d) = the load of (width, signed) at base + w3
    fn load_at(&mut self, d: Reg, base: Reg, w: u8, signed: bool) {
        match (w, signed) {
            (4, _) => self.a.ldr_u(d, base, 3),
            (2, false) => self.a.ldrh_u(d, base, 3),
            (2, true) => self.a.ldrsh_u(d, base, 3),
            (1, false) => self.a.ldrb_u(d, base, 3),
            _ => self.a.ldrsb_u(d, base, 3),
        }
    }

    /// w(d) = load(width, signed) at guest address w(addr). Inline RAM, XIP out of line, else the
    /// bus. `last`: the op's last act, so that `after` is looked at here, past the bus only.
    fn load(&mut self, d: Reg, addr: Reg, w: u8, signed: bool, idx: u32, last: bool) {
        let (miss, done) = (self.a.label(), self.a.label());
        self.ram_offset(addr, w, false, miss);
        self.load_at(d, RAM, w, signed);
        self.a.bind(done);
        let after = self.after.filter(|_| last);
        self.checked |= after.is_some();
        self.cold(move |g| {
            let slow = g.a.label();
            let mem = *g.mem;
            g.a.bind(miss);
            if mem.xip_len != 0 {
                g.window_offset(addr, mem.xip_base, mem.xip_len, w, slow);
                g.a.ldr_lit_x(2, mem.xip as u64);
                g.load_at(d, 2, w, signed);
                g.a.b(done);
            }
            g.a.bind(slow);
            g.a.mov(1, addr);
            g.a.mov_x(0, CTX);
            g.done(2, idx);
            g.a.mov32(3, w as u32);
            g.call(g.h_read);
            match (w, signed) {
                (2, true) => g.a.sxth(d, 0),
                (1, true) => g.a.sbfx(d, 0, 0, 8),
                _ => g.a.mov(d, 0),
            }
            g.leave_after(after);
            g.a.b(done);
        });
    }

    /// store(width) of w(v) at guest address w(addr). Inline RAM, else the bus (`last`: as `load`).
    fn store(&mut self, v: Reg, addr: Reg, w: u8, idx: u32, last: bool) {
        let (slow, done) = (self.a.label(), self.a.label());
        self.ram_offset(addr, w, true, slow);
        if !self.mem.ram_code.is_null() {
            self.a.lsr_imm(2, 3, 2);
            self.a.ldrb_u(2, FLAGS, 2);
            self.a.cbnz(2, slow);
        }
        match w {
            4 => self.a.str_u(v, RAM, 3),
            2 => self.a.strh_u(v, RAM, 3),
            _ => self.a.strb_u(v, RAM, 3),
        }
        self.a.bind(done);
        let after = self.after.filter(|_| last);
        self.checked |= after.is_some();
        self.cold(move |g| {
            g.a.bind(slow);
            g.a.mov(2, v);
            g.a.mov(1, addr);
            g.a.mov_x(0, CTX);
            g.done(3, idx);
            g.call(g.h_write[w as usize / 2]);
            g.leave_after(after);
            g.a.b(done);
        });
    }
    /// The check after an op (`After`): leave, or on.
    fn leave_after(&mut self, after: Option<After>) {
        let Some(t) = after else { return };
        match t.pred {
            Some((te, ee, ts)) => self.check_brk_pred(t.next_pc, t.count, te, ee, ts),
            None if t.hold => self.check_brk_hold(t.next_pc, t.count, t.rest),
            None => self.check_brk(t.next_pc, t.count, t.rest),
        }
    }

    /// After an instruction that may have called the bus: leave if the next tick is due (or
    /// code was written), `rest` instructions before the block's end (`Cpu::stop_rest`).
    fn check_brk_hold(&mut self, next_pc: u32, count: u32, rest: u32) {
        let go = self.a.label();
        self.a.ldr(9, CTX, OFF_BRK);
        self.a.cbz(9, go);
        self.a.mov32(9, 1);
        self.a.str(9, CPU, off_hold());
        self.rest(rest);
        self.exit_imm(next_pc, count);
        self.a.bind(go);
    }
    fn check_brk(&mut self, next_pc: u32, count: u32, rest: u32) {
        let go = self.a.label();
        self.a.ldr(9, CTX, OFF_BRK);
        self.a.cbz(9, go);
        self.rest(rest);
        self.exit_imm(next_pc, count);
        self.a.bind(go);
    }
    /// Leaving `rest` instructions before the block's end: a runner's stretch learns where the
    /// block's call ends (`Cpu::stop_rest`).
    fn rest(&mut self, rest: u32) {
        if let (true, Some(total)) = (self.stops, self.probe_copy) {
            // a probe copy: the call in progress ends at the stop pc while it lies ahead
            let (at_end, out) = (self.a.label(), self.a.label());
            self.a.mov32(10, total - rest); // (the instructions done so far)
            self.a.ldr(9, SP, SLOT_STOPI);
            self.a.subs(9, 9, 10);
            self.a.b_cond(AC::Lo, at_end);
            self.a.str(9, CPU, off_stop_rest());
            self.a.b(out);
            self.a.bind(at_end);
            if rest > 0 {
                self.a.mov32(9, rest);
                self.a.str(9, CPU, off_stop_rest());
            }
            self.a.bind(out);
        } else if self.stops && rest > 0 {
            self.a.mov32(9, rest);
            self.a.str(9, CPU, off_stop_rest());
        }
    }
    /// On past this if the registers and sp are as when the runner's probe began, else to `on`.
    fn as_probed(&mut self, on: Label) {
        for (i, h) in HOST.into_iter().chain([HSP]).enumerate() {
            self.a.ldr(9, CPU, off_probe(i as u32));
            self.a.cmp(h, 9);
            self.a.b_cond(AC::Ne, on);
        }
    }
    /// A probe copy, before its instruction `ins` at pc: if that is the stop (`STOPI`), the
    /// runner's checks between its calls, as at a block's entry: the registers and sp as when
    /// the probe began leave (polling with nothing to do); a helper that may have reached a
    /// peripheral (`stop_io`) or less than `STRETCH_ROOM` of the limit left leaves too; else on.
    fn probe_point(&mut self, pc: u32, ins: u32) {
        let (skip, on, out) = (self.a.label(), self.a.label(), self.a.label());
        self.a.ldr(9, SP, SLOT_STOPI);
        self.a.cmp_imm(9, ins);
        self.a.b_cond(AC::Ne, skip);
        self.as_probed(on);
        self.a.b(out);
        self.a.bind(on);
        self.a.ldr(9, CPU, off_stop_io());
        self.a.cbnz(9, out);
        // (less than that left: what `LEFT` is with the whole block taken, and the rest of it)
        self.a.add_imm(9, LEFT, self.taken - ins);
        self.a.cmp_imm(9, crate::STRETCH_ROOM);
        self.a.b_cond(AC::Hi, skip);
        self.a.bind(out);
        self.exit_imm(pc, ins);
        self.a.bind(skip);
    }
    /// Inside an if-else block's then-part, after an op that may have used the bus: leave if
    /// the next tick is due, with the skip (te, ee, ts) for `Cpu::pred_skips` (`Ctx::pred`).
    fn check_brk_pred(&mut self, next_pc: u32, count: u32, te: u32, ee: u32, ts: u32) {
        let go = self.a.label();
        self.a.ldr(9, CTX, OFF_BRK);
        self.a.cbz(9, go);
        self.a.mov32(9, te);
        self.a.str(9, CTX, OFF_PRED);
        self.a.mov32(9, ee);
        self.a.str(9, CTX, OFF_PRED + 4);
        self.a.mov32(9, ts);
        self.a.str(9, CTX, OFF_PRED + 8);
        self.exit_imm(next_pc, count);
        self.a.bind(go);
    }
    /// Jump to `taken` when a predicated block's condition holds (`exec_fast`'s IfBlk).
    fn if_jump(&mut self, a: u8, rk: u8, fam: u8, alt: bool, rv: u32, taken: Label) {
        let (x, y) = (HOST[a as usize & 15], self.rhs(rk, rv));
        let c = if fam == 2 {
            self.a.tst(x, y);
            if alt { AC::Ne } else { AC::Eq }
        } else {
            self.cmp(fam >= 8, x, y);
            acond(crate::cond_of_fam(fam as u64, alt))
        };
        self.a.b_cond(c, taken);
    }
    /// After a swapped pair (or an if-else block's then-part): leave if the next tick is due
    /// (or a code word was written), or an interrupt is pending (then `run_fast` stops:
    /// `Ctx::stop`). Nothing to call while neither brk is set nor `Ctx::irq` (none pending,
    /// known since the last helper).
    /// (`rest`: instructions left in the block, as `check_brk`)
    fn check_pair(&mut self, next_pc: u32, count: u32, rest: u32) {
        let go = self.a.label();
        self.a.ldr_x(9, CTX, OFF_BRK); // brk | irq << 32
        self.a.cbz_x(9, go);
        self.a.mov_x(0, CTX);
        self.call(self.h_pair);
        self.a.cbz(0, go);
        self.rest(rest);
        self.exit_imm(next_pc, count);
        self.a.bind(go);
    }
}

/// Native code for one plain micro-op, instruction `idx` of its block (the helpers' tick index),
/// `next_pc` after it; true: it may have used the bus.
#[cfg(target_arch = "aarch64")]
fn emit_op<B: Bus>(g: &mut Gen, fast: Fast, idx: u32, next_pc: u32, profile: bool) -> bool {
    let count = idx + 1;
    // guest register r's host register
    let h = |r: u8| HOST[r as usize & 15];
    // an access's address: base + off, in the base's own register or w0
    let at = |g: &mut Gen, b: Base, off: u32| {
        let b = match b { Base::Reg(r) => h(r), Base::Sp => HSP };
        if off == 0 { return b; }
        g.add_imm(0, b, off);
        0
    };
    let mut bus_used = false;
    match fast {
        Fast::Nop => {}
        Fast::MovI { d, v } => g.a.mov32(h(d), v),
        Fast::Mov { d, s } => g.a.mov(h(d), h(s)),
        Fast::AddRI { d, s, v } => g.add_imm(h(d), h(s), v),
        Fast::ShlI { d, s, n } => g.a.lsl_imm(h(d), h(s), n as u32 & 31),
        Fast::SarI { d, s, n } => g.a.asr_imm(h(d), h(s), n as u32 & 31),
        Fast::Alu3 { d, a, b, op } => g.alu3(op, h(d), h(a), h(b)),
        Fast::Alu3I { d, a, v, op } => g.alu_imm(op, h(d), h(a), v),
        Fast::Alu2 { d, b, op } => g.alu3(op, h(d), h(d), h(b)),
        Fast::Alu2I { d, v, op } => g.alu_imm(op, h(d), h(d), v),
        Fast::A4 { d, s, op, rk: 1, rv } => g.alu_imm(op, h(d), h(s), rv),
        Fast::A4 { d, s, op, rk, rv } => {
            let y = g.rhs(rk, rv);
            g.alu3(op, h(d), h(s), y);
        }
        Fast::Ext { d, s, part, signed } => {
            let (p, l) = match part { 0 => (0, 8), 1 => (0, 16), _ => (16, 16) };
            if signed { g.a.sbfx(h(d), h(s), p, l) } else { g.a.ubfx(h(d), h(s), p, l) }
        }
        Fast::MinMax { d, a, b, kind } => {
            g.a.cmp(h(a), h(b));
            let c = match kind { 0 => AC::Lt, 1 => AC::Gt, 2 => AC::Lo, _ => AC::Hi };
            g.a.csel(h(d), h(a), h(b), c);
        }
        // ---- branches (always a block's last op)
        Fast::BrI { a, v, cond, target } => {
            let t = g.a.label();
            g.cmp_imm(h(a), v);
            g.a.b_cond(acond(cond), t);
            g.chain(next_pc, count);
            g.a.bind(t);
            g.chain(target, count);
        }
        Fast::BrIEq { a, v, target } | Fast::BrINe { a, v, target } => {
            let t = g.a.label();
            g.cmp_imm(h(a), v);
            g.a.b_cond(if matches!(fast, Fast::BrIEq { .. }) { AC::Eq } else { AC::Ne }, t);
            g.chain(next_pc, count);
            g.a.bind(t);
            g.chain(target, count);
        }
        Fast::BrR { a, b, cond, target } => {
            let t = g.a.label();
            g.cmp(cond.is_float(), h(a), h(b));
            g.a.b_cond(acond(cond), t);
            g.chain(next_pc, count);
            g.a.bind(t);
            g.chain(target, count);
        }
        Fast::BitBr { r, mk, ne, mv, target } => {
            let t = g.a.label();
            let y = g.rhs(mk, mv);
            g.a.tst(h(r), y);
            g.a.b_cond(if ne { AC::Ne } else { AC::Eq }, t);
            g.chain(next_pc, count);
            g.a.bind(t);
            g.chain(target, count);
        }
        Fast::DecBr { r, cond, v, target } => {
            let t = g.a.label();
            g.a.sub_imm(h(r), h(r), 1);
            g.cmp_imm(h(r), v);
            g.a.b_cond(acond(cond), t);
            g.chain(next_pc, count);
            g.a.bind(t);
            g.chain(target, count);
        }
        Fast::Goto { target } => g.chain(target, count),
        Fast::Call { target } => {
            g.a.mov32(0, next_pc);
            g.a.str(0, CPU, off_rets());
            g.chain(target, count);
        }
        Fast::IfBlk { a, rk, fam, alt, has_else: false, rv, then_d, .. } => {
            // without an else part a predicated block is a conditional jump over its then part
            let taken = g.a.label();
            g.if_jump(a, rk, fam, alt, rv, taken);
            g.chain(next_pc.wrapping_add(then_d as u32), count);
            g.a.bind(taken);
            g.chain(next_pc, count);
        }
        // (the multiply-accumulates 7 / 8 read d too, min / max are `fminmax`, and the rounding
        // conversions other than trunc have no single A64 instruction here: through the
        // interpreter's executor)
        Fast::FOp { d, a, b, op } if matches!(op, 0..=3 | 0x1f | 0x5f | 0x8f | 0x9f) => {
            g.ld_reg(0, a);
            match op {
                0x1f | 0x5f => {
                    g.a.fmov_s_w(0, 0);
                    if op == 0x1f { g.a.fcvtzs(0, 0) } else { g.a.fcvtzu(0, 0) }
                    // a NaN goes as the infinity of its sign (`fpu`): w1 = sign ^ 0x7fffffff /
                    // !sign, w1 when unordered
                    g.a.fmov_w_s(1, 0);
                    g.a.asr_imm(1, 1, 31);
                    if op == 0x1f { g.a.mov32(2, 0x7fff_ffff); } else { g.a.mov32(2, u32::MAX); }
                    g.a.eor(1, 1, 2);
                    g.a.fcmp(0, 0);
                    g.a.csel(0, 1, 0, AC::Vs);
                }
                0x8f | 0x9f => {
                    if op == 0x8f { g.a.scvtf(0, 0) } else { g.a.ucvtf(0, 0) }
                    g.a.fmov_w_s(0, 0);
                }
                _ => {
                    g.ld_reg(1, b);
                    g.a.fmov_s_w(0, 0);
                    g.a.fmov_s_w(1, 1);
                    let opc = match op { 0 => 0x1e20_2800, 1 => 0x1e20_3800, 2 => 0x1e20_0800, _ => 0x1e20_1800 };
                    g.a.fop(opc, 0, 0, 1);
                    g.a.fmov_w_s(0, 0);
                    // every NaN is 0x7f800001 (`fnan`)
                    g.a.fcmp(0, 0);
                    g.a.mov32(1, 0x7f80_0001);
                    g.a.csel(0, 1, 0, AC::Vs);
                }
            }
            g.st_reg(0, d);
        }
        Fast::Rts => {
            g.a.ldr(0, CPU, off_rets());
            g.ind(0, count);
        }
        Fast::CallR { r } => {
            g.a.mov32(0, next_pc);
            g.a.str(0, CPU, off_rets());
            g.ind(h(r), count);
        }
        Fast::GotoR { r } => {
            g.ind(h(r), count);
        }
        // ---- memory
        // (a single access, the op's last act: `Gen::after` is looked at on its slow path. A base
        // to be moved on after it is moved before, its address kept)
        Fast::Ld { d, b, off, w, signed } => {
            let a = at(g, b, off);
            g.load(h(d), a, w, signed, idx, true);
            bus_used = true;
        }
        Fast::LdW { d, b, off } => {
            let a = at(g, Base::Reg(b), off);
            g.load(h(d), a, 4, false, idx, true);
            bus_used = true;
        }
        Fast::LdWSp { d, off } => {
            let a = at(g, Base::Sp, off);
            g.load(h(d), a, 4, false, idx, true);
            bus_used = true;
        }
        Fast::LdBu { d, b, off } => {
            let a = at(g, Base::Reg(b), off);
            g.load(h(d), a, 1, false, idx, true);
            bus_used = true;
        }
        Fast::St { s, b, off, w } => {
            let a = at(g, b, off);
            g.store(h(s), a, w, idx, true);
            bus_used = true;
        }
        Fast::StW { s, b, off } => {
            let a = at(g, Base::Reg(b), off);
            g.store(h(s), a, 4, idx, true);
            bus_used = true;
        }
        Fast::StWSp { s, off } => {
            let a = at(g, Base::Sp, off);
            g.store(h(s), a, 4, idx, true);
            bus_used = true;
        }
        Fast::LdIdx { d, b, i, sh, w, signed } => {
            g.a.add_lsl(0, h(b), h(i), sh as u32 & 31);
            g.load(h(d), 0, w, signed, idx, true);
            bus_used = true;
        }
        Fast::StIdx { s, b, i, sh, w } => {
            g.a.add_lsl(0, h(b), h(i), sh as u32 & 31);
            g.store(h(s), 0, w, idx, true);
            bus_used = true;
        }
        Fast::LdPost { d, b, w, signed, inc } => {
            if d & 15 == b & 15 {
                // (after the load wrote d, as the interpreter)
                g.load(h(d), h(b), w, signed, idx, false);
                g.add_imm(h(b), h(b), inc);
            } else {
                g.a.mov(0, h(b));
                g.add_imm(h(b), h(b), inc);
                g.load(h(d), 0, w, signed, idx, true);
            }
            bus_used = true;
        }
        Fast::StPost { s, b, w, inc } => {
            g.a.mov(0, h(b));
            let v = if s & 15 == b & 15 { g.a.mov(1, h(s)); 1 } else { h(s) };
            g.add_imm(h(b), h(b), inc);
            g.store(v, 0, w, idx, true);
            bus_used = true;
        }
        // (i 16: the immediate increment; else register i's)
        Fast::LdPre { d, b, i, w, signed, inc } => {
            if i < 16 { g.a.add(h(b), h(b), h(i)) } else { g.add_imm(h(b), h(b), inc) }
            g.load(h(d), h(b), w, signed, idx, true);
            bus_used = true;
        }
        Fast::StPre { s, b, i, w, inc } => {
            if i < 16 { g.a.add(h(b), h(b), h(i)) } else { g.add_imm(h(b), h(b), inc) }
            g.store(h(s), h(b), w, idx, true);
            bus_used = true;
        }
        Fast::LdPostR { d, b, i, w, signed } => {
            // (the increment as it was before the load wrote d)
            if d & 15 == b & 15 {
                g.a.mov(KEEP, h(i));
                g.load(h(d), h(b), w, signed, idx, false);
                g.a.add(h(b), h(b), KEEP);
            } else {
                g.a.mov(0, h(b));
                g.a.add(h(b), h(b), h(i));
                g.load(h(d), 0, w, signed, idx, true);
            }
            bus_used = true;
        }
        Fast::StPostR { s, b, i, w } => {
            g.a.mov(0, h(b));
            let v = if s & 15 == b & 15 { g.a.mov(1, h(s)); 1 } else { h(s) };
            g.a.add(h(b), h(b), h(i));
            g.store(v, 0, w, idx, true);
            bus_used = true;
        }
        Fast::Rmw { b, w, op: rop, off, v } => {
            g.add_imm(KEEP, h(b), off);
            if let RmwOp::Mov = rop {
                g.a.mov32(1, v);
            } else {
                g.load(0, KEEP, w, false, idx, false);
                g.a.mov32(2, v);
                match rop {
                    RmwOp::Or => g.a.orr(1, 0, 2),
                    RmwOp::And => g.a.and(1, 0, 2),
                    RmwOp::Xor => g.a.eor(1, 0, 2),
                    RmwOp::Add => g.a.add(1, 0, 2),
                    RmwOp::Sub => g.a.sub(1, 0, 2),
                    RmwOp::Mov => unreachable!(),
                }
            }
            // (a tick may be due from the load too: then the check comes after the op)
            g.store(1, KEEP, w, idx, matches!(rop, RmwOp::Mov));
            bus_used = true;
        }
        Fast::MemA4 { b, off, op: aop, rk, rv } => {
            let y = g.rhs(rk, rv);
            g.a.mov(KEEP2, y);
            g.add_imm(KEEP, h(b), off as u32);
            g.load(0, KEEP, 4, false, idx, false);
            g.alu3(aop, 1, 0, KEEP2);
            g.store(1, KEEP, 4, idx, false);
            bus_used = true;
        }
        Fast::SpAdd { v } => g.add_imm(HSP, HSP, v),
        Fast::RFromSp { d, v } => g.add_imm(h(d), HSP, v),
        Fast::Mov2 { dh, dl, sh, sl } => {
            g.ld_reg(0, sh); g.ld_reg(1, sl);
            g.st_reg(0, dh); g.st_reg(1, dl);
        }
        Fast::Mov2I { dh, dl, v } => {
            g.a.mov32(h(dl), v);
            g.a.mov32(h(dh), ((v as i32) >> 31) as u32);
        }
        Fast::BitExt { d, s, p, l, signed } => {
            let (p, l) = (p as u32 & 31, l as u32 & 31);
            g.ld_reg(0, s); g.a.lsr_imm(0, 0, p);
            // (a width of 0 gives 0, `bit_extract`)
            if l == 0 { g.a.movz(0, 0, 0); } else if signed { g.a.sbfx(0, 0, 0, l); } else { g.a.ubfx(0, 0, 0, l); }
            g.st_reg(0, d);
        }
        Fast::BitIns { d, s, p, l } => {
            // (a width of 0 changes nothing, `bit_insert`)
            let (p, l) = (p as u32 & 31, l as u32 & 31);
            let mask = (1u32 << l) - 1;
            g.ld_reg(0, s); g.ld_reg(1, d);
            g.a.mov32(2, mask); g.a.and(0, 0, 2); g.a.lsl_imm(0, 0, p);
            g.a.mov32(2, !(mask << p)); g.a.and(1, 1, 2); g.a.orr(0, 0, 1);
            g.st_reg(0, d);
        }
        Fast::PushRets { n } => {
            let (top, bot) = ((n as i32).max(3), (n as i32).min(4));
            for r in std::iter::once(-1).chain((bot..=top).rev()) {
                g.a.sub_imm(HSP, HSP, 4);
                let v = if r < 0 { g.a.ldr(1, CPU, off_rets()); 1 } else { h(r as u8) };
                g.store(v, HSP, 4, idx, false);
            }
            bus_used = true;
        }
        Fast::PopPc { n } => {
            let (top, bot) = ((n as i32).max(3), (n as i32).min(4));
            for r in bot..=top {
                g.load(h(r as u8), HSP, 4, false, idx, false);
                g.a.add_imm(HSP, HSP, 4);
            }
            g.load(KEEP, HSP, 4, false, idx, false);
            g.a.add_imm(HSP, HSP, 4);
            g.ind_brk(KEEP, count, true);
        }
        Fast::PopRets => {
            g.load(0, HSP, 4, false, idx, false);
            g.a.mov32(1, crate::RETS_MASK);
            g.a.and(0, 0, 1);
            g.a.str(0, CPU, off_rets());
            g.a.add_imm(HSP, HSP, 4);
            bus_used = true;
        }
        Fast::Tb { r, half } => {
            g.add_imm(0, h(r), next_pc);
            g.load(0, 0, if half { 2 } else { 1 }, false, idx, false);
            g.a.lsl_imm(0, 0, 1);
            g.add_imm(0, 0, next_pc);
            g.ind_brk(0, count, true);
        }
        Fast::PushRet => {
            g.a.sub_imm(HSP, HSP, 4);
            g.a.ldr(1, CPU, off_rets());
            g.store(1, HSP, 4, idx, true);
            bus_used = true;
        }
        Fast::PopRet => {
            g.load(KEEP, HSP, 4, false, idx, false);
            g.a.add_imm(HSP, HSP, 4);
            g.ind_brk(KEEP, count, true);
        }
        Fast::Un { d, s, k } => {
            g.ld_reg(0, s);
            match k {
                0 => g.a.mvn(0, 0),
                1 => g.a.neg(0, 0),
                // (saturating: i32::MIN gives i32::MAX, the sign of the negated i32::MIN flips it)
                2 => {
                    g.a.cmp_imm(0, 0);
                    g.a.cneg(0, 0, AC::Lt);
                    g.a.asr_imm(1, 0, 31);
                    g.a.eor(0, 0, 1);
                }
                3 => g.a.rev(0, 0),
                4 => g.a.clz(0, 0),
                5 => {
                    g.a.mov32(1, 32767);
                    g.a.cmp(0, 1);
                    g.a.csel(0, 1, 0, AC::Gt);
                    g.a.mov32(1, (-32768i32) as u32);
                    g.a.cmp(0, 1);
                    g.a.csel(0, 1, 0, AC::Lt);
                }
                // (sat16 (u): an unsigned value into 0..65535)
                _ => {
                    g.a.mov32(1, 65535);
                    g.a.cmp(0, 1);
                    g.a.csel(0, 1, 0, AC::Hi);
                }
            }
            g.st_reg(0, d);
        }
        Fast::Div { d, a, b, k } => {
            // sdiv / udiv give 0 for a divisor of 0 and i32::MIN for i32::MIN / -1, as the
            // interpreter; a remainder is a - q * b, and 0 for a divisor of 0
            g.ld_reg(0, a);
            g.ld_reg(1, b);
            if k == 0 || k == 2 {
                g.a.sdiv(2, 0, 1);
            } else {
                g.a.udiv(2, 0, 1);
            }
            if k >= 2 {
                g.a.msub(2, 2, 1, 0);
                g.a.cmp_imm(1, 0);
                g.a.csel(2, ZR, 2, AC::Eq);
            }
            g.st_reg(2, d);
        }
        // (`sti` opens the bus's interrupt window: a helper of its own, `h_sti`)
        Fast::SetIe { on: false } if off_ie() < 4096 => g.a.strb(ZR, CPU, off_ie()),
        Fast::SetIe { on: true } => {
            g.a.mov_x(0, CTX);
            g.done(1, idx);
            g.call(if profile { h_sti::<B, true> as *const () as u64 } else { h_sti::<B, false> as *const () as u64 });
            bus_used = true;
        }
        // (with its flags always: in a rep loop its next lap reads the carry, which the scan for a
        // later reader does not see)
        Fast::AddC { d, a, b, sub } => emit_addc(g, d, a, b, sub, true),
        // the saturating add and subtract: on overflow the end the first operand's sign is on
        Fast::Raw { route: 39, raw } => {
            g.ld_reg(0, (raw >> 20) as u8 & 15);
            g.ld_reg(1, (raw >> 24) as u8 & 15);
            g.a.asr_imm(2, 0, 31);
            g.a.eor_mask31(2, 2);
            if raw & 0x8_0000 != 0 { g.a.subs(0, 0, 1) } else { g.a.adds(0, 0, 1) }
            g.a.csel(0, 2, 0, AC::Vs);
            g.st_reg(0, (raw >> 28) as u8);
        }
        Fast::Raw { route: 21, raw } if emit_pair_op(g, raw) => {}
        // rev8 / rev16 / revs (exec_raw's route 22: d bits 28-31, the source 24-27, the form
        // 22-23; popcnt, form 3, stays with the executor)
        Fast::Raw { route: 22, raw } if (raw >> 22) & 3 != 3 => {
            g.ld_reg(0, ((raw >> 24) & 0xf) as u8);
            match (raw >> 22) & 3 {
                0 => g.a.rev(0, 0),
                1 => g.a.rev16(0, 0),
                _ => {
                    g.a.rev16(0, 0);
                    g.a.sxth(0, 0);
                }
            }
            g.st_reg(0, ((raw >> 28) & 0xf) as u8);
        }
        Fast::LdPair { p, b, off } => {
            // (the address kept across both loads, as the interpreter takes it before either)
            let a = at(g, b, off);
            g.a.mov(KEEP, a);
            g.load(h(2 * (p & 7)), KEEP, 4, false, idx, false);
            g.add_imm(0, KEEP, 4);
            g.load(h(2 * (p & 7) + 1), 0, 4, false, idx, false);
            bus_used = true;
        }
        Fast::StPair { p, b, off } => {
            let a = at(g, b, off);
            g.a.mov(KEEP, a);
            g.store(h(2 * (p & 7)), KEEP, 4, idx, false);
            g.add_imm(0, KEEP, 4);
            g.store(h(2 * (p & 7) + 1), 0, 4, idx, false);
            bus_used = true;
        }
        // a block move (memcpy's inner loop): each word as a plain load or store, RAM inline,
        // in the interpreter's order (ascending registers from the lowest address), the base
        // written last. KEEP holds the start across the bus's calls
        Fast::BlockMove { base, mask, store, post, down } => {
            let n = mask.count_ones();
            g.add_imm(KEEP, h(base), if down { (4 * n).wrapping_neg() } else { 0 });
            let mut k = 0;
            for i in 0..16u8 {
                if mask >> i & 1 == 0 {
                    continue;
                }
                g.add_imm(0, KEEP, 4 * k);
                if store {
                    g.store(h(i), 0, 4, idx, false);
                } else {
                    g.load(h(i), 0, 4, false, idx, false);
                }
                k += 1;
            }
            // (a load into its own base keeps the loaded word, as the interpreter)
            if post && (store || mask >> (base & 15) & 1 == 0) {
                g.add_imm(h(base), KEEP, if down { 0 } else { 4 * n });
            }
            bus_used = true;
        }
        // ---- everything else: the interpreter's executor for this one op
        other => bus_used = emit_exec::<B>(g, other, idx, next_pc, profile),
    }
    // (true: the caller makes the check after it)
    bus_used && !std::mem::take(&mut g.checked)
}

/// An op through the interpreter's executor (`h_op`, or `h_op_quiet` for one that touches only the
/// CPU), its flags set; true: it may have used the bus.
#[cfg(target_arch = "aarch64")]
fn emit_exec<B: Bus>(g: &mut Gen, other: Fast, idx: u32, next_pc: u32, profile: bool) -> bool {
    let count = idx + 1;
    let p = g.kept.op(other);
    g.a.mov_x(0, CTX);
    g.a.ldr_lit_x(1, p as u64);
    g.done(2, idx);
    g.a.mov32(3, next_pc);
    g.call_cpu(op_helper::<B>(&other, profile));
    if other.quiet() {
        return false;
    }
    let fall = g.a.label();
    g.a.tbz(0, 32, fall); // bit 32: jumped (x0)
    g.ind_brk(0, count, true);
    g.a.bind(fall);
    if other.may_jump() {
        // a jump through the interpreter (`pop` with pc in its mask) that fell
        // through: leave first if the next tick is due, as after any bus access
        g.check_brk(next_pc, count, 0);
        g.chain(next_pc, count);
    }
    true
}

/// Native code for one op of a block that is no pair or if-else block, its flags with it when they
/// are read later.
#[cfg(target_arch = "aarch64")]
fn emit_bop<B: Bus>(g: &mut Gen, op: &crate::BOp, idx: u32, next_pc: u32, profile: bool) -> bool {
    if op.flags { emit_flags_op::<B>(g, op.fast, idx, next_pc, profile) } else { emit_op::<B>(g, op.fast, idx, next_pc, profile) }
}

/// An op whose flags a later instruction reads (`BOp::flags`): the adds and subtracts with the
/// host's own flags (the guest's N Z C V in bits 3..0 are NZCV in the same order, the carry of a
/// subtract no borrow in both), anything else through the executor.
#[cfg(target_arch = "aarch64")]
fn emit_flags_op<B: Bus>(g: &mut Gen, fast: Fast, idx: u32, next_pc: u32, profile: bool) -> bool {
    let (d, a, rk, rv, op) = match fast {
        Fast::Alu3 { d, a, b, op } => (d, a, 0, b as u32, op),
        Fast::Alu3I { d, a, v, op } => (d, a, 1, v, op),
        Fast::Alu2 { d, b, op } => (d, d, 0, b as u32, op),
        Fast::Alu2I { d, v, op } => (d, d, 1, v, op),
        Fast::AddRI { d, s, v } => (d, s, 1, v, Op::Add),
        Fast::A4 { d, s, op, rk, rv } => (d, s, rk, rv, op),
        Fast::AddC { d, a, b, sub } => {
            emit_addc(g, d, a, b, sub, true);
            return false;
        }
        _ => return emit_exec::<B>(g, fast, idx, next_pc, profile),
    };
    if !matches!(op, Op::Add | Op::Sub | Op::RSub) {
        return emit_exec::<B>(g, fast, idx, next_pc, profile);
    }
    let (d, x, y) = (HOST[d as usize & 15], HOST[a as usize & 15], g.rhs(rk, rv));
    match op {
        Op::Add => g.a.adds(d, x, y),
        Op::Sub => g.a.subs(d, x, y),
        _ => g.a.subs(d, y, x),
    }
    g.save_flags();
    false
}

/// rD = rA + rB + c, or rA - rB - !c; `flags`: and the flags after it.
#[cfg(target_arch = "aarch64")]
fn emit_addc(g: &mut Gen, d: u8, a: u8, b: u8, sub: bool, flags: bool) {
    let (d, a, b) = (HOST[d as usize & 15], HOST[a as usize & 15], HOST[b as usize & 15]);
    g.a.ldr(9, CPU, off_flags());
    g.a.lsl_imm(9, 9, 28);
    g.a.msr_nzcv(9);
    if sub { g.a.sbcs(d, a, b) } else { g.a.adcs(d, a, b) }
    if flags {
        g.save_flags();
    }
}

/// The 64-bit pair op `raw` (route 21) without its flags, where it has code of its own.
#[cfg(target_arch = "aarch64")]
fn emit_pair_op(g: &mut Gen, raw: u32) -> bool {
    let (p, q) = (((raw >> 29) & 7) as u8, ((raw >> 21) & 7) as u8);
    let (a, b) = (((raw >> 20) & 0xf) as u8, ((raw >> 24) & 0xf) as u8);
    let n = (raw >> 16) & 0xf | ((raw >> 24) & 3) << 4;
    let pair = |g: &mut Gen, p: u8| {
        g.ld_reg(0, 2 * p);
        g.ld_reg(1, 2 * p + 1);
        g.a.add_x_lsl(0, 0, 1, 32);
    };
    match raw & 0xff {
        0xf8 | 0xfc | 0xfe => {
            g.ld_reg(2, a);
            g.ld_reg(3, b);
            if (raw >> 28) & 1 != 0 { g.a.smull(2, 2, 3) } else { g.a.umull(2, 2, 3) }
            match raw & 0xff {
                0xf8 => g.a.mov_x(0, 2),
                0xfc => { pair(g, p); g.a.add_x(0, 0, 2) }
                _ => { pair(g, p); g.a.sub_x(0, 0, 2) }
            }
        }
        // (a count of 0 is 64, op 1 the saturating shift: the executor's)
        0xd0 if n != 0 && (raw >> 26) & 3 != 1 => {
            pair(g, p);
            match (raw >> 26) & 3 {
                0 => g.a.lsl_imm_x(0, 0, n),
                2 => g.a.lsr_imm_x(0, 0, n),
                _ => g.a.asr_imm_x(0, 0, n),
            }
        }
        0xde => {
            // the pair shifted and saturated into one register
            pair(g, q);
            if raw & 0x0800_0000 != 0 {
                g.a.asr_imm_x(0, 0, n);
                g.a.asr_imm_x(1, 0, 63);
                g.a.eor_mask31(1, 1);
                g.a.cmp_x_sxtw(0, 0);
            } else {
                g.a.lsr_imm_x(0, 0, n);
                g.a.movn(1, 0, 0);
                g.a.cmp_x_uxtw(0, 0);
            }
            g.a.csel(0, 0, 1, AC::Eq);
            g.st_reg(0, (raw >> 28) as u8);
            return true;
        }
        _ => return false,
    }
    g.st_reg(0, 2 * p);
    g.a.lsr_imm_x(0, 0, 32);
    g.st_reg(0, 2 * p + 1);
    true
}

/// The ops of a block from pc0 (and an if-else block's then-part), and the chain off its end.
/// `probe`: the copy a runner's stretch runs when its stop pc lies inside the block
/// (`compile`): before each instruction after the first, at the stop pc (`STOPI` holds its
/// index), the runner's own checks, made here.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
fn emit_ops<B: Bus>(g: &mut Gen, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: &[crate::BOp], pc0: u32, profile: bool, probe: bool) {
    let mut pc = pc0;
    // instructions so far (a swapped pair is two)
    let mut ins = 0u32;
    for op in ops {
        if probe && ins > 0 {
            g.probe_point(pc, ins);
        }
        let next_pc = pc + op.len as u32;
        if let Fast::Swap { idx: s } = op.fast {
            // a dual-issue pair run second instruction first (the pair rule's result, as
            // `exec_careful_op` runs it whole): the second with both ticks taken, then the head
            // (registers only); then leave if the next tick is due or an interrupt is pending,
            // as the careful path stops after a pair
            let (head, tail, hlen) = swaps[s as usize];
            let mid = pc + hlen as u32;
            emit_op::<B>(g, tail, ins + 1, next_pc, profile);
            emit_op::<B>(g, head, ins, mid, profile);
            g.check_pair(next_pc, ins + 2, insns(ops) - (ins + 2));
            ins += 2;
            pc = next_pc;
            continue;
        }
        if let Fast::IfBlk { a, rk, fam, alt, has_else: true, rv, then_d, else_d } = op.fast {
            // an if-else block with its then-part (`Jit::entry`: the block's last op): not taken,
            // on at the else part; taken, the then-part, then past the else part. Interrupts wait
            // through the then-part (an exit inside it leaves the skip in `Ctx::pred`, for
            // pred_skips) and after it the careful path stops if one is pending (`check_pair`).
            let te = next_pc.wrapping_add(then_d as u32);
            let ee = te.wrapping_add(else_d as u32);
            let taken = g.a.label();
            g.if_jump(a, rk, fam, alt, rv, taken);
            g.chain(te, ins + 1);
            g.a.bind(taken);
            let (mut tpc, mut j) = (next_pc, ins + 1);
            for (k, t) in then.iter().enumerate() {
                let tnext = tpc + t.len as u32;
                let check = After { next_pc: tnext, count: j + 1, rest: 0, hold: false, pred: Some((te, ee, next_pc)) };
                g.after = Some(check).filter(|_| k + 1 < then.len() && !t.fast.may_jump());
                if emit_bop::<B>(g, t, j, tnext, profile) && k + 1 < then.len() {
                    g.leave_after(Some(check));
                }
                g.after = None;
                (tpc, j) = (tnext, j + 1);
            }
            if !then.is_empty() {
                g.check_pair(ee, j, 0);
            }
            g.chain(ee, j);
            ins = j;
            break;
        }
        // (leaving between a glued pair's two instructions: interrupts wait for the second)
        let check = After { next_pc, count: ins + 1, rest: insns(ops) - (ins + 1), hold: op.glue, pred: None };
        g.after = Some(check).filter(|_| !op.fast.may_jump());
        if emit_bop::<B>(g, op, ins, next_pc, profile) {
            g.leave_after(g.after);
        }
        g.after = None;
        ins += 1;
        pc = next_pc;
        if op.fast.may_jump() {
            break; // (the block's last op)
        }
    }
    // fell off the end of the prefix
    if !ops.last().is_some_and(|o| o.fast.may_jump()) {
        g.chain(pc, ins);
    }
}

/// The check at a RAM body's entry: its `bytes` from pc0 are what they were when it was compiled
/// (`RamGuard`), else back to Rust before running any of it. None: it lies outside the RAM.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::vec_box)]
fn ram_guard<B: Bus>(g: &mut Gen, pc0: u32, bytes: usize, guards: &mut Vec<Box<RamGuard>>) -> Option<()> {
    let mem = g.mem;
    if !(0x0200_0000..0x0400_0000).contains(&pc0) {
        let off = pc0.wrapping_sub(mem.ram_base) as usize;
        let len = (bytes + 6).min((mem.ram_len as usize).checked_sub(off)?);
        // SAFETY: jit_mem provides a live RAM allocation, and the range is checked above.
        let snapshot = unsafe { std::slice::from_raw_parts(mem.ram.add(off), len) }.into();
        guards.push(Box::new(RamGuard::new(pc0, snapshot)));
        let guard = guards.last_mut().unwrap().as_mut() as *mut RamGuard as u64;
        let valid = g.a.label();
        // no code word written since the snapshot was last found current: no call
        g.a.ldr_x(9, CTX, OFF_VER);
        g.a.ldr_lit_x(1, guard);
        g.a.ldr_x(10, 1, 0);
        g.a.cmp_x(9, 10);
        g.a.b_cond(AC::Eq, valid);
        g.a.mov_x(0, CTX);
        g.call(h_ram_ok::<B> as *const () as u64);
        g.a.cbnz(0, valid);
        g.exit_imm(pc0, 0);
        g.a.bind(valid);
    }
    Some(())
}

/// One lap of a rep loop's body (`ops`, from pc0) and its countdown: at the end the loop is left
/// (`rep_end` = 0, as `finish` does), or the next tick is due (back to Rust at the body's start),
/// else on into the code that follows.
#[cfg(target_arch = "aarch64")]
fn emit_rep_lap<B: Bus>(g: &mut Gen, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], pc0: u32, profile: bool) {
    let total = insns(ops);
    let (mut pc, mut ins, mut last_bus) = (pc0, 0u32, false);
    for (i, op) in ops.iter().enumerate() {
        let next_pc = pc + op.len as u32;
        // (after the last op the countdown comes first: a tick due is looked at past it)
        let last = i + 1 == ops.len();
        if let Fast::Swap { idx } = op.fast {
            let (head, tail, hlen) = swaps[idx as usize];
            last_bus = emit_op::<B>(g, tail, ins + 1, next_pc, profile);
            emit_op::<B>(g, head, ins, pc + hlen as u32, profile);
            ins += 2;
            // (inside a rep loop nothing stops after a pair but a tick that is due)
            if last_bus && !last {
                g.check_brk(next_pc, ins, 0);
            }
        } else {
            g.after = Some(After { next_pc, count: ins + 1, rest: 0, hold: op.glue, pred: None }).filter(|_| !last);
            last_bus = emit_bop::<B>(g, op, ins, next_pc, profile);
            ins += 1;
            if last_bus {
                g.leave_after(g.after);
            }
            g.after = None;
        }
        pc = next_pc;
    }
    let more = g.a.label();
    g.a.ldr(9, CPU, off_rep_count());
    g.a.sub_imm(9, 9, 1);
    g.a.str(9, CPU, off_rep_count());
    g.a.cbnz(9, more);
    g.a.str(9, CPU, off_rep_end()); // (0)
    g.exit_imm(pc, total);
    g.a.bind(more);
    if last_bus {
        let go = g.a.label();
        g.a.ldr(9, CTX, OFF_BRK);
        g.a.cbz(9, go);
        g.exit_imm(pc0, total);
        g.a.bind(go);
    }
}

/// Native code for a rep loop whose body is `ops` from pc0 (`Jit::rep_entry`), entered at the
/// body's start with the loop in progress.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments, clippy::vec_box)]
fn compile_rep<B: Bus>(ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], pc0: u32, mem: &JitMem, guards: &mut Vec<Box<RamGuard>>, kept: &mut Kept, profile: bool, itab: u64) -> Option<Vec<u8>> {
    if [off_reg(15), off_sp(), off_rets(), off_pc(), off_hold(), off_flags(), off_rep_count(), off_rep_end()].iter().any(|&o| o >= 16384) {
        return None;
    }
    let mut a = Asm::new();
    let exit = a.label();
    let mut g = Gen {
        a,
        mem,
        exit,
        h_read: h_read::<B> as *const () as u64,
        h_write: [h_write_w::<B, 1> as *const () as u64, h_write_w::<B, 2> as *const () as u64, h_write_w::<B, 4> as *const () as u64],
        h_pair: h_pair::<B> as *const () as u64,
        itab,
        kept,
        stops: false,
        taken: 0,
        after: None,
        checked: false,
        cold: Vec::new(),
        probe_copy: None,
    };
    g.prologue();
    ram_guard::<B>(&mut g, pc0, ops.iter().map(|o| o.len as usize).sum(), guards)?;
    let again = g.a.label();
    g.a.bind(again);
    g.take(insns(ops), pc0);
    emit_rep_lap::<B>(&mut g, ops, swaps, pc0, profile);
    g.a.b(again);
    g.colds();
    g.epilogue();
    Some(g.a.finish().iter().flat_map(|w| w.to_le_bytes()).collect())
}

/// (Only the AArch64 JIT compiles rep loops: elsewhere their bodies stay interpreted.)
#[cfg(not(target_arch = "aarch64"))]
#[allow(clippy::too_many_arguments, clippy::vec_box)]
fn compile_rep<B: Bus>(_: &[crate::BOp], _: &[(Fast, Fast, u8)], _: u32, _: &JitMem, _: &mut Vec<Box<RamGuard>>, _: &mut Kept, _: bool, _: u64) -> Option<Vec<u8>> {
    None
}

/// Native code for a block prefix of plain micro-ops (none careful), and its body's offset.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments, clippy::vec_box)]
fn compile<B: Bus>(ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: &[crate::BOp], pc0: u32, mem: &JitMem, guards: &mut Vec<Box<RamGuard>>, kept: &mut Kept, profile: bool, itab: u64, stops: Option<bool>) -> Option<(Vec<u8>, usize)> {
    for o in [off_reg(15), off_sp(), off_rets(), off_pc(), off_hold(), off_flags(), off_stop_pc(), off_stop_io(), off_stop_rest(), off_probe(16)] {
        if o >= 16384 {
            return None;
        }
    }
    let mut a = Asm::new();
    let exit = a.label();
    let mut g = Gen {
        a,
        mem,
        exit,
        h_read: h_read::<B> as *const () as u64,
        h_write: [h_write_w::<B, 1> as *const () as u64, h_write_w::<B, 2> as *const () as u64, h_write_w::<B, 4> as *const () as u64],
        h_pair: h_pair::<B> as *const () as u64,
        itab,
        kept,
        stops: stops.is_some(),
        taken: 0,
        after: None,
        checked: false,
        cold: Vec::new(),
        probe_copy: None,
    };
    // a block a probe copy can serve: plain ops one instruction each (no pair, glue or
    // if-else), so every instruction after the first has a point to stop at
    // and that ends where the runner's block from the stop would: at a jump, or short of the
    // 32 ops a block holds (`Cpu::build_block`), else the block from the stop runs on past
    // this one's end, and its checks come at another instruction
    let probe_ok = stops == Some(true) && ops.len() > 1 && then.is_empty()
        && ops.iter().all(|o| !o.glue && !o.pair_head && !matches!(o.fast, Fast::Swap { .. } | Fast::IfBlk { has_else: true, .. }))
        && (ops.len() < 32 || ops.last().is_some_and(|o| o.fast.may_jump()));
    let probe_l = probe_ok.then(|| g.a.label());
    // prologue (entry from Rust); chained blocks enter at the body
    g.prologue();
    let body = g.a.here();
    if probe_ok {
        g.a.str(ZR, SP, SLOT_STOPI);
    }
    // a runner's stretch (`Cpu::stop_pc`): entered after the call's first block, from the end
    // of a block compiled whole, this is where one of the runner's calls ends. Back to Rust
    // here when the runner could decide otherwise from here on: the stop lies in this block,
    // a helper may have reached a peripheral, the stretch is spent (`STRETCH_ROOM` short of
    // the limit), or this block isn't compiled whole (its rest runs interpreted)
    if let Some(whole) = stops {
        let (go, stop) = (g.a.label(), g.a.label());
        g.a.ldr(9, SP, SLOT_LIMIT);
        g.a.cmp(9, LEFT);
        g.a.b_cond(AC::Eq, go);
        g.a.ldr(9, CPU, off_stop_pc());
        g.a.cbz(9, go);
        if whole {
            let bytes: u32 = ops.iter().map(|o| o.len as u32).sum();
            let (inside, on) = (g.a.label(), g.a.label());
            g.a.mov32(10, pc0);
            // back at the stop pc, this block's start: the runner's own test, made here, as
            // jit_wasm.rs does. The registers and sp as when its probe began is polling with
            // nothing to do: leave (the runner stops the core). Else the lap goes on: the
            // runner would only call again with the same stretch (DUELL's core 1 came back
            // every 7 instructions).
            g.a.cmp(9, 10);
            g.a.b_cond(AC::Ne, inside);
            g.as_probed(on);
            g.a.b(stop);
            // the stop pc inside the block, past its start: leave before it, or, where the
            // probe copy serves the block, run it (below), past the runner's checks here
            g.a.bind(inside);
            g.a.sub(9, 9, 10);
            g.a.cmp_imm(9, bytes);
            if probe_ok {
                g.a.b_cond(AC::Hs, on);
                g.a.movz(10, 1, 0);
                g.a.str(10, SP, SLOT_STOPI);
            } else {
                g.a.b_cond(AC::Lo, stop);
            }
            g.a.bind(on);
            g.a.ldr(9, CPU, off_stop_io());
            g.a.cbnz(9, stop);
            g.a.cmp_imm(LEFT, crate::STRETCH_ROOM);
            g.a.b_cond(AC::Hi, go);
        }
        g.a.bind(stop);
        g.exit_imm(pc0, 0);
        g.a.bind(go);
    }
    ram_guard::<B>(&mut g, pc0, ops.iter().chain(then).map(|op| op.len as usize).sum(), guards)?;
    // the whole prefix must fit the call's limit, else back to Rust before running any of it
    g.take(insns(ops) + then.len() as u32, pc0);
    if let Some(l) = probe_l {
        g.a.ldr(9, SP, SLOT_STOPI);
        g.a.cbnz(9, l);
    }

    emit_ops::<B>(&mut g, ops, swaps, then, pc0, profile, false);
    if let Some(l) = probe_l {
        // the copy for a stop pc inside the block: which instruction it is (`STOPI`), else
        // leave as before (a stop the copy has no check before)
        g.a.bind(l);
        g.probe_copy = Some(insns(ops));
        let start = g.a.label();
        g.a.ldr(9, CPU, off_stop_pc());
        let mut q = pc0;
        for (i, op) in ops.iter().enumerate() {
            if i > 0 {
                let next = g.a.label();
                g.a.mov32(10, q);
                g.a.cmp(9, 10);
                g.a.b_cond(AC::Ne, next);
                g.a.movz(10, i as u32, 0);
                g.a.str(10, SP, SLOT_STOPI);
                g.a.b(start);
                g.a.bind(next);
            }
            q += op.len as u32;
        }
        g.exit_imm(pc0, 0);
        g.a.bind(start);
        emit_ops::<B>(&mut g, ops, swaps, then, pc0, profile, true);
    }
    g.colds();
    g.epilogue();
    Some((g.a.finish().iter().flat_map(|w| w.to_le_bytes()).collect(), body * 4))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Base, BOp};
    /// 256 bytes of RAM at 0 (no XIP); a word read at `MMIO` and up gives `mmio`, and makes the
    /// next tick due when `due_on_mmio` (a peripheral touched, as the Soc does).
    /// (`irq`: an interrupt pending; a write at `MMIO` and up sets it from the value's bit 0)
    /// (`quiet`: writes don't count as code writes, which would end a block after each)
    /// (`window`: the bytes of it compiled code is shown as RAM, `xip`: all of it shown as an XIP
    /// window as well, at 0 too: `Paths`)
    struct Memory { data: Vec<u8>, flags: Vec<u8>, version: u64, mmio: u32, due_on_mmio: bool, due: bool, irq: bool, quiet: bool, window: u32, xip: bool }
    const MMIO: u32 = 0x1000;
    /// How a lockstep test's loads and stores reach `Memory`, which the interpreter always reads
    /// and writes through the bus: all in line, as RAM (no word flagged); every word flagged as
    /// code, so each store takes the bus (`h_write`); the RAM window over the block's own code
    /// only and the data an XIP window, so loads read it there in line and stores take the bus;
    /// no window over the data at all, loads and stores both through the helpers.
    #[derive(Clone, Copy, Debug)]
    enum Paths { Inline, Flagged, Xip, Bus }
    impl Memory {
        fn new() -> Self { Self { data: vec![0; 256], flags: vec![1; 65], version: 0, mmio: 0, due_on_mmio: false, due: false, irq: false, quiet: false, window: 256, xip: false } }
        /// (the tests' blocks lie in bytes 0..32, their data from 32 up)
        fn paths(&mut self, paths: Paths) {
            self.flags.iter_mut().for_each(|f| *f = matches!(paths, Paths::Flagged) as u8);
            self.window = if matches!(paths, Paths::Xip | Paths::Bus) { 32 } else { 256 };
            self.xip = matches!(paths, Paths::Xip);
        }
        fn wrote(&mut self) { if !self.quiet { self.version += 1; } }
    }
    impl Bus for Memory {
        fn read8(&mut self, a: u32) -> u8 { self.data[a as usize] }
        // (the halfword at a & !1, as the Soc reads one)
        fn read16(&mut self, a: u32) -> u16 { let a = (a & !1) as usize; u16::from_le_bytes(self.data[a..a + 2].try_into().unwrap()) }
        fn read32(&mut self, a: u32) -> u32 {
            if a >= MMIO {
                self.due |= self.due_on_mmio;
                return self.mmio;
            }
            u32::from_le_bytes(self.data[a as usize..a as usize+4].try_into().unwrap())
        }
        fn write8(&mut self, a: u32, v: u8) {
            if a >= MMIO {
                (self.irq, self.due) = (v & 1 != 0, self.due || self.due_on_mmio);
                return;
            }
            self.data[a as usize] = v; self.wrote();
        }
        fn write16(&mut self, a: u32, v: u16) { self.data[a as usize..a as usize+2].copy_from_slice(&v.to_le_bytes()); self.wrote(); }
        fn write32(&mut self, a: u32, v: u32) { self.data[a as usize..a as usize+4].copy_from_slice(&v.to_le_bytes()); self.wrote(); }
        fn tick_room(&self) -> u64 { 1000 }
        fn next_tick_due(&self) -> bool { self.due }
        fn irq_pending(&self) -> bool { self.irq }
        fn add_ticks(&mut self, _: u64) {}
        fn code_writes(&self) -> Option<u64> { Some(self.version) }
        fn jit_mem(&mut self) -> Option<JitMem> {
            let (xip, xip_base, xip_len) = if self.xip { (self.data.as_ptr(), 0, 256) } else { (std::ptr::null(), 0x02000000, 0) };
            Some(JitMem { ram: self.data.as_mut_ptr(), ram_base: 0, ram_len: self.window, ram_code: self.flags.as_ptr(), xip, xip_base, xip_len })
        }
    }
    fn op(fast: Fast) -> BOp { BOp { fast, len: 2, careful: false, pair_head: false, glue: false, flags: false } }
    fn hot(j: &mut Jit, id: usize, pc: u32, ops: &[BOp], mem: &JitMem) -> *const u8 {
        for _ in 0..HOT { j.entry::<Memory>(id, ops, &[], None, pc, mem, true, false); }
        j.entry::<Memory>(id, ops, &[], None, pc, mem, true, false).unwrap().code
    }
    /// A dropped cache gives its mapping back: far more of them than would fit were they kept
    /// (Windows commits each one's 64 MB), and where the system can tell, the range is mapped no
    /// more (msync fails on one that is not; a range another thread's mapping took at once says
    /// nothing, so several are tried).
    #[test]
    fn a_dropped_code_cache_is_unmapped() {
        for _ in 0..4096 {
            assert!(CodeCache::new(64 << 20).is_some());
        }
        #[cfg(not(windows))]
        {
            extern "C" {
                fn msync(addr: *mut c_void, len: usize, flags: c_int) -> c_int;
            }
            let gone = (0..64).any(|_| {
                let cache = CodeCache::new(64 << 20).unwrap();
                let (base, size) = (cache.base as *mut c_void, cache.size);
                drop(cache);
                // SAFETY: msync (MS_ASYNC) of a private mapping, or of no mapping, changes nothing
                unsafe { msync(base, size, 1) != 0 }
            });
            assert!(gone, "a dropped cache's range is still mapped");
        }
    }
    /// The op a block hands to the executor's helper (and on x86-64 a chain exit's slot) is the
    /// Jit's, kept while the block's code is and gone at its reset, with the code's entries.
    #[test]
    fn what_compiled_code_refers_to_is_kept_with_it() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut cpu = Cpu::new(0); let mut j = Jit::new(false).unwrap();
        let code = hot(&mut j, 0, 0, &[op(Fast::IcfgRd { d: 3 }), op(Fast::Goto { target: 32 })], &mem);
        assert_eq!(j.kept.ops.len(), 1);
        #[cfg(target_arch = "x86_64")]
        assert_eq!(j.kept.slots.len(), 1);
        // (more of them, so the list holding the first has grown: its address stays)
        for id in 1..200 {
            hot(&mut j, id, 64, &[op(Fast::IcfgWr { s: 4 })], &mem);
        }
        cpu.sreg_store[0] = 0x155;
        assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 2);
        assert_eq!((cpu.regs[3], cpu.pc), (cpu.icfg(), 32));
        j.reset();
        assert!(j.kept.ops.is_empty() && j.body(0).is_none());
        #[cfg(target_arch = "x86_64")]
        assert!(j.kept.slots.is_empty());
    }
    /// An inline window shorter than an access holds none of it: a load or store at its base
    /// takes the bus (here one that reads 0xbb bytes and lets no write land), where a window
    /// just long enough is read and written in place.
    #[test]
    fn a_window_shorter_than_the_access_takes_the_bus() {
        struct Short { ram: [u8; 8], xip: [u8; 8], len: u32, stores: u32 }
        const RAM: u32 = 0x100;
        const XIP: u32 = 0x0300_0000;
        impl Bus for Short {
            fn read8(&mut self, _: u32) -> u8 { 0xbb }
            fn read16(&mut self, _: u32) -> u16 { 0xbbbb }
            fn read32(&mut self, _: u32) -> u32 { 0xbbbb_bbbb }
            fn write8(&mut self, _: u32, _: u8) { self.stores += 1 }
            fn write16(&mut self, _: u32, _: u16) { self.stores += 1 }
            fn write32(&mut self, _: u32, _: u32) { self.stores += 1 }
            fn tick_room(&self) -> u64 { 1000 }
            fn next_tick_due(&self) -> bool { false }
            fn jit_mem(&mut self) -> Option<JitMem> {
                Some(JitMem { ram: self.ram.as_mut_ptr(), ram_base: RAM, ram_len: self.len, ram_code: std::ptr::null(), xip: self.xip.as_ptr(), xip_base: XIP, xip_len: self.len })
            }
        }
        let mut j = Jit::new(false).unwrap();
        let mut id = 0;
        // (the block at an XIP pc: no RAM guard, so no RAM under it)
        let mut go = |fast: Fast, bus: &mut Short, base: u32| {
            let mem = bus.jit_mem().unwrap();
            let ops = [op(fast)];
            let code = (0..=HOT).find_map(|_| j.entry::<Short>(id, &ops, &[], None, 0x0200_0000, &mem, false, false)).unwrap().code;
            id += 1;
            let mut cpu = Cpu::new(0);
            (cpu.regs[1], cpu.regs[2]) = (0x4433_2211, base);
            assert_eq!(unsafe { run(code, &mut cpu, bus, &mem, 0, 1, false) }.0, 1, "{fast:?}");
            cpu.regs[0]
        };
        for w in [1u8, 2, 4] {
            let all = u32::MAX >> (32 - 8 * w as u32);
            for (len, inline) in [(w as u32 - 1, false), (w as u32, true)] {
                let mut bus = Short { ram: [0x11; 8], xip: [0x22; 8], len, stores: 0 };
                let ld = Fast::Ld { d: 0, b: Base::Reg(2), off: 0, w, signed: false };
                assert_eq!(go(ld, &mut bus, RAM), all & if inline { 0x1111_1111 } else { 0xbbbb_bbbb }, "RAM of {len}, {w} wide");
                assert_eq!(go(ld, &mut bus, XIP), all & if inline { 0x2222_2222 } else { 0xbbbb_bbbb }, "XIP of {len}, {w} wide");
                go(Fast::St { s: 1, b: Base::Reg(2), off: 0, w }, &mut bus, RAM);
                let stored = u32::from_le_bytes(bus.ram[..4].try_into().unwrap());
                let want = if inline { (0x1111_1111 & !all) | (0x4433_2211 & all) } else { 0x1111_1111 };
                assert_eq!((stored, bus.stores), (want, !inline as u32), "RAM of {len}, a store {w} wide");
            }
        }
    }
    #[test]
    fn ram_chain_rejects_changed_target_and_respects_budget() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut cpu = Cpu::new(0); let mut j = Jit::new(false).unwrap();
        let from = hot(&mut j, 0, 0, &[op(Fast::Goto { target: 32 })], &mem);
        hot(&mut j, 1, 32, &[op(Fast::MovI { d: 0, v: 42 })], &mem);
        let (_, slot, _) = unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 10, false) };
        assert!(!slot.is_null());
        unsafe { link(slot, j.body(1).unwrap()); }
        assert_eq!(unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 1);
        assert_eq!(cpu.regs[0], 0);
        assert_eq!(unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 2);
        assert_eq!(cpu.regs[0], 42);
        bus.write8(32, 1); cpu.regs[0] = 0;
        assert_eq!(unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 1);
        assert_eq!(cpu.pc, 32); assert_eq!(cpu.regs[0], 0);
    }
    /// Returns and computed jumps go straight on into the compiled body of their target through
    /// `Jit::itab`: only when the target's whole prefix fits the limit, its RAM snapshot is
    /// current, and (after a bus access) the next tick is not due; else back to Rust at the target.
    #[test]
    fn computed_jumps_continue_through_the_table() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut j = Jit::new(false).unwrap();
        let rts = hot(&mut j, 0, 0, &[op(Fast::Rts)], &mem);
        let goto = hot(&mut j, 1, 2, &[op(Fast::GotoR { r: 3 })], &mem);
        let callr = hot(&mut j, 2, 4, &[op(Fast::CallR { r: 3 })], &mem);
        let pop = hot(&mut j, 3, 6, &[op(Fast::PopRet)], &mem);
        hot(&mut j, 4, 32, &[op(Fast::MovI { d: 0, v: 42 }), op(Fast::MovI { d: 1, v: 7 })], &mem);
        let fresh = |pc: u32| { let mut c = Cpu::new(0); c.rets = pc; c.regs[3] = pc; c.sp = MMIO; c };
        for (code, what) in [(rts, "rts"), (goto, "goto R"), (callr, "call R"), (pop, "pop pc")] {
            // into the body at 32, which runs to its end (then exits there: nothing compiled at 36)
            bus.mmio = 32;
            let mut cpu = fresh(32);
            assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 3, "{what}");
            assert_eq!((cpu.regs[0], cpu.regs[1], cpu.pc), (42, 7, 36), "{what}");
            // the limit: the target's prefix does not fit, so back to Rust before it
            let mut cpu = fresh(32);
            assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 2, false) }.0, 1, "{what}");
            assert_eq!((cpu.regs[0], cpu.pc), (0, 32), "{what}");
            // nothing compiled there (and an odd pc that maps to the same entry)
            for to in [64, 33, 32 + (2 << ITAB_BITS)] {
                bus.mmio = to;
                let mut cpu = fresh(to);
                assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 1, "{what}");
                assert_eq!((cpu.regs[0], cpu.pc), (0, to), "{what}");
            }
        }
        // call R leaves its return address
        let mut cpu = fresh(32);
        unsafe { run(callr, &mut cpu, &mut bus, &mem, 0, 10, false) };
        assert_eq!(cpu.rets, 6);
        // a pop from a peripheral that makes the next tick due: leave at the target
        (bus.mmio, bus.due_on_mmio) = (32, true);
        let mut cpu = fresh(32);
        assert_eq!(unsafe { run(pop, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 1);
        assert_eq!((cpu.regs[0], cpu.pc, cpu.sp), (0, 32, MMIO + 4));
        (bus.due, bus.due_on_mmio) = (false, false);
        // the target's code changed (a write the bus counts): its guard sends it back to Rust
        bus.write8(33, 0xff);
        let mut cpu = fresh(32);
        assert_eq!(unsafe { run(rts, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 1);
        assert_eq!((cpu.regs[0], cpu.pc), (0, 32));
        // a reset forgets the table
        j.reset();
        assert!(j.itab.iter().enumerate().all(|(i, e)| e.pc == itab_empty(i).pc && itab_slot(e.pc) != i));
    }

    /// A body evicted from the table by a later one on the same entry goes back in with
    /// `relist` (as run_fast does when an exit with no chain slot lands on it), and the
    /// computed jumps enter it again.
    #[test]
    fn an_evicted_body_is_listed_again() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut j = Jit::new(false).unwrap();
        let rts = hot(&mut j, 0, 0, &[op(Fast::Rts)], &mem);
        hot(&mut j, 1, 32, &[op(Fast::MovI { d: 0, v: 42 })], &mem);
        let mut go = |to: u32| {
            let mut cpu = Cpu::new(0); cpu.rets = to;
            let k = unsafe { run(rts, &mut cpu, &mut bus, &mem, 0, 10, false) }.0;
            (k, cpu.regs[0], cpu.pc)
        };
        assert_eq!(go(32), (2, 42, 34));
        // a later body on the same entry, 32 KB on (past this bus's RAM: put there by hand)
        let other = 32 + (2 << ITAB_BITS);
        j.itab[itab_slot(32)] = ITab { pc: other, _pad: 0, body: 0 };
        assert_eq!(go(32), (1, 0, 32));
        j.relist(32, j.body(1).unwrap());
        assert_eq!(go(32), (2, 42, 34));
        assert_eq!(go(other), (1, 0, other));
    }

    /// A computed jump to 0xffff_ffff (an erased-flash function pointer, a trashed rets) whose
    /// entry is empty goes back to Rust there, as the interpreter would, not into body 0.
    #[test]
    fn computed_jump_to_all_ones_goes_back_to_rust() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut j = Jit::new(false).unwrap();
        let rts = hot(&mut j, 0, 0, &[op(Fast::Rts)], &mem);
        let mut cpu = Cpu::new(0); cpu.rets = u32::MAX;
        assert_eq!(unsafe { run(rts, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 1);
        assert_eq!(cpu.pc, u32::MAX);
    }

    /// A swapped pair (`Fast::Swap`) compiled: its second instruction, then the head. Random
    /// register-only heads and random second instructions (no jumps: those end the prefix before
    /// the pair) that `swappable_with` takes must leave what the pair rule (`exec_fast_paired`,
    /// as `step` runs a pair) leaves: registers, sp, rets, pc, memory; and the two count as two
    /// instructions (the limit, the count returned).
    #[test]
    fn compiled_swapped_pairs_match_the_pair_rule() {
        use crate::{Op, RmwOp};
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u32 };
        let ops = [Op::Add, Op::Sub, Op::RSub, Op::Or, Op::Xor, Op::And, Op::AndNot, Op::Mul, Op::Shl, Op::Shr, Op::Sar];
        let mut jit = Jit::new(false).unwrap();
        let (mut id, mut n) = (0, 0);
        while n < 3000 {
            let (x, y) = (rnd(), rnd());
            // registers 0..7 for data, 8..11 hold addresses in the test RAM (as below)
            let mut rr = { let mut z = rnd(); move || { z = z.rotate_right(3); (z % 8) as u8 } };
            let op = ops[x as usize / 32 % ops.len()];
            let head = match x % 17 {
                0 => Fast::Mov { d: rr(), s: rr() },
                1 => Fast::MovI { d: rr(), v: x },
                2 => Fast::Alu3 { d: rr(), a: rr(), b: rr(), op },
                3 => Fast::Alu3I { d: rr(), a: rr(), v: x >> 7, op },
                4 => Fast::Alu2 { d: rr(), b: rr(), op },
                5 => Fast::Alu2I { d: rr(), v: x >> 9, op },
                6 => Fast::A4 { d: rr(), s: rr(), op, rk: (x >> 5) as u8 % 3, rv: if (x >> 5) % 3 == 1 { x >> 3 } else { rr() as u32 } },
                7 => Fast::AddRI { d: rr(), s: rr(), v: x >> 4 },
                8 => Fast::ShlI { d: rr(), s: rr(), n: (x >> 8) as u8 % 32 },
                9 => Fast::SarI { d: rr(), s: rr(), n: (x >> 8) as u8 % 32 },
                10 => Fast::Ext { d: rr(), s: rr(), part: (x >> 8) as u8 % 3, signed: x & 0x100 != 0 },
                11 => Fast::BitExt { d: rr(), s: rr(), p: (x >> 8) as u8 % 32, l: (x >> 16) as u8 % 32, signed: x & 0x80 != 0 },
                12 => Fast::BitIns { d: rr(), s: rr(), p: (x >> 8) as u8 % 32, l: (x >> 16) as u8 % 32 },
                13 => Fast::Mov2 { dh: rr(), dl: rr(), sh: rr(), sl: rr() },
                14 => Fast::Mov2I { dh: rr(), dl: rr(), v: x },
                15 => Fast::Un { d: rr(), s: rr(), k: (x >> 8) as u8 % 7 },
                _ => Fast::MinMax { d: rr(), a: rr(), b: rr(), kind: (x >> 8) as u8 % 4 },
            };
            let w = [1u8, 2, 4][y as usize % 3];
            let b = 8 + (y >> 4) as u8 % 3;
            let tail = match y % 13 {
                0 => Fast::Ld { d: rr(), b: Base::Reg(b), off: (y >> 8) % 4, w, signed: y & 0x80 != 0 },
                1 => Fast::St { s: rr(), b: Base::Reg(b), off: (y >> 8) % 4, w },
                2 => Fast::LdPost { d: rr(), b, w, signed: y & 0x80 != 0, inc: 4 },
                3 => Fast::StPost { s: rr(), b, w, inc: 0xffff_fffc },
                4 => Fast::LdIdx { d: rr(), b, i: 11, sh: (y >> 8) as u8 % 3, w, signed: y & 0x80 != 0 },
                5 => Fast::StIdx { s: rr(), b, i: 11, sh: (y >> 8) as u8 % 3, w },
                6 => Fast::Rmw { b, w, op: RmwOp::Xor, off: 1, v: y },
                7 => Fast::MemA4 { b: 8, off: 4, op: Op::Add, rk: 0, rv: rr() as u32 },
                8 => Fast::LdW { d: rr(), b: 8, off: 4 },
                9 => Fast::StW { s: rr(), b: 8, off: 4 },
                10 => Fast::Alu3 { d: rr(), a: rr(), b: rr(), op },
                11 => Fast::Mov { d: rr(), s: rr() },
                _ => Fast::MovI { d: rr(), v: y },
            };
            if !head.swappable_with(tail) {
                continue;
            }
            n += 1;
            let mut bus = Memory::new(); let mut reference = Memory::new();
            for i in 32..256 { let v = rnd() as u8; bus.data[i] = v; reference.data[i] = v; }
            bus.flags.iter_mut().for_each(|f| *f = 0);
            let mem = bus.jit_mem().unwrap();
            let mut cpu = Cpu::new(0);
            for r in &mut cpu.regs[..8] { *r = if rnd() % 3 == 0 { rnd() % 40 } else { rnd() }; }
            cpu.regs[8] = 64 + (rnd() % 32) * 4; cpu.regs[9] = 65 + (rnd() % 32) * 2; cpu.regs[10] = 129 + rnd() % 64;
            cpu.regs[11] = rnd() % 16;
            let mut e = Cpu::new(0);
            e.regs = cpu.regs;
            let _ = e.exec_fast_paired(&mut reference, head, true, 2);
            let pc = e.exec_fast_paired(&mut reference, tail, false, 4).unwrap_or(4);
            // the pair alone: it fits a limit of 2, not 1
            let swap = BOp { fast: Fast::Swap { idx: 0 }, len: 4, careful: true, pair_head: true, glue: false, flags: false };
            for _ in 0..HOT { jit.entry::<Memory>(id, &[swap], &[(head, tail, 2)], None, 0, &mem, true, false); }
            let code = jit.entry::<Memory>(id, &[swap], &[(head, tail, 2)], None, 0, &mem, true, false).unwrap().code;
            id += 1;
            let regs0 = cpu.regs;
            assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 0, "{head:?} {tail:?}");
            assert_eq!(cpu.regs, regs0);
            assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 2, false) }.0, 2, "{head:?} {tail:?}");
            let regs = |c: &Cpu| c.regs.map(|r| format!("{r:08x}"));
            assert_eq!((regs(&cpu), cpu.pc), (regs(&e), pc), "{head:?} then {tail:?}");
            assert_eq!(bus.data, reference.data, "{head:?} then {tail:?}");
        }
    }

    /// A RAM body enters without `h_ram_ok` while the bus's count of code-word writes is the
    /// one its snapshot was last found current at (`RamGuard::ver`); a write the bus counts
    /// sends it to `h_ram_ok`, which compares the snapshot: still the same (the write was not to
    /// its bytes) enters, else back to Rust. A compiled store into its own code word leaves
    /// right after it, and the body is not entered again.
    #[test]
    fn ram_guards_compare_the_write_count_inline() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        bus.flags.fill(0); // (no watched words yet: compiled stores go straight to RAM)
        let mut j = Jit::new(false).unwrap();
        let ops = [op(Fast::MovI { d: 0, v: 42 }), op(Fast::St { s: 2, b: Base::Reg(1), off: 0, w: 1 })];
        let code = hot(&mut j, 0, 32, &ops, &mem);
        let guard = &j.guards[0];
        assert_eq!(guard.ver, u64::MAX);
        let fresh = |r1: u32| { let mut c = Cpu::new(32); (c.regs[1], c.regs[2]) = (r1, 0x5a); c };
        // the first entry finds the snapshot current (a call), the count is kept
        let mut cpu = fresh(200);
        assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 2);
        assert_eq!((cpu.regs[0], cpu.pc, bus.data[200]), (42, 36, 0x5a));
        assert_eq!(j.guards[0].ver, bus.version);
        // the snapshot changed behind the bus's back (no count): the inline compare enters
        // anyway (the bus counts every write that can reach code: that is what it relies on)
        bus.data[32] ^= 0xff;
        let mut cpu = fresh(200);
        assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 2);
        bus.data[32] ^= 0xff;
        // a counted write elsewhere: h_ram_ok compares, finds it current, takes the new count
        bus.write8(100, 1);
        let mut cpu = fresh(200);
        assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 2);
        assert_eq!(j.guards[0].ver, bus.version);
        // the body's store into its own code (a watched word: through the bus, which counts it):
        // it leaves right after, and the next entry finds the snapshot changed
        bus.flags[33 / 4] = 1;
        let mut cpu = fresh(33);
        assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 2);
        assert_eq!((bus.data[33], cpu.pc), (0x5a, 36));
        let mut cpu = fresh(200);
        assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 0);
        assert_eq!((cpu.regs[0], cpu.pc), (0, 32));
    }

    /// An if-else block compiled with its then-part in tow (`Jit::entry`'s `then`) against the
    /// careful path (`exec_careful`, as run_fast runs it, stopping where a tick comes due): not
    /// taken, on at the else part; taken, the then-part and past the else part, stopping there
    /// with an interrupt pending; a then-part instruction that makes the next tick due leaves
    /// right after it with the skip in pred_skips (or, the last one, past the else part).
    #[test]
    fn if_else_blocks_with_their_then_part_match_the_careful_path() {
        use crate::Op;
        let mut seed = 0x1357_9bdf_2468_ace0u64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u32 };
        let mut jit = Jit::new(false).unwrap();
        for round in 0..3000 {
            let (x, y) = (rnd(), rnd());
            let fam = [0u8, 1, 2, 4, 5, 6][x as usize % 6];
            let (rk, alt) = ((x >> 4) as u8 % 3, x & 0x100 != 0);
            let rv = if rk == 1 { rnd() % 8 } else { (x >> 9) % 4 };
            // (careful, as the decoder makes an if-else block)
            let iff = |then_d, else_d| BOp { careful: true, ..op(Fast::IfBlk { a: 0, rk, fam, alt, has_else: true, rv, then_d, else_d }) };
            // a then-part of 0-4 plain ops, a byte store to a peripheral among them now and then
            let mut then = vec![];
            for k in 0..y % 5 {
                then.push(op(match (rnd() % 4, k) {
                    (0, _) if y & 0x100 != 0 => Fast::St { s: 2, b: Base::Reg(9), off: 0, w: 1 },
                    (1, _) => Fast::Alu2I { d: 1, v: rnd() % 7, op: Op::Add },
                    (2, _) => Fast::MovI { d: 3, v: rnd() },
                    _ => Fast::St { s: 1, b: Base::Reg(8), off: 0, w: 4 },
                }));
            }
            let then_d = 2 * then.len() as u16;
            let else_d = 2 * (1 + rnd() % 4) as u16;
            let (te, ee) = (2 + then_d as u32, 2 + (then_d + else_d) as u32);
            let block = [iff(then_d, else_d)];
            let mut bus = Memory::new();
            bus.flags.fill(0);
            (bus.irq, bus.due_on_mmio) = (rnd() % 3 == 0, rnd() % 2 == 0);
            let mem = bus.jit_mem().unwrap();
            let mut cpu = Cpu::new(0);
            for r in &mut cpu.regs[..4] { *r = rnd() % 6; }
            (cpu.regs[8], cpu.regs[9], cpu.regs[2]) = (64 + 4 * (rnd() % 16), MMIO, rnd());
            let mut e = Cpu::new(0);
            e.regs = cpu.regs;
            let mut reference = Memory { data: bus.data.clone(), flags: bus.flags.clone(), version: 0, mmio: 0, due_on_mmio: bus.due_on_mmio, due: false, irq: bus.irq, quiet: false, ..Memory::new() };
            // the careful path: the if (nothing in progress), then its then-part while one is
            let (mut k, mut stop) = (1, false);
            let (mut still, _) = e.exec_careful(&mut reference, block[0].fast, false, false, 2);
            let mut at = 2;
            if still && at != te {
                for t in &then {
                    let (s2, st) = e.exec_careful(&mut reference, t.fast, false, true, at + 2);
                    (still, stop, k, at) = (s2, st, k + 1, at + 2);
                    if stop || reference.next_tick_due() {
                        break;
                    }
                }
            }
            for _ in 0..HOT { jit.entry::<Memory>(round, &block, &[], Some(&then), 0, &mem, true, false); }
            let p = jit.entry::<Memory>(round, &block, &[], Some(&then), 0, &mem, true, false).unwrap();
            assert_eq!(p.insns, 1 + then.len() as u32);
            let (got, _, got_stop) = unsafe { run(p.code, &mut cpu, &mut bus, &mem, 0, 10, false) };
            let what = format!("round {round}: {:?} then {:?}", block[0].fast, then.iter().map(|o| o.fast).collect::<Vec<_>>());
            assert_eq!((got, cpu.pc, got_stop), (k, e.pc, stop), "{what}");
            assert_eq!((cpu.regs, &cpu.pred_skips, &bus.data), (e.regs, &e.pred_skips, &reference.data), "{what}");
            let _ = (te, ee, still);
        }
    }

    /// Blocks of several ops over all 16 registers (more than the AArch64 code keeps in host
    /// registers, so some are given up and taken again mid-block), loads and stores among them,
    /// against the interpreter running the same ops one after another.
    #[test]
    fn compiled_blocks_match_interpreter() {
        blocks_match_interpreter(Paths::Inline);
    }
    /// The same blocks with their stores, or their loads and stores, through the bus's helpers
    /// (in mid-block, with registers held in host registers across each call), and with their
    /// loads through the XIP window.
    #[test]
    fn compiled_blocks_match_interpreter_off_the_inline_ram_paths() {
        for paths in [Paths::Flagged, Paths::Xip, Paths::Bus] {
            blocks_match_interpreter(paths);
        }
    }
    fn blocks_match_interpreter(paths: Paths) {
        use crate::Op;
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u32 };
        let ops = [Op::Add, Op::Sub, Op::RSub, Op::Or, Op::Xor, Op::And, Op::AndNot, Op::Mul, Op::Shl, Op::Shr, Op::Sar];
        let mut jit = Jit::new(false).unwrap();
        for case in 0..3000usize {
            // results go to 0..7 and 12..15: 8..11 keep pointing into the test RAM (8..10 bases, 11 an index)
            let dst = |x: u32| { let d = (x % 12) as u8; if d < 8 { d } else { d + 4 } };
            let mut block = vec![];
            for _ in 0..(2 + rnd() % 14) {
                let (a, b, c) = (rnd(), rnd(), rnd());
                let d = dst(a);
                let s1 = (b % 16) as u8;
                let s2 = (c % 16) as u8;
                let base = 8 + (b % 3) as u8;
                let w = [1u8, 2, 4][(c % 3) as usize];
                let p = [0u8, 1, 2, 3, 6, 7][(b % 6) as usize];
                block.push(match rnd() % 16 {
                    12 => Fast::Un { d, s: s1, k: (c % 7) as u8 },
                    13 => Fast::Div { d, a: s1, b: s2, k: (c % 4) as u8 },
                    14 => Fast::LdPair { p, b: Base::Reg(base), off: 4 * (c % 4) },
                    15 => Fast::StPair { p, b: if a & 1 != 0 { Base::Sp } else { Base::Reg(base) }, off: 4 * (c % 4) },
                    0 => Fast::Alu3 { d, a: s1, b: s2, op: ops[(a >> 8) as usize % ops.len()] },
                    1 => Fast::Alu3I { d, a: s1, v: c, op: ops[(a >> 8) as usize % ops.len()] },
                    2 => Fast::Alu2 { d, b: s2, op: ops[(a >> 8) as usize % ops.len()] },
                    3 => Fast::Mov { d, s: s1 },
                    4 => Fast::MovI { d, v: c },
                    5 => Fast::AddRI { d, s: s1, v: c },
                    6 => Fast::Ld { d, b: Base::Reg(base), off: c % 8, w, signed: a & 1 != 0 },
                    7 => Fast::St { s: s1, b: Base::Reg(base), off: c % 8, w },
                    8 => Fast::LdW { d, b: 8, off: 4 * (c % 4) },
                    9 => Fast::StW { s: s1, b: 8, off: 4 * (c % 4) },
                    10 => Fast::LdPost { d, b: base, w, signed: false, inc: 2 },
                    _ => Fast::Ext { d, s: s1, part: (c % 3) as u8, signed: a & 1 != 0 },
                });
            }
            let ops_b: Vec<BOp> = block.iter().map(|&f| op(f)).collect();
            let mut bus = Memory::new(); let mut reference = Memory::new();
            bus.quiet = true;
            for i in 32..256 { let v = rnd() as u8; bus.data[i] = v; reference.data[i] = v; }
            bus.paths(paths);
            let mem = bus.jit_mem().unwrap();
            let mut cpu = Cpu::new(0);
            for r in &mut cpu.regs { *r = rnd(); }
            cpu.regs[8] = 64 + (rnd() % 16) * 4; cpu.regs[9] = 65 + (rnd() % 16) * 2; cpu.regs[10] = 129 + rnd() % 32;
            cpu.regs[11] = rnd() % 16;
            cpu.sp = 192; cpu.rets = 0x0200_1234;
            let mut expected = Cpu::new(0);
            expected.regs = cpu.regs; expected.sp = cpu.sp; expected.rets = cpu.rets;
            let mut pc = 0;
            for &f in &block { pc = expected.exec_fast(&mut reference, f, pc + 2).unwrap_or(pc + 2); }
            expected.pc = pc;
            let code = hot(&mut jit, case, 0, &ops_b, &mem);
            assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, block.len() as u32, false) }.0, block.len() as u32, "{paths:?}: {block:?}");
            let regs = |c: &Cpu| c.regs.map(|r| format!("{r:08x}"));
            assert_eq!((regs(&cpu), cpu.pc), (regs(&expected), expected.pc), "{paths:?} case {case}: {block:?}");
            assert_eq!(bus.data, reference.data, "{paths:?} case {case}: {block:?}");
        }
    }
    #[test]
    fn a_runners_stretch_leaves_where_a_call_would_end() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut cpu = Cpu::new(0); let mut j = Jit::new(false).unwrap();
        j.stops = true;
        // 0: goto 32; 32: two ops (bytes 32..36); 64: an op, then one that runs interpreted
        let from = hot(&mut j, 0, 0, &[op(Fast::Goto { target: 32 })], &mem);
        let to = hot(&mut j, 1, 32, &[op(Fast::MovI { d: 0, v: 42 }), op(Fast::MovI { d: 1, v: 7 })], &mem);
        let from2 = hot(&mut j, 2, 96, &[op(Fast::Goto { target: 64 })], &mem);
        let careful = BOp { careful: true, ..op(Fast::Nop) };
        hot(&mut j, 3, 64, &[op(Fast::MovI { d: 2, v: 5 }), careful], &mem);
        for (code, id) in [(from, 1), (from2, 3)] {
            let (_, slot, _) = unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 100, false) };
            unsafe { link(slot, j.body(id).unwrap()); }
        }
        // (`probe`: r0 when the runner's probe began, the other registers and sp 0)
        let mut go = |code, stop_pc, stop_io, cap, probe: u32| {
            cpu.regs = [0; 16]; cpu.stop_pc = stop_pc; cpu.stop_io = stop_io;
            cpu.probe = [0; 17]; cpu.probe[0] = probe;
            let k = unsafe { run(code, &mut cpu, &mut bus, &mem, 0, cap, false) }.0;
            (k, cpu.pc, cpu.regs[0])
        };
        // no stretch, or nothing to stop for: on into the next block
        assert_eq!(go(from, 0, 0, 100, 0), (3, 36, 42));
        assert_eq!(go(from, 0x40, 0, 100, 0), (3, 36, 42));
        // back before it: the stop starts it or lies in it, a peripheral was reached, or the
        // stretch is spent (`STRETCH_ROOM` short of the limit)
        assert_eq!(go(from, 32, 0, 100, 0), (1, 32, 0));
        // (at the stop with registers other than the probe's: on, as the runner would call again)
        assert_eq!(go(from, 32, 0, 100, 1), (3, 36, 42));
        // the stop inside it (its second op): the probe copy runs to it and makes the runner's
        // test there: the registers as the probe began leave at it, else on; a peripheral
        // reached leaves at the block's entry; the stretch spent at the stop leaves at it
        assert_eq!(go(from, 34, 0, 100, 0), (3, 36, 42));
        assert_eq!(go(from, 34, 0, 100, 42), (2, 34, 42));
        assert_eq!(go(from, 34, 1, 100, 0), (1, 32, 0));
        assert_eq!(go(from, 34, 0, 2 + crate::STRETCH_ROOM, 0), (2, 34, 42));
        assert_eq!(go(from, 34, 0, 3 + crate::STRETCH_ROOM, 0), (3, 36, 42));
        assert_eq!(go(from, 36, 0, 100, 0), (3, 36, 42));
        assert_eq!(go(from, 0x40, 1, 100, 0), (1, 32, 0));
        let room = crate::STRETCH_ROOM;
        assert_eq!(go(from, 0x40, 0, 1 + room, 0), (1, 32, 0));
        assert_eq!(go(from, 0x40, 0, 2 + room, 0), (3, 36, 42));
        // a block not compiled whole: only outside a stretch
        assert_eq!(go(from2, 0, 0, 100, 0).0, 2);
        assert_eq!(go(from2, 0x1000, 0, 100, 0), (1, 64, 0));
        // never at the call's first block
        assert_eq!(go(to, 32, 1, 100, 0), (2, 36, 42));
        cpu.stop_pc = 0; cpu.stop_io = 0;
    }
    #[test]
    fn a_block_cut_at_32_ops_has_no_probe_copy() {
        // 32 plain ops from 32 (the most a block holds, not ended by a jump): the runner's
        // block from a stop inside it runs on past its end, so a stretch with the stop there
        // still leaves before it, as before the probe copies (the copy would end the call
        // at this block's end)
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut cpu = Cpu::new(0); let mut j = Jit::new(false).unwrap();
        j.stops = true;
        let from = hot(&mut j, 0, 0, &[op(Fast::Goto { target: 32 })], &mem);
        let long: Vec<BOp> = (0..32).map(|i| op(Fast::MovI { d: (i % 8) as u8, v: i })).collect();
        hot(&mut j, 1, 32, &long, &mem);
        let (_, slot, _) = unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 200, false) };
        unsafe { link(slot, j.body(1).unwrap()); }
        cpu.regs = [0; 16]; cpu.probe = [0; 17]; cpu.stop_pc = 34; cpu.stop_io = 0;
        let k = unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 200, false) }.0;
        assert_eq!((k, cpu.pc), (1, 32));
        cpu.stop_pc = 0;
    }
    #[test]
    fn a_probe_copy_ends_the_runners_call_at_the_stop() {
        // 0: goto 32; 32: a load that reaches a peripheral (the next tick then due), then two
        // ops; the stop at the third (36). Leaving after the load, the call in progress ends at
        // the stop, 1 instruction on (`Cpu::stop_rest`), not at the block's end (2)
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut cpu = Cpu::new(0); let mut j = Jit::new(false).unwrap();
        j.stops = true;
        let from = hot(&mut j, 0, 0, &[op(Fast::Goto { target: 32 })], &mem);
        hot(&mut j, 1, 32, &[op(Fast::LdW { d: 0, b: 1, off: 0 }), op(Fast::MovI { d: 2, v: 5 }), op(Fast::MovI { d: 3, v: 6 })], &mem);
        let (_, slot, _) = unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 100, false) };
        unsafe { link(slot, j.body(1).unwrap()); }
        bus.due_on_mmio = true; bus.mmio = 77;
        cpu.regs = [0; 16]; cpu.regs[1] = MMIO; cpu.probe = [0; 17];
        cpu.stop_pc = 36; cpu.stop_io = 0; cpu.stop_rest = 0;
        let k = unsafe { run(from, &mut cpu, &mut bus, &mem, 0, 100, false) }.0;
        assert_eq!((k, cpu.pc, cpu.regs[0], cpu.stop_rest), (2, 34, 77, 1));
        cpu.stop_pc = 0;
    }
    #[test]
    fn code_store_exits_before_following_instruction() {
        let mut bus = Memory::new(); let mem = bus.jit_mem().unwrap();
        let mut cpu = Cpu::new(0); let mut j = Jit::new(false).unwrap();
        cpu.regs[0] = 123; cpu.regs[1] = 2;
        j.stops = true;
        let code = hot(&mut j, 0, 0, &[
            op(Fast::St { s: 0, b: Base::Reg(1), off: 0, w: 4 }),
            op(Fast::MovI { d: 2, v: 99 }), op(Fast::MovI { d: 3, v: 98 })], &mem);
        assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 10, false) }.0, 1);
        assert_eq!(cpu.pc, 2); assert_eq!(cpu.regs[2], 0);
        assert_eq!(bus.read32(2), 123); assert_eq!(bus.version, 1);
        // (a runner's stretch learns where the block would have ended)
        assert_eq!(cpu.stop_rest, 2);
    }
    #[test]
    fn direct_ops_match_interpreter_with_aliases_and_edge_fields() {
        let mut cases = vec![Fast::SpAdd { v: u32::MAX - 3 }, Fast::RFromSp { d: 0, v: 17 },
            Fast::Mov2 { dh: 1, dl: 0, sh: 0, sl: 1 }, Fast::Mov2I { dh: 0, dl: 1, v: 0x80000001 },
            Fast::PopRets, Fast::Tb { r: 0, half: false }, Fast::Tb { r: 0, half: true }];
        for n in [0, 3, 4, 15] { cases.push(Fast::PushRets { n }); cases.push(Fast::PopPc { n }); }
        for p in [0, 1, 15, 31] { for l in [0, 1, 16, 31] {
            for signed in [false, true] { cases.push(Fast::BitExt { d: 1, s: 1, p, l, signed }); }
            cases.push(Fast::BitIns { d: 1, s: 1, p, l });
            cases.push(Fast::BitIns { d: 1, s: 2, p, l });
        }}
        let mut j = Jit::new(false).unwrap();
        for (id, fast) in cases.into_iter().enumerate() {
            let mut bus = Memory::new(); let mut reference = Memory::new();
            for i in 128..256 { bus.data[i] = i as u8; reference.data[i] = i as u8; }
            let mem = bus.jit_mem().unwrap();
            let mut cpu = Cpu::new(0); let mut expected = Cpu::new(0);
            cpu.regs = [0x87654321; 16]; cpu.regs[0] = 128; cpu.regs[2] = 0xfedcba98;
            cpu.sp = 192; cpu.rets = 0x12345678;
            expected.regs = cpu.regs; expected.sp = cpu.sp; expected.rets = cpu.rets;
            expected.pc = expected.exec_fast(&mut reference, fast, 2).unwrap_or(2);
            let code = hot(&mut j, id, 0, &[op(fast)], &mem);
            assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 1, "{fast:?}");
            assert_eq!((cpu.regs, cpu.sp, cpu.rets, cpu.pc), (expected.regs, expected.sp, expected.rets, expected.pc), "{fast:?}");
            assert_eq!(bus.data, reference.data, "{fast:?}");
        }
    }

    /// Every micro-op the compilers emit inline (and some through the executor), each alone in a block, from random registers
    /// (floats among them: NaN, both zeros, infinities, out of the integers' range): compiled
    /// code and the interpreter must leave the same registers, sp, rets, pc, memory and interrupt
    /// state (`ie`, icfg).
    #[test]
    fn compiled_ops_match_interpreter_from_random_state() {
        ops_match_interpreter_from_random_state(Paths::Inline);
    }
    /// The same ops with their stores, or their loads and stores, through the bus's helpers
    /// (a store there counts as a code write: the code leaves after the op), and with their
    /// loads through the XIP window.
    #[test]
    fn compiled_ops_match_interpreter_off_the_inline_ram_paths() {
        for paths in [Paths::Flagged, Paths::Xip, Paths::Bus] {
            ops_match_interpreter_from_random_state(paths);
        }
    }
    fn ops_match_interpreter_from_random_state(paths: Paths) {
        use crate::{Cond, Op, RmwOp};
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; seed as u32 };
        let floats = [0.0f32, -0.0, 1.0, -1.5, 0.5, f32::NAN, -f32::NAN, f32::INFINITY, f32::NEG_INFINITY,
            2147483648.0, -2147483904.0, 4294967296.0, 3e9, -3e9, 1e-40, 65536.25, f32::MAX, f32::MIN];
        let ops = [Op::Add, Op::Sub, Op::RSub, Op::Or, Op::Xor, Op::And, Op::AndNot, Op::Mul, Op::Shl, Op::Shr, Op::Sar];
        let conds = [Cond::Eq, Cond::Ne, Cond::LtU, Cond::GtU, Cond::LeU, Cond::GeU, Cond::LtS, Cond::GtS, Cond::LeS, Cond::GeS,
            Cond::FEq, Cond::FUne, Cond::FLt, Cond::FUge, Cond::FLe, Cond::FUgt, Cond::FGe, Cond::FUlt, Cond::FGt, Cond::FUle];
        let rmws = [RmwOp::Mov, RmwOp::Or, RmwOp::And, RmwOp::Xor, RmwOp::Add, RmwOp::Sub];
        // registers 8..15 hold addresses inside the test RAM (word, halfword, odd)
        let mut cases = vec![];
        for &op in &ops {
            cases.push(Fast::Alu3 { d: 0, a: 1, b: 2, op });
            cases.push(Fast::Alu3 { d: 1, a: 1, b: 1, op });
            cases.push(Fast::Alu3I { d: 0, a: 1, v: 0xffff_fff3, op });
            cases.push(Fast::Alu3I { d: 0, a: 1, v: 33, op });
            cases.push(Fast::Alu2 { d: 3, b: 2, op });
            cases.push(Fast::Alu2I { d: 3, v: 7, op });
            for rk in 0..3 { cases.push(Fast::A4 { d: 4, s: 5, op, rk, rv: if rk == 1 { 0x8000_0001 } else { 6 } }); }
            cases.push(Fast::MemA4 { b: 8, off: 4, op, rk: 0, rv: 2 });
        }
        for &cond in &conds {
            cases.push(Fast::BrR { a: 1, b: 2, cond, target: 0x40 });
            cases.push(Fast::BrR { a: 1, b: 1, cond, target: 0x40 });
            // (compares with an immediate and decrement-branches are integer only, as decoded)
            if !cond.is_float() {
                cases.push(Fast::BrI { a: 1, v: 0x8000_0000, cond, target: 0x40 });
                cases.push(Fast::DecBr { r: 3, cond, v: 5, target: 0x40 });
            }
        }
        for fop in [0u8, 1, 2, 3, 5, 6, 7, 8, 0x0f, 0x1f, 0x2f, 0x3f, 0x4f, 0x5f, 0x6f, 0x7f, 0x8f, 0x9f, 0xcf, 0xdf, 0xef, 0xff] { // (the ops fm1-isa decodes)
            cases.push(Fast::FOp { d: 0, a: 1, b: 2, op: fop });
            cases.push(Fast::FOp { d: 0, a: 1, b: 1, op: fop });
        }
        for kind in 0..4 { cases.push(Fast::MinMax { d: 0, a: 1, b: 2, kind }); }
        for k in 0..7 { cases.push(Fast::Un { d: 0, s: 1, k }); cases.push(Fast::Un { d: 1, s: 1, k }); }
        for k in 0..4 { cases.push(Fast::Div { d: 0, a: 1, b: 2, k }); cases.push(Fast::Div { d: 2, a: 2, b: 2, k }); }
        for on in [false, true] { cases.push(Fast::SetIe { on }); }
        for (p, b) in [(0, Base::Reg(8)), (1, Base::Reg(9)), (3, Base::Reg(10)), (2, Base::Sp)] {
            for off in [0u32, 4, 6, 0xffff_fffc] { cases.push(Fast::LdPair { p, b, off }); cases.push(Fast::StPair { p, b, off }); }
        }
        // (a pair that holds its own base: the address is taken before the first load)
        cases.push(Fast::LdPair { p: 4, b: Base::Reg(8), off: 4 });
        cases.push(Fast::StPair { p: 4, b: Base::Reg(9), off: 0 });
        for part in 0..3 { for signed in [false, true] { cases.push(Fast::Ext { d: 0, s: 1, part, signed }); } }
        for n in [0, 1, 31] { cases.push(Fast::ShlI { d: 0, s: 1, n }); cases.push(Fast::SarI { d: 0, s: 1, n }); }
        for mk in 0..3 { for ne in [false, true] { cases.push(Fast::BitBr { r: 1, mk, ne, mv: if mk == 1 { 0x10 } else { 2 }, target: 0x40 }); } }
        for (rk, rv) in [(0, 2), (1, 0x80), (2, 2)] { for fam in [0, 1, 2, 4, 5, 6] { for alt in [false, true] {
            cases.push(Fast::IfBlk { a: 1, rk, fam, alt, has_else: false, rv, then_d: 6, else_d: 0 });
        } } }
        for w in [1u8, 2, 4] { for b in [8u8, 9, 10] { for signed in [false, true] {
            cases.push(Fast::Ld { d: 0, b: Base::Reg(b), off: 2, w, signed });
            cases.push(Fast::LdIdx { d: 0, b, i: 11, sh: 1, w, signed });
            cases.push(Fast::LdPost { d: 0, b, w, signed, inc: 4 });
            cases.push(Fast::LdPost { d: b, b, w, signed, inc: 4 });
            for (d, i) in [(0, 11), (0, 16), (b, 11), (b, 16), (11, 11)] {
                cases.push(Fast::LdPre { d, b, i, w, signed, inc: 0xffff_fffe });
            }
            for (d, i) in [(0, 11), (b, 11), (11, 11), (0, b)] { cases.push(Fast::LdPostR { d, b, i, w, signed }); }
        }
            cases.push(Fast::St { s: 1, b: Base::Reg(b), off: 2, w });
            cases.push(Fast::St { s: 1, b: Base::Sp, off: 4, w });
            cases.push(Fast::StIdx { s: 1, b, i: 11, sh: 2, w });
            cases.push(Fast::StPost { s: 1, b, w, inc: 0xffff_fffe });
            for (s, i) in [(1, 11), (1, 16), (b, 11), (b, 16), (11, 11)] { cases.push(Fast::StPre { s, b, i, w, inc: 4 }); }
            for (s, i) in [(1, 11), (b, 11), (11, 11), (1, b)] { cases.push(Fast::StPostR { s, b, i, w }); }
            for &op in &rmws { cases.push(Fast::Rmw { b, w, op, off: 1, v: 0x1234_80ff }); }
        } }
        for (p, l) in [(0, 0), (0, 8), (1, 1), (7, 9), (16, 16), (31, 0), (31, 1), (3, 31)] {
            for signed in [false, true] { cases.push(Fast::BitExt { d: 0, s: 1, p, l, signed }); }
            cases.push(Fast::BitIns { d: 0, s: 1, p, l });
        }
        for n in [0, 3, 4, 7, 15] { cases.push(Fast::PushRets { n }); cases.push(Fast::PopPc { n }); }
        for half in [false, true] { cases.push(Fast::Tb { r: 8, half }); }
        // block moves off r8 (a word in RAM): one word, a run, gaps, and the base in its own list
        for mask in [0x0001u16, 0x0003, 0x00f0, 0x8421, 0x0103, 0x0100] { for store in [false, true] {
            for post in [false, true] { for down in [false, true] {
                cases.push(Fast::BlockMove { base: 8, mask, store, post, down });
            } }
        } }
        for v in [5, 0x8000_0000] { cases.push(Fast::Mov2I { dh: 0, dl: 1, v }); cases.push(Fast::MovI { d: 2, v }); }
        cases.extend([Fast::Nop, Fast::Mov { d: 0, s: 1 }, Fast::AddRI { d: 0, s: 1, v: 0xffff_fffc },
            Fast::Mov2 { dh: 0, dl: 1, sh: 1, sl: 2 }, Fast::SpAdd { v: 0xffff_fff0 }, Fast::RFromSp { d: 0, v: 8 },
            Fast::BrIEq { a: 1, v: 3, target: 0x40 }, Fast::BrINe { a: 1, v: 3, target: 0x40 },
            Fast::Goto { target: 0x40 }, Fast::Call { target: 0x40 }, Fast::Rts,
            Fast::LdW { d: 0, b: 8, off: 4 }, Fast::LdWSp { d: 0, off: 8 }, Fast::LdBu { d: 0, b: 10, off: 3 },
            Fast::StW { s: 1, b: 8, off: 4 }, Fast::StWSp { s: 1, off: 8 },
            Fast::PopRets, Fast::PushRet, Fast::PopRet,
            Fast::CallR { r: 1 }, Fast::CallR { r: 8 }, Fast::GotoR { r: 2 }, Fast::GotoR { r: 9 },
            Fast::SetIe { on: false }, Fast::SetIe { on: true }, Fast::IcfgRd { d: 3 }, Fast::IcfgWr { s: 4 }]);
        // (route 22: rev8, rev16, revs inline, popcnt through the executor; into another and the same register)
        for form in 0..4u32 { for d in [0u32, 1] { cases.push(Fast::Raw { route: 22, raw: d << 28 | 1 << 24 | form << 22 | 0xe070 }); } }
        let mut jit = Jit::new(false).unwrap();
        for (j, mut fast) in cases.into_iter().enumerate() {
            for round in 0..24 {
                let mut bus = Memory::new(); let mut reference = Memory::new();
                // (bytes 0..32 stay 0: the block's own code, which its RAM guard checks)
                for i in 32..256 { let v = rnd() as u8; bus.data[i] = v; reference.data[i] = v; }
                bus.paths(paths);
                let mem = bus.jit_mem().unwrap();
                let mut cpu = Cpu::new(0);
                for r in &mut cpu.regs[..8] {
                    *r = match rnd() % 4 { 0 => floats[rnd() as usize % floats.len()].to_bits(), 1 => rnd() % 40, _ => rnd() };
                }
                if round % 3 == 0 { cpu.regs[2] = cpu.regs[1]; }
                cpu.regs[8] = 64 + (rnd() % 32) * 4; cpu.regs[9] = 65 + (rnd() % 32) * 2; cpu.regs[10] = 129 + rnd() % 64;
                cpu.regs[11] = rnd() % 16;
                cpu.sp = 192; cpu.rets = 0x0200_1234;
                // (the interrupt state `cli`, `sti` and icfg read and write)
                cpu.ie = rnd() & 1 != 0; cpu.sreg_store[0] = rnd(); cpu.irq_levels = (0..rnd() % 3).map(|_| (rnd() % 8) as u8).collect();
                if let Fast::DecBr { ref mut v, .. } = fast { *v = cpu.regs[3].wrapping_sub(1); }
                // (a divisor of 0 and i32::MIN for the divisions and abs now and then)
                if round % 6 == 1 { cpu.regs[2] = 0; }
                if round % 6 == 2 { cpu.regs[1] = 0x8000_0000; cpu.regs[2] = u32::MAX; }
                cpu.ie = round % 2 == 0;
                let mut expected = Cpu::new(0);
                expected.regs = cpu.regs; expected.sp = cpu.sp; expected.rets = cpu.rets;
                (expected.ie, expected.sreg_store, expected.irq_levels) = (cpu.ie, cpu.sreg_store, cpu.irq_levels.clone());
                expected.pc = expected.exec_fast(&mut reference, fast, 2).unwrap_or(2);
                let code = hot(&mut jit, j * 24 + round, 0, &[op(fast)], &mem);
                assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 1, "{paths:?}: {fast:?}");
                let regs = |c: &Cpu| c.regs.map(|r| format!("{r:08x}"));
                assert_eq!((regs(&cpu), cpu.sp, cpu.rets, cpu.pc, cpu.ie), (regs(&expected), expected.sp, expected.rets, expected.pc, expected.ie),
                    "{paths:?} case {j} round {round}: {fast:?}");
                assert_eq!((cpu.ie, cpu.sreg_store), (expected.ie, expected.sreg_store), "{paths:?} case {j} round {round}: {fast:?}");
                assert_eq!(bus.data, reference.data, "{paths:?} case {j} round {round}: {fast:?}");
            }
        }
    }

    /// The ops whose flags are read later (`BOp::flags`), and the saturating add and subtract
    /// (route 39), against the executor: registers and flags, with every alias of the registers,
    /// carry in set and clear, and the edges of the signed and unsigned ranges.
    #[test]
    fn flags_and_saturating_ops_match_the_executor() {
        use crate::Op;
        let mut seed = 0x1357_9bdf_2468_ace1u64;
        let mut rnd = move || { seed ^= seed << 13; seed ^= seed >> 7; seed ^= seed << 17; (seed >> 16) as u32 };
        let edges = [0u32, 1, 2, 31, 32, 0x7fff_ffff, 0x8000_0000, 0x8000_0001, 0xffff_ffff, 0xffff_fffe];
        let (mut cases, all) = (vec![], [Op::Add, Op::Sub, Op::RSub, Op::Or, Op::Xor, Op::And, Op::AndNot, Op::Mul, Op::Shl, Op::Shr, Op::Sar]);
        for (d, a, b) in [(0u8, 1u8, 2u8), (1, 1, 2), (2, 1, 2), (0, 1, 1), (1, 1, 1)] {
            for &op in &all {
                cases.push((Fast::Alu3 { d, a, b, op }, true));
                cases.push((Fast::Alu2 { d, b, op }, true));
                for rk in 0..3 { cases.push((Fast::A4 { d, s: a, op, rk, rv: if rk == 1 { 0x8000_0001 } else { b as u32 } }, true)); }
                for v in [0, 1, 0x7fff_ffff, 0x8000_0000, 0xffff_ffff] {
                    cases.push((Fast::Alu3I { d, a, v, op }, true));
                    cases.push((Fast::Alu2I { d, v, op }, true));
                }
            }
            for v in [0, 1, 0x8000_0000, 0xffff_fffc] { cases.push((Fast::AddRI { d, s: a, v }, true)); }
            for sub in [false, true] {
                cases.push((Fast::AddC { d, a, b, sub }, true));
                cases.push((Fast::AddC { d, a, b, sub }, false));
                cases.push((Fast::Raw { route: 39, raw: (d as u32) << 28 | (b as u32) << 24 | (a as u32) << 20 | (sub as u32) << 19 }, false));
            }
        }
        let mut bus = Memory::new();
        let mem = bus.jit_mem().unwrap();
        let mut jit = Jit::new(false).unwrap();
        for (j, (fast, flags)) in cases.into_iter().enumerate() {
            let code = hot(&mut jit, j, 0, &[BOp { flags, ..op(fast) }], &mem);
            for i in 0..160 {
                let mut cpu = Cpu::new(0);
                for r in &mut cpu.regs { *r = rnd(); }
                if i < 100 { (cpu.regs[1], cpu.regs[2]) = (edges[i / 10], edges[i % 10]); }
                cpu.flags = rnd() & 15;
                let mut want = Cpu::new(0);
                (want.regs, want.flags) = (cpu.regs, cpu.flags);
                let before = cpu.regs;
                want.exec_fast(&mut Memory::new(), fast, 2);
                assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 1, "{fast:?}");
                assert_eq!(cpu.regs, want.regs, "{fast:?} from {before:x?}");
                if flags {
                    assert_eq!(cpu.flags, want.flags, "{fast:?}'s flags from {before:x?}");
                }
            }
        }
    }
}
