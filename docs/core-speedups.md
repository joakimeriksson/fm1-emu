# Speed-ups and fixes in fm1-isa, fm1-core and fm1-soc

These changes come from running fm1-emu on a TrimUI Brick, a handheld with a 1.8 GHz Cortex-A53
(AArch64, 32 KB L1 instruction cache), where the FM-1 firmwares at first ran far below real time.
They are generic: every mechanism is keyed to the hardware or to what a core is doing, never to a
particular firmware. Numbers are from that work (December 2026); "Exact" means traces or audio were
compared with the change off and found byte-identical.

**Defaults.** Everything exact is on by default. The pieces that change timing on purpose are off
unless asked for, so fm1-emu's front ends keep the exact model:

| Switch | Default | What it gives |
|---|---|---|
| `FM1_HLE=1` | off | the high-level peripheral models (S1), core 0's wait rounds (S2), core 1's spin hold (S3) |
| `FM1_LOOP_BUDGET=1` | off | compiled code checks its limit at loop edges only (C5) |
| `FM1_THREADED_CORE1=1` | off | core 1 on a worker thread (S4) |

What does change by default (all exact): `FM1_JIT_PIN` pins r0–r7 on AArch64, `FM1_JIT_SPLIT` is
on for Linux and Android, core 1's idle-probe rearms are 64.

Each section says what the change is, why it was made, what changed in the code, and its effect.
"Old path" means fm1-emu's JIT with these patches; some of those runs also had firmware-specific
settings that were removed before these changes were published.

Some pieces serve an external translating engine for AArch64 hosts, `fm1-eng`, which is not part
of these changes (it lives in [noerdk/fm1-emu](https://github.com/noerdk/fm1-emu) with the Brick
port): the engine interface (C14), part of the inline device paths (S7) and the flash window
tracking (S8). They are visibility and hooks only; without an engine nothing calls them.

## fm1-isa

### I1. Indexed instruction decode

- **What.** `decode_win` scans only the ISA classes that can match an instruction's first one or
  two bytes, instead of the whole table. The candidate lists are built lazily and kept for the
  process.
- **Why.** Guest code met for the first time cost about 38 µs a decode on the Brick's Cortex-A53
  (code comment). A new note or screen of a few thousand instructions stalled the emulator by
  20–150 ms, heard as a glitch right after choosing a firmware.
- **Change.** Upstream code changed: `decode_win`. New: `candidates()`, `decode_among()`. The old
  path is kept as `decode_win_scan`, with a test that the two agree
  (`the_indexed_decode_is_the_table_scan`). `FM1_ISA_SCAN=1` uses the old scan.
- **Effect.** With C10, first-time decode about 5× faster. Old path, Brick port, first 5 s after
  choosing a firmware: SHRUB 0.93 → 0.99× real time; Baud Girl with hand-like input 0.87 → 0.95×.
  Exact.

## fm1-core

### C1. Lean `rti` path

- **What.** A new `Bus::rti(core, depth)` hook. Its default calls `service()` as before. fm1-soc's
  `Soc` updates its "in an interrupt handler" state itself and stops the run only when an interrupt
  is pending.
- **Why.** Every `rti` went through `service()` and a trip through the run loop. One tested
  firmware returns from about 62,000 interrupts a guest second.
- **Change.** Upstream code changed: `rti` in the interpreter calls `bus.rti`; `Soc::rti` new.
  `FM1_RTI_SERVICE=1` restores the old behaviour.
- **Effect.** About 2.5 % for that firmware on the Mac, measured alone. Exact.

### C2. Interrupt window only when an interrupt can be taken

- **What.** After `sti`, a special-register pop or an icfg write, the run loop is asked to look only
  if a pending interrupt could be taken now (`irq_window_if`, `Bus::pending_prio`).
- **Why.** Each such look was a return to the run loop; most found nothing.
- **Effect.** Part of the event-path work measured together with C1 and C3. Exact.

### C3. More micro-ops, special registers by index

- **What.** New `Fast` micro-ops for `idle`, user/supervisor stack-pointer moves (`SpMove`), `rep`,
  `testset`, `IfZ`, the hardware lock and psr reads. Special-register push and pop by index
  (`sreg_get_idx`, `set_sreg_idx`) instead of by name.
- **Why.** These instructions went through `execute`'s decode and a string match each time.
- **Effect.** Old path, Brick, together with S6: Baud Girl 0.683 → 0.857× real time (guest
  10–30 s). Exact.

### C4. `rep` loops compiled

- **What.** `rep` is a micro-op, and a `rep` body runs as compiled code that loops itself
  (`Jit::rep_entry`). In core 1's probing stretches the laps of a one-instruction `rep` body run in
  a loop of their own (`rep_laps`).
- **Change.** Upstream code changed (block builder, JIT). Switches: `FM1_JIT_REP` (on),
  `FM1_JIT_REP_MIN` (1), `FM1_REP_LAPS` (on).
- **Effect.** Neutral on the lab's benchmark by itself; the stretch part was one piece of the
  change that brought Baud Girl to real time on the old path (measured with firmware-specific
  settings removed before publishing). Exact.

### C5. JIT speedups

Upstream code changed in `jit.rs`.

| Change | Switch (default) | Measured | Exact |
|---|---|---|---|
| Guest r0–r7 pinned in host registers between blocks | `FM1_JIT_PIN` (on: `1` = r0–r7; `0` off; or a list) | not measured alone | yes |
| Hot/cold layout: unit bodies packed together, entries, out-of-line paths and exits in a cold stream | `FM1_JIT_SPLIT` (on for Linux/Android, off elsewhere) | Brick (32 KB L1I): SHRUB +16 %, Baud Girl +5 %; Apple silicon −13 % (code comment) | yes |
| Slow paths out of line, registers preloaded, sp cached, register-pair forwarding, XIP-first loads by hint | — | not measured alone | yes |
| Fall-through blocks compiled into one unit | `FM1_EXT` (`3,1048576`: parts, instructions) | not measured alone | yes |
| A unit that branches to its start loops in its own code, registers kept | `FM1_JIT_LOOP` (on) | not measured alone | yes |
| The run's limit checked at loop edges only | `FM1_LOOP_BUDGET` (off; the Brick port turns it on) | not measured alone | **no**: an event can come up to one forward path late |
| RAM guards optional: compiled RAM code dropped on a code-word write instead | `FM1_RAM_GUARD` (off) | see C6 | yes |
| C flag not computed when dead | — | not measured alone | yes |

- **Why.** On the Brick, fm1-emu's JIT ran SHRUB at 0.117× real time at the start of the work
  (an older fm1-emu commit). Profiles showed about half of the main thread's cycles waiting on
  instruction fetch, and much time in register traffic around unit entries and exits.
- **Note.** The doc comment on `FM1_JIT_PIN` still says the default is "none"; the code pins
  r0–r7 by default on AArch64.

### C6. AArch64 assembler additions

- **What.** `finish_split` for the split layout, many new encodings, and `ldr_lit_x` builds a
  64-bit constant with `mov` sequences instead of a literal-pool load.
- **Why.** On the Brick's Cortex-A53 the RAM guard's literal load was 8 % of compiled code's time
  (code comment).

### C7. Inline TIMER4, P33 and SRAM2 in compiled code

- **What.** New bus hooks let fm1-core's JIT access a few device words without a helper call:
  `jit_t4` (TIMER4's count computed from the clock), `jit_mmio` (P33 CON and DAT), `jit_mmio_ptr`
  (GPIO port A's output word). A second inline RAM for SRAM2 (`JitMem::ram2`). Route-27 pops
  inline in stretches.
- **Why.** Helper calls cost 100–150 Brick cycles each. One dual-core firmware read TIMER4 3.7 M
  times a guest second.
- **Change.** Upstream code changed (`Bus` trait, JIT). Switches: `FM1_HLE_TIMER`,
  `FM1_JIT_MMIO`, `FM1_SRAM2_INLINE`, all on.
- **Effect.** Old path, lab benchmark: Melodee 0.12 → 0.30× with the SRAM2 change; its helper
  TIMER4 reads 3.72 M → 6.4 k a second with the TIMER4 change. Exact.

### C8. Stretch hooks for a threaded bus

- **What.** `Bus::stretch_looks`, `stretch_io`, `poll`. No-ops by default; core 1's worker bus
  (S4) uses them.

### C9. `testset` as one bus call

- **What.** `Bus::test_set8`: the byte test-and-set is one call, so a threaded bus can make it
  atomic.

### C10. Flag look-ahead remembered per pc

- **What.** The flag look-ahead (`flags_read_later`) is memoised per pc (`flag_look`).
- **Effect.** Part of I1's 5× faster first-time decode. Exact.

### C11. Pairs with live flags glued, with exact flags

- **What.** fm1-emu's block builder did not glue a pair whose head's flags are read later, because
  "the JITs do not set them". This change glues them when the JIT can compute the head's flags exactly
  (`jit::exact_flags`), and records that on the pair (`BOp::flags`).
- **Change.** Upstream code changed (block builder, JIT flag code). Test:
  `exact_flags_match_the_interpreter`.
- **Effect.** Fewer careful (interpreted) instructions. This change is also what exposed an
  bug in the separate translating engine (fm1-eng).

### C12. Warm lists

- **What.** A session records which blocks it built and which units it compiled. The next session
  builds and compiles them ahead, behind the picker. A unit is installed only when the run would
  compile the same thing, so the run stays exact. The list is keyed to the build
  (`FM1_WARM_BUILD`, an FNV hash of the isa, core and soc sources, set by `build.rs`).
- **Change.** New: `fm1-core/src/warm.rs`, `fm1-soc/src/warm.rs`, `Cpu::warm_record`,
  `warm_take`, `warm_apply`, `Jit::precompile`, `take_pending`.
- **Effect.** Old path, Brick port, SHRUB, 60 s: compiles at first run 5,209 → 1,498, new-code
  time in the first 5 s 132 → 34 ms, the longest single run 42.9 → 18.0 ms. Speed unchanged.
  Exact.
- **Note.** Only fm1-core's JIT uses warm lists. The engine neither writes nor applies them.

### C13. Counters and statistics

- **What.** `cnt.rs` (counters compiled in only with `--cfg fm1_count` or `fm1_state`),
  `jit_compile_stats`, `block_build_stats`, `warm_install_stats`, `FM1_EXIT_HIST`, `FM1_JIT_MAP`.

### C14. Engine interface

What `fm1-eng` needs from the core. Visibility only, except a few hooks:

- `pub mod engine_api` re-exports `BOp`, `Base`, `Cond`, `Fast`, `Op`, `RmwOp`. Made public:
  `Cpu::block_at`, `Cpu::exec_fast`, `Cpu::bops`, `Cpu::swaps`, `Cpu::user_irq`, `Cpu::drop_jit`,
  `Fast::regs_rw`, `sets_flags`, `reads_flags`, `may_jump`, `Bus::jit_mem`, `PlainState`.
- In fm1-soc: `Ram::data` and `Ram::code` public, with `Ram::bytes()` (the engine moves RAM into
  shared memory), `XIP_FLASH_OFFSET`, `Soc::xip_gen` and `xip_dirty` (S8), the layout functions
  `jit_gpio_a`, `jit_p33`, `jit_sfr_plain`, `jit_usb`, `jit_adc` (S7), and the `par::Runner` hook
  with `ParBus`, through which core 1's worker runs an external engine.

## fm1-soc

### S1. High-level emulation (HLE)

New `hle.rs`. Each piece is keyed to a hardware block, never to a firmware.

| Piece | What it does | Switch (default) |
|---|---|---|
| LCD transfer | An SPI1 transfer with its interrupt on ends `FM1_HLE_LCD_CYC` cycles (256) after it starts, not after its wire time. The LCD image still comes from the transferred bytes. | `FM1_HLE_LCD` (on), `FM1_HLE_LCD_CYC` (256), `FM1_HLE_LCD_DIV` (0: off) |
| Key scan | The SPI2 transfer that starts a new sweep of the key matrix's columns is held to `FM1_HLE_SCAN_HZ` while the panel is quiet. Columns within a sweep keep hardware pace, so a firmware's debounce counts sweeps as before. Hardware pace returns for `FM1_HLE_SCAN_HOLD_MS` after any input change. | `FM1_HLE_SCAN` (on), `_HZ` (1000), `_HOLD_MS` (16), `_REARM` (4) |
| TIMER4 | Compiled code computes TIMER4's count itself (C7). Exact. | `FM1_HLE_TIMER` (on), `FM1_HLE_T4_CLOSE` (64) |
| Waits | Core 0's remembered wait rounds (S2) and core 1's spin hold (S3) on by default. | `FM1_HLE_WAIT` (on), `FM1_HLE_C1SPIN` (on) |

- **Why.** Some peripherals cost far more to emulate cycle by cycle than what they do. Two of the
  tested firmwares drive the LCD by DMA with its interrupt and clock the key matrix through SPI2
  with an interrupt per transfer: about 49,300 interrupts a guest second for the key scan alone.
- **Effect.** Mac, unthreaded, a fixed workload: four SHRUB runs 49.3 → 28.9 s; Baud Girl
  21.9 → 14.2 s. Old path on the Brick: the new SHRUB +47 %; stock the same speed at 84 % instead
  of 92 % busy.
- **Not exact, by design.** With the LCD piece, one firmware's note onsets move by up to about
  ±20 ms. The pieces are off by default (the exact model); `FM1_HLE=1` turns them on and
  `FM1_HLE_<NAME>=0` then turns one off. The Brick port sets `FM1_HLE=1` at startup unless the
  environment says otherwise.

### S2. Core 0's remembered wait rounds

- **What.** A loop round that a probe has proved to read only registers and plain memory and
  write only registers is remembered with the values it loaded. When core 0 is at that round
  again with the same registers and the same memory words, its rounds up to the next event are
  skipped at once. The guest's instruction count and clock move as if they had run.
- **Change.** `LoopSkip` in `machine.rs` (`free` mode). `FM1_WAIT_IDLE=1` (or `all`) on,
  `0` off; unset, it follows `FM1_HLE_WAIT` (on). The same for every firmware; the lab's
  firmware-specific variant is removed.
- **Not exact**: the two cores interleave differently. The exit cycle is the same.
- **Note.** The engine turns fm1-soc's loop skip off and does not use this.

### S3. Core 1's spin hold

- **What.** A core 1 that waits for work is held while every word its loop loads stays the same,
  capped at `FM1_C1_SPIN_CAP` cycles (65,536) per hold.
- **Why.** In several firmwares core 1 spins in an empty loop at full speed, which costs a host CPU.
- **Change.** New `spin.rs`. `FM1_C1_SPIN=1` on; unset, it follows `FM1_HLE_C1SPIN` (on).
- **Effect.** Old path, Brick port: the new SHRUB 0.329 → 0.801× at 240 MHz. Without the cap, one
  dual-core firmware missed audio refills after about 250 s of random input; the cap fixed that.
- **Not exact.**

### S4. Core 1 on a worker thread

- **What.** With `FM1_THREADED_CORE1=1`, core 1 runs on a worker thread (`par.rs`,
  `machine::run_threaded`), at most a lag behind core 0. Core 1's peripheral accesses become
  requests that core 0's thread serves. The machine falls back to the sequential runner when the
  worker does not pay off (`Par::unprofitable`).
- **Switches.** `FM1_THREADED_CORE1` (off in the core; `FM-1.sh` sets 1), `FM1_PAR_LAG`,
  `FM1_PAR_LAG_SHORT` (131,072 cycles; the engine sets 16,384), `FM1_CORE1_SLEEP_US` (300 µs of
  spinning before the worker parks), `FM1_PAR_SPIN` (off), `FM1_PAR_PROBE` (512),
  `FM1_CORE1_THROUGH` (off; `1` or `all` gives core 1's worker longer stretches for every
  firmware), `FM1_CORE1_LAZY_IO` (on, with THROUGH only), `FM1_ENG_C1_CHUNK` (2,048, the engine's
  core 1 chunk).
- **Why.** The two emulated cores then use two host CPUs.
- **Effect.** Part of every old-path real-time result. Not measured alone.
- **Not exact**: threaded runs are not repeatable instruction for instruction.

### S5. Slice sizes

- **What.** `FM1_SLICE` sets core 0's slice (default `SLICE`, 1,024 instructions; values below 64
  are ignored) and `FM1_CORE1_CHUNK` core 1's busy chunk (default 256). Larger values mean fewer
  switches between the cores and different timing.

### S6. Core 1 idle-probe rearms

- **What.** `FM1_CORE1_REARM`: a core 1 run may start a new idle probe 64 times (was 16; `0` off).
  A core 1 that polls between jobs went on running its polling loop for real once 16 were spent.
- **Effect.** Part of C3's measurement. Exact (the probes are exact).

### S7. Inline device paths

- **What.** Layout functions that let compiled code handle a few device registers itself: GPIO
  port A and H stores (in place unless they change the bits the SoC watches), P33 CON, SARADC CON
  and RES, plain SFR ranges, and USB CON1 while no cable is attached. LED timing is credited later
  (`led_credit`).
- **Change.** `lib.rs`, `p33.rs`, `usb.rs`, `periph.rs`. Switches `FM1_JIT_GPIO`, `FM1_JIT_P33`,
  `FM1_JIT_ADC`, `FM1_JIT_SFR`, all on. `FM1_GPIO_TRACE` disables the GPIO fast path.
- **Effect.** With the engine on the Brick: X0X's helper I/O calls 938 k → about 120 k a guest
  second; X0X 0.80 → 1.00×, OberVave 0.92 → 1.00×, Melodee 0.76 → 0.87×. These numbers include the
  engine's side of the work.

### S8. Flash window change tracking

- **What.** `Soc::xip_gen` and `xip_dirty` count and bound every change to the XIP window (flash
  erase and program, a re-read through the flash controller), so the engine can refresh its
  read-only copy.

### S9. LCD dirty rows

- **What.** `Lcd::dirty_lo` and `dirty_hi` bound the rows changed since a viewer last looked, so a
  front end copies only those.

### S10. Missed-refill detector

- **What.** fm1-soc's `refill.rs` counted a "missed refill" when a half was identical to the one
  before, or when flat and sounding halves alternated. This change splits out alternations in near
  silence (`starved_quiet`) and adds counts that look at the words: `replayed` (a non-constant half
  played again word for word: a true miss), `dropped` (a cleared half between two sounding ones),
  `partial` (a half that starts or ends with last time's words). `FM1_REFILL_LOG=1` logs each miss,
  `2` each half.
- **Why.** Stock firmware seemed to miss 75 refills in 60 s on the Brick. Most were the
  alternating rule counting the release tail of each note, some 70 dB down. By the word-level
  count, stock missed 2 on the engine and 2 on fm1-emu's own JIT.

### S11. Diagnostics and warm-list files

- **What.** `FM1_IRQ_TRACE`, half hashes, HLE counters, `Machine::core1_waits`, `jit_churn`; the
  warm-list file format in `fm1-soc/src/warm.rs` (kept beside a save, see C12).

## Not verified

- Most per-change numbers for C5 are not isolated in the notes; only the split layout and
  the literal-pool change have their own numbers.
- The old-path numbers (I1, C1–C4, C7, C12, S1–S4, S6) were measured before the firmware-specific
  code was removed. They were not re-measured since.
- The gains in S7 mix core-side layouts with the engine's translation; they cannot be credited
  to the core alone.

