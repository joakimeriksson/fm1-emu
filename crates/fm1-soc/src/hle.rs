//! High-level emulation of the FM-1's slow peripherals (docs/core-speedups.md, S1).
//!
//! The exact model times the LCD's SPI1 DMA at its 12 MHz wire speed and the key matrix's
//! SPI2-driven column scan at its hardware pace (~49 kHz of interrupts). Firmwares spend that
//! time waiting or re-scanning an unchanged matrix. Each piece here replaces one of these with
//! what the firmware needs to function, keyed only to the hardware (never to a firmware's
//! identity), and each has its own switch:
//!
//! * `FM1_HLE_LCD`: an SPI1 transfer (byte or DMA) with its interrupt enabled ends
//!   `FM1_HLE_LCD_CYC` cycles after it starts (default 256: past the few instructions an LCD
//!   driver runs between starting a DMA and marking it running), not after its wire time.
//!   The LCD image is taken from the transferred bytes as before.
//! * `FM1_HLE_SCAN`: an interrupt-driven SPI2 transfer (the 74HC595 column chain of the key
//!   matrix) is timed as on the hardware while the panel's input changes (and for
//!   `FM1_HLE_SCAN_HOLD_MS`, default 16 ms, after the last change; while an encoder still has
//!   quadrature steps to make), and otherwise the transfer that begins a new sweep of the 11
//!   columns is held until `1 / FM1_HLE_SCAN_HZ` (default 1000) after the last sweep began.
//!   Within a sweep the columns follow each other at hardware pace, so a firmware's per-sweep
//!   debounce counts sweeps as before.
//! * `FM1_HLE_WAIT`: core 0's remembered wait rounds for every firmware (`FM1_WAIT_IDLE=all`) on
//!   with the rest, and core 1's spin hold (`FM1_C1_SPIN`, its own switch `FM1_HLE_C1SPIN`). An explicit
//!   FM1_C1_SPIN / FM1_WAIT_IDLE in the environment still wins.
//!
//! Off by default (the exact model). `FM1_HLE=1` turns every piece on; `FM1_HLE_<NAME>=1` turns
//! one on, `FM1_HLE_<NAME>=0` one off when `FM1_HLE=1`. (The TrimUI Brick port turns them on.)

use std::sync::LazyLock;

fn env_on(name: &str) -> bool {
    static ALL: LazyLock<bool> = LazyLock::new(|| std::env::var("FM1_HLE").is_ok_and(|v| v != "0"));
    match std::env::var(name) {
        Ok(v) => v != "0",
        Err(_) => *ALL,
    }
}

fn env_u64(name: &str, d: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(d)
}

/// FM1_HLE_LCD
pub fn lcd() -> bool {
    static V: LazyLock<bool> = LazyLock::new(|| env_on("FM1_HLE_LCD"));
    *V
}

/// FM1_HLE_LCD_CYC: cycles from an SPI1 transfer's start to its end under `lcd()`.
pub fn lcd_cyc() -> u64 {
    static V: LazyLock<u64> = LazyLock::new(|| env_u64("FM1_HLE_LCD_CYC", 256).max(1));
    *V
}

/// FM1_HLE_LCD_DIV: under `lcd()` a transfer takes its wire time divided by this (at least
/// `lcd_cyc()`); 0: `lcd_cyc()` alone
pub fn lcd_div() -> u64 {
    static V: LazyLock<u64> = LazyLock::new(|| env_u64("FM1_HLE_LCD_DIV", 0));
    *V
}

/// FM1_HLE_SCAN
pub fn scan() -> bool {
    static V: LazyLock<bool> = LazyLock::new(|| env_on("FM1_HLE_SCAN"));
    *V
}

/// FM1_HLE_SCAN_HZ: matrix sweeps a second while the panel is quiet.
pub fn scan_hz() -> u64 {
    static V: LazyLock<u64> = LazyLock::new(|| env_u64("FM1_HLE_SCAN_HZ", 1000).max(1));
    *V
}

/// FM1_HLE_SCAN_HOLD_MS: hardware pace for this long after the panel's input last changed.
pub fn scan_hold_ms() -> u64 {
    static V: LazyLock<u64> = LazyLock::new(|| env_u64("FM1_HLE_SCAN_HOLD_MS", 16));
    *V
}

/// FM1_HLE_TIMER: compiled code computes TIMER4's count itself and loads GPIO port A's output
/// word itself (`Bus::jit_t4`, `Bus::jit_mmio_ptr`)
pub fn timer() -> bool {
    static V: LazyLock<bool> = LazyLock::new(|| env_on("FM1_HLE_TIMER"));
    *V
}

/// FM1_HLE_SCAN_REARM: while the key scan is held to its heartbeat, core 1's idle-probe allowance
/// is multiplied by this (fewer scan interrupts, longer polls between them)
pub fn scan_rearm_div() -> u64 {
    static V: LazyLock<u64> = LazyLock::new(|| env_u64("FM1_HLE_SCAN_REARM", 4).max(1));
    *V
}

/// FM1_HLE_C1SPIN (default on with FM1_HLE_WAIT; 0 off): core 1's spin hold (`FM1_C1_SPIN`) with
/// the HLE model. Uncapped it made Melodee 1.6.1 miss refills after ~250 s of random input; with
/// `spin::cap` (core 1 runs for real after each 64 k cycles held) none.
pub fn c1spin() -> bool {
    static V: LazyLock<bool> = LazyLock::new(|| std::env::var("FM1_HLE_C1SPIN").map_or(true, |v| v != "0") && wait());
    *V
}

/// FM1_HLE_WAIT
pub fn wait() -> bool {
    static V: LazyLock<bool> = LazyLock::new(|| env_on("FM1_HLE_WAIT"));
    *V
}

/// Counters for the corpus survey (per run; `Periph::hst`).
pub const ST_SPI1: usize = 0;
pub const ST_SPI1_IRQ: usize = 1;
pub const ST_SPI1_BYTES: usize = 2;
pub const ST_SPI2_IRQ: usize = 3;
pub const ST_SPI2_POLL: usize = 4;
pub const ST_LATCH: usize = 5;
pub const ST_LATCH_ISR: usize = 6;
pub const ST_SWEEP: usize = 7;
pub const ST_SWEEP_HELD: usize = 8;
pub const ST_SPI1_DMA: usize = 9;
pub const ST_N: usize = 10;
pub const ST_NAMES: [&str; ST_N] =
    ["spi1", "spi1_irq", "spi1_bytes", "spi2_irq", "spi2_poll", "latch", "latch_isr", "sweep", "sweep_held", "spi1_dma"];
