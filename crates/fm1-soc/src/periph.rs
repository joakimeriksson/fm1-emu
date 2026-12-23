//! Timed peripherals and the front panel, modelled from what Felucca's HAL
//! (reference/Felucca/firmware/hal/*.h) programs and from the RE docs:
//!
//! * a cycle counter (`hz`, one instruction per cycle; 240 MHz like the
//!   chip, lower for live play) paces everything, and the timers convert
//!   cycles to real time so the firmware's clock stays right at any `hz`;
//! * with `skip_idle`, a tight loop polling TIMER4 outside an ISR (a delay)
//!   jumps the clock to the next timed event instead of spinning;
//! * TIMER4 `0x10800`: free-running 24 MHz time base (CNT at +4);
//! * TIMER5 `0x10900`: 10 kHz tick (PRD at 6 MHz), pending CON bit 15,
//!   acknowledged by writing bit 14, IRQ 63;
//! * ALNK0 `0x12E00`: I2S out, double-buffered DMA of `LEN` int32 words per
//!   half (L/R, a 24-bit sample in the low bits of each word) at 44.1 kHz; a finished half sets
//!   CON2 bit 7 (cleared by writing bit 3), CON0 bit 15 = the half playing,
//!   IRQ 11;
//! * SARADC `0x13100`: CON (start = bit 6, done = bit 7, channel bits 8-11),
//!   RES = 10-bit value — MASTER pot on ch 4, battery on ch 3;
//! * the interrupt controller: enable/priority nibbles at `0x1EEF100` for cpu0 and
//!   `0x1EEF300` for cpu1 (one per source, bit 0 enable, bits 1-3 priority; the sources are
//!   shared, each core takes what its own bank enables), software latch set/clear at
//!   `0x1EEF1A0/1A4` (bit b = IRQ 120+b; the stock RTOS's context switch is bit 7 - cnum, its
//!   cross-core doorbell another bit), one RAM vector table at `0x01C7FE00` for both;
//! * the OS tick block at `0x1EEF0EC` (stock firmware): b[+0] bit 0 enable, bit 6 written =
//!   acknowledge, bit 7 read = pending; `+4` the count (written: restart), `+8` the period
//!   (`os_start`: clk/100, 10 ms); IRQ 3 (FM-1-RE docs/io/02-rtos.md);
//! * UART1 `0x12100` (MIDI IN, the TRS jack): bytes from `Action::Midi` arrive one per
//!   31250-baud byte time (320 us) and are DMA'd into the ring RXSADR..RXEADR. CON0 (the JieLi
//!   layout, SDK uart driver + Felucca hal/fm1_uart.h): bit 0 on, 2/3/5 TX/RX/timeout IE, 6 RX
//!   DMA, written bit 7 latches the bytes received since the last latch into HRXCNT (+0x28),
//!   written bits 10/12/13 clear the timeout / RX / TX pendings (bits 11/14/15). RX pending =
//!   RXCNT bytes since the last latch, timeout = OTCNT UART clocks (48 MHz) of silence after a
//!   byte; IRQ 20. A TX DMA (TXCNT written) finishes at once: no TX pin on the board;
//! * the key/encoder matrix: 11 columns from two 74HC595s (PA4 SER, PA3
//!   SRCLK, PA1 RCLK, MSB first, a low bit selects the column), rows PA0,
//!   PA5-PA8, PB7 with pull-ups (low = closed).
//! * the keys' carbon pills (as Velo, charlesvestal/fm1-velocity, and CS-1 sense them): rows PA7 / PA8 are also SARADC
//!   channels 0 / 1. A conversion there reads the key of that row in the latched column as a
//!   divider: the pill (its resistance falling with the force on it, ~100 ohm pressed firmly)
//!   in series with the matrix diode and the 595's low output (together 186 counts), against the
//!   row's 10k pull-up, or against the pin's own driver when the row is driven high (its strength
//!   from HD0 / HD: ~312 / 132 / 51 / 35 ohm, so that a firm press reads 389 / 547 / 740 / 805 as
//!   CS-1 measured on an FM-1). Open: 1023; driven low: 0. A press (Action::Key, at the velocity
//!   of Action::KeyVel) lands in 1.5 ms at a force of 0.33 + 0.67 vel / 127 (the pill: 100 ohm at
//!   1, ~3k at 0.33: the lightest press that seats, below CS-1's PRESS pulled up, ~990 driven)
//!   and stays there; Action::Pressure presses a held key to another velocity's force over 20 ms;
//!   a release lifts it in 8 ms. A count of noise (none with FM1_ADC_QUIET). The digital scan still sees the key as
//!   pressed from Action::Key to its release. A row that is neither pulled up nor driven reads
//!   adc_value as before.

use std::collections::VecDeque;

/// `Periph::adc_state`: CON, done, IRQ, the sample, the noise generator
pub(crate) type AdcState = (u32, bool, bool, u16, u32);

pub const CPU_HZ: u64 = 240_000_000;
/// TIMER4 counts the 24 MHz crystal; TIMER5 runs from OSC/4.
const T4_HZ: u64 = 24_000_000;

/// a * b / c, as u32: in u64 while the product fits (TIMER4's count: 2^64 / 24 M cycles, 53
/// minutes at 240 MHz), else in u128, the same quotient (a u128 division is a library call;
/// firmware polls these counts)
#[inline]
fn mul_div(a: u64, b: u64, c: u64) -> u32 {
    match a.checked_mul(b) {
        Some(p) => (p / c) as u32,
        None => (a as u128 * b as u128 / c as u128) as u32,
    }
}
const T5_HZ: u64 = 6_000_000;
/// TIMER4 ticks per I2S frame (Felucca audio.c DAC_TICKS: 44.1 kHz).
const FRAME_T4: u64 = 544;

pub const IRQ_ALNK0: u8 = 11;
pub const IRQ_TIMER5: u8 = 63;
pub const IRQ_OS_TICK: u8 = 3;
// AC79/WL82 SDK, asm/hwi.h: USB0 SOF and SIE use separate vectors.
pub(crate) const IRQ_USB_SOF: u8 = 8;
pub(crate) const IRQ_USB_CTRL: u8 = 9;
pub const IRQ_SPI1: u8 = 16;
pub const IRQ_SARADC: u8 = 24;
pub const IRQ_SPI2: u8 = 37;
pub const IRQ_UART1: u8 = 20;
/// The UART's clock (CLK_CON1 selects PLL48M; OTCNT counts it).
const UART_HZ: u64 = 48_000_000;
/// Bits per MIDI byte on the wire (start, 8 data, stop) and the baud rate.
const MIDI_BYTE_BITS: u64 = 10;
const MIDI_BAUD: u64 = 31_250;
/// The most MIDI bytes waiting behind the jack (about a second at 31250 baud).
const MIDI_QUEUE_MAX: usize = 3125;

/// UART1's receive side (see the module notes).
#[derive(Default)]
struct Uart {
    con0: u32,
    rxsadr: u32,
    rxeadr: u32,
    rxcnt: u32,
    otcnt: u32,
    hrxcnt: u32,
    /// Bytes DMA'd since the last RDC latch.
    since: u32,
    /// The DMA's next write offset into the ring.
    wr: u32,
    rpnd: bool,
    otpnd: bool,
    tpnd: bool,
    /// Bytes on their way in, the cycle the next one has arrived, and when the timeout fires.
    q: VecDeque<u8>,
    next: u64,
    ot_next: u64,
    /// Bytes dropped: arrived with the UART off or without a ring, or past the queue's cap.
    dropped: u64,
}

/// The JL_TIMER prescaler table: CON bits 4-7 index it (the stock firmware's own copy at
/// 0x0204F8C0 reads the same).
const TMR_DIV: [u64; 16] = [1, 4, 16, 64, 2, 8, 32, 128, 256, 1024, 4096, 16384, 512, 2048, 8192, 32768];

/// TIMER0..3 (`0x10400 + 0x100 * n`, IRQ 4 + n): CON (bit 0 on; low nibble 9 = the 24 MHz
/// crystal, bits 4-7 the prescaler, bit 15 pending, written bit 14 clears it), CNT (where it
/// counts from), PRD (the count that raises the interrupt and restarts). The stock firmware
/// runs its usr_timer engine (the 2 ms ADC scan, key scan) on TIMER1.
/// A running timer is kept as the cycle it was armed on and counts since then, so its periods
/// add up exactly at any CPU clock: each interrupt falls on the cycle its count is reached on,
/// with no rounding carried from one period to the next.
#[derive(Clone, Copy, Default)]
struct Tmr {
    con: u32,
    prd: u32,
    /// the count at `start` (0 after an interrupt)
    cnt0: u32,
    /// the cycle it was armed on
    start: u64,
    /// counts from `start` to the last interrupt (0 before the first)
    done: u64,
    /// counts from `start` to the next interrupt
    due: u64,
    next: u64,
    pending: bool,
}
pub const VEC_BASE: u32 = 0x01C7_FE00;

/// How long an eye takes in a LED, in seconds (`led_shown`). A firmware that dims a LED pulses it
/// faster than this, and a 16 ms frame catches a varying number of the pulses: a dim LED drawn
/// from one frame's fraction flickers. Raise it if a dim LED still flickers, lower it if a LED
/// that blinks on the beat looks smeared.
const LED_SEEN_S: f32 = 0.04;

/// A change in a LED's lit fraction bigger than this shows at once (`led_shown`), so a button
/// lights and goes out as it is pressed: a lit LED is on for 1 matrix column in 11 (about
/// 0.09), while a dim LED's fraction only wobbles from frame to frame (DX747's: 0.027..0.041).
const LED_STEP: f32 = 0.03;

/// Key id at (packed row bit, physical column), -1 = none
/// (hal/fm1_input.h FM1_KEYMAP). Ids 0..13 are buttons, 14..40 note keys
/// (F3 .. G5).
const KEYMAP: [[i8; 11]; 6] = [
    [-1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1],
    [5, 11, 4, 10, 3, 9, 2, 8, -1, -1, -1],
    [34, 35, 36, 37, 38, 40, 39, 13, 7, 6, 12],
    [23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33],
    [0, 1, 15, 14, 17, 16, 19, 18, 20, 21, 22],
    [-1, -1, -1, -1, -1, -1, -1, -1, -1, -1, -1],
];
/// Encoder i: contact A at (col, row), B at (col, row) (FM1_ENC).
const ENC: [[u8; 4]; 7] = [
    [0, 0, 1, 0],
    [2, 0, 3, 0],
    [8, 1, 9, 1],
    [8, 0, 9, 0],
    [6, 0, 7, 0],
    [4, 0, 5, 0],
    [0, 5, 1, 5],
];
/// Quadrature states in turning order: (A, B).
const GRAY: [(u8, u8); 4] = [(0, 0), (1, 0), (1, 1), (0, 1)];

pub struct Periph {
    pub cycles: u64,
    /// Emulated CPU clock (cycles per second of firmware time).
    pub hz: u64,
    /// The clock's ticks per CPU cycle: 1, or 8 for fm1-live's FM1_STRICT, whose clock counts
    /// eighths of a cycle (`hz` is then 8 x the CPU's). What is costed in CPU cycles (the HW
    /// DSP / EQ / SRC units' jobs) takes this many ticks a cycle.
    pub cycle_ticks: u64,
    /// Jump over TIMER4 polling loops (see the module notes).
    pub skip_idle: bool,
    /// Set by the runner while cpu0 is inside an ISR (no skipping there).
    pub in_isr: bool,
    /// Set while core 1 loads (`Soc::core1_read32`): its polls never skip. Its run is paced by
    /// core 0's cycles, so a skip would run the shared clock ahead of core 0.
    pub core1_load: bool,
    /// Core 1's TIMER4 reads in its current run (the clock stands still within one: `c1_cnt_at`);
    /// the third sets `core1_polls`, and `run_cpu1` ends the run.
    c1_cnt_at: u64,
    c1_cnt_reads: u32,
    pub core1_polls: bool,
    last_cnt_read: u64,
    /// Consecutive close TIMER4 reads outside ISRs (a poll needs 3).
    cnt_streak: u32,
    /// The same inside ISRs (`fm1_core::JitT4`'s `isr_last` / `isr_streak`): not watched
    /// (`t4_isr_watch` stays off), kept for the compiled code's layout.
    isr_cnt_read: u64,
    isr_streak: u32,
    /// Nothing timed happens before this cycle (0 = recompute): `advance`
    /// returns at once until then.
    pub next_due: u64,
    /// At most this many ticks per stretch of compiled code (`tick_room`): with two cores the
    /// JIT must hand back after a slice, or a loop waiting on cpu1 spins until the next event
    /// (up to 2^30 instructions) before cpu1 runs at all.
    pub room_cap: u64,
    /// Cycles jumped over by `skip_idle`.
    pub skipped: u64,
    // TIMER4
    t4_con: u32,
    /// TIMER4's period word (0x10808): kept so it reads back; the count runs free whatever it is
    t4_prd: u32,
    t4_base: u64,
    // TIMER5
    t5_con: u32,
    t5_prd: u32,
    t5_next: u64,
    t5_pending: bool,
    // ALNK0
    alnk_con0: u32,
    alnk_con1: u32,
    alnk_con3: u32,
    alnk_pend: u32,
    alnk_adr: u32,
    alnk_len: u32,
    alnk_half: u32,
    alnk_next: u64,
    /// Interleaved L/R 16-bit samples played so far.
    pub audio: Vec<i16>,
    pub audio_halves: u64,
    // SARADC
    adc_con: u32,
    pub adc_value: [u16; 16],
    // interrupt controller
    pub ilat: u32,
    /// The CPU exception (interrupt 1) is pending: a guard tripped (`Soc::guard_trip`); taken
    /// once (the runner clears it as it enters the handler)
    pub exc_pending: bool,
    /// Enable/priority words at 0x1EEF100 (one nibble per source).
    pub icfg: [u32; 32],
    /// cpu1's enable/priority words at 0x1EEF300.
    pub icfg1: [u32; 32],
    /// The OS tick block at 0x1EEF0EC (enable byte, period, when it started, next tick).
    tick_ctl: u32,
    tick_prd: u32,
    tick_start: u64,
    tick_next: u64,
    tick_pending: bool,
    /// SPI1 finished a transfer with its interrupt enabled (CON bit 13); CON bit 14 clears.
    pub spi1_pending: bool,
    /// SMK-37: the cycle SPI1's transfer in progress ends at (CON's done bit reads set from
    /// then), and its interrupt's (u64::MAX: none). Its stock firmware redraws as often as the
    /// screen's DMA lets it: finishing at once, ~185 frames a second through the LCD model.
    pub spi1_done_at: u64,
    spi1_irq_at: u64,
    /// SPI1's transfers' time on the wire, all told (cycles; --shot reports it against the run)
    pub spi1_wire: u64,
    /// SARADC: a conversion finished (CON bit 7), and its IRQ 24 when CON bit 5 enabled it.
    adc_done: bool,
    adc_irq: bool,
    /// SMK-37: the cycle a conversion in progress finishes at (u64::MAX: none). Its stock
    /// firmware chains conversions through IRQ 24 (each handler starts the next): finishing at
    /// once, the next interrupt was due as the handler returned, ~2.4 M a second, and the main
    /// code never ran.
    adc_next: u64,
    /// SPI2 finished a transfer with its interrupt enabled (the stock key scan), and when
    /// the transfer under way finishes.
    pub spi2_pending: bool,
    spi2_next: u64,
    /// USB frames (usb.rs): the next, and cycles per millisecond; MAX = no cable.
    pub(crate) usb_next: u64,
    pub(crate) usb_period: u64,
    usb_sof_irq: bool,
    usb_ctrl_irq: bool,
    /// The cycle the watchdog runs out at (p33.rs; MAX: stopped).
    pub(crate) wdt_at: u64,
    tmr: [Tmr; 4],
    uart: Uart,
    /// The UART's interrupt condition (enabled and pending), kept for `any_pending`.
    uart_irq: bool,
    // key matrix
    sr_shift: u16,
    sr_latched: u16,
    pa_out: u32,
    ph_out: u32,
    /// Front-panel LEDs: cycles each key/button LED has been lit, and the
    /// cycle of the last change of the LED lines or the column latch.
    led_acc: [u64; 41],
    /// The LED state (lines, latched column) credited last and the time pending for it.
    led_key: (u32, u16),
    led_pend: u64,
    led_last: u64,
    led_since: u64,
    led_avg: [f32; 41],
    pub keys_down: [bool; 41],
    /// The keys' force (the module notes): a ramp from `from` to `to` over `dur` cycles from `t0`
    key_force: [Ramp; 41],
    /// FM-1: the velocity of the next presses (Action::KeyVel; 1..127)
    pub key_vel: u8,
    /// Port A's direction (1 = input), pull-ups and drive strength, for the rows' readings
    pa_dir: u32,
    pa_pu: u32,
    pa_hd0: u32,
    pa_hd: u32,
    adc_noise: u32,
    /// FM1_ADC_QUIET: the pills read without the count of noise, so a held key's pressure is steady and
    /// a firmware reads the same whenever it looks (golden traces that a change of the firmware's timing
    /// must not move)
    adc_quiet: bool,
    enc_state: [u8; 8],
    enc_pending: [i32; 8],
    enc_next: [u64; 8],
    /// The panel around the chip: the FM-1's (above), or the SMK-37's (`smk`).
    pub board: crate::Board,
    pub smk: crate::smk::Panel,
    /// SMK-37: microseconds between a key's first and second contact (its velocity; less is
    /// harder), in clock ticks as a key goes down (`hz`: FM1_STRICT's eighths too).
    pub smk_vel_us: u32,
    /// SMK-37: the ADC's last conversion (taken when it starts, from the mux then latched).
    adc_sample: u16,
    /// Scheduled front-panel actions: (cycle, action).
    pub script: VecDeque<(u64, Action)>,
    /// survey counters (`crate::hle::ST_*`)
    pub hst: [u64; crate::hle::ST_N],
    /// (FM1_HLE_SCAN) columns latched in the sweep under way (bit = column), a sweep was
    /// completed since the last SPI2 transfer began, when the last sweep's first transfer ends,
    /// the panel is quiet from this cycle on, and a held transfer's hardware end (0: none held)
    scan_swept: u16,
    scan_sweep_done: bool,
    scan_last_start: u64,
    scan_quiet_from: u64,
    scan_held_hw: u64,
    /// `hz` once TIMER4's count has been read through the helper with one tick a cycle; 0:
    /// compiled code leaves the read to the helper
    t4_jit_hz: u64,
    /// `read_t4_count` looks for polls outside ISRs (`skip_idle`); inside them it does
    /// not (always off: compiled code computes those reads itself)
    t4_watch: bool,
    t4_isr_watch: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Key { id: u8, down: bool },
    /// Turn encoder `enc` by `clicks` detents (+ = clockwise).
    Enc { enc: u8, clicks: i32 },
    /// Set ADC channel `ch` to `value` (0..1023).
    Adc { ch: u8, value: u16 },
    /// One MIDI byte into the MIDI IN jack (UART1); it arrives a byte time after the one before.
    Midi { b: u8 },
    /// SMK-37: the next keys' velocity, as microseconds between their two contacts.
    Vel { us: u32 },
    /// FM-1: the next keys' velocity (1..127): how hard they land on their pills.
    KeyVel { vel: u8 },
    /// FM-1: a held key pressed to the force of velocity `vel` (aftertouch; 1..127).
    Pressure { id: u8, vel: u8 },
}

/// A key's force: from `from` to `to` (0..1) over `dur` cycles from cycle `t0`.
#[derive(Debug, Clone, Copy, Default)]
struct Ramp {
    from: f32,
    to: f32,
    t0: u64,
    dur: u64,
}

impl Ramp {
    fn at(&self, t: u64) -> f32 {
        if self.dur == 0 || t >= self.t0 + self.dur {
            return self.to;
        }
        let x = t.saturating_sub(self.t0) as f32 / self.dur as f32;
        self.from + (self.to - self.from) * x
    }
}

/// The force a key lands at for velocity `vel` (1..127)
fn vel_force(vel: u8) -> f32 {
    0.33 + 0.67 * vel.clamp(1, 127) as f32 / 127.0
}

/// The ADC reading of a row with a key of force `f` on it (0: open, buttons 1) against the
/// source resistance `rs` (the pull-up or the pin driver), in counts
fn pill_reading(f: f32, rs: f32) -> f32 {
    if f <= 0.001 {
        return 1023.0;
    }
    let r = 100.0 * f.min(1.0).powf(-3.06);
    186.0 + 837.0 * r / (r + rs)
}

impl Default for Periph {
    fn default() -> Self {
        let mut adc_value = [512u16; 16];
        adc_value[3] = 640; // battery: full (ui_draw.c: >= 591 is 3 bars)
        adc_value[4] = 900; // MASTER pot
        Self {
            cycles: 0,
            hz: CPU_HZ,
            cycle_ticks: 1,
            skip_idle: false,
            in_isr: false,
            core1_load: false,
            c1_cnt_at: u64::MAX,
            c1_cnt_reads: 0,
            core1_polls: false,
            last_cnt_read: 0,
            cnt_streak: 0,
            isr_cnt_read: 0,
            isr_streak: 0,
            next_due: 0,
            skipped: 0,
            room_cap: u64::MAX,
            t4_con: 0,
            t4_prd: 0,
            t4_base: 0,
            t5_con: 0,
            t5_prd: 0,
            t5_next: u64::MAX,
            t5_pending: false,
            alnk_con0: 0,
            alnk_con1: 0,
            alnk_con3: 0,
            alnk_pend: 0,
            alnk_adr: 0,
            alnk_len: 0,
            alnk_half: 0,
            alnk_next: u64::MAX,
            audio: Vec::new(),
            audio_halves: 0,
            adc_con: 0,
            adc_value,
            ilat: 0,
            exc_pending: false,
            icfg: [0; 32],
            icfg1: [0; 32],
            tick_ctl: 0,
            tick_prd: 0,
            tick_start: 0,
            tick_next: u64::MAX,
            tick_pending: false,
            spi1_pending: false,
            spi1_done_at: 0,
            spi1_irq_at: u64::MAX,
            spi1_wire: 0,
            adc_done: false,
            adc_irq: false,
            adc_next: u64::MAX,
            spi2_pending: false,
            spi2_next: u64::MAX,
            hst: [0; crate::hle::ST_N],
            scan_swept: 0,
            scan_sweep_done: false,
            scan_last_start: 0,
            scan_quiet_from: 0,
            scan_held_hw: 0,
            t4_jit_hz: 0,
            t4_watch: false,
            t4_isr_watch: false,
            usb_next: u64::MAX,
            usb_period: 0,
            usb_sof_irq: false,
            usb_ctrl_irq: false,
            wdt_at: u64::MAX,
            tmr: [Tmr { next: u64::MAX, ..Default::default() }; 4],
            uart: Uart { next: u64::MAX, ot_next: u64::MAX, ..Default::default() },
            uart_irq: false,
            sr_shift: 0xffff,
            sr_latched: 0xffff,
            pa_out: 0,
            ph_out: 0,
            led_acc: [0; 41],
            led_key: (0, 0),
            led_pend: 0,
            led_last: 0,
            led_since: 0,
            led_avg: [0.0; 41],
            keys_down: [false; 41],
            key_force: [Ramp::default(); 41],
            key_vel: 100,
            pa_dir: 0,
            pa_pu: 0,
            pa_hd0: 0,
            pa_hd: 0,
            adc_noise: 1,
            adc_quiet: std::env::var_os("FM1_ADC_QUIET").is_some(),
            enc_state: [0; 8],
            enc_pending: [0; 8],
            enc_next: [0; 8],
            board: crate::Board::Fm1,
            smk: crate::smk::Panel::default(),
            smk_vel_us: 3000,
            adc_sample: 0,
            script: VecDeque::new(),
        }
    }
}

/// What the cycle advance found due; the caller moves the audio half out
/// of RAM (and a received UART byte into it) because the peripheral block has no bus of its own.
#[derive(Debug, Default)]
pub struct Due {
    /// A half buffer finished playing: (RAM address, words).
    pub audio_half: Option<(u32, u32)>,
    /// A UART byte the RX DMA wrote: (address, byte).
    pub uart_rx: Option<(u32, u8)>,
    /// A USB frame is due (the SoC runs the host's millisecond: usb.rs).
    pub usb_frame: bool,
    /// The watchdog ran out (the SoC resets the chip).
    pub wdt: bool,
}

impl Periph {
    pub fn ms(&self) -> u64 {
        self.cycles * 1000 / self.hz
    }

    pub fn cycle_of_ms(&self, ms: u64) -> u64 {
        ms * self.hz / 1000
    }

    /// I2S frames the DAC clock has counted since boot: 24 MHz / 544 a second whatever the CPU
    /// clock, the pace the DMA keeps (half_period). `audio` holds the ones the firmware made;
    /// the difference is its silence from boot until it started the DMA.
    pub fn audio_frames_so_far(&self) -> u64 {
        Self::audio_frames_at(self.cycles, self.hz)
    }

    pub fn audio_frames_at(cycles: u64, hz: u64) -> u64 {
        (cycles as u128 * T4_HZ as u128 / (hz as u128 * FRAME_T4 as u128)) as u64
    }

    fn t5_period(&self) -> u64 {
        (self.t5_prd.max(1) as u64 * self.hz / T5_HZ).max(1)
    }

    fn tmr_div(&self, i: usize) -> u64 {
        TMR_DIV[((self.tmr[i].con >> 4) & 15) as usize]
    }

    /// The CPU cycles until TIMER0..3 `i` has counted `counts` (the crystal through the
    /// prescaler), rounded up to the cycle the count is reached on. Multiplied out before the one
    /// division, since at most clocks a count is not a whole number of cycles.
    fn tmr_cycles(&self, i: usize, counts: u64) -> u64 {
        (counts as u128 * self.tmr_div(i) as u128 * self.hz as u128).div_ceil(T4_HZ as u128) as u64
    }

    /// TIMER0..3 `i`'s count now (CNT).
    fn tmr_count(&self, i: usize) -> u32 {
        let t = self.tmr[i];
        if t.next == u64::MAX {
            return t.cnt0;
        }
        let counts = (self.cycles - t.start) as u128 * T4_HZ as u128 / (self.tmr_div(i) as u128 * self.hz as u128);
        t.cnt0.wrapping_add((counts as u64 - t.done) as u32)
    }

    /// Start counting from `cnt0`, now.
    fn tmr_arm(&mut self, i: usize) {
        let t = self.tmr[i];
        if t.con & 3 == 0 || t.prd == 0 {
            self.tmr[i].next = u64::MAX;
            return;
        }
        let left = t.prd.saturating_sub(t.cnt0).max(1) as u64;
        self.tmr[i].start = self.cycles;
        self.tmr[i].done = 0;
        self.tmr[i].due = left;
        self.tmr[i].next = self.cycles + self.tmr_cycles(i, left);
    }

    /// The OS tick: 10 ms however the period register is scaled (os_start writes clk/100).
    fn tick_period(&self) -> u64 {
        (self.hz / 100).max(1)
    }

    fn half_period(&self) -> u64 {
        (self.alnk_len.max(2) as u64 / 2 * FRAME_T4 * self.hz / T4_HZ).max(1)
    }

    fn enc_step(&self) -> u64 {
        // contacts move one quadrature state every 2 ms (SMK-37: 4 ms, the port's decoder takes a
        // state once it has held for two 1.6 ms scan frames)
        if self.board == crate::Board::Smk37 { self.hz / 250 } else { self.hz / 500 }
    }

    /// The next cycle at which something timed happens.
    fn next_event(&self) -> u64 {
        let mut n = self.t5_next.min(self.alnk_next).min(self.tick_next).min(self.spi2_next).min(self.adc_next).min(self.spi1_irq_at);
        n = n.min(self.uart.next).min(self.uart.ot_next).min(self.usb_next).min(self.wdt_at);
        for t in &self.tmr {
            n = n.min(t.next);
        }
        if let Some((at, _)) = self.script.front() {
            n = n.min(*at);
        }
        for i in 0..8 {
            if self.enc_pending[i] != 0 {
                n = n.min(self.enc_next[i]);
            }
        }
        n
    }

    /// Advance `n` cycles; returns what came due.
    pub fn advance(&mut self, n: u64) -> Due {
        self.cycles += n;
        let mut due = Due::default();
        if self.cycles < self.next_due {
            return due;
        }
        if self.cycles >= self.t5_next {
            self.t5_pending = true;
            let period = self.t5_period();
            self.t5_next += period;
            if self.t5_next <= self.cycles {
                self.t5_next = self.cycles + period;
            }
        }
        if self.cycles >= self.spi2_next {
            self.spi2_pending = true;
            self.spi2_next = u64::MAX;
        }
        if self.cycles >= self.spi1_irq_at {
            self.spi1_irq_at = u64::MAX;
            self.spi1_pending = true;
        }
        if self.cycles >= self.adc_next {
            self.adc_next = u64::MAX;
            self.adc_done = true;
            self.adc_irq = self.adc_con & 0x20 != 0;
        }
        for i in 0..4 {
            if self.cycles >= self.tmr[i].next {
                self.tmr[i].pending = true;
                self.tmr[i].cnt0 = 0;
                let t = &mut self.tmr[i];
                t.done = t.due;
                t.due += t.prd.max(1) as u64;
                let next = t.start + self.tmr_cycles(i, self.tmr[i].due);
                self.tmr[i].next = next;
                if next <= self.cycles {
                    // (a whole period behind: count again from now)
                    self.tmr_arm(i);
                }
            }
        }
        if self.cycles >= self.tick_next {
            self.tick_pending = true;
            self.tick_start = self.tick_next;
            self.tick_next += self.tick_period();
            if self.tick_next <= self.cycles {
                self.tick_next = self.cycles + self.tick_period();
            }
        }
        if self.cycles >= self.alnk_next {
            let words = self.alnk_len.max(2);
            due.audio_half = Some((self.alnk_adr.wrapping_add(self.alnk_half * words * 4), words));
            self.alnk_half ^= 1;
            // every channel CON1 sets up pends with the block: FM1 Open's driver takes its
            // interrupt from the receive channel 0 (pending bit 4), the stock one from transmit
            // channel 3 (bit 7)
            for ch in 0..4 {
                if (self.alnk_con1 >> (4 * ch)) & 0xf != 0 {
                    self.alnk_pend |= 0x10 << ch;
                }
            }
            self.alnk_pend |= 0x80;
            self.alnk_next += self.half_period();
            self.audio_halves += 1;
        }
        if self.cycles >= self.uart.next {
            due.uart_rx = self.uart_receive();
        }
        if self.cycles >= self.usb_next {
            due.usb_frame = true;
            self.usb_next += self.usb_period;
            if self.usb_next <= self.cycles {
                self.usb_next = self.cycles + self.usb_period;
            }
        }
        if self.cycles >= self.wdt_at {
            self.wdt_at = u64::MAX;
            due.wdt = true;
        }
        if self.cycles >= self.uart.ot_next {
            self.uart.ot_next = u64::MAX;
            if self.uart.con0 & 1 != 0 {
                self.uart.otpnd = true;
                self.uart_update();
            }
        }
        for i in 0..8 {
            if self.enc_pending[i] != 0 && self.cycles >= self.enc_next[i] {
                let s = self.enc_state[i] as i32;
                self.enc_state[i] = ((s + self.enc_pending[i].signum()) & 3) as u8;
                self.enc_pending[i] -= self.enc_pending[i].signum();
                self.enc_next[i] = self.cycles + self.enc_step();
                self.scan_input_changed();
            }
        }
        while let Some((at, _)) = self.script.front() {
            if *at > self.cycles {
                break;
            }
            let (_, a) = self.script.pop_front().unwrap();
            self.apply(&a);
        }
        self.next_due = self.next_event();
        due
    }

    /// A chip reset: the chip's own state as at power-on. What is outside it stays: the clock
    /// and the runner's settings, the audio played so far, the keys, encoders and pots, the key
    /// matrix's shift registers (74HC595s: the columns they hold), the SMK-37's panel, the LEDs'
    /// light so far, the script, the UART's bytes on their way in, a USB cable (its frames) and
    /// the LCD's time on the wire so far (`spi1_wire`, a run statistic as `skipped`).
    /// A field added to `Periph` is reset unless it is named here.
    pub(crate) fn chip_reset(&mut self) {
        let mut uart = Uart { next: self.uart.next, ot_next: u64::MAX, ..Default::default() };
        (uart.q, uart.dropped) = (std::mem::take(&mut self.uart.q), self.uart.dropped);
        let old = std::mem::take(self);
        *self = Periph {
            cycles: old.cycles,
            hz: old.hz,
            cycle_ticks: old.cycle_ticks,
            skip_idle: old.skip_idle,
            hst: old.hst,
            scan_quiet_from: old.scan_quiet_from,
            room_cap: old.room_cap,
            skipped: old.skipped,
            spi1_wire: old.spi1_wire,
            audio: old.audio,
            audio_halves: old.audio_halves,
            adc_value: old.adc_value,
            usb_next: old.usb_next,
            usb_period: old.usb_period,
            uart,
            sr_shift: old.sr_shift,
            sr_latched: old.sr_latched,
            led_acc: old.led_acc,
            led_last: old.led_last,
            led_since: old.led_since,
            led_avg: old.led_avg,
            keys_down: old.keys_down,
            key_force: old.key_force,
            key_vel: old.key_vel,
            enc_state: old.enc_state,
            enc_pending: old.enc_pending,
            enc_next: old.enc_next,
            board: old.board,
            smk: old.smk,
            smk_vel_us: old.smk_vel_us,
            script: old.script,
            ..Default::default()
        };
    }

    /// Apply `a` at cycle `at`, after the actions already scheduled for that cycle.
    pub fn schedule(&mut self, at: u64, a: Action) {
        let i = self.script.partition_point(|(c, _)| *c <= at);
        self.script.insert(i, (at, a));
        self.next_due = 0;
    }

    pub fn apply(&mut self, a: &Action) {
        self.next_due = 0;
        if matches!(a, Action::Key { .. } | Action::Enc { .. } | Action::Pressure { .. } | Action::Adc { .. }) {
            self.scan_input_changed();
        }
        match *a {
            Action::Key { id, down } => {
                if self.board == crate::Board::Smk37 {
                    let vel = (self.hz as u128 * self.smk_vel_us as u128 / 1_000_000) as u64;
                    self.smk.key(id, down, self.cycles, vel);
                } else if (id as usize) < 41 {
                    let (i, t) = (id as usize, self.cycles);
                    if self.keys_down[i] != down {
                        let (to, ms) = if down { (if id < 14 { 1.0 } else { vel_force(self.key_vel) }, 1.5) } else { (0.0, 8.0) };
                        self.key_force[i] = Ramp { from: self.key_force[i].at(t), to, t0: t, dur: self.ms_cycles(ms) };
                    }
                    self.keys_down[i] = down;
                }
            }
            Action::KeyVel { vel } => self.key_vel = vel.clamp(1, 127),
            Action::Pressure { id, vel } => {
                let (i, t) = (id as usize, self.cycles);
                if i < 41 && self.keys_down[i] && id >= 14 {
                    self.key_force[i] = Ramp { from: self.key_force[i].at(t), to: vel_force(vel), t0: t, dur: self.ms_cycles(20.0) };
                }
            }
            Action::Enc { enc, clicks } => {
                let n = if self.board == crate::Board::Smk37 { crate::smk::NENC } else { 7 };
                if (enc as usize) < n {
                    // one detent = one full quadrature cycle (4 transitions);
                    // clockwise runs the Gray sequence backwards (Felucca
                    // flips the stock decoder's sign: + = clockwise)
                    self.enc_pending[enc as usize] -= clicks * 4;
                    self.enc_next[enc as usize] = self.cycles;
                }
            }
            Action::Adc { ch, value } if self.board == crate::Board::Smk37 => self.smk.set_analog(ch, value),
            Action::Vel { us } => self.smk_vel_us = us,
            Action::Adc { ch, value } => {
                if (ch as usize) < 16 {
                    self.adc_value[ch as usize] = value.min(1023);
                }
            }
            Action::Midi { b } => {
                // a USB keyboard can send faster than the 31250-baud jack takes it: past a
                // second's worth of backlog the bytes are dropped rather than played late
                if self.uart.q.len() >= MIDI_QUEUE_MAX {
                    self.uart.dropped += 1;
                    return;
                }
                if self.uart.q.is_empty() {
                    self.uart.next = self.uart.next.min(self.cycles + self.midi_byte_time());
                }
                self.uart.q.push_back(b);
            }
        }
    }

    // ---- UART1 (MIDI IN) ------------------------------------------------------

    fn midi_byte_time(&self) -> u64 {
        (self.hz * MIDI_BYTE_BITS / MIDI_BAUD).max(1)
    }

    /// The next queued byte has arrived: where the RX DMA writes it (None: dropped).
    fn uart_receive(&mut self) -> Option<(u32, u8)> {
        let b = self.uart.q.pop_front()?;
        self.uart.next = if self.uart.q.is_empty() { u64::MAX } else { self.cycles + self.midi_byte_time() };
        let u = &mut self.uart;
        let len = u.rxeadr.wrapping_sub(u.rxsadr);
        if u.con0 & 0x41 != 0x41 || len == 0 || len > 0x10000 {
            u.dropped += 1;
            return None;
        }
        let at = u.rxsadr.wrapping_add(u.wr % len); // (a ring across the top of the address space wraps)
        u.wr = (u.wr + 1) % len;
        u.since += 1;
        if u.rxcnt != 0 && u.since >= u.rxcnt {
            u.rpnd = true;
        }
        // the timeout: OTCNT UART clocks after the last byte (at least a byte time)
        let ot = (u.otcnt as u64 * self.hz / UART_HZ).max(self.midi_byte_time());
        self.uart.ot_next = self.cycles + ot;
        self.uart_update();
        Some((at, b))
    }

    fn uart_update(&mut self) {
        let u = &self.uart;
        self.uart_irq = (u.con0 & 0x08 != 0 && u.rpnd) || (u.con0 & 0x20 != 0 && u.otpnd) || (u.con0 & 0x04 != 0 && u.tpnd);
    }

    /// MIDI bytes waiting to arrive (the queue behind the jack).
    pub fn midi_queued(&self) -> usize {
        self.uart.q.len()
    }

    /// How many more MIDI bytes the queue behind the jack takes before it drops them.
    pub fn midi_room(&self) -> usize {
        MIDI_QUEUE_MAX.saturating_sub(self.uart.q.len())
    }

    /// MIDI bytes dropped (no receiver set up: the UART off or no DMA ring; or a full queue).
    pub fn midi_dropped(&self) -> u64 {
        self.uart.dropped
    }

    /// The SARADC's state as a polling loop can change it (`machine`'s loop skip): CON, done,
    /// the IRQ line, and what a conversion start sets: the sample (a row's key force, which
    /// ramps) and the noise generator (it moves on every row conversion, so rounds that convert
    /// a row never repeat, and a failed probe's undo puts it back).
    pub(crate) fn adc_state(&self) -> AdcState {
        (self.adc_con, self.adc_done, self.adc_irq, self.adc_sample, self.adc_noise)
    }

    pub(crate) fn set_adc_state(&mut self, (con, done, irq, sample, noise): AdcState) {
        (self.adc_con, self.adc_done, self.adc_irq, self.adc_sample, self.adc_noise) = (con, done, irq, sample, noise);
    }

    /// One cycle; true when something timed is due (call `advance(0)`).
    #[inline(always)]
    pub fn tick(&mut self) -> bool {
        self.cycles += 1;
        self.cycles >= self.next_due
    }

    /// Ticks that can pass before one is due (a tick is due once cycles reach next_due).
    #[inline]
    pub fn tick_room(&self) -> u64 {
        self.next_due.saturating_sub(self.cycles + 1).min(self.room_cap)
    }

    #[inline]
    pub fn next_tick_due(&self) -> bool {
        self.cycles + 1 >= self.next_due
    }

    /// Any interrupt source pending at all (before enables and priorities).
    #[inline(always)]
    pub fn any_pending(&self) -> bool {
        self.t5_pending || self.alnk_pend & 0xf0 != 0 || self.ilat != 0 || self.tick_pending || self.spi1_pending || self.exc_pending
            || self.tmr.iter().any(|t| t.pending) || self.adc_irq || self.spi2_pending || self.uart_irq
            || self.usb_sof_irq || self.usb_ctrl_irq
    }

    pub(crate) fn set_usb_irqs(&mut self, (sof, ctrl): (bool, bool)) {
        if (sof && !self.usb_sof_irq) || (ctrl && !self.usb_ctrl_irq) {
            self.next_due = 0;
        }
        self.usb_sof_irq = sof;
        self.usb_ctrl_irq = ctrl;
    }

    /// Has core `core` (0, 1) source `n` enabled (its ICFG nibble's bit 0)?
    pub fn irq_enabled(&self, core: u32, n: u8) -> bool {
        let bank = if core == 0 { &self.icfg } else { &self.icfg1 };
        (bank[(n >> 3) as usize] >> ((n & 7) * 4)) & 1 != 0
    }

    /// The highest-priority source cpu0 has enabled and that is pending: (irq, prio).
    pub fn pending_irq(&self) -> Option<(u8, u8)> {
        self.pending_irq_for(0)
    }

    /// The same for core `core` (its own enable bank).
    pub fn pending_irq_for(&self, core: u32) -> Option<(u8, u8)> {
        let bank = if core == 0 { &self.icfg } else { &self.icfg1 };
        let icfg = |n: u8| bank[(n >> 3) as usize];
        if !self.any_pending() {
            return None;
        }
        let mut best: Option<(u8, u8)> = None;
        let mut consider = |n: u8| {
            let nib = (icfg(n) >> ((n & 7) * 4)) & 0xf;
            if nib & 1 != 0 {
                let prio = ((nib >> 1) & 7) as u8;
                if best.is_none_or(|(_, p)| prio > p) {
                    best = Some((n, prio));
                }
            }
        };
        if self.exc_pending && core == 0 {
            consider(1); // the CPU exception (a guard: `Soc::guard_trip`)
        }
        if self.t5_pending {
            consider(IRQ_TIMER5);
        }
        if self.tick_pending {
            consider(IRQ_OS_TICK);
        }
        if self.spi1_pending {
            consider(IRQ_SPI1);
        }
        if self.adc_irq {
            consider(IRQ_SARADC);
        }
        if self.spi2_pending {
            consider(IRQ_SPI2);
        }
        if self.uart_irq {
            consider(IRQ_UART1);
        }
        if self.usb_sof_irq {
            consider(IRQ_USB_SOF);
        }
        if self.usb_ctrl_irq {
            consider(IRQ_USB_CTRL);
        }
        for (i, t) in self.tmr.iter().enumerate() {
            if t.pending {
                consider(4 + i as u8);
            }
        }
        if self.alnk_pend & 0xf0 != 0 && self.alnk_con0 & 0x800 != 0 {
            consider(IRQ_ALNK0);
        }
        for b in 0..8u8 {
            if self.ilat & (1 << b) != 0 {
                consider(120 + b);
            }
        }
        best
    }

    // ---- registers ------------------------------------------------------

    /// where compiled code finds TIMER4's inputs (`Bus::jit_t4`), offsets from `Periph`
    pub(crate) fn jit_t4_layout() -> fm1_core::JitT4 {
        use std::mem::offset_of;
        let o = |x: usize| x as u32;
        fm1_core::JitT4 {
            addr: 0x10804,
            block: 0,
            cycles: o(offset_of!(Periph, cycles)),
            base: o(offset_of!(Periph, t4_base)),
            last: o(offset_of!(Periph, last_cnt_read)),
            streak: o(offset_of!(Periph, cnt_streak)),
            isr_last: o(offset_of!(Periph, isr_cnt_read)),
            isr_streak: o(offset_of!(Periph, isr_streak)),
            watch: o(offset_of!(Periph, t4_watch)),
            isr_watch: o(offset_of!(Periph, t4_isr_watch)),
            in_isr: o(offset_of!(Periph, in_isr)),
            core1: o(offset_of!(Periph, core1_load)),
            on: o(offset_of!(Periph, t4_con)),
            hz: o(offset_of!(Periph, t4_jit_hz)),
            rate: T4_HZ,
            close: std::env::var("FM1_HLE_T4_CLOSE").ok().and_then(|v| v.parse().ok()).unwrap_or(64),
        }
    }

    pub(crate) fn read_t4_count(&mut self) -> u32 {
        // compiled code may compute the count itself from now on (`jit_t4_layout`)
        self.t4_jit_hz = if self.cycle_ticks == 1 { self.hz } else { 0 };
        (self.t4_watch, self.t4_isr_watch) = (self.skip_idle, false);
        if self.t4_con & 1 == 0 {
            return 0;
        }
        // three reads close together outside ISRs: a polling loop.
        // (Reads inside an ISR neither count nor trigger: a single
        // main-loop read right after the tick ISR's own read once
        // skipped time in ui_input and the notes went silent.)
        if self.skip_idle && self.core1_load {
            // a third read in one run of core 1 reads the same count: a poll that gets
            // nowhere before its next run
            self.c1_cnt_reads = if self.cycles == self.c1_cnt_at { self.c1_cnt_reads + 1 } else { 0 };
            self.c1_cnt_at = self.cycles;
            self.core1_polls |= self.c1_cnt_reads >= 2;
        } else if self.skip_idle && !self.in_isr {
            if self.cycles - self.last_cnt_read < 64 {
                self.cnt_streak += 1;
            } else {
                self.cnt_streak = 0;
            }
            if self.cnt_streak >= 2 {
                // never past the next event, and at most 20 us at a
                // time: the loop re-checks its own deadline (an
                // uncapped jump once crossed a whole boot delay)
                let next = self.next_event().min(self.cycles + self.hz / 1_000_000 * t4_skip_us());
                if next > self.cycles + 1 {
                    self.skipped += next - 1 - self.cycles;
                    self.cycles = next - 1;
                    self.next_due = 0;
                }
            }
            self.last_cnt_read = self.cycles;
        }
        mul_div(self.cycles - self.t4_base, T4_HZ, self.hz)
    }

    /// Reads handled here; `None` = plain SFR storage.
    pub fn read(&mut self, addr: u32) -> Option<u32> {
        Some(match addr {
            0x10800 => self.t4_con,
            0x10808 => self.t4_prd,
            0x10804 => self.read_t4_count(),
            0x10400 | 0x10500 | 0x10600 | 0x10700 => {
                let t = &self.tmr[((addr - 0x10400) >> 8) as usize];
                t.con | if t.pending { 0x8000 } else { 0 }
            }
            0x10404 | 0x10504 | 0x10604 | 0x10704 => self.tmr_count(((addr - 0x10400) >> 8) as usize),
            0x10408 | 0x10508 | 0x10608 | 0x10708 => self.tmr[((addr - 0x10400) >> 8) as usize].prd,
            0x10900 => self.t5_con | if self.t5_pending { 0x8000 } else { 0 },
            0x10904 => {
                if self.t5_con & 1 != 0 && self.t5_next != u64::MAX {
                    let period = self.t5_period();
                    // (a tick the clock has run past before it is serviced, FM1_STRICT's fetch
                    // costs: the difference wraps to more than a period, the count has started over)
                    let into = period - self.t5_next.wrapping_sub(self.cycles).min(period);
                    ((into * T5_HZ / self.hz) % self.t5_prd.max(1) as u64) as u32
                } else {
                    0
                }
            }
            0x10908 => self.t5_prd,
            0x12e00 => (self.alnk_con0 & !0x8000) | (self.alnk_half << 15),
            0x12e04 => self.alnk_con1,
            0x12e08 => self.alnk_pend,
            0x12e0c => self.alnk_con3,
            0x12e1c => self.alnk_adr,
            0x12e20 => self.alnk_len,
            // conversions are instant: done (bit 7) once started. Bit 4 reads as written
            // (Felucca's `|= 0x40` read-modify-write must keep it); the stock scan's "skip
            // while bit 4" passes because its IRQ 24 handler writes CON = 0x40, then 0.
            0x13100 => (self.adc_con & !0x80) | if self.adc_done { 0x80 } else { 0 },
            // RES: the conversion's value, taken when it started (the FM-1's rows: their key then)
            0x13104 => self.adc_sample as u32,
            // the latch's set word reads the pending bits; its clear word reads 0: the stock
            // IRQ 122 handler acknowledges with `[0x1EEF1A4] |= 4`, and a read-back of every
            // pending bit there cleared a pending context switch too (a task ran on after
            // blocking and was queued on its wait list twice)
            0x1eef1a0 => self.ilat,
            0x1eef1a4 => 0,
            0x1eef100..=0x1eef17f => self.icfg[((addr - 0x1eef100) / 4) as usize],
            0x1eef300..=0x1eef37f => self.icfg1[((addr - 0x1eef300) / 4) as usize],
            0x1eef0ec => self.tick_ctl | if self.tick_pending { 0x80 } else { 0 },
            0x1eef0f0 => {
                // how far into the period, in the period register's units
                if self.tick_next == u64::MAX {
                    0
                } else {
                    let into = (self.cycles - self.tick_start).min(self.tick_period());
                    mul_div(into, self.tick_prd as u64, self.tick_period())
                }
            }
            0x1eef0f4 => self.tick_prd,
            0x12100 => {
                let u = &self.uart;
                u.con0 | (u.otpnd as u32) << 11 | (u.rpnd as u32) << 14 | (u.tpnd as u32) << 15
            }
            0x1211c => self.uart.rxsadr,
            0x12120 => self.uart.rxeadr,
            0x12124 => self.uart.rxcnt,
            0x12110 => self.uart.otcnt,
            0x12128 => self.uart.hrxcnt,
            0x50004 if self.board == crate::Board::Smk37 => self.smk_pa_in(),
            0x501c4 if self.board == crate::Board::Smk37 => self.smk_ph_in(),
            0x50004 => self.pa_in(),
            0x50044 => self.pb_in(),
            _ => return None,
        })
    }

    /// Writes handled here; returns false for plain SFR storage.
    pub fn write(&mut self, addr: u32, v: u32) -> bool {
        // a timer or DMA may have been (re)programmed: the runner services the SoC before the
        // next instruction (leaving compiled code). Not for the FM-1's ADC: its conversions are
        // instant, so a write there changes only whether IRQ 24 is raised (then it does).
        // OberVave converts ~1 M times a second, 5 writes each: every one left the JIT.
        // Nor for the port pins (the key matrix's shift registers, the LED lines: nothing timed;
        // Felucca and its forks scan the matrix with ~0.5 M writes a second) but PD0, the flash
        // chip select, nor for the counters' words that ignore writes (the stock firmware's core
        // 1 writes TIMER5's ~1.3 M times a second).
        let untimed = matches!(addr, 0x13100 | 0x13104) && self.board != crate::Board::Smk37
            || matches!(addr, 0x50000..=0x501ff) && addr != 0x500c0
            || matches!(addr, 0x10808 | 0x10904);
        if !untimed {
            self.next_due = 0;
        }
        match addr {
            0x10800 => {
                if self.t4_con & 1 == 0 && v & 1 != 0 {
                    self.t4_base = self.cycles;
                }
                self.t4_con = v & !0x4000;
            }
            0x10804 => self.t4_base = self.cycles,
            0x10808 => self.t4_prd = v,
            0x10900 => {
                if v & 0x4000 != 0 {
                    self.t5_pending = false;
                }
                let was = self.t5_con & 1;
                self.t5_con = v & !0xc000;
                if was == 0 && v & 1 != 0 {
                    self.t5_next = self.cycles + self.t5_period();
                } else if v & 1 == 0 {
                    self.t5_next = u64::MAX;
                }
            }
            0x10904 => {}
            0x10908 => self.t5_prd = v,
            0x10400 | 0x10500 | 0x10600 | 0x10700 => {
                let i = ((addr - 0x10400) >> 8) as usize;
                if v & 0x4000 != 0 {
                    self.tmr[i].pending = false;
                }
                // (the interrupt handler's CON |= 1 << 14 changes nothing else: the count goes on.
                // A new mode or prescaler counts on from where it is.)
                if v & !0xc000 != self.tmr[i].con {
                    self.tmr[i].cnt0 = self.tmr_count(i);
                    self.tmr[i].con = v & !0xc000;
                    self.tmr_arm(i);
                }
            }
            0x10404 | 0x10504 | 0x10604 | 0x10704 => {
                let i = ((addr - 0x10400) >> 8) as usize;
                self.tmr[i].cnt0 = v;
                self.tmr_arm(i);
            }
            0x10408 | 0x10508 | 0x10608 | 0x10708 => {
                let i = ((addr - 0x10400) >> 8) as usize;
                self.tmr[i].cnt0 = self.tmr_count(i);
                self.tmr[i].prd = v;
                self.tmr_arm(i);
            }
            0x12e00 => {
                let was = self.alnk_con0 & 0x800;
                self.alnk_con0 = v & 0xffff & !0x8000;
                if was == 0 && v & 0x800 != 0 {
                    self.alnk_half = 0;
                    self.alnk_next = self.cycles + self.half_period();
                } else if v & 0x800 == 0 {
                    self.alnk_next = u64::MAX;
                }
            }
            0x12e04 => self.alnk_con1 = v & 0xffff,
            0x12e08 => self.alnk_pend &= !((v & 0xf) << 4), // bits 0-3 clear pendings 4-7
            0x12e0c => self.alnk_con3 = v & 0xff,
            0x12e1c => self.alnk_adr = v,
            0x12e20 => self.alnk_len = v & 0xffff,
            0x13100 => {
                // bit 6 with bit 4 (enable) starts a conversion, which finishes at once; with
                // bit 5 it raises IRQ 24 (the stock driver reads RES in that handler). Bit 6
                // without bit 4 acknowledges (`CON = 0x40`).
                if v & 0x40 != 0 {
                    if v & 0x10 != 0 {
                        if self.board == crate::Board::Smk37 {
                            // SMK-37: sampled now, from the mux address latched now; done ~40 us
                            // later (the hardware map's SMK timing), IRQ 24 then if enabled
                            let ch = (v >> 8) & 0xf;
                            self.adc_sample = self.smk.adc(ch).unwrap_or(self.adc_value[ch as usize]);
                            self.adc_done = false;
                            self.adc_irq = false;
                            self.adc_next = self.cycles + (self.hz / 25_000).max(1);
                            self.next_due = 0;
                        } else {
                            let ch = (v >> 8) & 0xf;
                            self.adc_sample = self.row_reading(ch).unwrap_or(self.adc_value[ch as usize]);
                            self.adc_done = true;
                            if self.adc_irq != (v & 0x20 != 0) {
                                self.next_due = 0;
                            }
                            self.adc_irq = v & 0x20 != 0;
                        }
                    } else {
                        if self.adc_irq {
                            self.next_due = 0;
                        }
                        self.adc_done = false;
                        self.adc_irq = false;
                    }
                }
                self.adc_con = v;
            }
            0x13104 => {}
            0x1eef100..=0x1eef17f => self.icfg[((addr - 0x1eef100) / 4) as usize] = v,
            0x1eef300..=0x1eef37f => self.icfg1[((addr - 0x1eef300) / 4) as usize] = v,
            0x1eef0ec => {
                if v & 0x40 != 0 {
                    self.tick_pending = false;
                }
                let was = self.tick_ctl & 1;
                self.tick_ctl = v & 0x3f;
                if was == 0 && v & 1 != 0 {
                    self.tick_start = self.cycles;
                    self.tick_next = self.cycles + self.tick_period();
                } else if v & 1 == 0 {
                    self.tick_next = u64::MAX;
                }
            }
            0x1eef0f0 => {
                self.tick_start = self.cycles;
                if self.tick_next != u64::MAX {
                    self.tick_next = self.cycles + self.tick_period();
                }
            }
            0x1eef0f4 => self.tick_prd = v,
            0x1eef1a0 => self.ilat |= v,
            0x1eef1a4 => self.ilat &= !v,
            0x12100 => {
                let u = &mut self.uart;
                if v & 0x80 != 0 {
                    u.hrxcnt = u.since;
                    u.since = 0;
                }
                if v & 0x400 != 0 {
                    u.otpnd = false;
                }
                if v & 0x1000 != 0 {
                    u.rpnd = false;
                }
                if v & 0x2000 != 0 {
                    u.tpnd = false;
                }
                u.con0 = v & 0xffff & !0xfc80;
                self.uart_update();
            }
            // the ring's start resets the DMA's write position
            0x1211c => {
                self.uart.rxsadr = v;
                self.uart.wr = 0;
            }
            0x12120 => self.uart.rxeadr = v,
            0x12124 => self.uart.rxcnt = v & 0xffff,
            0x12110 => self.uart.otcnt = v,
            // TX DMA count: sent at once (MIDI thru has no pin here)
            0x12118 => {
                self.uart.tpnd = true;
                self.uart_update();
                return false;
            }
            0x50000 if self.board == crate::Board::Smk37 => {
                // PA1's rising edge latches the 595 chain (SPI2 shifts it)
                if self.pa_out & 2 == 0 && v & 2 != 0 {
                    self.smk.latch();
                }
                self.pa_out = v;
            }
            0x501c0 if self.board == crate::Board::Smk37 => self.ph_out = v,
            0x50000 => {
                self.led_credit();
                self.pa_write(v);
            }
            // (also kept as plain SFRs: the rows' readings need them)
            0x50008 => {
                self.pa_dir = v;
                return false;
            }
            0x50010 => {
                self.pa_pu = v;
                return false;
            }
            0x50018 => {
                self.pa_hd0 = v;
                return false;
            }
            0x5001c => {
                self.pa_hd = v;
                return false;
            }
            0x501c0 => {
                self.led_credit();
                self.ph_out = v;
            }
            _ => return false,
        }
        true
    }

    // ---- LEDs ---------------------------------------------------------------
    // LED lines PA9, PA10, PH6, PH9 light the LED in the latched column on
    // row bit 1, 2, 3, 4 (hal/fm1_input.h fm1__led_lines); the LED belongs to
    // the key or button at that (row, column) of the matrix.

    fn led_credit(&mut self) {
        let dt = self.cycles - self.led_last;
        self.led_last = self.cycles;
        if dt == 0 {
            return;
        }
        let lines = ((self.pa_out >> 8) & 2) | ((self.pa_out >> 8) & 4) | ((self.ph_out >> 3) & 8) | ((self.ph_out >> 5) & 16);
        if lines == 0 {
            return;
        }
        // the same lines and column as last time: the time adds up, and the LEDs it lights are
        // charged when the state changes or the fractions are taken (Felucca's matrix scan writes
        // the port half a million times a second, most without a change)
        let key = (lines, self.sr_latched);
        if key == self.led_key {
            self.led_pend += dt;
            return;
        }
        self.led_flush();
        self.led_key = key;
        self.led_pend = dt;
    }

    /// Charge the time pending for the LED state last credited to its LEDs.
    fn led_flush(&mut self) {
        let (lines, latched) = self.led_key;
        let dt = std::mem::take(&mut self.led_pend);
        if dt == 0 {
            return;
        }
        for col in 0..11usize {
            if latched & (1 << col) != 0 {
                continue;
            }
            for (row, keys) in KEYMAP.iter().enumerate().take(5).skip(1) {
                if lines & (1 << row) != 0 {
                    let id = keys[col];
                    if id >= 0 {
                        self.led_acc[id as usize] += dt;
                    }
                }
            }
        }
    }

    /// The fraction of time each LED was lit since the last `led_take`, which goes on counting.
    pub fn led_peek(&mut self) -> [f32; 41] {
        self.led_credit();
        self.led_flush();
        let span = (self.cycles - self.led_since).max(1) as f32;
        std::array::from_fn(|i| self.led_acc[i] as f32 / span)
    }

    /// The fraction of time each LED was lit since the last call.
    pub fn led_take(&mut self) -> [f32; 41] {
        let out = self.led_peek();
        self.led_since = self.cycles;
        self.led_acc = [0; 41];
        out
    }

    /// The LEDs as an eye sees them, for a panel to draw: each LED's lit fraction since the last
    /// call (`led_take`), averaged over about LED_SEEN_S of emulated time; a jump of more than
    /// LED_STEP (a LED lit or put out) shows at once.
    pub fn led_shown(&mut self) -> [f32; 41] {
        let span = (self.cycles - self.led_since) as f32 / self.hz as f32;
        let now = self.led_take();
        let k = 1.0 - (-span / LED_SEEN_S).exp();
        for (avg, now) in self.led_avg.iter_mut().zip(now) {
            *avg = if (now - *avg).abs() > LED_STEP { now } else { *avg + k * (now - *avg) };
        }
        self.led_avg
    }

    // ---- key matrix -----------------------------------------------------

    /// cpu0 executed `idle` (it sleeps until an interrupt): with `skip_idle` and nothing
    /// pending, time jumps to just before the next event, where the interrupt that wakes it
    /// comes from. The stock firmware's idle task runs it on every pass.
    pub fn idle(&mut self) {
        if !self.skip_idle || self.any_pending() {
            return;
        }
        let next = self.next_event();
        if next != u64::MAX && next > self.cycles + 1 {
            self.skipped += next - 1 - self.cycles;
            self.cycles = next - 1;
            self.next_due = 0;
        }
    }

    /// An SPI1 transfer of `bytes` started at BAUD `baud` (the clock 60 MHz / (baud + 1): ~12 MHz at 4
    /// for the LCD, 6.67 MHz at 8 for the SMK-37's pad LEDs); with `irq` IRQ 16 at its end.
    /// BAUD is the firmware's word, kept whole: a divider past 60 M clocks at 1 Hz, the slowest
    /// (a clock of 0 would divide by it).
    pub fn spi1_start(&mut self, bytes: u32, baud: u32, irq: bool) {
        let clk = (60_000_000 / (baud as u64 + 1)).max(1);
        let wire = (bytes.max(1) as u64 * 8 * self.hz / clk).max(1);
        self.spi1_wire += wire;
        // (FM1_HLE_LCD) the FM-1's LCD: the transfer ends as soon as its driver can take it
        let dur = if self.board == crate::Board::Fm1 && crate::hle::lcd() {
            let d = crate::hle::lcd_div();
            wire.min(if d == 0 { crate::hle::lcd_cyc() } else { (wire / d).max(crate::hle::lcd_cyc()) })
        } else {
            wire
        };
        self.spi1_done_at = self.cycles + dur;
        if irq {
            self.hst[crate::hle::ST_SPI1_IRQ] += 1;
        }
        if irq {
            self.spi1_irq_at = self.spi1_done_at;
            self.next_due = 0;
        }
    }

    /// CON bit 13 cleared: IRQ 16 neither stays raised nor comes at the transfer's end.
    pub fn spi1_irq_off(&mut self) {
        self.spi1_pending = false;
        self.spi1_irq_at = u64::MAX;
    }

    /// A SPI2 transfer of `bytes` started (with its interrupt enabled when `irq`): it takes
    /// 16 * (baud + 1) peripheral clocks a byte (48 MHz assumed), so the stock firmware's
    /// interrupt-driven column scan runs at a hardware-like pace instead of back to back.
    pub fn spi2_start(&mut self, bytes: u32, baud: u32, irq: bool) {
        self.next_due = 0;
        if irq {
            // (the count and BAUD are the firmware's words, any 32 bits: past what 64 hold, the
            // transfer's end is never)
            let clocks = (bytes.max(1) as u64 * 16).saturating_mul(baud as u64 + 1);
            let dur = match clocks.checked_mul(self.hz) {
                Some(p) => p / 48_000_000,
                None => (clocks as u128 * self.hz as u128 / 48_000_000).min(u64::MAX as u128) as u64,
            };
            self.spi2_next = self.cycles.saturating_add(dur.max(1));
            self.hst[crate::hle::ST_SPI2_IRQ] += 1;
            self.scan_held_hw = 0;
            // (FM1_HLE_SCAN) a new sweep begins: with the panel quiet, at the heartbeat's pace
            if self.scan_sweep_done && self.board == crate::Board::Fm1 && crate::hle::scan() {
                self.scan_sweep_done = false;
                if self.cycles >= self.scan_quiet_from && self.enc_pending.iter().all(|&p| p == 0) {
                    let at = self.scan_last_start.saturating_add(self.hz / crate::hle::scan_hz());
                    if at > self.spi2_next {
                        self.scan_held_hw = self.spi2_next;
                        self.spi2_next = at;
                        self.hst[crate::hle::ST_SWEEP_HELD] += 1;
                    }
                }
                self.scan_last_start = self.spi2_next;
            }
        } else {
            self.hst[crate::hle::ST_SPI2_POLL] += 1;
        }
    }

    /// the panel's input changed: the key scan runs at hardware pace for a while, and a
    /// sweep held for the heartbeat starts now (no later than its hardware time)
    fn scan_input_changed(&mut self) {
        self.scan_quiet_from = self.cycles.saturating_add(self.hz / 1000 * crate::hle::scan_hold_ms());
        if self.scan_held_hw != 0 && self.spi2_next != u64::MAX {
            self.spi2_next = self.scan_held_hw.max(self.cycles + 1);
            self.scan_last_start = self.spi2_next;
            self.scan_held_hw = 0;
            self.next_due = 0;
        }
    }

    /// A byte clocked into the 74HC595 chain by SPI2, MSB first (the stock firmware drives
    /// the matrix columns this way; Felucca bit-bangs SER/SRCLK on PA4/PA3). RCLK (PA1)
    /// still latches.
    pub fn sr_shift_byte(&mut self, b: u8) {
        if self.board == crate::Board::Smk37 {
            return self.smk.spi2_byte(b);
        }
        for bit in (0..8).rev() {
            self.sr_shift = (self.sr_shift << 1) | ((b >> bit) & 1) as u16;
        }
    }

    /// (`Soc::jit_gpio_a`) the offsets of `pa_out` (u32) and `sr_shift` (u16)
    pub(crate) fn adc_layout() -> crate::JitAdc {
        use std::mem::offset_of;
        crate::JitAdc {
            fast: 0,
            periph: 0,
            con: offset_of!(Periph, adc_con) as u32,
            value: offset_of!(Periph, adc_value) as u32,
            done: offset_of!(Periph, adc_done) as u32,
            irq: offset_of!(Periph, adc_irq) as u32,
            sample: offset_of!(Periph, adc_sample) as u32,
        }
    }

    pub(crate) fn gpio_a_layout() -> (u32, u32, u32) {
        (std::mem::offset_of!(Periph, pa_out) as u32, std::mem::offset_of!(Periph, sr_shift) as u32, std::mem::offset_of!(Periph, ph_out) as u32)
    }

    fn pa_write(&mut self, v: u32) {
        let old = self.pa_out;
        self.pa_out = v;
        if old & 8 == 0 && v & 8 != 0 {
            // SRCLK rising edge: shift SER (PA4) in, MSB first
            self.sr_shift = (self.sr_shift << 1) | ((v >> 4) & 1) as u16;
        }
        if old & 2 == 0 && v & 2 != 0 {
            // RCLK rising edge: outputs follow the shift register
            self.sr_latched = self.sr_shift;
            self.hst[crate::hle::ST_LATCH] += 1;
            if self.in_isr {
                self.hst[crate::hle::ST_LATCH_ISR] += 1;
            }
            // a sweep: every one of the 11 columns selected (driven low) at least once
            self.scan_swept |= !self.sr_latched & 0x7ff;
            if self.scan_swept == 0x7ff {
                self.scan_swept = 0;
                self.scan_sweep_done = true;
                self.hst[crate::hle::ST_SWEEP] += 1;
            }
        }
    }

    fn ms_cycles(&self, ms: f64) -> u64 {
        (self.hz as f64 * ms / 1000.0) as u64
    }

    /// ADC channel 0 / 1 (row PA7 / PA8): the key in the latched column, through the row's
    /// pull-up or its driver (the module notes). None: not a row, or a row neither pulled up nor
    /// driven (the channel's adc_value then, as before).
    fn row_reading(&mut self, ch: u32) -> Option<u16> {
        let (row, pin) = match ch { 0 => (3usize, 7u32), 1 => (4usize, 8u32), _ => return None };
        let m = 1u32 << pin;
        let rs = if self.pa_dir & m == 0 {
            if self.pa_out & m == 0 {
                return Some(0);
            }
            [312.0, 132.0, 51.0, 35.0][((self.pa_hd0 & m != 0) as usize) | ((self.pa_hd & m != 0) as usize) << 1]
        } else if self.pa_pu & m != 0 {
            10_000.0
        } else {
            return None;
        };
        let t = self.cycles;
        let mut v = 1023.0f32;
        for (col, &id) in KEYMAP[row].iter().enumerate() {
            if self.sr_latched & (1 << col) == 0 && id >= 0 {
                v = v.min(pill_reading(self.key_force[id as usize].at(t), rs));
            }
        }
        self.adc_noise = self.adc_noise.wrapping_mul(1_103_515_245).wrapping_add(12345);
        let n = if self.adc_quiet { 0.0 } else { ((self.adc_noise >> 16) % 3) as f32 - 1.0 };
        Some((v + if v < 1023.0 { n } else { 0.0 }).round().clamp(0.0, 1023.0) as u16)
    }

    /// Row bits (0..5) pulled low by a closed contact in a selected column.
    fn closed_rows(&self) -> u32 {
        let mut rows = 0u32;
        // the selected columns (active low), usually one: called twice per matrix step (Baud
        // Girl reads the rows ~145,000 times a second), so only those are walked
        let mut sel = !self.sr_latched & 0x7ff;
        while sel != 0 {
            let col = sel.trailing_zeros() as usize;
            sel &= sel - 1;
            for (row, keys) in KEYMAP.iter().enumerate() {
                let id = keys[col];
                if id >= 0 && self.keys_down[id as usize] {
                    rows |= 1 << row;
                }
            }
            for (i, e) in ENC.iter().enumerate() {
                let (a, b) = GRAY[self.enc_state[i] as usize];
                if e[0] as usize == col && a != 0 {
                    rows |= 1 << e[1];
                }
                if e[2] as usize == col && b != 0 {
                    rows |= 1 << e[3];
                }
            }
        }
        rows
    }

    fn pa_in(&self) -> u32 {
        let r = self.closed_rows();
        // row 0 = PA0, rows 1-4 = PA5..PA8; everything else reads as pulled up
        let low = (r & 1) | ((r & 0x1e) << 4);
        (self.pa_out | 0xffff) & !low
    }

    /// SMK-37: the matrix rows closed in the latched column(s).
    fn smk_rows(&self) -> u32 {
        self.smk.rows(self.cycles, |i| {
            let (a, b) = GRAY[self.enc_state[i] as usize];
            (a != 0, b != 0)
        })
    }

    /// SMK-37 rows 0..4 on PA2, PA5..PA7, PA9 (pulled up: low = closed).
    fn smk_pa_in(&self) -> u32 {
        let r = self.smk_rows();
        let low = (r & 1) << 2 | (r & 0xe) << 4 | (r & 0x10) << 5;
        (self.pa_out | 0xffff) & !low
    }

    /// SMK-37 rows 5..7 on PH6, PH8, PH9.
    fn smk_ph_in(&self) -> u32 {
        let r = self.smk_rows();
        let low = (r & 0x20) << 1 | (r & 0xc0) << 2;
        (self.ph_out | 0xffff) & !low
    }

    fn pb_in(&self) -> u32 {
        let r = self.closed_rows();
        0xffff & !(((r >> 5) & 1) << 7)
    }
}

/// The names printed on the panel mapped to matrix key ids. SCL is Felucca's name (panel.c) for
/// the button printed SEL, and what this took before: both are that button.
pub fn key_id(name: &str) -> Option<u8> {
    let n = name.to_ascii_uppercase();
    let buttons = [
        ("OCTDN", 0), ("OCTUP", 1), ("FX", 2), ("SEL", 3), ("SCL", 3), ("ENV", 4), ("LFO", 5), ("EDIT", 6),
        ("GLO", 7), ("HOME", 8), ("SAVE", 9), ("ARP", 10), ("SEQ", 11), ("PLAY", 12), ("REC", 13),
    ];
    if let Some((_, id)) = buttons.iter().find(|(b, _)| *b == n) {
        return Some(*id);
    }
    if let Some(k) = n.strip_prefix('K') {
        return k.parse::<u8>().ok().filter(|&k| k < 41);
    }
    if let Some(k) = note_name(&n) {
        return Some(14 + k);
    }
    if let Some(note) = n.strip_prefix('N') {
        // note keys: n0 = F3 .. n26 = G5
        return note.parse::<u8>().ok().filter(|&k| k < 27).map(|k| 14 + k);
    }
    None
}

/// Encoder names (panel.c PANEL_DEFAULT) to matrix encoder index.
pub fn enc_id(name: &str) -> Option<u8> {
    let n = name.to_ascii_uppercase();
    match n.as_str() {
        "SELECT" => Some(0),
        "ALGO" | "ALGORITHM" => Some(1),
        "PRESET" | "PRESETS" => Some(6),
        "K1" => Some(2),
        "K2" => Some(3),
        "K3" => Some(4),
        "K4" => Some(5),
        _ => n.strip_prefix("ENC").and_then(|e| e.parse::<u8>().ok()).filter(|&e| e < 7),
    }
}

/// `C4`, `F#3`, `Bb4` -> note-key index (0 = F3 .. 26 = G5).
fn note_name(n: &str) -> Option<u8> {
    let b = n.as_bytes();
    let base = match *b.first()? {
        b'C' => 0, b'D' => 2, b'E' => 4, b'F' => 5, b'G' => 7, b'A' => 9, b'B' => 11,
        _ => return None,
    };
    let (acc, rest) = match b.get(1) {
        Some(b'#') => (1, &n[2..]),
        Some(b'B') if b.len() == 3 => (-1, &n[2..]), // "BB4" after uppercasing = Bb4
        _ => (0, &n[1..]),
    };
    let oct: i32 = rest.parse().ok()?;
    let midi = (oct + 1) * 12 + base + acc;
    let k = midi - 53; // F3 = MIDI 53
    (0..27).contains(&k).then_some(k as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_button_printed_sel_goes_by_felucca_s_name_for_it_too() {
        assert_eq!(key_id("sel"), Some(3));
        assert_eq!(key_id("SCL"), Some(3));
        assert_eq!(key_id("env"), Some(4));
        assert_eq!(enc_id("select"), Some(0));
    }

    /// One conversion on ADC channel `ch`, as hal/fm1_adc.h starts and takes it.
    fn convert(p: &mut Periph, ch: u32) -> u32 {
        p.write(0x13100, 0x40 | ch << 8 | 0x0e);
        p.write(0x13100, 0x40 | 0x10 | ch << 8 | 0x0e);
        p.read(0x13104).unwrap()
    }

    #[test]
    fn the_rows_read_a_keys_pill() {
        let mut p = Periph::default();
        let ms = p.hz / 1000;
        // row PA7 an input with its pull-up, column 0 latched: key 9 (id 23)
        p.write(0x50008, 1 << 7);
        p.write(0x50010, 1 << 7);
        p.sr_latched = !1;
        assert_eq!(convert(&mut p, 0), 1023, "open");
        p.apply(&Action::KeyVel { vel: 127 });
        p.apply(&Action::Key { id: 23, down: true });
        p.cycles += 2 * ms;
        assert!((193..=196).contains(&convert(&mut p, 0)), "firmly pressed, pulled up: the diode and a little");
        // driven high at the strongest (HD0 + HD): ~806 firm
        p.write(0x50008, 0);
        p.pa_out |= 1 << 7;
        p.write(0x50018, 1 << 7);
        p.write(0x5001c, 1 << 7);
        let firm = convert(&mut p, 0);
        assert!((804..=808).contains(&firm), "{firm}");
        p.apply(&Action::Key { id: 23, down: false });
        p.cycles += 10 * ms;
        assert_eq!(convert(&mut p, 0), 1023, "lifted");
        p.apply(&Action::KeyVel { vel: 1 });
        p.apply(&Action::Key { id: 23, down: true });
        p.cycles += 2 * ms;
        let light = convert(&mut p, 0);
        assert!((1004..=1012).contains(&light), "a light press reads higher: {light}");
        p.apply(&Action::Pressure { id: 23, vel: 127 });
        p.cycles += 25 * ms;
        assert!(convert(&mut p, 0) < 810, "pressed harder");
        p.sr_latched = !2;
        assert_eq!(convert(&mut p, 0), 1023, "another column: its key is open");
        p.pa_out &= !(1 << 7);
        assert_eq!(convert(&mut p, 0), 0, "driven low");
        assert_eq!(convert(&mut p, 4), 900, "the MASTER pot as before");
    }

    /// Advance to `cycle`, collecting the bytes the UART's DMA wrote.
    fn run_to(p: &mut Periph, cycle: u64, got: &mut Vec<(u32, u8)>) {
        while p.cycles < cycle {
            let step = p.next_event().min(cycle).max(p.cycles + 1) - p.cycles;
            if let Some(w) = p.advance(step).uart_rx {
                got.push(w);
            }
        }
    }

    #[test]
    fn uart_midi_in_dma_latch_and_timeout() {
        let mut p = Periph::default();
        // Felucca's set-up (hal/fm1_uart.h) with a 4-byte ring, plus the RX and timeout IRQs
        p.write(0x1211c, 0x1000);
        p.write(0x12120, 0x1004);
        p.write(0x12124, 4);
        p.write(0x12110, 48_000); // 1 ms of silence
        p.write(0x12100, 0x40 | 0x08 | 0x20 | 1);
        for b in [0x90, 0x3c, 0x64, 0x80, 0x3c] {
            p.apply(&Action::Midi { b });
        }
        let byte = p.midi_byte_time();
        let mut got = Vec::new();
        run_to(&mut p, 3 * byte, &mut got);
        assert_eq!(got, [(0x1000, 0x90), (0x1001, 0x3c), (0x1002, 0x64)]); // a byte time apart
        assert!(p.pending_irq_for(0).is_none() && !p.any_pending()); // IRQ 20 not enabled yet
        p.icfg[(IRQ_UART1 >> 3) as usize] |= 1 << ((IRQ_UART1 & 7) * 4);
        run_to(&mut p, 5 * byte, &mut got);
        assert_eq!(got[3..], [(0x1003, 0x80), (0x1000, 0x3c)]); // the ring wraps
        assert_eq!(p.read(0x12100).unwrap() & 0x4000, 0x4000); // RXCNT (4) bytes: RX pending
        assert_eq!(p.pending_irq_for(0).map(|(n, _)| n), Some(IRQ_UART1));
        // the handler's acknowledge: latch the count, clear the pending
        let con = p.read(0x12100).unwrap();
        p.write(0x12100, con | 0x80);
        let con = p.read(0x12100).unwrap();
        p.write(0x12100, con | 0x1000);
        assert_eq!(p.read(0x12128), Some(5));
        assert!(p.pending_irq_for(0).is_none());
        // a millisecond of silence after the last byte: the timeout
        let ms = p.hz / 1000;
        run_to(&mut p, 5 * byte + ms + 1, &mut got);
        assert_eq!(p.read(0x12100).unwrap() & 0x800, 0x800);
        assert_eq!(p.pending_irq_for(0).map(|(n, _)| n), Some(IRQ_UART1));
        let con = p.read(0x12100).unwrap();
        p.write(0x12100, con | 0x80 | 0x400);
        assert_eq!(p.read(0x12128), Some(0));
        assert!(p.pending_irq_for(0).is_none());
        // with the UART off a byte is dropped
        p.write(0x12100, 0);
        p.apply(&Action::Midi { b: 0xf8 });
        run_to(&mut p, 7 * byte + ms, &mut got);
        assert_eq!((got.len(), p.midi_dropped()), (5, 1));
    }

    #[test]
    fn audio_frames_follow_the_dac_clock() {
        // 24 MHz / 544 = 44117.6 frames per second, however fast the CPU runs
        assert_eq!(Periph::audio_frames_at(0, CPU_HZ), 0);
        assert_eq!(Periph::audio_frames_at(5440, CPU_HZ), 1);
        assert_eq!(Periph::audio_frames_at(CPU_HZ, CPU_HZ), 44_117);
        assert_eq!(Periph::audio_frames_at(160_000_000, 160_000_000), 44_117);
        assert_eq!(Periph::audio_frames_at(60 * 60 * CPU_HZ, CPU_HZ), 60 * 60 * 44_117 + 2329);
    }

    #[test]
    fn a_timer_keeps_the_crystals_time_at_any_cpu_clock() {
        // TIMER1 from the 24 MHz crystal, PRD 48000: the stock firmware's 2 ms engine tick
        for hz in [60_000_000, 80_000_000, 100_000_000, 120_000_000, 160_000_000, 200_000_000, 240_000_000] {
            for prescaler in [0, 4, 1] {
                let div = TMR_DIV[prescaler as usize] as u32;
                let mut p = Periph { hz, ..Periph::default() };
                p.write(0x10508, 48_000 / div);
                p.write(0x10500, prescaler << 4 | 1);
                let period = 2 * hz / 1000;
                p.advance(period / 2);
                assert_eq!(p.read(0x10504), Some(24_000 / div), "{hz} Hz / {div}: the count half way");
                p.advance(period / 2 - 1);
                assert!(!p.tmr[1].pending, "{hz} Hz / {div}: early");
                p.advance(1);
                assert!(p.tmr[1].pending, "{hz} Hz / {div}: on time");
                p.tmr[1].pending = false;
                p.advance(period);
                assert!(p.tmr[1].pending, "{hz} Hz / {div}: the next period on time");
            }
        }
    }

    #[test]
    fn a_timer_s_periods_add_up_exactly_through_late_pending_clears() {
        // TIMER1 at one 44.1 kHz sample (PRD 544): at 100 MHz a period is 2266.67 cycles. Each
        // interrupt is cleared 300 cycles late, as a handler does (CON |= 1 << 14), and the
        // N-th still falls on the cycle N periods' counts are reached on, 10000 periods on.
        let hz = 100_000_000u64;
        let mut p = Periph { hz, ..Periph::default() };
        p.write(0x10508, 544);
        p.write(0x10500, 1);
        let con = p.read(0x10500).unwrap();
        for n in 1..=10_000u64 {
            let want = ((n * 544) as u128 * hz as u128).div_ceil(T4_HZ as u128) as u64;
            p.advance(want - 1 - p.cycles);
            assert!(!p.tmr[1].pending, "interrupt {n}: early");
            p.advance(1);
            assert!(p.tmr[1].pending, "interrupt {n}: on cycle {want}");
            p.advance(300);
            assert_eq!(p.read(0x10504), Some((300 * T4_HZ / hz) as u32), "interrupt {n}: the count went on");
            p.write(0x10500, con | 0x4000);
            assert!(!p.tmr[1].pending);
        }
    }

    #[test]
    fn a_timer_counts_on_through_a_new_prescaler_or_period() {
        let mut p = Periph { hz: 240_000_000, ..Periph::default() };
        p.write(0x10508, 48_000);
        p.write(0x10500, 1);
        p.advance(240_000); // 1 ms: 24000 counts
        assert_eq!(p.read(0x10504), Some(24_000));
        p.write(0x10500, 4 << 4 | 1); // the prescaler /2: on from 24000, at half the rate
        p.advance(240_000);
        assert_eq!(p.read(0x10504), Some(36_000));
        p.write(0x10508, 40_000); // a shorter period: 4000 counts from here (8000 crystal ticks)
        p.advance(80_000 - 1);
        assert!(!p.tmr[1].pending);
        p.advance(1);
        assert!(p.tmr[1].pending);
    }

    #[test]
    fn led_peek_reads_the_fractions_without_taking_them() {
        // LED 5 lit for half of the 1000 cycles since the last take
        let mut p = Periph { cycles: 1000, led_last: 1000, ..Periph::default() };
        p.led_acc[5] = 500;
        assert_eq!(p.led_peek()[5], 0.5);
        assert_eq!(p.led_peek()[5], 0.5, "a peek leaves the window alone");
        assert_eq!(p.led_take()[5], 0.5, "the take still covers all of it");
        p.cycles = 2000;
        p.led_last = 2000;
        assert_eq!(p.led_take()[5], 0.0, "the take did reset it");
    }

    /// LED 5 lit `lit(t0, t1)` cycles of each 16 ms frame: (its lit fraction, its `led_shown`)
    /// for each frame once the average has settled.
    fn led_frames(lit: impl Fn(u64, u64) -> u64) -> Vec<(f32, f32)> {
        let mut p = Periph::default();
        let frame = p.cycle_of_ms(16);
        (0..2500 / 16)
            .map(|_| {
                p.led_acc[5] = lit(p.cycles, p.cycles + frame);
                p.cycles += frame;
                p.led_last = p.cycles;
                (p.led_acc[5] as f32 / frame as f32, p.led_shown()[5])
            })
            .skip(500 / 16)
            .collect()
    }

    fn swing(v: impl Iterator<Item = f32> + Clone) -> f32 {
        v.clone().fold(0.0, f32::max) / v.fold(f32::MAX, f32::min)
    }

    #[test]
    fn a_dim_led_whose_pulses_fall_unevenly_into_frames_looks_steady() {
        // a 45 us pulse every 2.4 ms: 6 or 7 pulses in a 16 ms frame
        let (period, width) = (CPU_HZ * 24 / 10_000, CPU_HZ * 45 / 1_000_000);
        let f = led_frames(|t0, t1| (t1 / period - t0 / period) * width);
        assert!(swing(f.iter().map(|x| x.0)) > 1.1, "a frame's fraction swings");
        assert!(swing(f.iter().map(|x| x.1)) < 1.05, "led_shown holds still");
        let mean = f.iter().map(|x| x.1).sum::<f32>() / f.len() as f32;
        assert!((mean / (width as f32 / period as f32) - 1.0).abs() < 0.02, "at the LED's duty");
    }

    #[test]
    fn a_led_blinking_on_the_beat_still_blinks() {
        // lit 64 ms of each 112 ms, at the matrix's full fraction (1 column in 11)
        let f = led_frames(|t0, t1| if t0 % (CPU_HZ * 112 / 1000) < CPU_HZ * 64 / 1000 { (t1 - t0) / 11 } else { 0 });
        assert!(swing(f.iter().map(|x| x.1)) > 2.0, "led_shown still goes dark and bright");
    }

    #[test]
    fn a_pressed_button_lights_and_goes_out_at_once() {
        // dark, lit at the matrix's full fraction from 1 s, dark again from 2 s
        let full = |t0: u64, t1: u64| (t1 - t0) / 11;
        let f = led_frames(|t0, t1| if (CPU_HZ..2 * CPU_HZ).contains(&t0) { full(t0, t1) } else { 0 });
        let lit = f.iter().position(|x| x.0 > 0.0).unwrap();
        assert!(f[lit].1 > 0.08, "fully tinted in its first frame: {}", f[lit].1);
        let dark = lit + f[lit..].iter().position(|x| x.0 == 0.0).unwrap();
        assert_eq!(f[dark].1, 0.0, "dark in its first frame");
    }

    #[test]
    fn spi1_takes_its_bytes_time_at_any_baud() {
        // 2 bytes at BAUD 4 (12 MHz): 16 bits, 320 cycles of the 240 MHz clock
        let mut p = Periph::default();
        p.spi1_start(2, 4, true);
        assert_eq!((p.spi1_done_at, p.spi1_irq_at), (320, 320));
        // the slowest clock for every divider from 60 M on, as for the last one below it
        for baud in [59_999_999, 60_000_000, 0x7fff_ffff, u32::MAX] {
            let mut p = Periph::default();
            p.spi1_start(1, baud, false);
            assert_eq!(p.spi1_done_at, 8 * CPU_HZ, "BAUD {baud:#x}");
        }
    }

    #[test]
    fn the_firmwares_words_at_their_ends_overflow_nothing() {
        // SPI2: 2 bytes at BAUD 0 (48 MHz / 16 a byte) end 160 cycles on; a count and a BAUD of all
        // ones, 2^68 clocks, never
        let mut p = Periph::default();
        p.spi2_start(2, 0, true);
        assert_eq!(p.spi2_next, 160);
        p.spi2_start(u32::MAX, u32::MAX, true);
        assert_eq!(p.spi2_next, u64::MAX);
        p.spi2_start(u32::MAX, 0x1000, true);
        assert_eq!(p.spi2_next, (u32::MAX as u128 * 16 * 0x1001 * CPU_HZ as u128 / 48_000_000) as u64, "past 64 bits in between only");
        // UART1's ring across the top of the address space: its bytes wrap to 0
        let mut p = Periph::default();
        p.write(0x1211c, 0xffff_fffe);
        p.write(0x12120, 2);
        p.write(0x12100, 0x41);
        let mut at = Vec::new();
        for b in 0..5 {
            p.apply(&Action::Midi { b });
            at.extend(p.advance(CPU_HZ / 1000).uart_rx);
        }
        assert_eq!(at, [(0xffff_fffe, 0), (0xffff_ffff, 1), (0, 2), (1, 3), (0xffff_fffe, 4)]);
        // TIMER5's count read with its tick overdue (the clock past it, the tick not yet taken): 0
        let mut p = Periph::default();
        p.write(0x10908, 600);
        p.write(0x10900, 1);
        p.cycles += 12_000;
        assert_eq!(p.read(0x10904), Some(300), "half a period in");
        p.cycles += 12_005;
        assert_eq!(p.read(0x10904), Some(0));
    }

    /// A Periph with TIMER4 running and the idle skip on, at cycle 1000.
    fn polled(hz: u64) -> Periph {
        let mut p = Periph { hz, skip_idle: true, cycles: 1000, ..Periph::default() };
        p.write(0x10800, 1);
        p
    }

    /// TIMER4's count read `gap` cycles after the read before: the cycles that read skipped.
    fn poll(p: &mut Periph, gap: u64) -> u64 {
        p.cycles += gap;
        let (at, skipped) = (p.cycles, p.skipped);
        p.read(0x10804).unwrap();
        assert_eq!(p.cycles - at, p.skipped - skipped, "what the clock jumped is counted");
        p.cycles - at
    }

    #[test]
    fn timer4_polls_skip_from_the_third_close_read() {
        // a delay loop on TIMER4's count: from the third read less than 64 cycles after the one
        // before, each read jumps the clock to one cycle short of 20 us on (4800 cycles at 240
        // MHz, 2000 at 100 MHz)
        for (hz, cap) in [(CPU_HZ, 4800), (100_000_000, 2000)] {
            let mut p = polled(hz);
            assert_eq!([poll(&mut p, 10), poll(&mut p, 10), poll(&mut p, 10), poll(&mut p, 10)], [0, 0, cap - 1, cap - 1], "{hz} Hz");
            assert_eq!(p.next_due, 0, "and the run loop looks again");
            // the count itself is the clock's, jumps included (24 MHz)
            let (c, before) = (p.cycles, p.read(0x10804).unwrap());
            assert_eq!(before as u64, (p.cycles - 1000) * 24_000_000 / hz);
            assert_eq!(p.cycles, c + cap - 1);
        }
        // 63 cycles apart is close, 64 is not: reads that far apart never skip
        let mut p = polled(CPU_HZ);
        assert_eq!([poll(&mut p, 63), poll(&mut p, 63), poll(&mut p, 63)], [0, 0, 4799]);
        let mut p = polled(CPU_HZ);
        assert!((0..20).all(|_| poll(&mut p, 64) == 0));
        // a read further off starts the count again: two more close ones before the next skip
        let mut p = polled(CPU_HZ);
        assert_eq!([poll(&mut p, 10), poll(&mut p, 10), poll(&mut p, 10), poll(&mut p, 500), poll(&mut p, 10), poll(&mut p, 10)], [0, 0, 4799, 0, 0, 4799]);
        // not with the skip off, nor with TIMER4 off (its count reads 0)
        let mut p = polled(CPU_HZ);
        p.skip_idle = false;
        assert!((0..20).all(|_| poll(&mut p, 10) == 0));
        let mut p = polled(CPU_HZ);
        p.write(0x10800, 0);
        assert!((0..20).all(|_| poll(&mut p, 10) == 0) && p.read(0x10804) == Some(0));
    }

    #[test]
    fn timer4_polls_skip_to_the_next_event_and_not_in_an_isr() {
        // an event sooner than 20 us on (a key due 1000 cycles after the third read): the clock
        // stops one cycle short of it, the next tick is its cycle, and the key goes down there
        let mut p = polled(CPU_HZ);
        p.script.push_back((1030 + 1000, Action::Key { id: 5, down: true }));
        assert_eq!([poll(&mut p, 10), poll(&mut p, 10), poll(&mut p, 10)], [0, 0, 999]);
        assert!(!p.keys_down[5] && p.tick());
        p.advance(0);
        assert!(p.keys_down[5]);
        // with the event the very next cycle, or already due, nothing is skipped
        let mut p = polled(CPU_HZ);
        p.script.push_back((1031, Action::Key { id: 5, down: true }));
        assert_eq!([poll(&mut p, 10), poll(&mut p, 10), poll(&mut p, 10), poll(&mut p, 10)], [0, 0, 0, 0]);
        // reads in an ISR neither skip nor count as close reads: the two outside it, 20 cycles
        // apart with the handler's between them, are the first and second
        let mut p = polled(CPU_HZ);
        p.in_isr = true;
        assert!((0..20).all(|_| poll(&mut p, 10) == 0));
        p.in_isr = false;
        assert_eq!(poll(&mut p, 10), 0);
        p.in_isr = true;
        assert_eq!(poll(&mut p, 10), 0);
        p.in_isr = false;
        assert_eq!([poll(&mut p, 10), poll(&mut p, 10)], [0, 4799]);
    }

    #[test]
    fn idle_skips_to_one_cycle_short_of_the_next_event() {
        // cpu0's `idle` with nothing pending: to the cycle before TIMER5's tick (PRD 600: 24000
        // cycles on), which then comes with the next tick
        let mut p = Periph { skip_idle: true, cycles: 1000, ..Periph::default() };
        p.write(0x10908, 600);
        p.write(0x10900, 1);
        p.idle();
        assert_eq!((p.cycles, p.skipped, p.next_due), (1000 + 24_000 - 1, 23_999, 0));
        assert!(!p.any_pending() && p.tick());
        p.advance(0);
        assert!(p.any_pending() && p.pending_irq_for(0).is_none(), "the tick is pending (and not enabled)");
        // with an interrupt source pending it wakes at once: no skip
        let at = p.cycles;
        p.idle();
        assert_eq!(p.cycles, at);
        // nor with nothing to wait for (no event at all), nor with the skip off
        let mut p = Periph { skip_idle: true, cycles: 1000, ..Periph::default() };
        p.idle();
        assert_eq!((p.cycles, p.skipped), (1000, 0));
        p.write(0x10908, 600);
        p.write(0x10900, 1);
        p.skip_idle = false;
        p.idle();
        assert_eq!((p.cycles, p.skipped), (1000, 0));
    }

    #[test]
    fn timer5_alnk_and_the_os_tick_at_100_mhz() {
        // their periods are whole cycles of the CPU clock, rounded down, and add up from there.
        // At 240 MHz every one is exact (40 cycles a TIMER5 count, 5440 a frame); at 100 MHz
        // TIMER5 is 16.67 cycles a count and a frame 2266.67:
        let mut p = Periph { hz: 100_000_000, ..Periph::default() };
        // TIMER5 at PRD 600 (10 kHz): 10000 cycles, exact; its count half way
        p.write(0x10908, 600);
        p.write(0x10900, 1);
        p.advance(5_000);
        assert_eq!((p.read(0x10904), p.t5_pending), (Some(300), false));
        p.advance(4_999);
        assert!(!p.t5_pending);
        p.advance(1);
        assert!(p.t5_pending);
        // at PRD 601: 10016 cycles, not the 10016.67 of 601 counts (67 ppm short)
        p.write(0x10900, 0x4000);
        p.write(0x10908, 601);
        p.write(0x10900, 0x4001);
        for _ in 0..3 {
            p.advance(10_015);
            assert!(!p.t5_pending);
            p.advance(1);
            assert!(std::mem::take(&mut p.t5_pending));
        }
        p.write(0x10900, 0);
        // the OS tick: 10 ms, 1,000,000 cycles
        p.write(0x1eef0ec, 1);
        p.advance(999_999);
        assert!(!p.tick_pending);
        p.advance(1);
        assert!(p.tick_pending);
        p.write(0x1eef0ec, 0x40);
        // ALNK0 with halves of 64 frames (LEN 128 words): a half every 145066 cycles, not the
        // 145066.67 of 64 frames (4.6 ppm short: after 3000 halves the DAC clock, which
        // `audio_frames_at` counts exactly, is a frame behind the 192000 played)
        p.write(0x12e1c, 0x01c1_0000);
        p.write(0x12e20, 128);
        p.write(0x12e00, 0x800);
        let t0 = p.cycles;
        for n in 0..3000u32 {
            assert_eq!(p.advance(145_065).audio_half, None, "half {n}");
            assert_eq!(p.advance(1).audio_half, Some((0x01c1_0000 + (n % 2) * 512, 128)), "half {n}");
        }
        assert_eq!(Periph::audio_frames_at(p.cycles - t0, p.hz), 3000 * 64 - 1);
        // at 240 MHz: 348160 cycles, 64 frames to the cycle
        let mut p = Periph::default();
        p.write(0x12e20, 128);
        p.write(0x12e00, 0x800);
        for _ in 0..100 {
            assert_eq!(p.advance(348_159).audio_half, None);
            assert!(p.advance(1).audio_half.is_some());
        }
        assert_eq!(Periph::audio_frames_at(p.cycles, p.hz), 100 * 64);
    }

    #[test]
    fn writes_that_leave_compiled_code_running_move_no_event() {
        // the words `write` does not stop the run for (the port pins but PD0, the FM-1's ADC,
        // TIMER4's period and TIMER5's count): with every timer, the OS tick and the audio DMA
        // running, a write there changes neither when the next event is nor, the ADC's interrupt
        // apart, when the run loop looks next
        for board in [crate::Board::Fm1, crate::Board::Smk37] {
            let mut p = Periph { board, ..Periph::default() };
            p.write(0x10800, 1);
            p.write(0x10908, 60_000);
            p.write(0x10900, 1);
            p.write(0x1eef0f4, 2_400_000);
            p.write(0x1eef0ec, 1);
            for i in 0..4u32 {
                p.write(0x10408 + 0x100 * i, 50_000);
                p.write(0x10400 + 0x100 * i, 1);
            }
            p.write(0x12e20, 256);
            p.write(0x12e00, 0x800);
            p.advance(1000);
            let (event, due) = (p.next_event(), p.next_due);
            assert!(event != u64::MAX && due == event);
            let pins = (0x50000..0x50200u32).step_by(4).filter(|&a| a != 0x500c0);
            for addr in pins.chain([0x10808, 0x10904]) {
                for v in [0, 1, 0x1a, 0x5a5a_5a5a, !0] {
                    p.write(addr, v);
                    assert_eq!((p.next_event(), p.next_due), (event, due), "{board:?}: {addr:#x} = {v:#x}");
                }
            }
            if board == crate::Board::Fm1 {
                for (addr, v) in [(0x13104, !0), (0x13100, 0x50), (0x13100, 0x40), (0x13100, 0x70), (0x13100, 0x40), (0x13100, 0)] {
                    p.write(addr, v);
                    assert_eq!(p.next_event(), event, "{addr:#x} = {v:#x}");
                }
            }
            // and the other way round, for every word `write` knows: one that moves any source's
            // next event, or makes an interrupt pending, has the run loop look (`next_due` 0)
            let timed = |p: &Periph| {
                let t = [p.t5_next, p.alnk_next, p.tick_next, p.spi2_next, p.adc_next, p.spi1_irq_at, p.uart.next, p.uart.ot_next, p.usb_next, p.wdt_at];
                (t, p.tmr.map(|t| t.next), p.any_pending())
            };
            let words = [0x10400..0x10920u32, 0x12100..0x12130, 0x12e00..0x12e40, 0x13100..0x13120, 0x50000..0x50200, 0x1eef000..0x1eef400];
            for addr in words.into_iter().flatten().step_by(4) {
                for v in [0, 1, 0x50, 0x800, 0x4001, 0x2_0003, !0, 1] {
                    p.advance(0);
                    let before = (timed(&p), p.next_due);
                    p.write(addr, v);
                    assert!(p.next_due == 0 || (timed(&p), p.next_due) == before, "{board:?}: {addr:#x} = {v:#x} moved an event unseen");
                }
            }
        }
    }
}

/// FM1_T4_SKIP_US: the longest a polling loop's TIMER4 reads skip at a time (default 20 us).
pub(crate) fn t4_skip_us() -> u64 {
    static V: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| std::env::var("FM1_T4_SKIP_US").ok().and_then(|v| v.parse().ok()).unwrap_or(20));
    *V
}
