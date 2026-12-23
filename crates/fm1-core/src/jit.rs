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

// (the x86-64 backend, jit/x64.rs, uses only part of what the AArch64 one shares here)
#![cfg_attr(target_arch = "x86_64", allow(dead_code))]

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

/// The x86-64 backend's `compile`, in the AArch64 one's shape. It has no register hint,
/// fall-through blocks or rep-loop bodies: a hint and fall-through blocks are left out (as the
/// AArch64 one does when it can't use them; no parts, no skip), and a rep body is not compiled
/// (`Jit::rep_entry` gets no code, so the interpreter runs the loop).
#[cfg(target_arch = "x86_64")]
#[allow(clippy::too_many_arguments, clippy::vec_box)]
fn compile<B: Bus>(ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: &[crate::BOp], pc0: u32, mem: &JitMem, guards: &mut Vec<Box<RamGuard>>, kept: &mut Kept, profile: bool, itab: u64, stops: Option<bool>, _hint: Option<[u32; 16]>, _ext: &[(u32, Vec<crate::BOp>)], rep: Option<u32>) -> Option<(Vec<u8>, usize, usize, usize)> {
    if rep.is_some() {
        return None;
    }
    let (code, body) = x64::compile::<B>(ops, swaps, then, pc0, mem, guards, kept, profile, itab, stops)?;
    Some((code, body, 0, 0))
}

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
    /// A second RAM to read and write directly (the FM-1's SRAM2), on the same terms as
    /// `ram` but with no code in it (no flags: the bus counts no code writes there): `ram2_len`
    /// bytes from guest `ram2_base`; a length of 0: none. Compiled code tries it on a load's or
    /// store's way to the bus (`Gen::emit_cold`), where it would otherwise call the bus.
    pub ram2: *mut u8,
    pub ram2_base: u32,
    pub ram2_len: u32,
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
/// `take_mmio`'s kinds past `jit_mmio`'s words (the "bits a read clears" slot)
const MMIO_T4: u32 = u32::MAX;
const MMIO_PTR: u32 = u32::MAX - 1;
const OFF_EXTRA: u32 = std::mem::offset_of!(Ctx, extra) as u32;
const OFF_SYNCED: u32 = std::mem::offset_of!(Ctx, synced) as u32;
const OFF_BUS: u32 = 8;
const OFF_BRK: u32 = 24;
const OFF_SLOT: u32 = 32;
const OFF_VER: u32 = 40;
const OFF_PRED: u32 = 56;
const _: () = assert!(std::mem::offset_of!(Ctx, pred) == OFF_PRED as usize);
const _: () = assert!(std::mem::offset_of!(Ctx, ver) == OFF_VER as usize);
const _: () = assert!(std::mem::offset_of!(Ctx, brk) == OFF_BRK as usize);
const _: () = assert!(std::mem::offset_of!(Ctx, bus) == OFF_BUS as usize);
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
    /// the split layout's chunk (`alloc_split`): hot code taken from `lo` up, cold from `hi` down
    lo: usize,
    hi: usize,
}

/// The split layout's chunk: a `tbz`/`tbnz` reaches 32 KB, and every branch between a unit's
/// hot and cold code stays inside its chunk.
#[cfg(target_arch = "aarch64")]
const SPLIT_CHUNK: usize = 32 << 10;

/// Compiled units laid out split (FM1_JIT_SPLIT=1/0; default on on Linux, off elsewhere): each
/// unit's hot code (its body, up to its out-of-line paths) packed with the other units' hot
/// code, and its entry from Rust, its out-of-line paths and its exit in a cold stream
/// (`Asm::finish_split`). The hot code that runs then fills fewer instruction-cache lines: on the
/// TrimUI Brick's Cortex-A53 (32 KB L1I, half of the main thread's cycles waiting on
/// instruction fetch) SHRUB ran 16% faster, Baud Girl 5%; on Apple silicon (192 KB L1I) 13%
/// slower, so not there by default.
#[cfg(target_arch = "aarch64")]
pub(crate) fn jit_split() -> bool {
    static V: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| match std::env::var("FM1_JIT_SPLIT") {
        Ok(v) => v != "0",
        Err(_) => cfg!(any(target_os = "linux", target_os = "android")),
    });
    *V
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
        Some(CodeCache { base: p as *mut u8, size, used: 0, lo: 0, hi: 0 })
    }

    /// Room for a unit laid out split: (hot, cold) byte offsets in one chunk, a new one when the
    /// current one has no room. None: no room at all, or a unit too big for a chunk.
    #[cfg(target_arch = "aarch64")]
    fn alloc_split(&mut self, hot: usize, cold: usize) -> Option<(usize, usize)> {
        if hot + cold > SPLIT_CHUNK {
            return None;
        }
        if self.hi - self.lo < hot + cold {
            if self.used + SPLIT_CHUNK > self.size {
                return None;
            }
            (self.lo, self.hi) = (self.used, self.used + SPLIT_CHUNK);
            self.used += SPLIT_CHUNK;
        }
        let at = (self.lo, self.hi - cold);
        self.lo += hot;
        self.hi -= cold;
        Some(at)
    }

    /// Write words at byte offset `off` (inside room `alloc_split` gave).
    #[cfg(target_arch = "aarch64")]
    fn write_at(&mut self, off: usize, words: &[u32]) -> *const u8 {
        let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
        let bytes = code.len();
        assert!(off + bytes <= self.size);
        // SAFETY: as `write`, at an offset `alloc_split` handed out
        unsafe {
            let dst = self.base.add(off);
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
                flush_icache(dst, bytes);
            }
            #[cfg(windows)]
            std::ptr::copy_nonoverlapping(code.as_ptr(), dst, bytes);
            dst as *const u8
        }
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
    /// the core's registers as a block about to compile begins (`Cpu::run_fast` sets them):
    /// where its loads will likely read, RAM or XIP (`Gen::xip_first`)
    pub(crate) hint: Option<[u32; 16]>,
    /// the blocks that fall through from the one about to be compiled (`compile`'s `ext`),
    /// set by the caller for that one compile
    pub(crate) ext: Vec<(u32, Vec<crate::BOp>)>,
    /// body -> bytes of its limit check at its start: a forward chain goes in past it
    /// (`fwd_entry`, FM1_LOOP_BUDGET)
    fast: std::collections::HashMap<usize, u32>,
    /// the bus's code-write count the code was compiled under (`code_ver`, without RAM guards)
    ver_seen: Option<Option<u64>>,
    /// rep blocks' bodies compiled as loops of their own (`rep_entry`), by the body's start pc
    reps: std::collections::HashMap<u32, Entry>,
    /// the rep block's end for the unit about to be compiled (`rep_entry`), for `compile`
    rep_next: Option<u32>,
    /// units compiled ahead from a warm list (`precompile`), and rep loops
    /// (`precompile_rep`), by pc: installed when the run compiles a unit there, if it would compile
    /// the same (`take_pending`)
    pending: std::collections::HashMap<u32, Pending>,
    rep_pending: std::collections::HashMap<u32, Pending>,
    /// while compiling ahead: the computed jumps' table entries a body would have made,
    /// made at its install instead
    defer: Option<Vec<(u32, *const u8)>>,
}

/// A unit compiled ahead (`Jit::precompile`): what it was compiled from besides the block's
/// ops (`crate::unit_inputs`), the registers the code generator read of the hint and their values,
/// the result, and its computed jumps' table entries.
struct Pending {
    inputs: String,
    hint: Vec<(u8, u32)>,
    e: Entry,
    list: Vec<(u32, *const u8)>,
}

/// Compiling ahead stops once the code cache holds this much (64 MB in all): what the
/// session compiles itself keeps the room it had.
const PENDING_ROOM: usize = 24 << 20;

/// Of every core in the process: units installed from a warm list's compile ahead, and
/// those compiled afresh although one was pending (the registers the hint read differed; the
/// inputs differed).
pub static WARM_STATS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// FM1_JIT_REP (default on; 0 off): `rep` is a micro-op (`Fast::Rep`) and a rep block's body
/// runs as compiled code that loops itself (`Jit::rep_entry`), not one careful op and one block
/// lookup at a time.
pub(crate) fn rep_on() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_JIT_REP").map_or(true, |v| v != "0"));
    *ON
}

/// FM1_JIT_REP_MIN: the laps a rep must have left for its compiled body to be entered (fewer:
/// the careful path runs them, cheaper than an entry into compiled code and back)
pub(crate) fn rep_min() -> u32 {
    static V: std::sync::LazyLock<u32> = std::sync::LazyLock::new(|| std::env::var("FM1_JIT_REP_MIN").ok().and_then(|v| v.parse().ok()).unwrap_or(1));
    *V
}

/// May this op be in a rep body compiled as a loop (`Jit::rep_entry`)? What a compiled prefix
/// takes plain, run straight through: no jump, no pair, nothing careful, no flags read (the
/// flags' liveness is worked out in program order, not round the loop).
pub(crate) fn rep_body_op(o: &crate::BOp) -> bool {
    !o.careful && !o.pair_head && !o.glue && !o.fast.may_jump() && !o.fast.reads_flags()
        && !matches!(o.fast, Fast::Swap { .. } | Fast::IfBlk { .. })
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

thread_local! {
    /// the guest registers whose values as the block began (`Jit::hint`) the code
    /// generator has read since `hint_used_take` (a warm list records them: `crate::warm`)
    static HINT_USED: std::cell::Cell<u16> = const { std::cell::Cell::new(0) };
}

/// The code generator reads `Gen::hint[r]`.
#[inline]
fn hint_read(r: u8) {
    HINT_USED.with(|h| h.set(h.get() | 1 << (r & 15)));
}

/// The registers whose hints were read since the last call (then cleared).
pub(crate) fn hint_used_take() -> u16 {
    HINT_USED.with(|h| h.replace(0))
}

impl Jit {
    pub fn new(profile: bool) -> Option<Jit> {
        // (the mapping first: a host that refuses it gets None before anything else is made)
        let cache = CodeCache::new(64 << 20)?;
        let itab = (0..1 << ITAB_BITS).map(itab_empty).collect();
        Some(Jit { cache, state: Vec::new(), guards: Vec::new(), kept: Kept::default(), profile, itab, stops: false, hint: None, ext: Vec::new(), fast: Default::default(), ver_seen: None, reps: Default::default(), rep_next: None, pending: Default::default(), rep_pending: Default::default(), defer: None })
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

    /// (`Cpu::warm_apply`) Has block `id` not been compiled (nor refused) yet?
    pub(crate) fn is_cold(&self, id: usize) -> bool {
        !matches!(self.state.get(id), Some(Entry::Code(..) | Entry::No))
    }

    /// Will `rep_entry` compile the rep loop at pc0 on its next call? (`None`: it has
    /// been compiled or refused.)
    pub(crate) fn rep_cold(&self, pc0: u32) -> Option<bool> {
        match self.reps.get(&pc0) {
            None => Some(HOT <= 1),
            Some(Entry::Cold(c)) => Some(c + 1 >= HOT),
            _ => None,
        }
    }

    /// (`Cpu::warm_apply`) Compile the block at pc0 (`ops`) ahead, as `entry` would compile
    /// it with the hint (`self.hint`) and fall-through blocks (`self.ext`) the caller set, but keep
    /// it aside: `entry` installs it when it compiles a block at pc0, if it would compile the same.
    /// Nothing the run sees changes now (no block's state, not the computed jumps' table). False:
    /// not compiled (pending already, or the cache past `PENDING_ROOM`).
    pub(crate) fn precompile<B: Bus>(&mut self, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: Option<&[crate::BOp]>, pc0: u32, mem: &JitMem, table: bool) -> bool {
        if self.pending.contains_key(&pc0) || self.cache.used > PENDING_ROOM {
            self.ext = Vec::new();
            return false;
        }
        let inputs = crate::unit_inputs(ops, swaps, then, &self.ext, pc0, table);
        hint_used_take();
        self.defer = Some(Vec::new());
        let e = self.compile_entry::<B>(ops, swaps, then, pc0, mem, table);
        let list = self.defer.take().unwrap_or_default();
        let used = hint_used_take();
        let h = self.hint.unwrap_or_default();
        let hint = (0..16u8).filter(|r| used >> r & 1 != 0).map(|r| (r, h[r as usize])).collect();
        self.ext = Vec::new();
        self.pending.insert(pc0, Pending { inputs, hint, e, list });
        true
    }

    /// `precompile` for a rep loop (`rep_entry`'s compile: no hint, no table entry).
    pub(crate) fn precompile_rep<B: Bus>(&mut self, pc0: u32, end: u32, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], mem: &JitMem) -> bool {
        if self.rep_cold(pc0).is_none() || self.rep_pending.contains_key(&pc0) || self.cache.used > PENDING_ROOM {
            return false;
        }
        let inputs = crate::rep_inputs(ops, swaps, end);
        self.rep_next = Some(end);
        let p = self.compile_prefix::<B>(ops, swaps, &[], pc0, mem, false, false, false);
        self.rep_next = None;
        self.rep_pending.insert(pc0, Pending { inputs, hint: Vec::new(), e: p.map_or(Entry::No, |p| Entry::Code(p, None)), list: Vec::new() });
        true
    }

    /// The unit compiled ahead at pc0, if `entry` would compile the same now: the
    /// same inputs, and the registers as the block begins (`self.hint`) the same where the code
    /// generator read them. (Its code is then what the compile would make, but for where it lies in
    /// the cache: the generator is a function of these.) Its table entries are made now.
    fn take_pending(&mut self, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: Option<&[crate::BOp]>, pc0: u32, table: bool) -> Option<Entry> {
        if self.pending.is_empty() {
            return None;
        }
        let p = self.pending.remove(&pc0)?;
        let h = self.hint.unwrap_or_default();
        if !p.hint.iter().all(|&(r, v)| self.hint.is_some() && h[r as usize] == v) {
            WARM_STATS[1].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        if p.inputs != crate::unit_inputs(ops, swaps, then, &self.ext, pc0, table) {
            WARM_STATS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        for (pc, body) in p.list {
            self.itab[itab_slot(pc)] = ITab { pc, _pad: 0, body: body as u64 };
        }
        self.ext = Vec::new();
        // (what the code generator read, as if it had run now: a warm list records it again)
        HINT_USED.with(|u| u.set(u.get() | p.hint.iter().fold(0u16, |m, &(r, _)| m | 1 << r)));
        WARM_STATS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(p.e)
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
                let e = match self.take_pending(ops, swaps, then, pc0, table) {
                    Some(e) => e,
                    None => self.compile_entry::<B>(ops, swaps, then, pc0, mem, table),
                };
                self.state[id] = e;
                match e {
                    Entry::Code(p, q) => if inside { q } else { Some(p) },
                    _ => None,
                }
            }
        }
    }

    /// `entry`'s compile of a block (`ops`; `then`, `self.ext` as there).
    #[allow(clippy::too_many_arguments)]
    fn compile_entry<B: Bus>(&mut self, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: Option<&[crate::BOp]>, pc0: u32, mem: &JitMem, table: bool) -> Entry {
        {
            {
                // the plain prefix; a swapped pair joins it unless its second instruction jumps
                let plen = ops
                    .iter()
                    .take_while(|o| match o.fast {
                        Fast::Swap { idx } => !swaps[idx as usize].1.may_jump(),
                        _ => !o.careful || exact_ok(o),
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
                e
            }
        }
    }

    /// The compiled loop of a rep block whose body is `ops` (all `rep_body_op`), from pc0 (the
    /// rep's start) to `end` (its end), once it is hot. Each lap checks the call's limit first and
    /// counts `Cpu::rep_count` down in the Cpu after the body, as `Cpu::finish` does; at 0 it
    /// clears `rep_end` and goes back to Rust at `end` (`run_fast` runs the rest of the block
    /// there as the careful path would). Any way out inside leaves the rep's state as the careful
    /// path would have it there.
    pub(crate) fn rep_entry<B: Bus>(&mut self, pc0: u32, end: u32, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], mem: &JitMem) -> Option<Prefix> {
        let e = self.reps.get(&pc0).copied().unwrap_or(Entry::Cold(0));
        match e {
            Entry::Code(p, _) => Some(p),
            Entry::No => None,
            Entry::Cold(c) if c + 1 < HOT => {
                self.reps.insert(pc0, Entry::Cold(c + 1));
                None
            }
            Entry::Cold(_) => {
                // compiled ahead from the same inputs: that
                if let Some(pend) = self.rep_pending.remove(&pc0) {
                    if pend.inputs == crate::rep_inputs(ops, swaps, end) {
                        WARM_STATS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        self.reps.insert(pc0, pend.e);
                        return match pend.e { Entry::Code(p, _) => Some(p), _ => None };
                    }
                    WARM_STATS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
                self.rep_next = Some(end);
                let p = self.compile_prefix::<B>(ops, swaps, &[], pc0, mem, false, false, false);
                self.rep_next = None;
                self.reps.insert(pc0, p.map_or(Entry::No, |p| Entry::Code(p, None)));
                p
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
        let ext = if listed && whole { std::mem::take(&mut self.ext) } else { Vec::new() };
        let t0 = std::time::Instant::now();
        let compiled = compile::<B>(ops, swaps, then, pc0, mem, &mut self.guards, &mut self.kept, self.profile, itab, stops, self.hint, &ext, self.rep_next);
        COMPILE_STATS[0].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        COMPILE_STATS[1].fetch_add(t0.elapsed().as_nanos() as u64, std::sync::atomic::Ordering::Relaxed);
        let (code, body, parts, skip) = compiled?;
        // AArch64: placed split (`jit_split`) when it can be: p the hot part, `body` 0 in it,
        // `cold_part` the cold stream's start (the entry from Rust) and the hot part's length
        #[cfg(target_arch = "aarch64")]
        let (p, body, code, cold_part) = {
            let unit = code;
            let (bw, cw) = (body / 4, unit.cold);
            let mut placed = None;
            if jit_split() {
                let (hl, cl) = unit.asm.split_lens(bw, cw);
                if let Some((h, c)) = self.cache.alloc_split(4 * hl, 4 * cl) {
                    let (hb, cb) = (self.cache.base as u64 + h as u64, self.cache.base as u64 + c as u64);
                    if let Some((hw, cwds)) = unit.asm.finish_split(bw, cw, hb, cb) {
                        let hp = self.cache.write_at(h, &hw);
                        let cp = self.cache.write_at(c, &cwds);
                        let bytes: Vec<u8> = hw.iter().chain(cwds.iter()).flat_map(|w| w.to_le_bytes()).collect();
                        placed = Some((hp, 0usize, bytes, Some((cp, hw.len() * 4))));
                    }
                }
            }
            match placed {
                Some(x) => x,
                None => {
                    let code: Vec<u8> = unit.asm.finish().iter().flat_map(|w| w.to_le_bytes()).collect();
                    (self.cache.write(&code)?, body, code, None)
                }
            }
        };
        #[cfg(not(target_arch = "aarch64"))]
        let p = self.cache.write(&code)?;
        if let Some(f) = std::env::var_os("FM1_JIT_MAP") {
            // (profiling: where each compiled block went)
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(f) {
                let hex: String = code.iter().map(|b| format!("{b:02x}")).collect();
                let last = ops.last().map(|o| format!("{:?}", o.fast)).unwrap_or_default();
                let last: String = last.split(|c: char| !c.is_alphanumeric()).next().unwrap_or("").into();
                let target = |f: Fast| match f {
                    Fast::BrI { target, .. } | Fast::BrIEq { target, .. } | Fast::BrINe { target, .. } | Fast::BrR { target, .. }
                    | Fast::BitBr { target, .. } | Fast::DecBr { target, .. } | Fast::Goto { target } => Some(target),
                    _ => None,
                };
                // a branch of the unit back to its start (a loop the unit is)
                let looped = ops.iter().chain(ext.iter().take(parts).flat_map(|p| p.1.iter())).any(|o| target(o.fast) == Some(pc0));
                let mut uses = [0u32; 16];
                for o in ops.iter().chain(ext.iter().take(parts).flat_map(|p| p.1.iter())) {
                    if let Some((r, w)) = o.fast.regs_rw() {
                        for (i, u) in uses.iter_mut().enumerate() {
                            *u += ((r | w) >> i & 1) as u32;
                        }
                    }
                }
                let uses: Vec<String> = uses.iter().map(|u| u.to_string()).collect();
                #[cfg(target_arch = "aarch64")]
                let (cold, len) = match cold_part { Some((_, hl)) => (hl, hl), None => (COLD_AT.load(std::sync::atomic::Ordering::Relaxed), code.len()) };
                #[cfg(not(target_arch = "aarch64"))]
                let (cold, len) = (0, code.len());
                let _ = writeln!(f, "{:x} {:x} {pc0:08x} {body} {} {last} {parts} {} {} {cold}", p as usize, len, &hex[..2 * len], looped as u8, uses.join(","));
                #[cfg(target_arch = "aarch64")]
                if let Some((cp, hot_len)) = cold_part {
                    // the cold stream: its entry from Rust, out-of-line paths and exit
                    let _ = writeln!(f, "{:x} {:x} c{pc0:07x} 0 {} cold 0 0 0 0", cp as usize, code.len() - hot_len, &hex[2 * hot_len..]);
                }
            }
        }
        // SAFETY: body is a byte offset inside the code just written
        let body = unsafe { p.add(body) };
        if skip > 0 {
            self.fast.insert(body as usize, skip as u32);
        }
        // a block of a region: its first tier's body goes there too
        if listed && (table || (0x0200_0000..0x0400_0000).contains(&pc0)) {
            match self.defer.as_mut() {
                Some(d) => d.push((pc0, body)),
                None => self.itab[itab_slot(pc0)] = ITab { pc: pc0, _pad: 0, body: body as u64 },
            }
        }
        #[cfg(target_arch = "aarch64")]
        let entry = cold_part.map_or(p, |(cp, _)| cp);
        #[cfg(not(target_arch = "aarch64"))]
        let entry = p;
        Some(Prefix {
            code: entry,
            body,
            insns: insns(ops) + then.len() as u32,
            end: pc0 + ops.iter().map(|o| o.len as u32).sum::<u32>(),
            inside_ok: parts == 0 && !ops.iter().any(|o| (o.glue && !o.fast.reg_only()) || (o.careful && !matches!(o.fast, Fast::Swap { .. }))),
            whole,
        })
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
        COMPILE_STATS[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.state.clear();
        self.reps.clear();
        self.pending.clear();
        self.rep_pending.clear();
        self.cache.used = 0;
        (self.cache.lo, self.cache.hi) = (0, 0);
        self.guards.clear();
        self.kept = Kept::default();
        self.fast.clear();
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
    crate::cnt::bump(crate::cnt::LINK);
    // (bit 0 marks a forward chain: `Jit::fwd_entry`)
    let slot = (slot as usize & !1) as *mut u64;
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
    crate::cnt::ev("jit_in", cpu.pc as u64);
    let k = f(cpu as *mut Cpu, &mut ctx, mem.ram, mem.xip, limit, mem.ram_code);
    crate::cnt::bump(crate::cnt::JITRUN);
    crate::cnt::ev("jit_out", cpu.pc as u64);
    crate::cnt::add(crate::cnt::JITINS, k as u64);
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
    crate::cnt::bump(crate::cnt::HREAD);
    crate::cnt::ev("rd", addr as u64);
    #[cfg(fm1_count)]
    crate::cnt::hist("h_read", addr as u64, &addr);
    // SAFETY: ctx is the live context `run` passed in; the bus pointer is the caller's &mut B.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    unsafe { sync(ctx, bus, idx) };
    let v = match w {
        1 => bus.read8(addr) as u32,
        2 => bus.read16(addr) as u32,
        _ => bus.read32(addr),
    };
    stop_io(ctx, bus);
    if bus.next_tick_due() || bus.code_writes() != ctx.code_version {
        ctx.brk = 1;
    }
    ctx.irq = 2;
    v
}
}

code_abi! {
fn h_write<B: Bus>(ctx: *mut Ctx, addr: u32, v: u32, idx: u32, w: u32) {
    crate::cnt::bump(crate::cnt::HWRITE);
    crate::cnt::ev("wr", addr as u64);
    #[cfg(fm1_count)]
    crate::cnt::hist("h_write", addr as u64, &addr);
    // SAFETY: as h_read.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    unsafe { sync(ctx, bus, idx) };
    match w {
        1 => bus.write8(addr, v as u8),
        2 => bus.write16(addr, v as u16),
        _ => bus.write32(addr, v),
    }
    stop_io(ctx, bus);
    if bus.next_tick_due() || bus.code_writes() != ctx.code_version {
        ctx.brk = 1;
    }
    ctx.irq = 2;
}
}

// PROF: count the call (`Cpu::jit_helpers`); chosen when compiling, so code compiled without
// profiling pays nothing for it
code_abi! {
/// Any op through the interpreter's own executor: bit 32 = jumped (target in the low word).
fn h_op<B: Bus, const PROF: bool>(ctx: *mut Ctx, op: *const Fast, idx: u32, next_pc: u32) -> u64 {
    crate::cnt::bump(crate::cnt::HOP);
    crate::cnt::ev("h_op", next_pc as u64);
    // SAFETY: as h_read; `op` points at a Fast the Jit keeps unchanged as long as this code (`Kept`).
    let ctx = unsafe { &mut *ctx };
    #[cfg(fm1_count)]
    {
        let f = unsafe { &*op };
        crate::cnt::hist(if unsafe { (*ctx.cpu).core_id } == 0 { "c0 h_op" } else { "c1 h_op" }, crate::cnt::key_of(f, crate::op_route(f)), f);
    }
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    let cpu = unsafe { &mut *ctx.cpu };
    unsafe { sync(ctx, bus, idx) };
    if PROF {
        cpu.profile_helper(unsafe { &*op });
    }
    let j = cpu.exec_fast(bus, unsafe { *op }, next_pc);
    if cpu.stop_pc != 0 && bus.stretch_io() {
        cpu.stop_io = 1;
    }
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
/// What `h_op` does around the op it runs, for an op compiled inline that was one of
/// its (route 27): the clock brought to instruction `idx`, then a break if the next tick is due
/// or a code word was written (and the stretch's I/O mark, as `h_op` sets it).
fn h_due<B: Bus>(ctx: *mut Ctx, idx: u32) {
    // SAFETY: as h_read.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    unsafe { sync(ctx, bus, idx) };
    let cpu = unsafe { &mut *ctx.cpu };
    if cpu.stop_pc != 0 && bus.stretch_io() {
        cpu.stop_io = 1;
    }
    if bus.next_tick_due() || bus.code_writes() != ctx.code_version {
        ctx.brk = 1;
    }
    ctx.irq = 2;
}
}

code_abi! {
/// `h_op` for a `Fast::quiet` op (`cli`, `R = icfg`): CPU state only, so as for an op compiled
/// inline, no ticks to sync first and nothing due after (it cannot change either).
fn h_op_quiet<const PROF: bool>(ctx: *mut Ctx, op: *const Fast, _idx: u32, _next_pc: u32) -> u64 {
    // SAFETY: as h_op.
    let ctx = unsafe { &mut *ctx };
    #[cfg(fm1_count)]
    {
        let f = unsafe { &*op };
        crate::cnt::hist(if unsafe { (*ctx.cpu).core_id } == 0 { "c0 h_op_quiet" } else { "c1 h_op_quiet" }, crate::cnt::key_of(f, crate::op_route(f)), f);
    }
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
    crate::cnt::bump(crate::cnt::HSTI);
    crate::cnt::ev("h_sti", 0);
    // SAFETY: as h_op.
    let ctx = unsafe { &mut *ctx };
    let bus = unsafe { &mut *(ctx.bus as *mut B) };
    let cpu = unsafe { &mut *ctx.cpu };
    unsafe { sync(ctx, bus, idx) };
    if PROF {
        cpu.profile_helper(&Fast::SetIe { on: true });
    }
    cpu.ie = true;
    cpu.irq_window_if(bus);
    if cpu.stop_pc != 0 && bus.stretch_io() {
        cpu.stop_io = 1;
    }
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

/// FM1_LOOP_BUDGET (default off; 1 on, as the TrimUI Brick port has it): a chain forward goes into its target past the target's
/// limit check, so the limit is checked where code loops back (a backward chain, a computed
/// jump, an entry from Rust): every loop passes one. A call may overrun its limit by the
/// longest forward path: an event or interrupt comes that many instructions late.
pub(crate) fn loop_budget() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_LOOP_BUDGET").is_ok_and(|v| v != "0"));
    *ON && !EXACT_LIMITS.load(std::sync::atomic::Ordering::Relaxed)
}
/// FM1_RAM_GUARD (default 0: off): each RAM body checks at its entry that its code is what it
/// was compiled from (`RamGuard`). Off, a body has no check: when the bus's count of code-word
/// writes moved, all compiled code is dropped before compiled code runs again (`Jit::code_ver`),
/// where a body's guard would see the same count (`Ctx::ver` is taken at each entry from Rust).
pub(crate) fn ram_guards() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_RAM_GUARD").is_ok_and(|v| v != "0"));
    *ON || FORCE_GUARDS.load(std::sync::atomic::Ordering::Relaxed)
}
/// RAM guards on whatever FM1_RAM_GUARD says: the tests of the guards themselves set it.
pub(crate) static FORCE_GUARDS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// (for a front end's log; no effect on the run) Of every core in the process: bodies
/// compiled, the ns that took, and the times all compiled code of a core was dropped (`Jit::reset`).
pub static COMPILE_STATS: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

impl Jit {
    /// Before compiled code runs from Rust (`ram_guards` off): the code dropped if a code word was
    /// written since it was compiled.
    pub(crate) fn code_ver(&mut self, v: Option<u64>) {
        if ram_guards() || self.ver_seen == Some(v) {
            return;
        }
        if self.ver_seen.is_some() {
            self.reset();
        }
        self.ver_seen = Some(v);
    }
}

/// FM1_JIT_LOOP (default on; 0 off): a unit that branches back to its start loops in its own
/// code, its registers kept (`Gen::loop_back`).
pub(crate) fn jit_loop() -> bool {
    static ON: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var("FM1_JIT_LOOP").map_or(true, |v| v != "0"));
    *ON
}
/// Every block checks the limit (`loop_budget` off): a test comparing stops with the
/// interpreter's sets it.
pub(crate) static EXACT_LIMITS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

impl Jit {
    /// Where a chain goes in at `body`: past its limit check for a forward chain (`slot`'s bit
    /// 0, set by its exit; cleared here).
    pub(crate) fn fwd_entry(&self, slot: &mut *mut u64, body: *const u8) -> *const u8 {
        let fwd = *slot as usize & 1 != 0;
        *slot = (*slot as usize & !1) as *mut u64;
        match self.fast.get(&(body as usize)) {
            Some(&skip) if fwd => unsafe { body.add(skip as usize) },
            _ => body,
        }
    }
}

/// Instructions in a compiled prefix (a swapped pair is two).
pub(crate) fn insns_of(ops: &[crate::BOp]) -> u32 {
    insns(ops)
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

#[cfg(target_arch = "aarch64")]
const CPU: Reg = 19;
#[cfg(target_arch = "aarch64")]
const CTX: Reg = 20;
#[cfg(target_arch = "aarch64")]
const RAM: Reg = 21;
#[cfg(target_arch = "aarch64")]
const XIP: Reg = 22;
#[cfg(target_arch = "aarch64")]
const KEEP: Reg = 23;
#[cfg(target_arch = "aarch64")]
const KEEP2: Reg = 24;
#[cfg(target_arch = "aarch64")]
const FLAGS: Reg = 25;
#[cfg(target_arch = "aarch64")]
const DONE: Reg = 26;
#[cfg(target_arch = "aarch64")]
const LIMIT: Reg = 27;
/// a probe copy's stop: the index of the instruction at the stop pc (`emit_ops`)
#[cfg(target_arch = "aarch64")]
const STOPI: Reg = 28;
#[cfg(target_arch = "aarch64")]
const FRAME: i32 = 112;
/// a word of the frame past the saved registers, kept across a helper call (`Fast::MemA4`)
#[cfg(target_arch = "aarch64")]
const SPILL: u32 = 96;
/// the call's limit, in the frame (x27, its register once, is the pool's: `POOL`)
#[cfg(target_arch = "aarch64")]
const LIMIT_SLOT: u32 = 104;

/// (FM1_JIT_MAP) the byte offset where the last compiled unit's out-of-line code begins
#[cfg(target_arch = "aarch64")]
static COLD_AT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(target_arch = "aarch64")]
struct Gen<'a> {
    a: Asm,
    mem: &'a JitMem,
    exit: Label,
    h_read: u64,
    h_write: u64,
    h_pair: u64,
    h_ram_ok: u64,
    /// `Jit::itab`'s address
    itab: u64,
    kept: &'a mut Kept,
    /// the runner's stop checks are compiled (`Jit::stops`)
    stops: bool,
    rc: RegCache,
    /// emitting a probe copy (`emit_ops`): the block's instructions
    probe_copy: Option<u32>,
    /// the op being emitted writes C, and a later op of the block replaces it before anything
    /// can read it or leave the block (`c_dead_after`): its C need not be computed
    c_dead: bool,
    /// the slow paths of the inline loads and stores, laid out after the block (`emit_cold`)
    cold: Vec<Cold>,
    /// the op being emitted must set the flags exactly (`exact_ok`)
    exact: bool,
    /// the registers as the block began (`Jit::hint`), and which still hold that value: a load
    /// whose base points into XIP checks XIP inline first (`load_to`), the rest RAM
    hint: [u32; 16],
    hint_ok: u16,
    /// A register-pair op just left the whole pair (lo, lo + 1) in this host register as
    /// well as in the pool: the next op may read it from there (`emit_op` hands it on to the
    /// next op only).
    wide: Option<(u8, Reg)>,
    /// A two-way branch whose fall-through is this pc goes on into the code compiled after it
    /// (`compile`'s fall-through blocks) instead of chaining there; its taken way is laid out
    /// later (`deferred`), with the registers as they were at the branch.
    extend_at: Option<u32>,
    extended: bool,
    deferred: Vec<(Label, RegCache, u16, u32, u32)>,
    /// the register the next access's address is in (`addr`): w0, or the base's pool register
    /// when there is no offset to add
    areg: Reg,
    /// the next access's likely address (`addr`: a register set to a constant in this block,
    /// `known`, else the registers as the block began, `hint`), for `Bus::jit_mmio`
    pred: Option<u32>,
    known: [u32; 16],
    known_ok: u16,
    /// `B::jit_mmio` of the bus compiled for
    mmio: fn(u32, bool) -> Option<(u32, u32)>,
    /// `B::jit_t4` and `B::jit_mmio_ptr`: loads compiled code makes itself (`take_mmio`)
    t4: Option<crate::JitT4>,
    mmio_ptr: fn(u32) -> Option<u32>,
    /// `B::jit_stretch_inline`, or no runner's stops compiled: route 27 and the second
    /// RAM inline
    inline_ok: bool,
    /// compiling a rep block's body (`Jit::rep_entry`): the rep's end. Going on there (falling
    /// off the body: `chain`) or leaving there (`exit_imm`) counts the rep down first.
    rep_end: Option<u32>,
    /// the cache's registers hold `PINNED` across blocks (`pinned`): every body is entered,
    /// and every chain and computed jump left, with each pool register holding its guest
    /// register; memory has them only after an exit to Rust or around a helper's call
    pin: bool,
    /// the pc of the op being emitted (`emit_ops`): a chain to a later pc is forward
    op_pc: u32,
    /// the cache's clock as the op being emitted began (`take_slot` keeps its operands)
    op_clock: u32,
    /// a unit that branches back to its own start loops in its own code (`loop_back`, FM1_JIT_LOOP):
    /// its start pc, the label past its entry checks and preload, the register cache there (the
    /// preloaded registers marked changed, so a lap need not write them back) and the
    /// instructions its entry check counts
    loop_at: Option<(u32, Label, RegCache, u32)>,
}

/// The guest register each pool register holds between blocks when they are pinned
/// (`Gen::pin`), FM1_JIT_PIN: 1 for r0..r7 (the registers compiled code uses most), or a comma
/// list of 8; unset, empty or 0: none (the default: on the Mac it cost 2-5%, the stores and
/// loads around exits and helper calls outweighing those saved between blocks).
#[cfg(target_arch = "aarch64")]
fn pinned() -> Option<&'static [u8]> {
    static V: std::sync::LazyLock<Option<Vec<u8>>> = std::sync::LazyLock::new(|| {
        let v = std::env::var("FM1_JIT_PIN").unwrap_or_else(|_| "1".into());
        let r: Vec<u8> = match v.as_str() {
            "" | "0" => return None,
            "1" => vec![0, 1, 2, 3, 4, 5, 6, 7],
            v => v.split(',').filter_map(|x| x.trim().parse().ok()).filter(|&x: &u8| x < 16).collect(),
        };
        // (the rest of the pool stays free for the other registers)
        (!r.is_empty() && r.len() + 2 <= POOL.len()).then_some(r)
    });
    V.as_deref()
}

/// The register cache as a body is entered with pinned registers: each pinned pool register
/// holding its guest register, whose copy in memory may be behind (so changed, as far as it
/// knows); the rest of the pool free.
#[cfg(target_arch = "aarch64")]
fn pinned_rc(g: &[u8]) -> RegCache {
    let mut rc = RegCache::default();
    for (i, &r) in g.iter().enumerate() {
        rc.guest[i] = Some(r);
        rc.dirty[i] = true;
    }
    rc
}

/// A load's or store's way off its inline RAM path (`Gen::load` / `Gen::store`): XIP (loads) and
/// the bus, emitted out of line after the block so the RAM path runs straight on. `rc`: the
/// register cache as it was at the access (the slow path's call writes back and reloads it).
#[cfg(target_arch = "aarch64")]
struct Cold {
    at: Label,
    done: Label,
    w: u8,
    signed: bool,
    store: bool,
    idx: u32,
    rc: RegCache,
    /// a `check_brk` after a helper call instead (`Brk`)
    brk: Option<Brk>,
    /// a load's result register, if not w0 (`load_to`); a store's value register, if not w1
    reg: Option<Reg>,
    /// a load that checked XIP inline (`load_to`): RAM, then the bus, here
    xip_first: bool,
    /// not an access's slow path but a way out of the hot code (`Stub`)
    stub: Option<Stub>,
    /// the register the access's address is in, if not w0 (`Gen::areg`): moved there first
    addr: Reg,
    /// a word access likely at a peripheral word compiled code reads or writes itself
    /// (`Bus::jit_mmio`): (address, offset from the bus, bits a read clears), tried first here
    mmio: Option<(u32, u32, u32)>,
}

/// Out-of-line code that leaves the hot path (`Gen::emit_cold`), so the hot code of a block
/// runs straight through, without jumping over it, and packs the instruction cache.
#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
enum Stub {
    /// back to Rust at pc, `count` instructions done (`exit_imm`)
    Exit { pc: u32, count: u32 },
    /// a chain's way to Rust while its branch at `site` is not linked (`chain`)
    ChainBack { pc: u32, site: Label, pinned: bool, fwd: bool },
    /// a RAM block's snapshot check when the code-write count moved: `h_ram_ok` (x1 the guard),
    /// back to `done` if it holds, else out at pc
    Guard { pc: u32 },
}

/// An op's check for a break after it called a helper (`Gen::check_brk`): where to leave to.
#[cfg(target_arch = "aarch64")]
struct Brk {
    next_pc: u32,
    count: u32,
    rest: u32,
    hold: bool,
    probe_copy: Option<u32>,
}

/// DONE's bit 32: a helper was called since the last break check (`Gen::call`). Only a helper
/// can set `Ctx::brk`, so an op whose accesses all stayed inline needs no check of it. (DONE's
/// 32-bit uses ignore the bit; its 32-bit writes clear it, at a block's exits only.)
#[cfg(target_arch = "aarch64")]
const CALLED_BIT: u32 = 32;

/// The register holding the RAM window as compiled code checks it: base in the low half, the
/// last offset a word may start at in the high half (`load` / `store`). (x29: saved by the
/// prologue, and kept by the helpers, which save it as a frame pointer.)
#[cfg(target_arch = "aarch64")]
const WIN: Reg = 29;

/// Guest registers kept in host registers within a block. `ld_reg` loads one into its host
/// register at its first use and `st_reg` only marks it changed; whatever leaves the block's
/// straight line writes the changed ones back first: an exit or a chain (`flush`), and a helper
/// call, which reloads them afterwards (`call`: the helper may read or set any of them, and the
/// pool is caller-saved). An op's lowering branches only to leave, so every path through a block
/// sees the same assignment. (Each operand was a load and each result a store, and audio code
/// feeds one op's result straight into the next: the store-to-load wait was most of its time.)
#[cfg(target_arch = "aarch64")]
const POOL: [Reg; 11] = [5, 6, 7, 8, 14, 15, 16, 17, 27, 30, 24];
#[cfg(target_arch = "aarch64")]
#[derive(Default, Clone)]
struct RegCache {
    /// the guest register each pool register holds
    guest: [Option<u8>; POOL.len()],
    /// changed since it was loaded (memory is behind)
    dirty: [bool; POOL.len()],
    /// last use, for choosing which to give up when all are taken
    used: [u32; POOL.len()],
    clock: u32,
    /// `SPC` holds sp (`Gen::sp_reg`): read once, until an op writes sp (`writes_sp`)
    sp: bool,
}

/// The register sp is cached in within a block (`RegCache::sp`): free there (computed jumps use
/// it on their way out), caller-saved, so loaded again after a helper (`Gen::reload`).
#[cfg(target_arch = "aarch64")]
const SPC: Reg = 13;

/// Can this op's code leave sp as it found it (in memory, and so `SPC`)? The ops that do not
/// write it inline; a helper's call reloads `SPC` itself.
#[cfg(target_arch = "aarch64")]
fn keeps_sp(f: Fast) -> bool {
    matches!(f, Fast::Nop | Fast::Mov { .. } | Fast::MovI { .. } | Fast::Alu3 { .. } | Fast::Alu3I { .. }
        | Fast::Alu2 { .. } | Fast::Alu2I { .. } | Fast::A4 { .. } | Fast::AddRI { .. } | Fast::ShlI { .. }
        | Fast::SarI { .. } | Fast::Ext { .. } | Fast::MinMax { .. } | Fast::BitExt { .. } | Fast::BitIns { .. }
        | Fast::Mov2 { .. } | Fast::Mov2I { .. } | Fast::AddC { .. } | Fast::PsrRd { .. } | Fast::Raw { route: 21 | 22 | 27, .. }
        | Fast::Ld { .. } | Fast::St { .. } | Fast::LdW { .. } | Fast::StW { .. } | Fast::LdBu { .. }
        | Fast::LdWSp { .. } | Fast::StWSp { .. } | Fast::LdIdx { .. } | Fast::StIdx { .. } | Fast::LdPost { .. }
        | Fast::StPost { .. } | Fast::RFromSp { .. } | Fast::SpAdd { .. } | Fast::PushRets { .. })
}

fn off_reg(r: u8) -> u32 {
    (std::mem::offset_of!(Cpu, regs) + 4 * (r & 15) as usize) as u32
}
fn off_rep_count() -> u32 {
    std::mem::offset_of!(Cpu, rep_count) as u32
}
fn off_rep_end() -> u32 {
    std::mem::offset_of!(Cpu, rep_end) as u32
}
fn off_sp() -> u32 {
    std::mem::offset_of!(Cpu, sp) as u32
}
fn off_rets() -> u32 {
    std::mem::offset_of!(Cpu, rets) as u32
}
/// A runner's stop is set (`Cpu::stop_pc`): this access may have reached a peripheral
/// (asked after the access, and of the bus, `Bus::stretch_io`: by default always, as before.)
fn stop_io<B: Bus>(ctx: &mut Ctx, bus: &mut B) {
    // SAFETY: ctx.cpu is the live Cpu `run` was given.
    let cpu = unsafe { &mut *ctx.cpu };
    if cpu.stop_pc != 0 && bus.stretch_io() {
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
impl Gen<'_> {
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
    /// w = guest register r (see `RegCache`)
    fn ld_reg(&mut self, w: Reg, r: u8) {
        let r = r & 15;
        let i = match self.slot(r) {
            Some(i) => i,
            None => {
                let i = self.take_slot(r);
                self.a.ldr(POOL[i], CPU, off_reg(r));
                i
            }
        };
        self.a.mov(w, POOL[i]);
    }
    /// guest register r = w (see `RegCache`)
    fn st_reg(&mut self, w: Reg, r: u8) {
        let r = r & 15;
        self.hint_ok &= !(1 << r);
        self.known_ok &= !(1 << r);
        let i = match self.slot(r) {
            Some(i) => i,
            None => self.take_slot(r),
        };
        self.a.mov(POOL[i], w);
        self.rc.dirty[i] = true;
    }
    /// The pool register holding guest register r, loaded if it is not yet (see `RegCache`):
    /// an operand read in place, without a copy.
    fn src(&mut self, r: u8) -> Reg {
        let r = r & 15;
        let i = match self.slot(r) {
            Some(i) => i,
            None => {
                let i = self.take_slot(r);
                self.a.ldr(POOL[i], CPU, off_reg(r));
                i
            }
        };
        POOL[i]
    }
    /// The pool register for guest register r, marked changed: a result written in place. Take
    /// it after the operands' `src` (they were just used, so it never evicts them), and write it
    /// only once they have been read.
    fn dst(&mut self, r: u8) -> Reg {
        let r = r & 15;
        self.hint_ok &= !(1 << r);
        self.known_ok &= !(1 << r);
        let i = match self.slot(r) {
            Some(i) => i,
            None => self.take_slot(r),
        };
        self.rc.dirty[i] = true;
        POOL[i]
    }
    /// Mark the pool register `p` (one `src` just gave) changed: it is written in place.
    fn dst_of(&mut self, p: Reg) {
        if let Some(i) = POOL.iter().position(|&r| r == p) {
            self.rc.dirty[i] = true;
            if let Some(g) = self.rc.guest[i] {
                self.hint_ok &= !(1 << g);
                self.known_ok &= !(1 << g);
            }
        }
    }
    /// Will a load at guest register `b` + `off` likely read XIP (`hint`)?
    fn xip_first(&self, b: u8, off: u32) -> bool {
        let b = b & 15;
        if self.hint_ok & (1 << b) == 0 || self.mem.xip_len < 4 {
            return false;
        }
        hint_read(b);
        let a = self.hint[b as usize].wrapping_add(off).wrapping_sub(self.mem.xip_base);
        a < self.mem.xip_len
    }
    /// flags for w(x) - imm (w1 clobbered for an immediate cmp cannot take)
    fn cmp_ri(&mut self, x: Reg, v: u32) {
        if v < 4096 {
            self.a.cmp_imm(x, v);
        } else if v.wrapping_neg() < 4096 {
            self.a.cmn_imm(x, v.wrapping_neg());
        } else {
            self.a.mov32(1, v);
            self.a.cmp(x, 1);
        }
    }
    /// w(d) = op(w(x), w(y)) for the ops that are one instruction; false for the others
    fn alu_rr(&mut self, op: Op, d: Reg, x: Reg, y: Reg) -> bool {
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
            _ => return false,
        }
        true
    }
    /// Set the guest C flag to bit 0 of w(c) (w2 clobbered), unless it is dead (`c_dead`).
    /// A host register holding the guest pair (lo, lo + 1) as one 64-bit value: the one the
    /// previous op left it in (`wide`), else `scratch` filled from the pool.
    fn pair_in(&mut self, lo: u8, wide: Option<(u8, Reg)>, scratch: Reg) -> Reg {
        if let Some((w, r)) = wide {
            if w == lo {
                return r;
            }
        }
        let (l, h) = (self.src(lo), self.src(lo + 1));
        self.a.orr_x_lsl(scratch, l, h, 32);
        scratch
    }
    /// The 64-bit result in host register x into the pair (lo, lo + 1), kept there for the
    /// next op (`wide`).
    fn pair_out(&mut self, lo: u8, x: Reg) {
        let l = self.dst(lo);
        self.a.mov(l, x);
        let h = self.dst(lo + 1);
        self.a.lsr_imm_x(h, x, 32);
        self.wide = Some((lo, x));
    }
    fn set_c(&mut self, c: Reg) {
        if self.c_dead {
            return;
        }
        let flags = std::mem::offset_of!(Cpu, flags) as u32;
        self.a.ldr(2, CPU, flags);
        self.a.bfi(2, c, crate::F_C.trailing_zeros(), 1);
        self.a.str(2, CPU, flags);
    }
    /// The pool register holding r, if one does (counted as a use).
    fn slot(&mut self, r: u8) -> Option<usize> {
        let i = self.rc.guest.iter().position(|&g| g == Some(r))?;
        self.rc.clock += 1;
        self.rc.used[i] = self.rc.clock;
        Some(i)
    }
    /// A pool register for r: a free one, else the least recently used, written back if changed.
    fn take_slot(&mut self, r: u8) -> usize {
        // pinned: a pinned register to its own slot, another to a free slot of the rest, else the
        // least recently used of the rest; never a slot the op in progress used (its operands)
        let pin = if self.pin { pinned() } else { None };
        let fresh = |i: usize| self.rc.used[i] < self.op_clock;
        let home = pin.and_then(|g| g.iter().position(|&x| x == r)).filter(|&i| self.rc.guest[i].is_none() || fresh(i));
        let lo = pin.map_or(0, |g| g.len());
        let pick = home
            .or_else(|| (lo..POOL.len()).find(|&i| self.rc.guest[i].is_none()))
            .or_else(|| (lo..POOL.len()).filter(|&i| fresh(i)).min_by_key(|&i| self.rc.used[i]))
            .filter(|_| pin.is_some())
            .or_else(|| (0..POOL.len()).find(|&i| self.rc.guest[i].is_none()))
            .or_else(|| (0..POOL.len()).filter(|&i| fresh(i)).min_by_key(|&i| self.rc.used[i]));
        let i = match pick {
            Some(i) => {
                if let (Some(old), true) = (self.rc.guest[i], self.rc.dirty[i]) {
                    self.a.str(POOL[i], CPU, off_reg(old));
                }
                i
            }
            None => {
                let i = (0..POOL.len()).min_by_key(|&i| self.rc.used[i]).unwrap();
                if self.rc.dirty[i] {
                    self.a.str(POOL[i], CPU, off_reg(self.rc.guest[i].unwrap()));
                }
                i
            }
        };
        self.rc.clock += 1;
        self.rc.guest[i] = Some(r);
        self.rc.dirty[i] = false;
        self.rc.used[i] = self.rc.clock;
        i
    }
    /// Write the changed guest registers back. The assignment stays as it is: after a side exit
    /// the straight line goes on with them still in their host registers.
    fn flush(&mut self) {
        for i in 0..POOL.len() {
            if let (Some(r), true) = (self.rc.guest[i], self.rc.dirty[i]) {
                self.a.str(POOL[i], CPU, off_reg(r));
            }
        }
    }
    /// Load the held guest registers again (after a call: the pool is caller-saved).
    fn reload(&mut self) {
        for i in 0..POOL.len() {
            if let Some(r) = self.rc.guest[i] {
                self.a.ldr(POOL[i], CPU, off_reg(r));
            }
        }
        if self.rc.sp {
            self.a.ldr(SPC, CPU, off_sp());
        }
    }
    /// The register holding sp, loaded at its first use in the block (`RegCache::sp`).
    fn sp_reg(&mut self) -> Reg {
        if !self.rc.sp {
            self.a.ldr(SPC, CPU, off_sp());
            self.rc.sp = true;
        }
        SPC
    }
    /// The address sp + off for the next access (`areg`).
    fn sp_addr(&mut self, off: u32) {
        let s = self.sp_reg();
        if off == 0 {
            self.areg = s;
        } else {
            self.add_imm(0, s, off);
            self.areg = 0;
        }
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
    /// w0 = op(w0, w1)
    fn alu(&mut self, op: Op) {
        let a = &mut self.a;
        match op {
            Op::Add => a.add(0, 0, 1),
            Op::Sub => a.sub(0, 0, 1),
            Op::RSub => a.sub(0, 1, 0),
            Op::And => a.and(0, 0, 1),
            Op::AndNot => a.bic(0, 0, 1),
            Op::Or => a.orr(0, 0, 1),
            Op::Xor => a.eor(0, 0, 1),
            Op::Mul => a.mul(0, 0, 1),
            // the count is w1's low 8 bits, and 32 and up shift everything out (`shift32`);
            // lslv/lsrv/asrv take it mod 32, so a larger count gives 0, or for >>> shifts by 31
            // (w9 clobbered)
            Op::Shl | Op::Shr => {
                a.and_mask(1, 1, 8, 0);
                if matches!(op, Op::Shl) { a.lslv(0, 0, 1) } else { a.lsrv(0, 0, 1) }
                a.cmp_imm(1, 31);
                a.csel(0, 0, ZR, AC::Ls);
            }
            Op::Sar => {
                a.and_mask(1, 1, 8, 0);
                a.movz(9, 31, 0);
                a.cmp_imm(1, 31);
                a.csel(1, 1, 9, AC::Ls);
                a.asrv(0, 0, 1);
            }
        }
    }
    /// w1 = an A4/BitBr right-hand side: rk 0 register, 1 immediate, 2 `1 << reg`
    fn rhs(&mut self, rk: u8, rv: u32) {
        match rk {
            0 => self.ld_reg(1, rv as u8),
            1 => self.a.mov32(1, rv),
            _ => {
                self.ld_reg(2, rv as u8);
                self.a.movz(1, 1, 0);
                self.a.lslv(1, 1, 2);
            }
        }
    }
    /// Call a helper with the guest registers in memory, where it reads and sets them.
    fn call(&mut self, f: u64) {
        self.flush();
        self.a.ldr_lit_x(9, f);
        self.a.blr(9);
        self.a.orr_bit32_x(DONE, DONE);
        self.reload();
    }
    /// Leave with pc = imm, `count` instructions of this block done.
    fn exit_imm(&mut self, pc: u32, count: u32) {
        self.flush();
        if let (Some(end), Some((start, ..))) = (self.rep_end.filter(|&e| e == pc), self.loop_at.as_ref()) {
            // leaving at a rep body's end: the lap is over, count down (`Cpu::finish`): on at
            // the start, or at the end with the rep over
            let start = *start;
            let set = self.a.label();
            self.a.ldr(9, CPU, off_rep_count());
            self.a.subs_imm(9, 9, 1);
            self.a.str(9, CPU, off_rep_count());
            self.a.mov32(10, start);
            self.a.b_cond(AC::Ne, set);
            self.a.str(ZR, CPU, off_rep_end());
            self.a.mov32(10, end);
            self.a.bind(set);
            self.a.str(10, CPU, off_pc());
            self.a.add_imm(0, DONE, count);
            self.a.b(self.exit);
            return;
        }
        self.a.mov32(9, pc);
        self.a.str(9, CPU, off_pc());
        self.a.add_imm(0, DONE, count);
        self.a.b(self.exit);
    }
    /// Continue at a fixed pc: straight into its compiled body when the slot holds one,
    /// else back to Rust, which fills the slot once that block is compiled.
    /// (AArch64: the "slot" is the branch itself, `b` to the exit code right after it until
    /// `link` patches it into `b body`: one direct branch instead of a slot load and a branch
    /// through a register, on every block's way out)
    /// Back to the pinned registers (`Gen::pin`) before a chain or computed jump: the changed
    /// registers the cache holds elsewhere written back, then each pool register loaded with
    /// its pinned guest register where it holds another. (Code after this on another path
    /// still has the cache as it was: the caller puts it back.)
    fn repin(&mut self) {
        let g = pinned().unwrap();
        let want = |i: usize| g.get(i).copied();
        for i in 0..POOL.len() {
            if let (Some(r), true) = (self.rc.guest[i], self.rc.dirty[i]) {
                if Some(r) != want(i) {
                    self.a.str(POOL[i], CPU, off_reg(r));
                }
            }
        }
        for (i, &r) in g.iter().enumerate() {
            if self.rc.guest[i] != Some(r) {
                self.a.ldr(POOL[i], CPU, off_reg(r));
            }
        }
        self.rc = pinned_rc(g);
    }
    /// Store the pinned registers (on a way back to Rust after `repin`).
    fn store_pinned(&mut self) {
        for (i, &r) in pinned().unwrap().iter().enumerate() {
            self.a.str(POOL[i], CPU, off_reg(r));
        }
    }
    /// `chain` as the last code of a block (a goto, a call, falling off its end): straight on
    /// into the next part of the unit when it starts at pc (`extend_at`).
    fn chain_last(&mut self, pc: u32, count: u32) {
        if self.extend_at == Some(pc) {
            self.extend_at = None;
            self.extended = true;
            return;
        }
        self.chain(pc, count);
    }
    fn chain(&mut self, pc: u32, count: u32) {
        if self.rep_end == Some(pc) && self.loop_at.is_some() {
            // off a rep body's end: count down; another lap (`loop_back`, which checks the
            // call's limit first), or, the rep over, back to Rust at the end: the careful path
            // runs the rest of the rep's block from there as before (`run_fast`), so what runs
            // compiled after a rep, and where a call may run past its limit, stays as it was
            let again = self.a.label();
            self.a.ldr(9, CPU, off_rep_count());
            self.a.subs_imm(9, 9, 1);
            self.a.str(9, CPU, off_rep_count());
            self.a.b_cond(AC::Ne, again);
            self.a.str(ZR, CPU, off_rep_end());
            let saved = self.rc.clone();
            self.rep_end = None;
            self.exit_imm(pc, count);
            self.rep_end = Some(pc);
            self.rc = saved;
            self.a.bind(again);
            self.loop_back(count);
            return;
        }
        if self.loop_at.as_ref().is_some_and(|l| l.0 == pc) && self.probe_copy.is_none() {
            self.loop_back(count);
            return;
        }
        let saved = self.rc.clone();
        if self.pin {
            self.repin();
        } else {
            self.flush();
        }
        let (site, done) = (self.a.label(), self.a.label());
        self.a.add_imm(DONE, DONE, count);
        self.a.bind(site);
        // (to the way back to Rust, out of line, until `link` patches it)
        let fwd = pc > self.op_pc && loop_budget();
        let back = self.stub(Stub::ChainBack { pc, site, pinned: self.pin, fwd }, done);
        self.a.b(back);
        self.rc = saved;
    }
    /// Back to the unit's own start (`loop_at`), staying in its code: the register cache brought
    /// to the one the loop's head has (changed registers it holds elsewhere written back, then
    /// the head's loaded), the instructions counted, the entry's limit check (over: out, the
    /// registers written back), then a branch to the head.
    fn loop_back(&mut self, count: u32) {
        let (pc0, head, h, n0) = self.loop_at.clone().unwrap();
        let saved = self.rc.clone();
        for i in 0..POOL.len() {
            if self.rc.guest[i] != h.guest[i] {
                if let (Some(r), true) = (self.rc.guest[i], self.rc.dirty[i]) {
                    self.a.str(POOL[i], CPU, off_reg(r));
                }
            }
        }
        for i in 0..POOL.len() {
            if self.rc.guest[i] != h.guest[i] {
                if let Some(r) = h.guest[i] {
                    self.a.ldr(POOL[i], CPU, off_reg(r));
                }
            }
        }
        self.rc = h;
        self.a.add_imm(DONE, DONE, count);
        let fits = self.a.label();
        let out = self.stub(Stub::Exit { pc: pc0, count: 0 }, fits);
        self.a.add_imm(9, DONE, n0);
        self.a.ldr(10, SP, LIMIT_SLOT);
        self.a.cmp(9, 10);
        self.a.b_cond(AC::Hi, out);
        self.a.bind(fits);
        self.a.b(head);
        self.rc = saved;
    }
    /// The end of a two-way branch, taken to t: on at next_pc (chained, or straight on into
    /// a fall-through block: `extend_at`), and from t on at target.
    fn two_way(&mut self, t: Label, next_pc: u32, target: u32, count: u32) {
        if self.extend_at == Some(next_pc) {
            self.extend_at = None;
            self.extended = true;
            self.deferred.push((t, self.rc.clone(), self.hint_ok, target, count));
            return;
        }
        self.chain(next_pc, count);
        self.a.bind(t);
        self.chain(target, count);
    }
    /// Continue at pc = w(reg), a computed target: straight into its compiled body when the
    /// table holds one for that pc, else back to Rust.
    fn ind(&mut self, reg: Reg, count: u32) {
        self.ind_brk(reg, count, false);
    }
    /// `ind` after an instruction that may have used the bus (`brk`): first leave if the next
    /// tick is due (or a code word was written), as `check_brk` does.
    fn ind_brk(&mut self, reg: Reg, count: u32, brk: bool) {
        // (either way out: the target's body, or Rust, finds the registers in memory; pinned,
        // the body finds them pinned, and Rust in memory)
        let saved = self.rc.clone();
        self.a.mov(12, reg);
        if self.pin {
            self.repin();
        } else {
            self.flush();
        }
        let back = self.a.label();
        self.a.add_imm(DONE, DONE, count);
        if brk {
            self.a.ldr(9, CTX, OFF_BRK);
            self.a.cbnz(9, back);
        }
        self.a.ubfx(10, 12, 1, ITAB_BITS);
        self.a.ldr_lit_x(11, self.itab);
        self.a.add_x_lsl(11, 11, 10, 4);
        self.a.ldr(13, 11, 0);
        self.a.cmp(13, 12);
        self.a.b_cond(AC::Ne, back);
        self.a.ldr_x(9, 11, 8);
        self.a.br(9);
        self.a.bind(back);
        if self.pin {
            self.store_pinned();
        }
        self.a.str(12, CPU, off_pc());
        self.a.mov(0, DONE);
        self.a.b(self.exit);
        self.rc = saved;
    }
    /// The helpers' instruction index of op `i` of this block: w2 = DONE + i.
    fn idx_w2(&mut self, i: u32) {
        self.a.add_imm(2, DONE, i);
    }

    /// Is the RAM window checked inline (`WIN`)? Not one too short for a word.
    fn ram_inline(&self) -> bool {
        self.mem.ram_len >= 4
    }
    /// w0 = load(width, signed) at guest address w0. Inline RAM; XIP and the bus out of line
    /// (`emit_cold`). (A halfword is the one at addr & !1, as the Soc's read16. Offsets in the
    /// window's last three bytes take the slow path, whatever the width: the bus reads them.)
    fn load(&mut self, w: u8, signed: bool, idx: u32) {
        let (at, done) = (self.a.label(), self.a.label());
        if self.ram_inline() {
            self.a.sub(3, 0, WIN);
            if w == 2 {
                self.a.and_mask(3, 3, 31, 1);
            }
            self.a.cmp_x_lsr32(3, WIN);
            self.a.b_cond(AC::Hi, at);
            match (w, signed) {
                (4, _) => self.a.ldr_u(0, RAM, 3),
                (2, false) => self.a.ldrh_u(0, RAM, 3),
                (2, true) => self.a.ldrsh_u(0, RAM, 3),
                (1, false) => self.a.ldrb_u(0, RAM, 3),
                _ => self.a.ldrsb_u(0, RAM, 3),
            }
        } else {
            self.a.b(at);
        }
        self.a.bind(done);
        let mmio = self.take_mmio(w, false);
        self.cold.push(Cold { at, done, w, signed, store: false, idx, rc: self.rc.clone(), brk: None, reg: None, xip_first: false, stub: None, addr: 0, mmio });
    }

    /// store(width) of w1 at guest address w0. Inline RAM (not over code: `FLAGS`), else the
    /// bus out of line (`emit_cold`).
    fn store(&mut self, w: u8, idx: u32) {
        let (at, done) = (self.a.label(), self.a.label());
        let mem = *self.mem;
        if self.ram_inline() {
            if w == 2 {
                self.a.tbnz(0, 0, at); // an odd halfword goes the Soc's merging way
            }
            self.a.sub(3, 0, WIN);
            self.a.cmp_x_lsr32(3, WIN);
            self.a.b_cond(AC::Hi, at);
            if !mem.ram_code.is_null() {
                self.a.lsr_imm(2, 3, 2);
                self.a.ldrb_u(2, FLAGS, 2);
                self.a.cbnz(2, at);
            }
            match w {
                4 => self.a.str_u(1, RAM, 3),
                2 => self.a.strh_u(1, RAM, 3),
                _ => self.a.strb_u(1, RAM, 3),
            }
        } else {
            self.a.b(at);
        }
        self.a.bind(done);
        let mmio = self.take_mmio(w, true);
        self.cold.push(Cold { at, done, w, signed: false, store: true, idx, rc: self.rc.clone(), brk: None, reg: None, xip_first: false, stub: None, addr: 0, mmio });
    }

    /// Guest register d = load(width, signed) at guest address w0, straight into d's pool
    /// register. (The slow path's call neither writes d's old value back nor needs it: its result
    /// replaces it.)
    fn load_to(&mut self, w: u8, signed: bool, idx: u32, d: u8) {
        self.load_to_x(w, signed, idx, d, false);
    }
    /// `load_to`, checking XIP inline (immediates) rather than RAM when `xip` (`xip_first`)
    fn load_to_x(&mut self, w: u8, signed: bool, idx: u32, d: u8, xip: bool) {
        let xip = xip && self.mem.xip_len >= 4;
        let a = std::mem::take(&mut self.areg);
        if !self.ram_inline() && !xip {
            if a != 0 {
                self.a.mov(0, a);
            }
            self.load(w, signed, idx);
            self.st_reg(0, d);
            return;
        }
        let p = self.dst(d);
        let mut rc = self.rc.clone();
        if let Some(i) = POOL.iter().position(|&r| r == p) {
            rc.dirty[i] = false;
        }
        let (at, done) = (self.a.label(), self.a.label());
        let base = if xip { XIP } else { RAM };
        let (xb, xl) = (self.mem.xip_base, self.mem.xip_len);
        // XIP with immediates (no window register): offset = addr - base, by `eor` where the base
        // is one bit above the window (an address outside it then gives an offset past it),
        // else `sub`; inline below the window's last 4 KB, whose offsets take the slow path
        // (exact there: the bus reads them)
        let one_bit = xb.count_ones() == 1 && xl <= xb;
        if xip && (one_bit || (xb & 0xfff == 0 && xb >> 12 < 4096)) && xl >> 12 >= 2 && xl >> 12 <= 4096 {
            if one_bit {
                self.a.eor_mask(3, a, 1, xb.trailing_zeros());
            } else {
                self.a.sub_imm_lsl12(3, a, xb >> 12);
            }
            if w == 2 {
                self.a.and_mask(3, 3, 31, 1);
            }
            self.a.cmp_imm_lsl12(3, (xl >> 12) - 1);
            self.a.b_cond(AC::Hs, at);
        } else if xip {
            self.a.mov32(2, xb);
            self.a.sub(3, a, 2);
            if w == 2 {
                self.a.and_mask(3, 3, 31, 1);
            }
            self.a.mov32(2, xl - 4);
            self.a.cmp(3, 2);
            self.a.b_cond(AC::Hi, at);
        } else {
            self.a.sub(3, a, WIN);
            if w == 2 {
                self.a.and_mask(3, 3, 31, 1);
            }
            self.a.cmp_x_lsr32(3, WIN);
            self.a.b_cond(AC::Hi, at);
        }
        match (w, signed) {
            (4, _) => self.a.ldr_u(p, base, 3),
            (2, false) => self.a.ldrh_u(p, base, 3),
            (2, true) => self.a.ldrsh_u(p, base, 3),
            (1, false) => self.a.ldrb_u(p, base, 3),
            _ => self.a.ldrsb_u(p, base, 3),
        }
        self.a.bind(done);
        let mmio = self.take_mmio(w, false);
        self.cold.push(Cold { at, done, w, signed, store: false, idx, rc, brk: None, reg: Some(p), xip_first: xip, stub: None, addr: a, mmio });
    }

    /// store(width) of guest register s at guest address w0, from s's pool register.
    fn store_from(&mut self, w: u8, idx: u32, s: u8) {
        let a = std::mem::take(&mut self.areg);
        if !self.ram_inline() {
            if a != 0 {
                self.a.mov(0, a);
            }
            self.ld_reg(1, s);
            self.store(w, idx);
            return;
        }
        let v = self.src(s);
        let (at, done) = (self.a.label(), self.a.label());
        if w == 2 {
            self.a.tbnz(a, 0, at);
        }
        self.a.sub(3, a, WIN);
        self.a.cmp_x_lsr32(3, WIN);
        self.a.b_cond(AC::Hi, at);
        if !self.mem.ram_code.is_null() {
            self.a.lsr_imm(2, 3, 2);
            self.a.ldrb_u(2, FLAGS, 2);
            self.a.cbnz(2, at);
        }
        match w {
            4 => self.a.str_u(v, RAM, 3),
            2 => self.a.strh_u(v, RAM, 3),
            _ => self.a.strb_u(v, RAM, 3),
        }
        self.a.bind(done);
        let mmio = self.take_mmio(w, true);
        self.cold.push(Cold { at, done, w, signed: false, store: true, idx, rc: self.rc.clone(), brk: None, reg: Some(v), xip_first: false, stub: None, addr: a, mmio });
    }

    /// The peripheral word the access about to be emitted likely makes, if compiled code may
    /// make it itself (`Bus::jit_mmio`; word accesses, not in a runner's stretch, whose helper
    /// calls also tell it a peripheral was reached)
    fn take_mmio(&mut self, w: u8, store: bool) -> Option<(u32, u32, u32)> {
        let a = self.pred.take()?;
        if w != 4 || self.stops {
            return None;
        }
        if !store {
            // TIMER4's count computed, a plain word loaded through the bus's pointer
            if self.t4.is_some_and(|t| t.addr == a) {
                return Some((a, 0, MMIO_T4));
            }
            if let Some(off) = (self.mmio_ptr)(a) {
                return Some((a, off, MMIO_PTR));
            }
        }
        (self.mmio)(a, store).map(|(off, clear)| (a, off, clear))
    }

    /// w0 = guest register r + off (the address of an access)
    fn addr(&mut self, r: u8, off: u32) {
        let b = r & 15;
        self.pred = if self.known_ok & (1 << b) != 0 {
            Some(self.known[b as usize].wrapping_add(off))
        } else if self.hint_ok & (1 << b) != 0 {
            hint_read(b);
            Some(self.hint[b as usize].wrapping_add(off))
        } else {
            None
        };
        let x = self.src(r);
        if off == 0 {
            self.areg = x;
        } else {
            self.add_imm(0, x, off);
            self.areg = 0;
        }
    }

    /// A stub out of line (`Stub`), the cache as it is now; its label to branch to.
    fn stub(&mut self, stub: Stub, done: Label) -> Label {
        let at = self.a.label();
        self.cold.push(Cold { at, done, w: 0, signed: false, store: false, idx: 0, rc: self.rc.clone(), brk: None, reg: None, xip_first: false, stub: Some(stub), addr: 0, mmio: None });
        at
    }

    /// Lay out the loads' and stores' slow paths (`Cold`), each back to where its access left off.
    fn emit_cold(&mut self) {
        let hot = std::mem::replace(&mut self.rc, RegCache::default());
        let probe_copy = self.probe_copy;
        for c in std::mem::take(&mut self.cold) {
            self.rc = c.rc;
            self.a.bind(c.at);
            let w = c.w;
            match c.stub {
                Some(Stub::Exit { pc, count }) => {
                    self.exit_imm(pc, count);
                    continue;
                }
                Some(Stub::ChainBack { pc, site, pinned, fwd }) => {
                    if pinned {
                        self.store_pinned();
                    }
                    self.a.mov32(9, pc);
                    self.a.str(9, CPU, off_pc());
                    self.a.adr(10, site);
                    if fwd {
                        // (bit 0: a forward chain, `fwd_entry`)
                        self.a.add_imm_x(10, 10, 1);
                    }
                    self.a.str_x(10, CTX, OFF_SLOT);
                    self.a.mov(0, DONE);
                    self.a.b(self.exit);
                    continue;
                }
                Some(Stub::Guard { pc }) => {
                    self.a.mov_x(0, CTX);
                    self.call(self.h_ram_ok);
                    self.a.cbnz(0, c.done);
                    self.exit_imm(pc, 0);
                    continue;
                }
                None => {}
            }
            if c.addr != 0 {
                self.a.mov(0, c.addr);
            }
            if let Some((a, off, clear)) = c.mmio.filter(|m| m.2 == MMIO_T4 || m.2 == MMIO_PTR) {
                // as below, strictly inside the call's limit; else the helper
                let other = self.a.label();
                self.a.mov32(2, a);
                self.a.cmp(0, 2);
                self.a.b_cond(AC::Ne, other);
                self.a.add_imm(9, DONE, c.idx + 1);
                self.a.ldr(10, SP, LIMIT_SLOT);
                self.a.cmp(9, 10);
                self.a.b_cond(AC::Hs, other);
                self.a.ldr_x(2, CTX, OFF_BUS);
                let d = c.reg.unwrap_or(0);
                if clear == MMIO_PTR {
                    self.a.mov64(3, off as u64);
                    self.a.ldr_xu(2, 2, 3);
                    self.a.mov32(3, a);
                    self.a.ldr_u(d, 2, 3);
                } else {
                    let t = self.t4.unwrap();
                    self.a.mov64(3, t.block as u64);
                    self.a.add_x(2, 2, 3);
                    self.a.ldrb(3, 2, t.core1);
                    self.a.cbnz(3, other);
                    self.a.ldr(3, 2, t.on);
                    self.a.tbz(3, 0, other);
                    self.a.ldr_x(4, 2, t.hz);
                    self.a.cbz_x(4, other);
                    // now = the clock + this instruction's ticks not yet applied (`sync`)
                    self.a.add_imm(10, DONE, c.idx);
                    self.a.ldr(9, CTX, OFF_EXTRA);
                    self.a.add(10, 10, 9);
                    self.a.ldr(9, CTX, OFF_SYNCED);
                    self.a.subs(10, 10, 9);
                    self.a.csel(10, 10, 31, AC::Hi);
                    self.a.ldr_x(3, 2, t.cycles);
                    self.a.add_x(3, 3, 10);
                    // a read close after the last (in an ISR: the last in one): the helper's (a poll)
                    let (isr, join) = (self.a.label(), self.a.label());
                    self.a.ldrb(9, 2, t.in_isr);
                    self.a.mov64(12, t.close);
                    self.a.cbnz(9, isr);
                    for (last, streak, watch, end) in [(t.last, t.streak, t.watch, Some(join)), (t.isr_last, t.isr_streak, t.isr_watch, None)] {
                        // (no watch: the helper would do nothing more for a close read either)
                        let far = self.a.label();
                        self.a.ldrb(9, 2, watch);
                        self.a.cbz(9, far);
                        self.a.ldr_x(9, 2, last);
                        self.a.subs_x(11, 3, 9);
                        self.a.cmp_x(11, 12);
                        self.a.b_cond(AC::Lo, other);
                        self.a.bind(far);
                        self.a.str_x(3, 2, last);
                        self.a.str(31, 2, streak);
                        match end {
                            Some(j) => {
                                self.a.b(j);
                                self.a.bind(isr);
                            }
                            None => self.a.bind(join),
                        }
                    }
                    // (now - base) * rate / hz, as q * rate + r * rate / hz
                    self.a.ldr_x(9, 2, t.base);
                    self.a.subs_x(3, 3, 9);
                    self.a.udiv_x(9, 3, 4);
                    self.a.msub_x(10, 9, 4, 3);
                    self.a.mov64(11, t.rate);
                    self.a.mul_x(9, 9, 11);
                    self.a.mul_x(10, 10, 11);
                    self.a.udiv_x(10, 10, 4);
                    self.a.add_x(9, 9, 10);
                    self.a.mov(d, 9);
                }
                self.a.b(c.done);
                self.a.bind(other);
            } else if let Some((a, off, clear)) = c.mmio {
                // the peripheral word itself, at its place in the bus (`Ctx::bus`), when the
                // address is the one foreseen; else on as below
                // Only strictly inside the call's limit: there no tick can be due after this
                // instruction (all of the call's ticks fit the room), where the helper would
                // find none due either and go on; at or past it (a forward chain runs on past
                // the limit, FM1_LOOP_BUDGET) the helper, which may find one due and leave.
                let other = self.a.label();
                self.a.mov32(2, a);
                self.a.cmp(0, 2);
                self.a.b_cond(AC::Ne, other);
                self.a.add_imm(9, DONE, c.idx + 1);
                self.a.ldr(10, SP, LIMIT_SLOT);
                self.a.cmp(9, 10);
                self.a.b_cond(AC::Hs, other);
                self.a.ldr_x(2, CTX, OFF_BUS);
                let off = if off < 16384 {
                    off
                } else {
                    self.a.mov64(3, off as u64);
                    self.a.add_x(2, 2, 3);
                    0
                };
                if c.store {
                    self.a.str(c.reg.unwrap_or(1), 2, off);
                } else {
                    let d = c.reg.unwrap_or(0);
                    self.a.ldr(d, 2, off);
                    if clear != 0 {
                        self.a.mov32(3, clear);
                        self.a.bic(d, d, 3);
                    }
                }
                self.a.b(c.done);
                self.a.bind(other);
            }
            if let Some(b) = c.brk {
                self.a.mov(DONE, DONE); // (clears CALLED_BIT)
                self.a.ldr(9, CTX, OFF_BRK);
                self.a.cbz(9, c.done);
                if b.hold {
                    self.a.mov32(9, 1);
                    self.a.str(9, CPU, off_hold());
                }
                self.probe_copy = b.probe_copy;
                self.rest(b.rest);
                self.exit_imm(b.next_pc, b.count);
                continue;
            }
            if c.store {
                self.ram2_access(c.w, c.store, c.signed, c.reg, c.done, c.idx);
                self.a.mov(2, c.reg.unwrap_or(1));
                self.a.mov(1, 0);
                self.a.mov_x(0, CTX);
                self.a.add_imm(3, DONE, c.idx);
                self.a.mov32(4, w as u32);
                self.call(self.h_write);
            } else {
                let slow = self.a.label();
                let mem = *self.mem;
                // the other window: XIP, or RAM for a load that checked XIP first. off = addr -
                // base; the word holding it must lie inside (as the Soc's fast paths; a window
                // shorter than the access holds none of it)
                let (gbase, len, hbase) = if c.xip_first { (mem.ram_base, mem.ram_len, RAM) } else { (mem.xip_base, mem.xip_len, XIP) };
                self.a.mov32(2, gbase);
                self.a.sub(3, 0, 2);
                if w == 2 {
                    self.a.mov32(2, !1u32);
                    self.a.and(3, 3, 2);
                }
                self.a.mov32(2, len.saturating_sub(w as u32));
                self.a.cmp(3, 2);
                self.a.b_cond(if len < w as u32 { AC::Hs } else { AC::Hi }, slow);
                match (w, c.signed) {
                    (4, _) => self.a.ldr_u(0, hbase, 3),
                    (2, false) => self.a.ldrh_u(0, hbase, 3),
                    (2, true) => self.a.ldrsh_u(0, hbase, 3),
                    (1, false) => self.a.ldrb_u(0, hbase, 3),
                    _ => self.a.ldrsb_u(0, hbase, 3),
                }
                if let Some(p) = c.reg {
                    self.a.mov(p, 0);
                }
                self.a.b(c.done);
                self.a.bind(slow);
                self.ram2_access(c.w, c.store, c.signed, c.reg, c.done, c.idx);
                self.a.mov(1, 0);
                self.a.mov_x(0, CTX);
                self.idx_w2(c.idx);
                self.a.mov32(3, w as u32);
                self.call(self.h_read);
                match (w, c.signed) {
                    (2, true) => self.a.sxth(0, 0),
                    (1, true) => self.a.sbfx(0, 0, 0, 8),
                    _ => {}
                }
                if let Some(p) = c.reg {
                    self.a.mov(p, 0);
                }
            }
            self.a.b(c.done);
        }
        self.rc = hot;
        self.probe_copy = probe_copy;
    }

    /// A slow access's try at the second RAM (`JitMem::ram2`), before the bus: the
    /// guest address in w0, a store's value in its register; inside, the access itself and on at
    /// `done`, else on below (to the bus). As the Soc does it there: a word at any offset whose
    /// four bytes lie inside, a halfword at the address & !1, a byte (a halfword's or a byte's
    /// store merges into its aligned word, which lies inside too: the same bytes change). Plain
    /// memory: no ticks to sync and nothing that can come due (as the RAM's inline paths).
    fn ram2_access(&mut self, w: u8, store: bool, signed: bool, reg: Option<Reg>, done: Label, idx: u32) {
        let mem = *self.mem;
        let w = w as u32;
        if !self.inline_ok || mem.ram2.is_null() || mem.ram2_len < 4 || mem.ram2_base & 3 != 0 || mem.ram2_len & 3 != 0 {
            return;
        }
        let out = self.a.label();
        // only strictly inside the call's limit, as the peripheral words above (`mmio`): at or
        // past it the helper, which may find a tick due and leave
        self.a.add_imm(9, DONE, idx + 1);
        self.a.ldr(10, SP, LIMIT_SLOT);
        self.a.cmp(9, 10);
        self.a.b_cond(AC::Hs, out);
        self.a.mov32(2, mem.ram2_base);
        self.a.sub(3, 0, 2);
        if w == 2 {
            self.a.mov32(2, !1u32);
            self.a.and(3, 3, 2);
        }
        self.a.mov32(2, mem.ram2_len - w);
        self.a.cmp(3, 2);
        self.a.b_cond(AC::Hi, out);
        self.a.ldr_lit_x(2, mem.ram2 as u64);
        if store {
            let v = reg.unwrap_or(1);
            match w {
                4 => self.a.str_u(v, 2, 3),
                2 => self.a.strh_u(v, 2, 3),
                _ => self.a.strb_u(v, 2, 3),
            }
        } else {
            match (w, signed) {
                (4, _) => self.a.ldr_u(0, 2, 3),
                (2, false) => self.a.ldrh_u(0, 2, 3),
                (2, true) => self.a.ldrsh_u(0, 2, 3),
                (1, false) => self.a.ldrb_u(0, 2, 3),
                _ => self.a.ldrsb_u(0, 2, 3),
            }
            if let Some(p) = reg {
                self.a.mov(p, 0);
            }
        }
        self.a.b(done);
        self.a.bind(out);
    }

    /// After an instruction that may have called the bus: leave if the next tick is due (or
    /// code was written), `rest` instructions before the block's end (`Cpu::stop_rest`).
    fn check_brk_hold(&mut self, next_pc: u32, count: u32, rest: u32) {
        self.check_brk_cold(next_pc, count, rest, true);
    }
    fn check_brk(&mut self, next_pc: u32, count: u32, rest: u32) {
        self.check_brk_cold(next_pc, count, rest, false);
    }
    /// After an op that may have called a helper: only if one was called (`CALLED_BIT`), out of
    /// line, leave if the next tick is due (or code was written); `hold`: with interrupts held
    /// for a glued pair's second instruction.
    fn check_brk_cold(&mut self, next_pc: u32, count: u32, rest: u32, hold: bool) {
        let (at, done) = (self.a.label(), self.a.label());
        self.a.tbnz(DONE, CALLED_BIT, at);
        self.a.bind(done);
        let brk = Brk { next_pc, count, rest, hold, probe_copy: self.probe_copy };
        self.cold.push(Cold { at, done, w: 0, signed: false, store: false, idx: 0, rc: self.rc.clone(), brk: Some(brk), reg: None, xip_first: false, stub: None, addr: 0, mmio: None });
    }
    /// Leaving `rest` instructions before the block's end: a runner's stretch learns where the
    /// block's call ends (`Cpu::stop_rest`).
    fn rest(&mut self, rest: u32) {
        if let (true, Some(total)) = (self.stops, self.probe_copy) {
            // a probe copy: the call in progress ends at the stop pc while it lies ahead
            let (at_end, out) = (self.a.label(), self.a.label());
            self.a.mov32(10, total - rest); // (the instructions done so far)
            self.a.subs(9, STOPI, 10);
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
    /// w = guest register r as it is now, without changing which the cache holds
    fn peek_reg(&mut self, w: Reg, r: u8) {
        match self.rc.guest.iter().position(|&g| g == Some(r)) {
            Some(i) => self.a.mov(w, POOL[i]),
            None => self.a.ldr(w, CPU, off_reg(r)),
        }
    }
    /// A probe copy, before its instruction `ins` at pc: if that is the stop (`STOPI`), the
    /// runner's checks between its calls, as at a block's entry: the registers and sp as when
    /// the probe began leave (polling with nothing to do); a helper that may have reached a
    /// peripheral (`stop_io`) or less than `STRETCH_ROOM` of the limit left leaves too; else on.
    fn probe_point(&mut self, pc: u32, ins: u32) {
        let (skip, on, out) = (self.a.label(), self.a.label(), self.a.label());
        self.a.cmp_imm(STOPI, ins);
        self.a.b_cond(AC::Ne, skip);
        for r in 0..16u8 {
            self.peek_reg(10, r);
            self.a.ldr(11, CPU, off_probe(r as u32));
            self.a.cmp(10, 11);
            self.a.b_cond(AC::Ne, on);
        }
        self.a.ldr(10, CPU, off_sp());
        self.a.ldr(11, CPU, off_probe(16));
        self.a.cmp(10, 11);
        self.a.b_cond(AC::Ne, on);
        self.a.b(out);
        self.a.bind(on);
        self.a.ldr(9, CPU, off_stop_io());
        self.a.cbnz(9, out);
        self.add_imm(9, DONE, ins + crate::STRETCH_ROOM);
        self.a.ldr(10, SP, LIMIT_SLOT);
        self.a.cmp(9, 10);
        self.a.b_cond(AC::Lo, skip);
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
        self.rhs(rk, rv);
        self.ld_reg(0, a);
        let c = if fam == 2 {
            self.a.tst(0, 1);
            if alt { AC::Ne } else { AC::Eq }
        } else {
            self.cmp(fam >= 8, 0, 1);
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
    let wide = g.wide.take();
    g.rc.clock += 1;
    g.op_clock = g.rc.clock;
    let bus_used = emit_op_in::<B>(g, fast, idx, next_pc, profile, wide);
    if !keeps_sp(fast) {
        g.rc.sp = false;
    }
    bus_used
}

#[cfg(target_arch = "aarch64")]
fn emit_op_in<B: Bus>(g: &mut Gen, fast: Fast, idx: u32, next_pc: u32, profile: bool, wide: Option<(u8, Reg)>) -> bool {
    let count = idx + 1;
    let mut bus_used = false;
    g.pred = None;
    match fast {
        Fast::Nop => {}
        // flags the guest reads later, set as the interpreter sets them (`exact_flags`)
        Fast::Alu3 { .. } | Fast::Alu3I { .. } | Fast::Alu2 { .. } | Fast::Alu2I { .. } | Fast::AddRI { .. } | Fast::A4 { .. } if g.exact => {
            let (d, x, y, op) = match fast {
                Fast::Alu3 { d, a, b, op } => (d, g.src(a), g.src(b), op),
                Fast::Alu3I { d, a, v, op } => { let x = g.src(a); g.a.mov32(1, v); (d, x, 1, op) }
                Fast::Alu2 { d, b, op } => (d, g.src(d), g.src(b), op),
                Fast::Alu2I { d, v, op } => { let x = g.src(d); g.a.mov32(1, v); (d, x, 1, op) }
                Fast::AddRI { d, s, v } => { let x = g.src(s); g.a.mov32(1, v); (d, x, 1, Op::Add) }
                Fast::A4 { d, s, op, rk, rv } => { g.rhs(rk, rv); let x = g.src(s); (d, x, 1, op) }
                _ => unreachable!(),
            };
            let flags = std::mem::offset_of!(Cpu, flags) as u32;
            match op {
                Op::Add | Op::Sub | Op::RSub => {
                    match op {
                        Op::Add => g.a.adds(0, x, y),
                        Op::Sub => g.a.subs(0, x, y),
                        _ => g.a.subs(0, y, x),
                    }
                    g.a.mrs_nzcv(2);
                    g.a.lsr_imm(2, 2, 28);
                }
                _ => {
                    g.alu_rr(op, 0, x, y);
                    // N and Z from the result, C and V kept
                    g.a.ldr(2, CPU, flags);
                    g.a.and_mask(2, 2, 2, 0);
                    g.a.lsr_imm(3, 0, 31);
                    g.a.bfi(2, 3, crate::F_N.trailing_zeros(), 1);
                    g.a.cmp_imm(0, 0);
                    g.a.cset(3, AC::Eq);
                    g.a.bfi(2, 3, crate::F_Z.trailing_zeros(), 1);
                }
            }
            g.a.str(2, CPU, flags);
            let d = g.dst(d);
            g.a.mov(d, 0);
        }
        Fast::AddC { d, a, b, sub } => {
            // C in, all four out (`add_flags`): AArch64's adcs / sbcs, the same carry
            let flags = std::mem::offset_of!(Cpu, flags) as u32;
            let (x, y) = (g.src(a), g.src(b));
            g.a.ldr(2, CPU, flags);
            g.a.lsl_imm(2, 2, 28);
            g.a.msr_nzcv(2);
            if sub {
                g.a.sbcs(0, x, y);
            } else {
                g.a.adcs(0, x, y);
            }
            g.a.mrs_nzcv(2);
            g.a.lsr_imm(2, 2, 28);
            g.a.str(2, CPU, flags);
            let d = g.dst(d);
            g.a.mov(d, 0);
        }
        // (operands and results in their pool registers, `src` / `dst`: no copies through w0)
        Fast::MovI { d, v } => {
            let p = g.dst(d);
            g.a.mov32(p, v);
            g.known[(d & 15) as usize] = v;
            g.known_ok |= 1 << (d & 15);
        }
        Fast::Mov { d, s } => {
            let s = g.src(s);
            let d = g.dst(d);
            if d != s {
                g.a.mov(d, s);
            }
        }
        Fast::AddRI { d, s, v } => {
            let s = g.src(s);
            let d = g.dst(d);
            g.add_imm(d, s, v);
        }
        Fast::ShlI { d, s, n } => {
            let s = g.src(s);
            let d = g.dst(d);
            g.a.lsl_imm(d, s, n as u32 & 31);
        }
        Fast::SarI { d, s, n } => {
            let s = g.src(s);
            let d = g.dst(d);
            g.a.asr_imm(d, s, n as u32 & 31);
        }
        Fast::Alu3 { d, a, b, op } if !matches!(op, Op::Shl | Op::Shr | Op::Sar) => {
            let (x, y) = (g.src(a), g.src(b));
            let d = g.dst(d);
            g.alu_rr(op, d, x, y);
        }
        // (an add or subtract of an immediate that fits: one instruction)
        Fast::Alu3I { d, a, v, op: op @ (Op::Add | Op::Sub) } if v < 4096 || v.wrapping_neg() < 4096 => {
            let x = g.src(a);
            let d = g.dst(d);
            g.add_imm(d, x, if matches!(op, Op::Add) { v } else { v.wrapping_neg() });
        }
        Fast::Alu2I { d, v, op: op @ (Op::Add | Op::Sub) } if v < 4096 || v.wrapping_neg() < 4096 => {
            let x = g.src(d);
            let d = g.dst(d);
            g.add_imm(d, x, if matches!(op, Op::Add) { v } else { v.wrapping_neg() });
        }
        Fast::Alu3I { d, a, v, op } if !matches!(op, Op::Shl | Op::Shr | Op::Sar) => {
            let x = g.src(a);
            g.a.mov32(1, v);
            let d = g.dst(d);
            g.alu_rr(op, d, x, 1);
        }
        Fast::Alu2 { d, b, op } if !matches!(op, Op::Shl | Op::Shr | Op::Sar) => {
            let (x, y) = (g.src(d), g.src(b));
            let d = g.dst(d);
            g.alu_rr(op, d, x, y);
        }
        Fast::Alu2I { d, v, op } if !matches!(op, Op::Shl | Op::Shr | Op::Sar) => {
            let x = g.src(d);
            g.a.mov32(1, v);
            let d = g.dst(d);
            g.alu_rr(op, d, x, 1);
        }
        Fast::Alu3 { d, a, b, op } => {
            g.ld_reg(0, a);
            g.ld_reg(1, b);
            g.alu(op);
            g.st_reg(0, d);
        }
        Fast::Alu3I { d, a, v, op } => {
            g.ld_reg(0, a);
            g.a.mov32(1, v);
            g.alu(op);
            g.st_reg(0, d);
        }
        Fast::Alu2 { d, b, op } => {
            g.ld_reg(0, d);
            g.ld_reg(1, b);
            g.alu(op);
            g.st_reg(0, d);
        }
        Fast::Alu2I { d, v, op } => {
            g.ld_reg(0, d);
            g.a.mov32(1, v);
            g.alu(op);
            g.st_reg(0, d);
        }
        Fast::A4 { d, s, op, rk, rv } if !matches!(op, Op::Shl | Op::Shr | Op::Sar) => {
            // (the right-hand side in place: a register's pool register, else w1)
            let y = if rk == 0 { g.src(rv as u8) } else { g.rhs(rk, rv); 1 };
            let x = g.src(s);
            let d = g.dst(d);
            g.alu_rr(op, d, x, y);
        }
        Fast::A4 { d, s, op, rk, rv } => {
            g.rhs(rk, rv);
            g.ld_reg(0, s);
            g.alu(op);
            g.st_reg(0, d);
        }
        Fast::Ext { d, s, part, signed } => {
            let x = g.src(s);
            let d = g.dst(d);
            match (part, signed) {
                (0, false) => g.a.ubfx(d, x, 0, 8),
                (0, true) => g.a.sbfx(d, x, 0, 8),
                (1, false) => g.a.ubfx(d, x, 0, 16),
                (1, true) => g.a.sbfx(d, x, 0, 16),
                (_, false) => g.a.ubfx(d, x, 16, 16),
                (_, true) => g.a.sbfx(d, x, 16, 16),
            }
        }
        Fast::MinMax { d, a, b, kind } => {
            let (x, y) = (g.src(a), g.src(b));
            g.a.cmp(x, y);
            let c = match kind { 0 => AC::Lt, 1 => AC::Gt, 2 => AC::Lo, _ => AC::Hi };
            let d = g.dst(d);
            g.a.csel(d, x, y, c);
        }
        // ---- branches (always a block's last op)
        Fast::BrI { a, v, cond, target } => {
            let t = g.a.label();
            let x = g.src(a);
            g.cmp_ri(x, v);
            g.a.b_cond(acond(cond), t);
            g.two_way(t, next_pc, target, count);
        }
        Fast::BrIEq { a, v, target } | Fast::BrINe { a, v, target } => {
            let t = g.a.label();
            let x = g.src(a);
            g.cmp_ri(x, v);
            g.a.b_cond(if matches!(fast, Fast::BrIEq { .. }) { AC::Eq } else { AC::Ne }, t);
            g.two_way(t, next_pc, target, count);
        }
        Fast::BrR { a, b, cond, target } => {
            let t = g.a.label();
            let (x, y) = (g.src(a), g.src(b));
            g.cmp(cond.is_float(), x, y);
            g.a.b_cond(acond(cond), t);
            g.two_way(t, next_pc, target, count);
        }
        Fast::BitBr { r, mk, ne, mv, target } => {
            let t = g.a.label();
            g.rhs(mk, mv);
            let x = g.src(r);
            g.a.tst(x, 1);
            g.a.b_cond(if ne { AC::Ne } else { AC::Eq }, t);
            g.two_way(t, next_pc, target, count);
        }
        Fast::DecBr { r, cond, v, target } => {
            let t = g.a.label();
            let x = g.src(r);
            g.dst_of(x);
            g.a.sub_imm(x, x, 1);
            g.cmp_ri(x, v);
            g.a.b_cond(acond(cond), t);
            g.two_way(t, next_pc, target, count);
        }
        Fast::Goto { target } => g.chain_last(target, count),
        Fast::Call { target } => {
            g.a.mov32(0, next_pc);
            g.a.str(0, CPU, off_rets());
            g.chain_last(target, count);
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
            g.a.ldr(9, CPU, off_rets());
            g.ind(9, count);
        }
        Fast::CallR { r } => {
            g.a.mov32(0, next_pc);
            g.a.str(0, CPU, off_rets());
            g.ld_reg(9, r);
            g.ind(9, count);
        }
        Fast::GotoR { r } => {
            g.ld_reg(9, r);
            g.ind(9, count);
        }
        // ---- memory
        Fast::Ld { d, b, off, w, signed } => {
            let x = matches!(b, Base::Reg(r) if g.xip_first(r, off));
            match b {
                Base::Reg(r) => g.addr(r, off),
                Base::Sp => g.sp_addr(off),
            }
            g.load_to_x(w, signed, idx, d, x);
            bus_used = true;
        }
        Fast::LdW { d, b, off } => {
            let x = g.xip_first(b, off);
            g.addr(b, off);
            g.load_to_x(4, false, idx, d, x);
            bus_used = true;
        }
        Fast::LdWSp { d, off } => {
            g.sp_addr(off);
            g.load_to(4, false, idx, d);
            bus_used = true;
        }
        Fast::LdBu { d, b, off } => {
            let x = g.xip_first(b, off);
            g.addr(b, off);
            g.load_to_x(1, false, idx, d, x);
            bus_used = true;
        }
        Fast::St { s, b, off, w } => {
            match b {
                Base::Reg(r) => g.addr(r, off),
                Base::Sp => g.sp_addr(off),
            }
            g.store_from(w, idx, s);
            bus_used = true;
        }
        Fast::StW { s, b, off } => {
            g.addr(b, off);
            g.store_from(4, idx, s);
            bus_used = true;
        }
        Fast::StWSp { s, off } => {
            g.sp_addr(off);
            g.store_from(4, idx, s);
            bus_used = true;
        }
        Fast::LdIdx { d, b, i, sh, w, signed } => {
            let off = if g.hint_ok & (1 << (i & 15)) != 0 { hint_read(i & 15); g.hint[(i & 15) as usize] << (sh as u32 & 31) } else { 0 };
            let xf = g.xip_first(b, off);
            let (x, y) = (g.src(b), g.src(i));
            g.a.add_lsl(0, x, y, sh as u32 & 31);
            g.load_to_x(w, signed, idx, d, xf);
            bus_used = true;
        }
        Fast::StIdx { s, b, i, sh, w } => {
            let (x, y) = (g.src(b), g.src(i));
            g.a.add_lsl(0, x, y, sh as u32 & 31);
            g.store_from(w, idx, s);
            bus_used = true;
        }
        Fast::LdPost { d, b, w, signed, inc } => {
            let x = g.xip_first(b, 0);
            g.addr(b, 0);
            g.load_to_x(w, signed, idx, d, x);
            // (b after the load wrote d, as the interpreter)
            let r = g.src(b);
            g.dst_of(r);
            g.add_imm(r, r, inc);
            bus_used = true;
        }
        Fast::StPost { s, b, w, inc } => {
            g.addr(b, 0);
            g.store_from(w, idx, s);
            let r = g.src(b);
            g.dst_of(r);
            g.add_imm(r, r, inc);
            bus_used = true;
        }
        // (i 16: the immediate increment; else register i's)
        // (in the pool registers: the new base computed in place and the access made from it,
        // `areg`; a load into the base itself wins, as it is written last)
        Fast::LdPre { d, b, i, w, signed, inc } => {
            let x = g.xip_first(b, if i < 16 { 0 } else { inc });
            let bx = g.src(b);
            if i < 16 {
                let ix = g.src(i);
                let bd = g.dst(b);
                g.a.add(bd, bx, ix);
            } else {
                let bd = g.dst(b);
                g.add_imm(bd, bx, inc);
            }
            g.areg = g.src(b);
            g.load_to_x(w, signed, idx, d, x);
            bus_used = true;
        }
        Fast::StPre { s, b, i, w, inc } => {
            let bx = g.src(b);
            if i < 16 {
                let ix = g.src(i);
                let bd = g.dst(b);
                g.a.add(bd, bx, ix);
            } else {
                let bd = g.dst(b);
                g.add_imm(bd, bx, inc);
            }
            g.areg = g.src(b);
            g.store_from(w, idx, s);
            bus_used = true;
        }
        Fast::LdPostR { d, b, i, w, signed } => {
            let ix = g.src(i);
            g.a.mov(KEEP, ix); // (the increment as it was before the load wrote d)
            let x = g.xip_first(b, 0);
            g.areg = g.src(b);
            g.load_to_x(w, signed, idx, d, x);
            let bx = g.src(b);
            let bd = g.dst(b);
            g.a.add(bd, bx, KEEP);
            bus_used = true;
        }
        Fast::StPostR { s, b, i, w } => {
            g.areg = g.src(b);
            g.store_from(w, idx, s);
            let (bx, ix) = (g.src(b), g.src(i));
            let bd = g.dst(b);
            g.a.add(bd, bx, ix);
            bus_used = true;
        }
        Fast::Rmw { b, w, op: rop, off, v } => {
            g.ld_reg(0, b);
            g.add_imm(KEEP, 0, off);
            if let RmwOp::Mov = rop {
                g.a.mov32(1, v);
            } else {
                g.a.mov(0, KEEP);
                g.load(w, false, idx);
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
            g.a.mov(0, KEEP);
            g.store(w, idx);
            bus_used = true;
        }
        Fast::MemA4 { b, off, op: aop, rk, rv } => {
            g.rhs(rk, rv);
            g.a.str(1, SP, SPILL);
            g.ld_reg(0, b);
            g.add_imm(KEEP, 0, off as u32);
            g.a.mov(0, KEEP);
            g.load(4, false, idx);
            g.a.ldr(1, SP, SPILL);
            g.alu(aop);
            g.a.mov(1, 0);
            g.a.mov(0, KEEP);
            g.store(4, idx);
            bus_used = true;
        }
        // (sp written through: `SPC` keeps it, so the next read of sp waits on no store)
        Fast::SpAdd { v } => {
            let s = g.sp_reg();
            g.add_imm(SPC, s, v);
            g.a.str(SPC, CPU, off_sp());
        }
        Fast::RFromSp { d, v } => {
            let s = g.sp_reg();
            g.add_imm(0, s, v); g.st_reg(0, d);
        }
        // (both read before either is written: in place unless dh is sl)
        Fast::Mov2 { dh, dl, sh, sl } if (dh & 15) != (sl & 15) => {
            let (x, y) = (g.src(sh), g.src(sl));
            let h = g.dst(dh);
            if h != x {
                g.a.mov(h, x);
            }
            let l = g.dst(dl);
            if l != y {
                g.a.mov(l, y);
            }
        }
        Fast::Mov2 { dh, dl, sh, sl } => {
            g.ld_reg(0, sh); g.ld_reg(1, sl);
            g.st_reg(0, dh); g.st_reg(1, dl);
        }
        Fast::Mov2I { dh, dl, v } => {
            let l = g.dst(dl);
            g.a.mov32(l, v);
            let h = g.dst(dh);
            g.a.mov32(h, ((v as i32) >> 31) as u32);
        }
        Fast::BitExt { d, s, p, l, signed } => {
            // (a width of 0 gives 0; a field past bit 31 has 0s there, so it reads unsigned:
            // `bit_extract`)
            let (p, l) = (p as u32 & 31, l as u32 & 31);
            let x = g.src(s);
            let d = g.dst(d);
            if l == 0 {
                g.a.movz(d, 0, 0);
            } else if p + l > 32 {
                g.a.ubfx(d, x, p, 32 - p);
            } else if signed {
                g.a.sbfx(d, x, p, l);
            } else {
                g.a.ubfx(d, x, p, l);
            }
        }
        Fast::BitIns { d, s, p, l } => {
            // (a width of 0 changes nothing, the field cut off at bit 31: `bit_insert`)
            let (p, l) = (p as u32 & 31, l as u32 & 31);
            if l > 0 {
                let x = g.src(s);
                let d = g.src(d);
                g.dst_of(d);
                g.a.bfi(d, x, p, l.min(32 - p));
            }
        }
        // a push or pop of registers (`exec_fast`): word by word, sp in KEEP, written back at the end
        Fast::PushRegs { mask } => {
            g.a.ldr(KEEP, CPU, off_sp());
            for r in (0..16u8).rev() {
                if mask >> r & 1 != 0 {
                    g.a.sub_imm(KEEP, KEEP, 4);
                    g.areg = KEEP;
                    g.store_from(4, idx, r);
                }
            }
            g.a.str(KEEP, CPU, off_sp());
            bus_used = true;
        }
        Fast::PopRegs { mask } => {
            g.a.ldr(KEEP, CPU, off_sp());
            for r in 0..16u8 {
                if mask >> r & 1 != 0 {
                    g.areg = KEEP;
                    g.load_to(4, false, idx, r);
                    g.a.add_imm(KEEP, KEEP, 4);
                }
            }
            g.a.str(KEEP, CPU, off_sp());
            bus_used = true;
        }
        // sp in KEEP through the op (callee-saved: it outlasts a slow access's call), written once
        // at its end (no helper reads sp) and kept in `SPC`
        Fast::PushRets { n } => {
            let (top, bot) = ((n as i32).max(3), (n as i32).min(4));
            let s = g.sp_reg();
            g.a.mov(KEEP, s);
            for r in std::iter::once(-1).chain((bot..=top).rev()) {
                g.a.sub_imm(KEEP, KEEP, 4);
                if r < 0 { g.a.ldr(1, CPU, off_rets()); } else { g.ld_reg(1, r as u8); }
                g.a.mov(0, KEEP);
                g.store(4, idx);
            }
            g.a.str(KEEP, CPU, off_sp());
            g.a.mov(SPC, KEEP);
            g.rc.sp = true;
            bus_used = true;
        }
        Fast::PopPc { n } => {
            let (top, bot) = ((n as i32).max(3), (n as i32).min(4));
            let s = g.sp_reg();
            g.a.mov(KEEP, s);
            for r in bot..=top {
                g.areg = KEEP;
                g.load_to(4, false, idx, r as u8);
                g.a.add_imm(KEEP, KEEP, 4);
            }
            g.a.mov(0, KEEP); g.load(4, false, idx);
            g.a.add_imm(KEEP, KEEP, 4);
            g.a.str(KEEP, CPU, off_sp());
            g.a.mov(KEEP, 0);
            g.ind_brk(KEEP, count, true);
        }
        Fast::PopRets => {
            g.a.ldr(0, CPU, off_sp()); g.load(4, false, idx);
            g.a.mov32(1, crate::RETS_MASK); g.a.and(0, 0, 1); g.a.str(0, CPU, off_rets());
            g.a.ldr(0, CPU, off_sp()); g.a.add_imm(0, 0, 4); g.a.str(0, CPU, off_sp());
            bus_used = true;
        }
        Fast::Tb { r, half } => {
            g.ld_reg(0, r); g.add_imm(0, 0, next_pc);
            g.load(if half { 2 } else { 1 }, false, idx);
            g.a.lsl_imm(0, 0, 1); g.add_imm(0, 0, next_pc);
            g.ind_brk(0, count, true);
        }
        Fast::PushRet => {
            g.a.ldr(0, CPU, off_sp());
            g.a.sub_imm(0, 0, 4);
            g.a.str(0, CPU, off_sp());
            g.a.ldr(1, CPU, off_rets());
            g.store(4, idx);
            bus_used = true;
        }
        Fast::PopRet => {
            g.a.ldr(0, CPU, off_sp());
            g.load(4, false, idx);
            g.a.mov(KEEP, 0);
            g.a.ldr(0, CPU, off_sp());
            g.a.add_imm(0, 0, 4);
            g.a.str(0, CPU, off_sp());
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
            g.a.add_imm(1, DONE, idx);
            g.call(if profile { h_sti::<B, true> as *const () as u64 } else { h_sti::<B, false> as *const () as u64 });
            bus_used = true;
        }
        // Immediate wide pair shifts. Preserve C exactly as the reference micro-op does.
        Fast::Raw { route: 21, raw } if raw & 0xff == 0xd0 && (raw >> 26) & 3 != 1 => {
            let lo = (((raw >> 29) & 7) * 2) as u8;
            let op = (raw >> 26) & 3;
            let encoded = (((raw >> 16) & 15) | (((raw >> 24) & 3) << 4)) as u32;
            let shift = if encoded == 0 { 64 } else { encoded };
            let mut x = g.pair_in(lo, wide, 0);
            if !g.c_dead && x == 2 {
                g.a.mov_x(0, 2); // (set_c takes w2)
                x = 0;
            }
            // C is the last bit shifted out: bit 64 - n for <<=, bit n - 1 for the right shifts
            if !g.c_dead {
                g.a.lsr_imm_x(1, x, if op == 0 { 64 - shift } else { shift - 1 });
                g.set_c(1);
            }
            match op {
                0 if shift < 64 => g.a.lsl_imm_x(0, x, shift),
                2 if shift < 64 => g.a.lsr_imm_x(0, x, shift),
                3 => g.a.asr_imm_x(0, x, shift.min(63)),
                _ => g.a.mov(0, ZR),
            }
            g.pair_out(lo, 0);
        }
        // Register-pair shifts by a register (`d8`): the count is its low 8 bits, 64 and up shift
        // everything out (`>>>=` by 63); C the last bit shifted out, kept for a count of 0.
        // (`<<<=`, the saturating form, stays with the executor.)
        Fast::Raw { route: 21, raw } if raw & 0xff == 0xd8 && (raw >> 16) & 3 != 1 => {
            let lo = (((raw >> 29) & 7) * 2) as u8;
            let op = (raw >> 16) & 3;
            let r = g.src(((raw >> 24) & 15) as u8);
            let x = g.pair_in(lo, wide, 0);
            if x != 0 {
                g.a.mov_x(0, x);
            }
            g.a.and_mask(1, r, 8, 0); // n
            g.a.cmp_imm(1, 64);
            // w3 = n.min(64)
            g.a.movz(3, 64, 0);
            g.a.csel(3, 1, 3, AC::Lo);
            // C: bit 64 - m for the left shift, m - 1 for the right ones (`exec_raw`)
            let flags = std::mem::offset_of!(Cpu, flags) as u32;
            let keep = g.a.label();
            if !g.c_dead {
            g.a.cbz(1, keep);
            if op == 0 {
                g.a.movz(4, 64, 0);
                g.a.sub(4, 4, 3);
            } else {
                g.a.sub_imm(4, 3, 1);
            }
            g.a.lsrv_x(4, 0, 4);
            g.a.ldr(2, CPU, flags);
            g.a.bfi(2, 4, crate::F_C.trailing_zeros(), 1);
            g.a.str(2, CPU, flags);
            }
            g.a.bind(keep);
            match op {
                0 | 2 => {
                    if op == 0 { g.a.lslv_x(2, 0, 1) } else { g.a.lsrv_x(2, 0, 1) }
                    g.a.cmp_imm(1, 64);
                    g.a.csel_x(2, 2, ZR, AC::Lo);
                }
                _ => {
                    g.a.movz(4, 63, 0);
                    g.a.cmp_imm(1, 63);
                    g.a.csel(4, 1, 4, AC::Ls);
                    g.a.asrv_x(2, 0, 4);
                }
            }
            g.pair_out(lo, 2);
        }
        // the psr: the stored status bits but the flags, and the flags (`Cpu::psr`)
        Fast::PsrRd { d } => {
            let store = std::mem::offset_of!(Cpu, sreg_store) as u32 + 4 * 5;
            g.a.ldr(0, CPU, store);
            g.a.ldr(1, CPU, std::mem::offset_of!(Cpu, flags) as u32);
            g.a.and_mask(0, 0, 28, 4);
            g.a.orr(0, 0, 1);
            let d = g.dst(d);
            g.a.mov(d, 0);
        }
        // Wide register-pair multiply. It leaves guest flags unchanged.
        Fast::Raw { route: 21, raw } if raw & 0xff == 0xf8 => {
            let lo = (((raw >> 29) & 7) * 2) as u8;
            let (x, y) = (g.src(((raw >> 20) & 15) as u8), g.src(((raw >> 24) & 15) as u8));
            if raw & (1 << 28) != 0 {
                g.a.smull(2, x, y);
            } else {
                g.a.umull(2, x, y);
            }
            g.pair_out(lo, 2);
        }
        // Wide register-pair multiply-accumulate (`fc`) and -subtract (`fe`). Only C changes:
        // the 64-bit add's carry, or for -= no borrow (acc >= product), as AArch64's adds / subs
        // set it (exec_raw's route 21).
        Fast::Raw { route: 21, raw } if matches!(raw & 0xff, 0xfc | 0xfe) => {
            let lo = (((raw >> 29) & 7) * 2) as u8;
            let (x, y) = (g.src(((raw >> 20) & 15) as u8), g.src(((raw >> 24) & 15) as u8));
            if raw & (1 << 28) != 0 {
                g.a.smull(3, x, y);
            } else {
                g.a.umull(3, x, y);
            }
            let acc = g.pair_in(lo, wide, 0);
            if raw & 0xff == 0xfc {
                g.a.adds_x(0, acc, 3);
            } else {
                g.a.subs_x(0, acc, 3);
            }
            if !g.c_dead {
                g.a.cset(1, AC::Hs);
                g.set_c(1);
            }
            g.pair_out(lo, 0);
        }
        // `{rets, rN..rB} = [sp++]` (exec_raw's route 27, a function's epilogue): PopPc's
        // loads, the top slot into rets (masked) instead of the pc; sp in KEEP through the op, as
        // PushRets, and kept in `SPC` after it
        Fast::Raw { route: 27, raw } if g.inline_ok => {
            let n = (raw & 0xf) as i32;
            let (top, bot) = (n.max(3), n.min(4));
            let s = g.sp_reg();
            g.a.mov(KEEP, s);
            for r in bot..=top {
                g.areg = KEEP;
                g.load_to(4, false, idx, r as u8);
                g.a.add_imm(KEEP, KEEP, 4);
            }
            g.a.mov(0, KEEP);
            g.load(4, false, idx);
            g.a.mov32(1, crate::RETS_MASK);
            g.a.and(0, 0, 1);
            g.a.str(0, CPU, off_rets());
            g.a.add_imm(KEEP, KEEP, 4);
            g.a.str(KEEP, CPU, off_sp());
            g.a.mov(SPC, KEEP);
            g.rc.sp = true;
            // at or past the call's limit (a forward chain runs on past it, FM1_LOOP_BUDGET) the
            // executor's call (`h_op`) would have found a tick due and left after it: so does
            // `h_due` there (strictly inside, no tick can be due: all of the call's ticks fit)
            let inside = g.a.label();
            g.a.add_imm(9, DONE, idx + 1);
            g.a.ldr(10, SP, LIMIT_SLOT);
            g.a.cmp(9, 10);
            g.a.b_cond(AC::Lo, inside);
            g.a.mov_x(0, CTX);
            g.idx_w2(idx);
            g.a.mov(1, 2);
            g.call(h_due::<B> as *const () as u64);
            g.a.bind(inside);
            bus_used = true;
        }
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
            let base = match b {
                Base::Reg(r) => g.src(r),
                Base::Sp => g.sp_reg(),
            };
            // (the address kept across both loads, as the interpreter takes it before either)
            g.add_imm(KEEP, base, off);
            let (lo, hi) = (2 * (p & 7), 2 * (p & 7) + 1);
            let (slow, end) = (g.a.label(), g.a.label());
            let both_ram = g.ram_inline();
            let (rc, hint) = (g.rc.clone(), g.hint_ok);
            if both_ram {
                // both words in RAM: one 64-bit load (little-endian: the low word is the first)
                g.a.sub(3, KEEP, WIN);
                g.a.add_imm_x(2, 3, 4);
                g.a.cmp_x_lsr32(2, WIN);
                g.a.b_cond(AC::Hi, slow);
                g.a.ldr_xu(0, RAM, 3);
                g.st_reg(0, lo);
                g.a.lsr_imm_x(0, 0, 32);
                g.st_reg(0, hi);
                g.a.b(end);
                g.a.bind(slow);
            }
            let after = (g.rc.clone(), g.hint_ok);
            (g.rc, g.hint_ok) = (rc, hint);
            g.a.mov(0, KEEP);
            g.load(4, false, idx);
            g.st_reg(0, lo);
            g.add_imm(0, KEEP, 4);
            g.load(4, false, idx);
            g.st_reg(0, hi);
            if both_ram {
                debug_assert!(g.rc.guest == after.0.guest && g.rc.dirty == after.0.dirty && g.rc.sp == after.0.sp);
                g.a.bind(end);
            }
            bus_used = true;
        }
        Fast::StPair { p, b, off } => {
            match b {
                Base::Reg(r) => g.ld_reg(0, r),
                Base::Sp => g.a.ldr(0, CPU, off_sp()),
            }
            g.add_imm(KEEP, 0, off);
            g.a.mov(0, KEEP);
            g.ld_reg(1, 2 * (p & 7));
            g.store(4, idx);
            g.add_imm(0, KEEP, 4);
            g.ld_reg(1, 2 * (p & 7) + 1);
            g.store(4, idx);
            bus_used = true;
        }
        // a block move (memcpy's inner loop): each word as a plain load or store, RAM inline,
        // in the interpreter's order (ascending registers from the lowest address), the base
        // written last. KEEP holds the start across the bus's calls
        Fast::BlockMove { base, mask, store, post, down } => {
            let n = mask.count_ones();
            g.ld_reg(0, base & 15);
            g.add_imm(KEEP, 0, if down { (4 * n).wrapping_neg() } else { 0 });
            let mut k = 0;
            for i in 0..16u8 {
                if mask >> i & 1 == 0 {
                    continue;
                }
                g.add_imm(0, KEEP, 4 * k);
                if store {
                    g.ld_reg(1, i);
                    g.store(4, idx);
                } else {
                    g.load(4, false, idx);
                    g.st_reg(0, i);
                }
                k += 1;
            }
            // (a load into its own base keeps the loaded word, as the interpreter)
            if post && (store || mask >> (base & 15) & 1 == 0) {
                g.add_imm(0, KEEP, if down { 0 } else { 4 * n });
                g.st_reg(0, base & 15);
            }
            bus_used = true;
        }
        // ---- everything else: the interpreter's executor for this one op
        other => {
            let p = g.kept.op(other);
            g.a.mov_x(0, CTX);
            g.a.ldr_lit_x(1, p as u64);
            g.idx_w2(idx);
            g.a.mov32(3, next_pc);
            g.call(op_helper::<B>(&other, profile));
            let fall = g.a.label();
            g.a.tbz(0, 32, fall); // bit 32: jumped (x0)
            g.ind_brk(0, count, true);
            g.a.bind(fall);
            bus_used = true;
            if other.may_jump() {
                // a jump through the interpreter (`pop` with pc in its mask) that fell
                // through: leave first if the next tick is due, as after any bus access
                g.check_brk(next_pc, count, 0);
                g.chain(next_pc, count);
            }
        }
    }
    bus_used
}

/// The ops of a block from pc0 (and an if-else block's then-part), and the chain off its end.
/// `probe`: the copy a runner's stretch runs when its stop pc lies inside the block
/// (`compile`): before each instruction after the first, at the stop pc (`STOPI` holds its
/// index), the runner's own checks, made here.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments)]
fn emit_ops<B: Bus>(g: &mut Gen, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: &[crate::BOp], pc0: u32, profile: bool, probe: bool, ins0: u32) {
    let mut pc = pc0;
    // instructions so far (a swapped pair is two; a fall-through block counts on from its
    // predecessors': ins0)
    let mut ins = ins0;
    for (k, op) in ops.iter().enumerate() {
        if probe && ins > 0 {
            g.probe_point(pc, ins);
        }
        g.op_pc = pc;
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
            g.check_pair(next_pc, ins + 2, ins0 + insns(ops) - (ins + 2));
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
                g.op_pc = tpc;
                if emit_op::<B>(g, t.fast, j, tnext, profile) && k + 1 < then.len() {
                    g.check_brk_pred(tnext, j + 1, te, ee, next_pc);
                }
                (tpc, j) = (tnext, j + 1);
            }
            if !then.is_empty() {
                g.check_pair(ee, j, 0);
            }
            g.chain(ee, j);
            ins = j;
            break;
        }
        // (C dead: replaced later in the block, or not read before it is replaced at all, which
        // a compiled op only is: `flags_live` keeps a read one careful. As the JITs drop the
        // other ops' flags: `jit_drops_flags`)
        g.c_dead = (!probe && c_dead_after(ops, k)) || (!op.flags && matches!(op.fast, Fast::Raw { route: 21, .. }));
        g.exact = op.flags && exact_flags(op.fast) && (!op.pair_head || op.glue);
        let bus_used = emit_op::<B>(g, op.fast, ins, next_pc, profile);
        g.c_dead = false;
        g.exact = false;
        if bus_used && !op.fast.may_jump() {
            let rest = ins0 + insns(ops) - (ins + 1);
            if op.glue {
                // leaving between a glued pair's two instructions: interrupts wait for the second
                g.check_brk_hold(next_pc, ins + 1, rest);
            } else {
                g.check_brk(next_pc, ins + 1, rest);
            }
        }
        ins += 1;
        pc = next_pc;
        if op.fast.may_jump() {
            break; // (the block's last op)
        }
    }
    // fell off the end of the prefix
    if !ops.last().is_some_and(|o| o.fast.may_jump()) {
        g.chain_last(pc, ins);
    }
}

/// Does compiled code end with this op on at the next pc or the target (`Gen::two_way`)?
pub(crate) fn two_way(f: Fast) -> bool {
    matches!(f, Fast::BrI { .. } | Fast::BrIEq { .. } | Fast::BrINe { .. } | Fast::BrR { .. } | Fast::BitBr { .. } | Fast::DecBr { .. })
}
/// Would `Jit::entry` compile all of these ops (a plain block, no if-else block)?
pub(crate) fn plain_block(ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)]) -> bool {
    ops.iter().all(|o| match o.fast {
        Fast::Swap { idx } => !swaps[idx as usize].1.may_jump(),
        Fast::IfBlk { .. } => false,
        _ => !o.careful || exact_ok(o),
    })
}

/// Can compiled code set this op's flags as the interpreter does (`Gen::exact`)? The add /
/// subtract forms (AArch64's NZCV are the guest's, bit for bit: `add_flags`), the logic forms
/// (N and Z, C and V kept: `Cpu::set_nz`) and the carry add / subtract.
#[cfg(target_arch = "aarch64")]
pub(crate) fn exact_flags(f: Fast) -> bool {
    let logic = |op: Op| matches!(op, Op::And | Op::AndNot | Op::Or | Op::Xor | Op::Mul);
    match f {
        Fast::Alu3 { op, .. } | Fast::Alu3I { op, .. } | Fast::Alu2 { op, .. } | Fast::Alu2I { op, .. } | Fast::A4 { op, .. } => {
            matches!(op, Op::Add | Op::Sub | Op::RSub) || logic(op)
        }
        Fast::AddRI { .. } | Fast::AddC { .. } => true,
        _ => false,
    }
}
#[cfg(not(target_arch = "aarch64"))]
pub(crate) fn exact_flags(_: Fast) -> bool {
    false
}

/// A careful op only for its flags (`BOp::flags`), which compiled code sets exactly.
fn exact_ok(o: &crate::BOp) -> bool {
    o.flags && !o.pair_head && !o.glue && exact_flags(o.fast)
}

/// Does this micro-op, as `emit_op` compiles it, set C exactly (the register-pair shifts and
/// multiply-accumulates)?
fn writes_c_exactly(f: Fast) -> bool {
    matches!(f, Fast::Raw { route: 21, raw } if (raw & 0xff == 0xd0 && (raw >> 26) & 3 != 1) || matches!(raw & 0xff, 0xfc | 0xfe))
}

/// Is the C that ops[k] writes dead: does a later op of the prefix write C exactly
/// (`writes_c_exactly`) with only register ops between, which compiled code runs without
/// reading the flags or leaving the block? (A block's instructions all run once its budget
/// check passes, so nothing else sees the flags between the two.)
fn c_dead_after(ops: &[crate::BOp], k: usize) -> bool {
    if !writes_c_exactly(ops[k].fast) || ops[k].glue {
        return false;
    }
    for o in &ops[k + 1..] {
        if o.glue || o.careful || o.pair_head {
            return false;
        }
        if writes_c_exactly(o.fast) {
            return true;
        }
        let quiet = matches!(o.fast, Fast::Mov { .. } | Fast::MovI { .. } | Fast::AddRI { .. } | Fast::ShlI { .. }
            | Fast::SarI { .. } | Fast::Alu3 { .. } | Fast::Alu3I { .. } | Fast::Alu2 { .. } | Fast::Alu2I { .. }
            | Fast::Ext { .. } | Fast::MinMax { .. } | Fast::Nop)
            || matches!(o.fast, Fast::Raw { route: 21, raw } if raw & 0xff == 0xf8);
        if !quiet {
            return false;
        }
    }
    false
}

/// Load the guest registers the block reads before it writes them into the register cache
/// up front, in the order it first reads them (as many as the cache holds): back to back, the
/// loads overlap, where each at its first use would stall an in-order core (the Cortex-A53)
/// for its latency right there.
#[cfg(target_arch = "aarch64")]
fn preload(g: &mut Gen, ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)]) {
    let (mut seen, mut order) = (0u16, Vec::new());
    for o in ops {
        let rw = match o.fast {
            Fast::Swap { idx } => {
                let (h, t, _) = swaps[idx as usize];
                h.regs_rw().zip(t.regs_rw()).map(|((hr, hw), (tr, tw))| (hr | tr, hw | tw))
            }
            f => f.regs_rw(),
        };
        let Some((r, w)) = rw else { break };
        for i in 0..16u8 {
            if (r & !seen) >> i & 1 != 0 && order.len() < POOL.len() {
                order.push(i);
            }
        }
        seen |= r | w;
        if order.len() >= POOL.len() || o.fast.may_jump() {
            break;
        }
    }
    for r in order {
        g.src(r);
    }
}

/// Native code for a block prefix of plain micro-ops (none careful), and its body's offset.
#[cfg(target_arch = "aarch64")]
#[allow(clippy::too_many_arguments, clippy::vec_box)]
fn compile<B: Bus>(ops: &[crate::BOp], swaps: &[(Fast, Fast, u8)], then: &[crate::BOp], pc0: u32, mem: &JitMem, guards: &mut Vec<Box<RamGuard>>, kept: &mut Kept, profile: bool, itab: u64, stops: Option<bool>, hint: Option<[u32; 16]>, ext: &[(u32, Vec<crate::BOp>)], rep: Option<u32>) -> Option<(Unit, usize, usize, usize)> {
    for o in [off_reg(15), off_sp(), off_rets(), off_pc(), off_hold(), off_stop_pc(), off_stop_io(), off_stop_rest(), off_probe(16), off_rep_count(), off_rep_end()] {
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
        h_write: h_write::<B> as *const () as u64,
        h_pair: h_pair::<B> as *const () as u64,
        h_ram_ok: h_ram_ok::<B> as *const () as u64,
        itab,
        kept,
        stops: stops.is_some(),
        rc: RegCache::default(),
        probe_copy: None,
        c_dead: false,
        cold: Vec::new(),
        exact: false,
        hint: hint.unwrap_or_default(),
        hint_ok: if hint.is_some() { 0xffff } else { 0 },
        wide: None,
        extend_at: None,
        extended: false,
        deferred: Vec::new(),
        pin: stops.is_none() && pinned().is_some(),
        op_pc: pc0,
        op_clock: 0,
        loop_at: None,
        areg: 0,
        pred: None,
        known: [0; 16],
        known_ok: 0,
        mmio: B::jit_mmio,
        t4: B::jit_t4(),
        mmio_ptr: B::jit_mmio_ptr,
        inline_ok: stops.is_none() || B::jit_stretch_inline(),
        rep_end: None,
    };
    if g.pin {
        g.rc = pinned_rc(pinned().unwrap());
    }
    // fall-through blocks (`ext`): each the block at the end of the one before, which ends in a
    // two-way branch; only for a plain call (no runner's stops, no pinning, no then-part)
    let ext = if stops.is_none() && !g.pin && then.is_empty() && rep.is_none() { ext } else { &[] };
    // a rep block's body (`Jit::rep_entry`): only plain, and never with a runner's stops
    if rep.is_some() && (stops.is_some() || !then.is_empty()) {
        return None;
    }
    g.rep_end = rep;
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
    g.a.stp_pre(29, 30, SP, -FRAME);
    g.a.stp(CPU, CTX, SP, 16);
    g.a.stp(RAM, XIP, SP, 32);
    g.a.stp(KEEP, KEEP2, SP, 48);
    g.a.stp(25, DONE, SP, 64);
    g.a.stp(LIMIT, 28, SP, 80);
    g.a.mov_x(CPU, 0);
    g.a.mov_x(CTX, 1);
    g.a.mov_x(RAM, 2);
    g.a.mov_x(XIP, 3);
    g.a.str(4, SP, LIMIT_SLOT);
    g.a.mov_x(FLAGS, 5);
    g.a.mov64(WIN, (u64::from(mem.ram_len.saturating_sub(4)) << 32) | u64::from(mem.ram_base));
    g.a.movz(DONE, 0, 0);
    if g.pin {
        for (i, &r) in pinned().unwrap().iter().enumerate() {
            g.a.ldr(POOL[i], CPU, off_reg(r));
        }
    }
    let body = g.a.here();
    if probe_ok {
        g.a.movz(STOPI, 0, 0);
    }
    // a runner's stretch (`Cpu::stop_pc`): entered after the call's first block, from the end
    // of a block compiled whole, this is where one of the runner's calls ends. Back to Rust
    // here when the runner could decide otherwise from here on: the stop lies in this block,
    // a helper may have reached a peripheral, the stretch is spent (`STRETCH_ROOM` short of
    // the limit), or this block isn't compiled whole (its rest runs interpreted)
    if let Some(whole) = stops {
        let (go, stop) = (g.a.label(), g.a.label());
        g.a.cbz(DONE, go);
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
            // every 7 instructions). The registers are all in memory at a block's entry.
            g.a.cmp(9, 10);
            g.a.b_cond(AC::Ne, inside);
            for r in 0..16u8 {
                g.a.ldr(10, CPU, off_reg(r));
                g.a.ldr(11, CPU, off_probe(r as u32));
                g.a.cmp(10, 11);
                g.a.b_cond(AC::Ne, on);
            }
            g.a.ldr(10, CPU, off_sp());
            g.a.ldr(11, CPU, off_probe(16));
            g.a.cmp(10, 11);
            g.a.b_cond(AC::Ne, on);
            g.a.b(stop);
            // the stop pc inside the block, past its start: leave before it, or, where the
            // probe copy serves the block, run it (below), past the runner's checks here
            g.a.bind(inside);
            g.a.sub(9, 9, 10);
            g.a.cmp_imm(9, bytes);
            if probe_ok {
                g.a.b_cond(AC::Hs, on);
                g.a.movz(STOPI, 1, 0);
            } else {
                g.a.b_cond(AC::Lo, stop);
            }
            g.a.bind(on);
            g.a.ldr(9, CPU, off_stop_io());
            g.a.cbnz(9, stop);
            g.a.add_imm(9, DONE, crate::STRETCH_ROOM);
            g.a.ldr(10, SP, LIMIT_SLOT);
        g.a.cmp(9, 10);
            g.a.b_cond(AC::Lo, go);
        }
        g.a.bind(stop);
        g.exit_imm(pc0, 0);
        g.a.bind(go);
    }
    // the whole prefix must fit the call's limit, else back to Rust before running any of it
    // (a forward chain may enter past this check, `skip`: `Jit::fast`)
    let check_at = g.a.here();
    {
        let fits = g.a.label();
        let out = g.stub(Stub::Exit { pc: pc0, count: 0 }, fits);
        g.a.add_imm(9, DONE, insns(ops) + then.len() as u32);
        g.a.ldr(10, SP, LIMIT_SLOT);
        g.a.cmp(9, 10);
        g.a.b_cond(AC::Hi, out);
        g.a.bind(fits);
    }
    let skip = if check_at == body { (g.a.here() - body) * 4 } else { 0 };

    if !(0x0200_0000..0x0400_0000).contains(&pc0) && ram_guards() {
        let off = pc0.wrapping_sub(mem.ram_base) as usize;
        let len = ops.iter().chain(then).chain(ext.iter().filter(|p| p.0 >= pc0).flat_map(|p| p.1.iter())).map(|op| op.len as usize).sum::<usize>() + 6;
        let len = len.min((mem.ram_len as usize).checked_sub(off)?);
        // SAFETY: jit_mem provides a live RAM allocation, and the range is checked above.
        let bytes = unsafe { std::slice::from_raw_parts(mem.ram.add(off), len) }.into();
        guards.push(Box::new(RamGuard::new(pc0, bytes)));
        let guard = guards.last_mut().unwrap().as_mut() as *mut RamGuard as u64;
        let valid = g.a.label();
        // no code word written since the snapshot was last found current: no call (else
        // `h_ram_ok`, out of line)
        let check = g.stub(Stub::Guard { pc: pc0 }, valid);
        g.a.ldr_x(9, CTX, OFF_VER);
        g.a.ldr_lit_x(1, guard);
        g.a.ldr_x(10, 1, 0);
        g.a.cmp_x(9, 10);
        g.a.b_cond(AC::Ne, check);
        g.a.bind(valid);
    }
    if let Some(l) = probe_l {
        g.a.cbnz(STOPI, l);
    }

    preload(&mut g, ops, swaps);
    // a loop of the unit's own: its head here (`loop_back`)
    let targets = |f: Fast| match f {
        Fast::BrI { target, .. } | Fast::BrIEq { target, .. } | Fast::BrINe { target, .. } | Fast::BrR { target, .. }
        | Fast::BitBr { target, .. } | Fast::DecBr { target, .. } | Fast::Goto { target } => Some(target),
        _ => None,
    };
    if rep.is_some() || jit_loop() && probe_l.is_none() && stops.is_none() && !g.pin && then.is_empty()
        && ops.iter().chain(ext.iter().flat_map(|p| p.1.iter())).any(|o| targets(o.fast) == Some(pc0))
    {
        for i in 0..POOL.len() {
            if g.rc.guest[i].is_some() {
                g.rc.dirty[i] = true;
            }
        }
        g.rc.sp = false;
        let head = g.a.label();
        g.a.bind(head);
        g.loop_at = Some((pc0, head, g.rc.clone(), insns(ops)));
    }
    let bytes = |ops: &[crate::BOp]| ops.iter().map(|o| o.len as u32).sum::<u32>();
    let mut ins0 = insns(ops);
    let _ = bytes;
    g.extend_at = ext.first().map(|p| p.0);
    emit_ops::<B>(&mut g, ops, swaps, then, pc0, profile, false, 0);
    // on into each fall-through block the branch before it reached (`two_way`): its own share
    // of the call's limit checked first, as its entry would
    let mut parts = 0;
    for (i, (pcx, part)) in ext.iter().enumerate() {
        if !std::mem::take(&mut g.extended) {
            break;
        }
        parts += 1;
        let fits = g.a.label();
        let out = g.stub(Stub::Exit { pc: *pcx, count: ins0 }, fits);
        g.a.add_imm(9, DONE, ins0 + insns(part));
        g.a.ldr(10, SP, LIMIT_SLOT);
        g.a.cmp(9, 10);
        g.a.b_cond(AC::Hi, out);
        g.a.bind(fits);
        g.extend_at = ext.get(i + 1).map(|p| p.0);
        emit_ops::<B>(&mut g, part, swaps, &[], *pcx, profile, false, ins0);
        ins0 += insns(part);
    }
    g.extend_at = None;
    g.extended = false;
    // the taken ways of the branches that went on
    for (t, rc, hint_ok, target, count) in std::mem::take(&mut g.deferred) {
        g.a.bind(t);
        (g.rc, g.hint_ok) = (rc, hint_ok);
        g.chain(target, count);
    }
    if let Some(l) = probe_l {
        // the copy for a stop pc inside the block: which instruction it is (`STOPI`), else
        // leave as before (a stop the copy has no check before)
        g.a.bind(l);
        g.rc = if g.pin { pinned_rc(pinned().unwrap()) } else { RegCache::default() };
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
                g.a.movz(STOPI, i as u32, 0);
                g.a.b(start);
                g.a.bind(next);
            }
            q += op.len as u32;
        }
        g.exit_imm(pc0, 0);
        g.a.bind(start);
        emit_ops::<B>(&mut g, ops, swaps, then, pc0, profile, true, 0);
    }
    let cold = g.a.here();
    COLD_AT.store(cold * 4, std::sync::atomic::Ordering::Relaxed);
    g.emit_cold();
    g.a.bind(exit);
    g.a.ldp(LIMIT, 28, SP, 80);
    g.a.ldp(25, DONE, SP, 64);
    g.a.ldp(KEEP, KEEP2, SP, 48);
    g.a.ldp(RAM, XIP, SP, 32);
    g.a.ldp(CPU, CTX, SP, 16);
    g.a.ldp_post(29, 30, SP, FRAME);
    g.a.ret();
    Some((Unit { asm: g.a, cold }, body * 4, parts, skip))
}

/// A compiled unit before it is placed (`Jit::compile_prefix`): its code, and where its
/// out-of-line code begins (`Gen::emit_cold`; the code before `body` is its entry from Rust)
#[cfg(target_arch = "aarch64")]
pub(crate) struct Unit {
    asm: Asm,
    cold: usize,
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
            Some(JitMem { ram: self.data.as_mut_ptr(), ram_base: 0, ram_len: self.window, ram_code: self.flags.as_ptr(), xip, xip_base, xip_len, ram2: std::ptr::null_mut(), ram2_base: 0, ram2_len: 0 })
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
                Some(JitMem { ram: self.ram.as_mut_ptr(), ram_base: RAM, ram_len: self.len, ram_code: std::ptr::null(), xip: self.xip.as_ptr(), xip_base: XIP, xip_len: self.len, ram2: std::ptr::null_mut(), ram2_base: 0, ram2_len: 0 })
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
                // (AArch64: RAM inline only from a word's window up, `Gen::ram_inline`)
                let ram_inline = if cfg!(target_arch = "aarch64") { len >= 4 } else { inline };
                assert_eq!(go(ld, &mut bus, RAM), all & if ram_inline { 0x1111_1111 } else { 0xbbbb_bbbb }, "RAM of {len}, {w} wide");
                assert_eq!(go(ld, &mut bus, XIP), all & if inline { 0x2222_2222 } else { 0xbbbb_bbbb }, "XIP of {len}, {w} wide");
                go(Fast::St { s: 1, b: Base::Reg(2), off: 0, w }, &mut bus, RAM);
                let stored = u32::from_le_bytes(bus.ram[..4].try_into().unwrap());
                let want = if ram_inline { (0x1111_1111 & !all) | (0x4433_2211 & all) } else { 0x1111_1111 };
                assert_eq!((stored, bus.stores), (want, !ram_inline as u32), "RAM of {len}, a store {w} wide");
            }
        }
    }
    /// A load compiled to check XIP first (`Jit::hint`: its base pointed there) or RAM first
    /// reads XIP, RAM and the bus alike, at every width.
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn loads_read_every_window_whichever_is_checked_first() {
        struct Two { ram: [u8; 64], xip: [u8; 64] }
        const RAM: u32 = 0x100;
        const XIP: u32 = 0x0300_0000;
        impl Two {
            /// what the bus reads: a window's bytes, else 0xbb
            fn byte(&self, a: u32) -> u8 {
                if (RAM..RAM + 64).contains(&a) { self.ram[(a - RAM) as usize] } else if (XIP..XIP + 64).contains(&a) { self.xip[(a - XIP) as usize] } else { 0xbb }
            }
        }
        impl Bus for Two {
            fn read8(&mut self, a: u32) -> u8 { self.byte(a) }
            fn read16(&mut self, a: u32) -> u16 { let a = a & !1; u16::from_le_bytes([self.byte(a), self.byte(a + 1)]) }
            fn read32(&mut self, a: u32) -> u32 { u32::from_le_bytes([self.byte(a), self.byte(a + 1), self.byte(a + 2), self.byte(a + 3)]) }
            fn write8(&mut self, _: u32, _: u8) {}
            fn write16(&mut self, _: u32, _: u16) {}
            fn write32(&mut self, _: u32, _: u32) {}
            fn tick_room(&self) -> u64 { 1000 }
            fn next_tick_due(&self) -> bool { false }
            fn jit_mem(&mut self) -> Option<JitMem> {
                Some(JitMem { ram: self.ram.as_mut_ptr(), ram_base: RAM, ram_len: 64, ram_code: std::ptr::null(), xip: self.xip.as_ptr(), xip_base: XIP, xip_len: 64, ram2: std::ptr::null_mut(), ram2_base: 0, ram2_len: 0 })
            }
        }
        let mut j = Jit::new(false).unwrap();
        let mut id = 0;
        for hinted in [XIP, RAM, 0x5000] {
            for (w, signed) in [(1u8, false), (1, true), (2, false), (2, true), (4, false)] {
                let fill = |b: u8| std::array::from_fn::<u8, 64, _>(|i| b.wrapping_add(i as u8 * 7));
                let mut bus = Two { ram: fill(0x91), xip: fill(0xa2) };
                let mem = bus.jit_mem().unwrap();
                let ld = Fast::Ld { d: 0, b: Base::Reg(2), off: 2, w, signed };
                let mut regs = [0u32; 16];
                regs[2] = hinted;
                j.hint = Some(regs);
                let code = (0..=HOT).find_map(|_| j.entry::<Two>(id, &[op(ld)], &[], None, 0x0200_0000, &mem, false, false)).unwrap().code;
                j.hint = None;
                id += 1;
                for base in [XIP, RAM, 0x5000, XIP + 59, RAM + 59, XIP + 61, RAM + 62] {
                    let mut cpu = Cpu::new(0);
                    cpu.regs[2] = base;
                    let mut reference = Cpu::new(0);
                    reference.regs[2] = base;
                    let mut rbus = Two { ram: fill(0x91), xip: fill(0xa2) };
                    reference.exec_fast(&mut rbus, ld, 2);
                    assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 1);
                    assert_eq!(cpu.regs[0], reference.regs[0], "hint {hinted:#x}, base {base:#x}, {w} wide signed {signed}");
                }
            }
        }
    }
    #[test]
    fn ram_chain_rejects_changed_target_and_respects_budget() {
        FORCE_GUARDS.store(true, std::sync::atomic::Ordering::Relaxed);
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
        FORCE_GUARDS.store(true, std::sync::atomic::Ordering::Relaxed);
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
        FORCE_GUARDS.store(true, std::sync::atomic::Ordering::Relaxed);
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
                // (immediates `cmp` takes, `cmn` takes, and neither)
                for v in [0x8000_0000u32, 0, 5, 0xffff_fffc, 0x12345] {
                    cases.push(Fast::BrI { a: 1, v, cond, target: 0x40 });
                    cases.push(Fast::DecBr { r: 3, cond, v, target: 0x40 });
                }
            }
        }
        for fop in [0u8, 1, 2, 3, 5, 6, 7, 8, 0x0f, 0x1f, 0x2f, 0x3f, 0x4f, 0x5f, 0x6f, 0x7f, 0x8f, 0x9f, 0xcf, 0xdf, 0xef, 0xff] { // (the ops fm1-isa decodes)
            cases.push(Fast::FOp { d: 0, a: 1, b: 2, op: fop });
            cases.push(Fast::FOp { d: 0, a: 1, b: 1, op: fop });
        }
        for kind in 0..4 { cases.push(Fast::MinMax { d: 0, a: 1, b: 2, kind }); }
        for k in 0..7 { cases.push(Fast::Un { d: 0, s: 1, k }); cases.push(Fast::Un { d: 1, s: 1, k }); }
        for k in 0..4 { cases.push(Fast::Div { d: 0, a: 1, b: 2, k }); cases.push(Fast::Div { d: 2, a: 2, b: 2, k }); }
        for op in [0u32, 2, 3] {
            for shift in [0u32, 1, 31, 32, 63] {
                let raw = (op << 26) | ((shift & 0x30) << 20) | ((shift & 15) << 16) | 0xe1d0;
                cases.push(Fast::Raw { route: 21, raw });
            }
        }
        // shifts by a register: the count in r2, in the pair's own high half, and in r3 = 0..39
        for op in [0u32, 2, 3] {
            for b in [2u32, 1, 3] {
                cases.push(Fast::Raw { route: 21, raw: (b << 24) | (op << 16) | 0xe1d8 });
            }
        }
        for signed in [0u32, 1] {
            cases.push(Fast::Raw { route: 21, raw: (signed << 28) | 0x0210_e1f8 });
            for op in [0xfcu32, 0xfe] {
                cases.push(Fast::Raw { route: 21, raw: (signed << 28) | 0x0210_e100 | op });
                // the accumulator pair overlapping a source
                cases.push(Fast::Raw { route: 21, raw: (signed << 28) | 0x0010_e100 | op });
            }
        }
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
        for mask in [0x0001u16, 0x00f0, 0x8421, 0xffff, 0x4000] { cases.push(Fast::PushRegs { mask }); cases.push(Fast::PopRegs { mask }); }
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
            Fast::SetIe { on: false }, Fast::SetIe { on: true }, Fast::IcfgRd { d: 3 }, Fast::IcfgWr { s: 4 }, Fast::PsrRd { d: 3 }]);
        // (route 22: rev8, rev16, revs inline, popcnt through the executor; into another and the same register)
        for form in 0..4u32 { for d in [0u32, 1] { cases.push(Fast::Raw { route: 22, raw: d << 28 | 1 << 24 | form << 22 | 0xe070 }); } }
        // (route 27, `{rets, rN..rB} = [sp++]`, inline)
        for n in [0u32, 2, 3, 4, 7, 15] { cases.push(Fast::Raw { route: 27, raw: 0x0430 | n }); }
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
                // (the flags and psr's other bits, for the ops that read or write them exactly)
                cpu.flags = rnd() & 0xf; cpu.sreg_store[5] = rnd();
                let mut expected = Cpu::new(0);
                expected.flags = cpu.flags;
                expected.regs = cpu.regs; expected.sp = cpu.sp; expected.rets = cpu.rets;
                (expected.ie, expected.sreg_store, expected.irq_levels) = (cpu.ie, cpu.sreg_store, cpu.irq_levels.clone());
                expected.pc = expected.exec_fast(&mut reference, fast, 2).unwrap_or(2);
                // (a register-pair op's C is compiled only when it is read later: `BOp::flags`)
                let b = BOp { flags: matches!(fast, Fast::Raw { route: 21, .. }), ..op(fast) };
                let code = hot(&mut jit, j * 24 + round, 0, &[b], &mem);
                assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 1, "{paths:?}: {fast:?}");
                let regs = |c: &Cpu| c.regs.map(|r| format!("{r:08x}"));
                assert_eq!((regs(&cpu), cpu.sp, cpu.rets, cpu.pc, cpu.ie), (regs(&expected), expected.sp, expected.rets, expected.pc, expected.ie),
                    "{paths:?} case {j} round {round}: {fast:?}");
                assert_eq!((cpu.ie, cpu.sreg_store), (expected.ie, expected.sreg_store), "{paths:?} case {j} round {round}: {fast:?}");
                assert_eq!(bus.data, reference.data, "{paths:?} case {j} round {round}: {fast:?}");
                if matches!(fast, Fast::Raw { route: 21, .. } | Fast::PsrRd { .. } | Fast::AddC { .. }) {
                    assert_eq!(cpu.flags, expected.flags, "{paths:?} case {j} round {round}: {fast:?} flags");
                }
            }
        }
    }

    /// The ops compiled with their flags (`exact_flags`: read later, `BOp::flags`) leave the
    /// flags as the interpreter does, the registers too.
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn exact_flags_match_the_interpreter() {
        let mut x = 0x2545_f491_4f6c_dd1du64;
        let mut rnd = move || { x ^= x << 13; x ^= x >> 7; x ^= x << 17; x as u32 };
        let specials = [0u32, 1, 2, 0x7fff_ffff, 0x8000_0000, 0x8000_0001, 0xffff_ffff, 0xffff_fffe];
        let mut cases = Vec::new();
        for op in [Op::Add, Op::Sub, Op::RSub, Op::And, Op::AndNot, Op::Or, Op::Xor, Op::Mul] {
            cases.push(Fast::Alu3 { d: 0, a: 1, b: 2, op });
            cases.push(Fast::Alu3 { d: 1, a: 1, b: 1, op });
            cases.push(Fast::Alu3I { d: 0, a: 1, v: 0x8000_0000, op });
            cases.push(Fast::Alu3I { d: 0, a: 1, v: 1, op });
            cases.push(Fast::Alu2 { d: 0, b: 2, op });
            cases.push(Fast::Alu2I { d: 0, v: 0xffff_ffff, op });
            for (rk, rv) in [(0u8, 2u32), (1, 0x2000_0000), (2, 2)] { cases.push(Fast::A4 { d: 1, s: 2, op, rk, rv }); }
        }
        for v in [0u32, 1, 0xffff_fffc, 0x8000_0000] { cases.push(Fast::AddRI { d: 0, s: 1, v }); }
        for sub in [false, true] { cases.push(Fast::AddC { d: 0, a: 1, b: 2, sub }); cases.push(Fast::AddC { d: 1, a: 1, b: 1, sub }); }
        let mut jit = Jit::new(false).unwrap();
        for (j, fast) in cases.into_iter().enumerate() {
            assert!(exact_flags(fast), "{fast:?}");
            for round in 0..32 {
                let mut bus = Memory::new(); let mut reference = Memory::new();
                let mem = bus.jit_mem().unwrap();
                let mut cpu = Cpu::new(0);
                for r in &mut cpu.regs[..4] { *r = if rnd() % 2 == 0 { specials[rnd() as usize % specials.len()] } else { rnd() }; }
                cpu.flags = rnd() & 0xf;
                let mut expected = Cpu::new(0);
                (expected.regs, expected.flags) = (cpu.regs, cpu.flags);
                expected.exec_fast(&mut reference, fast, 2);
                let b = BOp { careful: true, flags: true, ..op(fast) };
                let code = hot(&mut jit, j * 32 + round, 0, &[b], &mem);
                assert_eq!(unsafe { run(code, &mut cpu, &mut bus, &mem, 0, 1, false) }.0, 1, "{fast:?}");
                assert_eq!((cpu.regs, cpu.flags), (expected.regs, expected.flags), "case {j} round {round}: {fast:?}");
            }
        }
    }

}
