//! USB0: the FM-1's full-speed device controller, and a host at the other end of the cable.
//!
//! The controller is a Mentor MUSB core (the classic FS byte map) behind JieLi's register
//! window at 0x11800 (Felucca's hal/fm1_usb.h is the reference, and its src/usb.c, which runs
//! on real FM-1s, the behaviour this follows):
//!   0x11800 CON0   bit 0 on, bit 2 SIE out of reset (USB_NRST), bits 3..5 set at attach,
//!                  bits 10/11 enable SOF/SIE interrupts, bit 12 write = clear SOF pending,
//!                  bits 13/14 SOF/SIE pending, bits 19.. endpoint
//!                  DMA off (cleared = on)
//!   0x11804 CON1   the SIE's registers, one byte at a time: write (r << 8) | v, or
//!                  (r << 8) | 0x4000 to read; bit 15 reads "done", the low byte the data
//!   0x11808 + 4n   EP_CNT(n), n = 0..3: bytes of the IN packet to send (written last)
//!   0x11818        EP0_ADR: EP0's buffer, both directions
//!   0x1181C + 8(n-1) / 0x11820 + 8(n-1)  EP n's IN (TADR) / OUT (RADR) buffer, n = 1..3
//!   0x11834 / 0x11838 / 0x1183C  EP4's count / IN / OUT buffer
//! and the D+ pull-up in USB_IO_CON0 (0x51000 bit 6): attached when it and CON0 bit 0 are set.
//! The endpoints move their packets straight to and from RAM (the buffers above).
//!
//! The SIE is in the USB clock domain, and every access is a round trip that takes time
//! (`sie_cycles`; an estimate, 1 µs by default, FM1_USB_SIE_NS sets it): firmwares poll the
//! done bit, so their USB code costs CPU here as on the chip. Without a cable the SIE does not
//! answer at all (as Felucca's usb.c notes: powered on without one, the SIE stays silent and
//! its driver gives up), which is what the emulator did before it had this model.
//!
//! The host (`--usb` in fm1-live, `Usb::cable`): every millisecond a frame (SOF, the frame
//! number), and in it the transactions of a full-speed host: after the pull-up, a bus reset,
//! then enumeration (device descriptor, SET_ADDRESS, the configuration and the product
//! string, SET_CONFIGURATION), then a USB-MIDI device's bulk endpoints: one OUT packet a frame
//! from what the computer sends (`midi_send`), one IN poll a frame into what it receives
//! (`midi_take`). An endpoint with several embedded jacks (its class-specific descriptor) has as
//! many cables, each a port of its own on the computer (`MidiPorts`, `midi_send_on`; `midi_take`
//! says which cable a message came on): an event packet's cable number is its jack's place in
//! the endpoint's list, and a packet on a cable the endpoint does not have reaches no port, as
//! with a computer's driver. The host reads such a device's jack names (iJack) too, as it names
//! the ports after them. USB audio (`audio_record`, fm1-live FM1_USB_WAV): a USB Audio Class 1
//! device's audio streaming interface with an isochronous IN endpoint is recorded as a
//! computer's recording program does: SET_INTERFACE to the alternate setting that has the
//! endpoint, SET_CUR of its sampling frequency (when its class-specific endpoint descriptor has
//! the control and the format offers the rate asked for; refused, the device's own rate), then
//! one isochronous IN transaction a frame, the PCM into `audio`. An isochronous IN
//! endpoint (TXCSR2 bit 6) is never NAKed: with no packet queued it sends a zero-length one
//! and sets UnderRun (TXCSR1 bit 2), which the firmware clears with its next TXCSR1 write.
//! The device only answers at its own address (FADDR), so a firmware that gets SET_ADDRESS
//! wrong drops off as it would on a real bus.
//!
//! SPDX-License-Identifier: MIT

use std::collections::VecDeque;

pub const USB_LO: u32 = 0x11800;
pub const USB_HI: u32 = 0x1183f;
/// USB_IO_CON0: the pads; bit 6 is the D+ pull-up (attach).
pub const USB_IO_CON0: u32 = 0x51000;

// SIE registers (MUSB FS byte map; usb.c's S_*)
const S_FADDR: u32 = 0;
const S_POWER: u32 = 1;
const S_INTRTX1: u32 = 2;
const S_INTRTX2: u32 = 3;
const S_INTRRX1: u32 = 4;
const S_INTRRX2: u32 = 5;
const S_INTRUSB: u32 = 6;
const S_INTRTX1E: u32 = 7;
const S_INTRTX2E: u32 = 8;
const S_INTRRX1E: u32 = 9;
const S_INTRRX2E: u32 = 10;
const S_INTRUSBE: u32 = 11;
const S_FRAME1: u32 = 12;
const S_FRAME2: u32 = 13;
const S_INDEX: u32 = 14;
const S_TXMAXP: u32 = 16;
const S_CSR0: u32 = 17; // = TXCSR1 for EP1..
const S_TXCSR2: u32 = 18;
const S_RXMAXP: u32 = 19;
const S_RXCSR1: u32 = 20;
const S_RXCSR2: u32 = 21;
const S_COUNT0: u32 = 22; // = RXCOUNT1 for EP1..
const S_RXCOUNT2: u32 = 23;

const NEP: usize = 5;
const SOFIE: u32 = 1 << 10;
const SIEIE: u32 = 1 << 11;
const CLR_SOF_PND: u32 = 1 << 12;
const SOF_PND: u32 = 1 << 13;
const SIE_PND: u32 = 1 << 14;

#[derive(Clone, Copy, Default, Debug)]
struct Ep {
    txmaxp: u8,
    rxmaxp: u8,
    txcsr2: u8,
    rxcsr2: u8,
    /// IN: a packet waits for the host (TxPktRdy).
    tx_rdy: bool,
    /// OUT: a packet waits for the firmware (RxPktRdy), its length.
    rx_rdy: bool,
    rx_count: u16,
    // EP0 only
    /// DataEnd written: the data stage is over (or there is none).
    data_end: bool,
    /// SendStall written: the next IN / OUT of this transfer is stalled.
    stall: bool,
    sent_stall: bool,
    setup_end: bool,
    /// Isochronous IN: an IN token found no packet queued (TXCSR1 bit 2).
    underrun: bool,
}

/// What the host gets back from a transaction.
#[derive(Debug, PartialEq)]
enum Reply {
    Data(Vec<u8>),
    Ack,
    Nak,
    Stall,
    /// Nobody answered (wrong address, no SIE).
    Silent,
}

/// Where the controller's DMA reads and writes (the SoC's bus).
pub trait Dma {
    fn dma_read8(&mut self, addr: u32) -> u8;
    fn dma_write8(&mut self, addr: u32, v: u8);
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Stage {
    #[default]
    Setup,
    DataIn,
    /// A control write's data (SET_CUR), then the status stage IN.
    DataOut,
    StatusOut,
    StatusIn,
}

#[derive(Clone, Debug, Default)]
struct Ctl {
    setup: [u8; 8],
    stage: Stage,
    got: Vec<u8>,
    want: usize,
    /// A control write's data.
    out: Vec<u8>,
    /// Frames this stage has been NAKed (a stuck device is given up on).
    naks: u32,
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum Step {
    #[default]
    DevDesc8,
    SetAddress,
    DevDesc,
    ConfHead,
    Conf,
    Lang,
    Product,
    /// The name of a cable's jack (its iJack string): the nth of `jack_strs`.
    JackName(u8),
    SetConfig,
}

#[derive(Clone, PartialEq, Debug, Default)]
enum HostState {
    /// No device on the bus (no pull-up).
    #[default]
    Detached,
    /// The pull-up came: the host waits before its bus reset (debounce), until this frame.
    Attached(u64),
    /// Bus reset done: enumeration from this frame on.
    Reset(u64),
    Enum(Step),
    Configured,
    /// Enumeration failed: the reason (the host waits for the device to go and come back).
    Failed(String),
}

/// The recording of a USB audio device: where it is in starting its stream.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
enum AudioStep {
    /// Not asked for, or nothing to record (no audio streaming interface).
    #[default]
    Off,
    SetInterface,
    SetRate,
    Streaming,
}

/// A USB audio device's stream as its configuration describes it: the audio streaming
/// interface's alternate setting with an isochronous IN endpoint, and its Type I format.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AudioStream {
    pub interface: u8,
    pub alt: u8,
    pub ep: u8,
    pub max_packet: u16,
    pub channels: u8,
    /// Bytes per sample (bSubframeSize).
    pub sample_bytes: u8,
    /// The discrete rates, or a continuous range (`rate_range`, `rates` empty).
    pub rates: Vec<u32>,
    pub rate_range: Option<(u32, u32)>,
    /// Its class-specific endpoint descriptor has the sampling frequency control (SET_CUR).
    pub rate_control: bool,
}

impl AudioStream {
    /// Does the format offer `hz`?
    pub fn offers(&self, hz: u32) -> bool {
        self.rates.contains(&hz) || self.rate_range.is_some_and(|(lo, hi)| (lo..=hi).contains(&hz))
    }

    /// The rate it streams at unasked: its first (or its range's lowest).
    pub fn default_rate(&self) -> u32 {
        self.rates.first().copied().or(self.rate_range.map(|r| r.0)).unwrap_or(0)
    }
}

/// One cable of a USB-MIDI endpoint: an embedded MIDI jack of the device.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MidiCable {
    /// The jack's id (0: the endpoint names no jacks, and has the one cable).
    pub jack: u8,
    /// Its name's string descriptor (iJack; 0: none), and the name once the host has read it.
    pub istr: u8,
    pub name: String,
}

/// A USB-MIDI device's ports as its configuration describes them: the MIDI streaming
/// interface's bulk endpoints, and the cables of each (the embedded jacks its class-specific
/// endpoint descriptor lists, in that order: an event packet's cable number is the place in the
/// list; an endpoint without the descriptor has one cable).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct MidiPorts {
    /// The bulk OUT endpoint (0: none) and its cables, computer to device.
    pub out_ep: u8,
    pub out: Vec<MidiCable>,
    /// The bulk IN endpoint (0: none) and its cables, device to computer.
    pub in_ep: u8,
    pub inp: Vec<MidiCable>,
}

impl MidiPorts {
    /// More than one cable in a direction: a port a cable on the computer, each with a name.
    pub fn several(&self) -> bool {
        self.out.len() > 1 || self.inp.len() > 1
    }

    /// What a computer calls the ports of the device it knows as `device`, a name a cable: those
    /// to the device, and those from it. One cable each way is the device itself; of several,
    /// each is the device and its jack's name, or "Port N" (from 1) without one (as macOS does).
    pub fn names(&self, device: &str) -> (Vec<String>, Vec<String>) {
        let several = self.several();
        let of = |cables: &[MidiCable]| -> Vec<String> {
            cables.iter().enumerate().map(|(n, c)| match (several, c.name.trim()) {
                (false, _) => device.to_string(),
                (true, "") => format!("{device} Port {}", n + 1),
                (true, name) => format!("{device} {name}"),
            }).collect()
        };
        (of(&self.out), of(&self.inp))
    }

    /// The string descriptors of the cables' names, each once.
    fn name_strings(&self) -> Vec<u8> {
        let mut v: Vec<u8> = self.out.iter().chain(&self.inp).map(|c| c.istr).filter(|&i| i != 0).collect();
        v.sort_unstable();
        v.dedup();
        v
    }
}

/// Something that happened on the bus, for the front end.
#[derive(Clone, Debug, PartialEq)]
pub enum UsbEvent {
    /// Enumerated and configured: the product string, vendor and product ids.
    Configured { product: String, vid: u16, pid: u16 },
    /// The device dropped off the bus (its pull-up went).
    Detached,
    /// Enumeration failed.
    Failed(String),
}

#[derive(Default)]
pub struct Usb {
    /// A cable to a host: without it the SIE never answers and nothing happens on the bus.
    pub cable: bool,
    /// CPU cycles per SIE round trip.
    pub sie_cycles: u64,
    regs: [u32; 16],
    con1: u32,
    sie_done_at: u64,
    sie_data: u8,
    // the SIE
    faddr: u8,
    power: u8,
    intrtx: u16,
    intrrx: u16,
    intrusb: u8,
    intrtxe: u16,
    intrrxe: u16,
    intrusbe: u8,
    frame: u16,
    index: u8,
    ep: [Ep; NEP],
    // the host
    host: HostState,
    frames: u64,
    addr: u8,
    ctl: Option<Ctl>,
    dev_desc: Vec<u8>,
    conf: Vec<u8>,
    lang: u16,
    product: String,
    /// The device's MIDI endpoints and their cables (from its configuration, at enumeration).
    pub midi: MidiPorts,
    /// The jack names still to read (string descriptors; only of a device with several cables).
    jack_strs: Vec<u8>,
    out_q: VecDeque<[u8; 4]>,
    in_q: VecDeque<[u8; 4]>,
    /// A SysEx under way, a cable.
    rx_sysex: [Vec<u8>; 16],
    /// USB audio: the rate to record at (`audio_record`), the stream found, where it is.
    audio_want: Option<u32>,
    pub audio_stream: Option<AudioStream>,
    audio_step: AudioStep,
    /// The recording: interleaved 16-bit samples as the device sent them, at `audio_rate`.
    pub audio: Vec<i16>,
    pub audio_rate: u32,
    /// Isochronous IN transactions, and those that found no packet (zero-length).
    pub audio_packets: u64,
    pub audio_empty: u64,
    /// Of those, the ones where the device had nothing queued (UnderRun), not a queued empty one.
    pub audio_underruns: u64,
    pub events: Vec<UsbEvent>,
    /// FM1_USB_TRACE: the host's transactions on stderr.
    pub trace: bool,
    /// SIE accesses so far (CPU cost: times `sie_cycles`).
    pub sie_accesses: u64,
    /// Packets each way on the MIDI endpoints.
    pub out_packets: u64,
    pub in_packets: u64,
    /// MIDI event packets from the device on a cable its IN endpoint does not have (dropped).
    pub in_stray: u64,
}

impl Usb {
    /// The cable in, to a host, with the CPU at `hz`.
    pub fn plug(&mut self, hz: u64) {
        let ns = std::env::var("FM1_USB_SIE_NS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(1000);
        self.cable = true;
        self.sie_cycles = (hz * ns / 1_000_000_000).max(1);
        self.trace = std::env::var_os("FM1_USB_TRACE").is_some();
    }

    /// After a chip reset (a fresh `Usb`, plugged again if `self` was): the recording goes on
    /// (what was asked for, the samples so far and their counts).
    pub fn keep_recording(&mut self, old: &mut Usb) {
        self.audio_want = old.audio_want;
        self.audio = std::mem::take(&mut old.audio);
        (self.audio_rate, self.audio_packets, self.audio_empty, self.audio_underruns) =
            (old.audio_rate, old.audio_packets, old.audio_empty, old.audio_underruns);
    }

    /// Record the device's USB audio (if it has any) at `rate` Hz, as a computer's recording
    /// program would, from when it is configured on.
    pub fn audio_record(&mut self, rate: u32) {
        self.audio_want = Some(rate);
    }

    fn con0(&self) -> u32 {
        self.regs[0]
    }

    fn sie_on(&self) -> bool {
        self.cable && self.con0() & 4 != 0
    }

    fn sie_pending(&self) -> bool {
        self.sie_on()
            && (self.intrtx & self.intrtxe != 0
                || self.intrrx & self.intrrxe != 0
                || self.intrusb & self.intrusbe != 0)
    }

    pub(crate) fn irq_lines(&self) -> (bool, bool) {
        let con = self.con0();
        (
            self.sie_on() && con & (SOF_PND | SOFIE) == (SOF_PND | SOFIE),
            con & SIEIE != 0 && self.sie_pending(),
        )
    }

    /// CON0's pending flags and CON1's done bit can change as USB runs.
    pub fn pure(&self, addr: u32) -> bool {
        !self.cable || !matches!(addr - USB_LO, 0 | 4)
    }

    pub fn read(&mut self, addr: u32, now: u64) -> u32 {
        let i = ((addr - USB_LO) / 4) as usize;
        match i {
            0 => self.con0() | if self.sie_pending() { SIE_PND } else { 0 },
            1 => {
                let done = self.sie_on() && now >= self.sie_done_at;
                (self.con1 & 0xff_7f00) | if done { 0x8000 | self.sie_data as u32 } else { 0 }
            }
            _ => self.regs[i],
        }
    }

    pub fn write(&mut self, addr: u32, v: u32, now: u64) {
        let i = ((addr - USB_LO) / 4) as usize;
        match i {
            0 => {
                let pend = if v & CLR_SOF_PND != 0 { 0 } else { self.con0() & SOF_PND };
                self.regs[0] = (v & !(CLR_SOF_PND | SOF_PND | SIE_PND)) | pend;
                if v & 4 == 0 {
                    self.sie_reset();
                }
            }
            1 => {
                self.con1 = v;
                if !self.sie_on() {
                    return;
                }
                self.sie_accesses += 1;
                let r = (v >> 8) & 0x3f;
                if v & 0x4000 != 0 {
                    self.sie_data = self.sie_read(r);
                } else {
                    self.sie_write(r, (v & 0xff) as u8);
                    self.sie_data = 0;
                }
                self.sie_done_at = now + self.sie_cycles;
            }
            _ => self.regs[i] = v,
        }
    }

    fn sie_reset(&mut self) {
        self.faddr = 0;
        self.power = 0;
        self.intrtx = 0;
        self.intrrx = 0;
        self.intrusb = 0;
        self.index = 0;
        self.ep = [Ep::default(); NEP];
    }

    /// Endpoint `n`'s DMA is on (CON0 bit 19 + n cleared).
    fn ep_dma(&self, n: usize) -> bool {
        self.con0() & (1 << (19 + n)) == 0
    }

    fn cnt(&self, n: usize) -> usize {
        (match n {
            0..=3 => self.regs[2 + n],
            _ => self.regs[13],
        } & 0x3ff) as usize
    }

    fn tadr(&self, n: usize) -> u32 {
        match n {
            0 => self.regs[6],
            1..=3 => self.regs[7 + 2 * (n - 1)],
            _ => self.regs[14],
        }
    }

    fn radr(&self, n: usize) -> u32 {
        match n {
            0 => self.regs[6],
            1..=3 => self.regs[8 + 2 * (n - 1)],
            _ => self.regs[15],
        }
    }

    fn sie_read(&mut self, r: u32) -> u8 {
        let e = &self.ep[self.index as usize % NEP];
        match r {
            S_FADDR => self.faddr,
            S_POWER => self.power,
            // the interrupt flags clear when read
            S_INTRTX1 => {
                let v = self.intrtx as u8;
                self.intrtx &= 0xff00;
                v
            },
            S_INTRTX2 => {
                let v = (self.intrtx >> 8) as u8;
                self.intrtx &= 0xff;
                v
            }
            S_INTRRX1 => {
                let v = self.intrrx as u8;
                self.intrrx &= 0xff00;
                v
            },
            S_INTRRX2 => {
                let v = (self.intrrx >> 8) as u8;
                self.intrrx &= 0xff;
                v
            }
            S_INTRUSB => std::mem::take(&mut self.intrusb),
            S_INTRTX1E => self.intrtxe as u8,
            S_INTRTX2E => (self.intrtxe >> 8) as u8,
            S_INTRRX1E => self.intrrxe as u8,
            S_INTRRX2E => (self.intrrxe >> 8) as u8,
            S_INTRUSBE => self.intrusbe,
            S_FRAME1 => self.frame as u8,
            S_FRAME2 => (self.frame >> 8) as u8 & 7,
            S_INDEX => self.index,
            S_TXMAXP => e.txmaxp,
            S_CSR0 if self.index == 0 => {
                e.rx_rdy as u8 | (e.tx_rdy as u8) << 1 | (e.sent_stall as u8) << 2 | (e.setup_end as u8) << 4
            }
            S_CSR0 => e.tx_rdy as u8 | (e.underrun as u8) << 2 | (e.stall as u8) << 4 | (e.sent_stall as u8) << 5,
            S_TXCSR2 => e.txcsr2,
            S_RXMAXP => e.rxmaxp,
            S_RXCSR1 => e.rx_rdy as u8 | (e.stall as u8) << 5 | (e.sent_stall as u8) << 6,
            S_RXCSR2 => e.rxcsr2,
            S_COUNT0 => e.rx_count as u8,
            S_RXCOUNT2 => (e.rx_count >> 8) as u8,
            _ => 0,
        }
    }

    fn sie_write(&mut self, r: u32, v: u8) {
        let n = self.index as usize % NEP;
        match r {
            S_FADDR => self.faddr = v & 0x7f,
            S_POWER => self.power = v,
            S_INTRTX1E => self.intrtxe = (self.intrtxe & 0xff00) | v as u16,
            S_INTRTX2E => self.intrtxe = (self.intrtxe & 0xff) | (v as u16) << 8,
            S_INTRRX1E => self.intrrxe = (self.intrrxe & 0xff00) | v as u16,
            S_INTRRX2E => self.intrrxe = (self.intrrxe & 0xff) | (v as u16) << 8,
            S_INTRUSBE => self.intrusbe = v,
            S_INDEX => self.index = v & 0xf,
            S_TXMAXP => self.ep[n].txmaxp = v,
            S_CSR0 if n == 0 => {
                let e = &mut self.ep[0];
                if v & 0x40 != 0 {
                    e.rx_rdy = false; // ServicedRxPktRdy
                }
                if v & 0x80 != 0 {
                    e.setup_end = false; // ServicedSetupEnd
                }
                if v & 0x20 != 0 {
                    e.stall = true;
                }
                if v & 0x08 != 0 {
                    e.data_end = true;
                }
                if v & 0x02 != 0 {
                    e.tx_rdy = true;
                }
                if v & 0x04 == 0 {
                    e.sent_stall = false; // (written 0)
                }
            }
            S_CSR0 => {
                let e = &mut self.ep[n];
                if v & 0x08 != 0 {
                    e.tx_rdy = false; // FlushFIFO
                } else if v & 1 != 0 {
                    e.tx_rdy = true;
                }
                e.stall = v & 0x10 != 0;
                if v & 0x20 == 0 {
                    e.sent_stall = false;
                }
                if v & 0x04 == 0 {
                    e.underrun = false; // (written 0)
                }
            }
            S_TXCSR2 => self.ep[n].txcsr2 = v,
            S_RXMAXP => self.ep[n].rxmaxp = v,
            S_RXCSR1 => {
                let e = &mut self.ep[n];
                // FlushFIFO or RxPktRdy written 0: the packet is taken
                if v & 0x10 != 0 || v & 1 == 0 {
                    e.rx_rdy = false;
                }
                e.stall = v & 0x20 != 0;
                if v & 0x40 == 0 {
                    e.sent_stall = false;
                }
            }
            S_RXCSR2 => self.ep[n].rxcsr2 = v,
            _ => {}
        }
    }

    // ------------------------------------------------------------- the device's side ---

    fn answers(&self, addr: u8) -> bool {
        self.sie_on() && self.faddr == addr
    }

    fn bus_reset(&mut self) {
        self.sie_reset();
        self.intrusb |= 4;
    }

    fn dev_setup(&mut self, dma: &mut dyn Dma, addr: u8, pkt: &[u8; 8]) -> Reply {
        if !self.answers(addr) {
            return Reply::Silent;
        }
        let at = self.radr(0);
        for (i, &b) in pkt.iter().enumerate() {
            dma.dma_write8(at.wrapping_add(i as u32), b);
        }
        let e = &mut self.ep[0];
        if e.tx_rdy || e.rx_rdy {
            e.setup_end = true; // the transfer before was cut short
        }
        *e = Ep { setup_end: e.setup_end, ..Default::default() };
        e.rx_rdy = true;
        e.rx_count = 8;
        self.intrtx |= 1;
        Reply::Ack
    }

    fn dev_in(&mut self, dma: &mut dyn Dma, addr: u8, n: usize, status: bool) -> Reply {
        if !self.answers(addr) {
            return Reply::Silent;
        }
        if n == 0 {
            let e = &mut self.ep[0];
            if e.stall {
                e.stall = false;
                e.sent_stall = true;
                self.intrtx |= 1;
                return Reply::Stall;
            }
            if status {
                // the status stage of a transfer without data: once the firmware wrote DataEnd
                if e.data_end && !e.rx_rdy {
                    e.data_end = false;
                    self.intrtx |= 1;
                    return Reply::Data(Vec::new());
                }
                return Reply::Nak;
            }
            if !e.tx_rdy {
                return Reply::Nak;
            }
            let (at, len) = (self.tadr(0), self.cnt(0).min(64));
            let d = (0..len).map(|i| dma.dma_read8(at.wrapping_add(i as u32))).collect();
            self.ep[0].tx_rdy = false;
            self.intrtx |= 1;
            return Reply::Data(d);
        }
        if n >= NEP || !self.ep_dma(n) {
            return Reply::Nak;
        }
        let e = &mut self.ep[n];
        let iso = e.txcsr2 & 0x40 != 0;
        if e.stall && !iso {
            e.sent_stall = true;
            return Reply::Stall;
        }
        if !e.tx_rdy {
            if iso {
                e.underrun = true; // no handshake: a zero-length packet
                self.audio_underruns += 1;
                return Reply::Data(Vec::new());
            }
            return Reply::Nak;
        }
        // (a bulk packet is at most 64 bytes at full speed, an isochronous one 1023)
        let (at, len) = (self.tadr(n), self.cnt(n).min(if iso { 1023 } else { 64 }));
        let d = (0..len).map(|i| dma.dma_read8(at.wrapping_add(i as u32))).collect();
        self.ep[n].tx_rdy = false;
        self.intrtx |= 1 << n;
        Reply::Data(d)
    }

    /// A control write's data stage on EP0 (up to 64 bytes): into EP0's buffer, RxPktRdy, as
    /// a SETUP packet is.
    fn dev_ctl_out(&mut self, dma: &mut dyn Dma, addr: u8, data: &[u8]) -> Reply {
        if !self.answers(addr) {
            return Reply::Silent;
        }
        let e = &mut self.ep[0];
        if e.stall {
            e.stall = false;
            e.sent_stall = true;
            self.intrtx |= 1;
            return Reply::Stall;
        }
        if e.rx_rdy {
            return Reply::Nak; // the SETUP not serviced yet
        }
        let at = self.radr(0);
        for (i, &b) in data.iter().enumerate() {
            dma.dma_write8(at.wrapping_add(i as u32), b);
        }
        let e = &mut self.ep[0];
        e.rx_rdy = true;
        e.rx_count = data.len() as u16;
        self.intrtx |= 1;
        Reply::Ack
    }

    fn dev_out(&mut self, dma: &mut dyn Dma, addr: u8, n: usize, data: &[u8]) -> Reply {
        if !self.answers(addr) {
            return Reply::Silent;
        }
        if n == 0 {
            // the status stage after IN data (a zero-length packet)
            let e = &mut self.ep[0];
            if e.stall {
                e.stall = false;
                e.sent_stall = true;
                self.intrtx |= 1;
                return Reply::Stall;
            }
            if e.tx_rdy {
                return Reply::Nak;
            }
            e.data_end = false;
            self.intrtx |= 1;
            return Reply::Ack;
        }
        if n >= NEP || !self.ep_dma(n) {
            return Reply::Nak;
        }
        let e = &mut self.ep[n];
        if e.stall {
            e.sent_stall = true;
            return Reply::Stall;
        }
        if e.rx_rdy {
            return Reply::Nak;
        }
        let at = self.radr(n);
        for (i, &b) in data.iter().enumerate() {
            dma.dma_write8(at.wrapping_add(i as u32), b);
        }
        let e = &mut self.ep[n];
        e.rx_rdy = true;
        e.rx_count = data.len() as u16;
        self.intrrx |= 1 << n;
        Reply::Ack
    }

    // --------------------------------------------------------------------- the host ---

    /// Configured, and what it is called.
    pub fn product(&self) -> Option<&str> {
        (self.host == HostState::Configured).then_some(self.product.as_str())
    }

    /// One MIDI message from the computer (a complete one, SysEx included) to the device, on
    /// its first cable (the only one of most devices).
    pub fn midi_send(&mut self, msg: &[u8]) {
        self.midi_send_on(0, msg);
    }

    /// One MIDI message from the computer to the device on this cable (a port of the computer's:
    /// `midi.out`). A cable the device does not have is no port: the message goes nowhere (false).
    pub fn midi_send_on(&mut self, cable: u8, msg: &[u8]) -> bool {
        if cable != 0 && usize::from(cable) >= self.midi.out.len() {
            return false;
        }
        self.out_q.extend(usb_midi_packets(msg).into_iter().map(|p| [p[0] | cable << 4, p[1], p[2], p[3]]));
        true
    }

    /// Bytes waiting to go to the device.
    pub fn midi_pending(&self) -> usize {
        self.out_q.len()
    }

    /// What the device sent the computer: complete MIDI messages, each with the cable it came
    /// on (a port of the computer's: `midi.inp`).
    pub fn midi_take(&mut self) -> Vec<(u8, Vec<u8>)> {
        let mut out = Vec::new();
        while let Some(p) = self.in_q.pop_front() {
            let (cable, mut msgs) = (p[0] >> 4, Vec::new());
            midi_from_packet(&p, &mut self.rx_sysex[usize::from(cable)], &mut msgs);
            out.extend(msgs.into_iter().map(|m| (cable, m)));
        }
        out
    }

    fn log(&self, s: impl FnOnce() -> String) {
        if self.trace {
            eprintln!("usb {:6}: {}", self.frames, s());
        }
    }

    fn fail(&mut self, why: String) {
        self.log(|| format!("enumeration failed: {why}"));
        self.events.push(UsbEvent::Failed(why.clone()));
        self.host = HostState::Failed(why);
        self.ctl = None;
    }

    /// One millisecond on the bus. `pullup`: USB_IO_CON0 bit 6.
    pub fn frame(&mut self, dma: &mut dyn Dma, pullup: bool) {
        self.frames += 1;
        let present = self.cable && pullup && self.con0() & 1 != 0;
        if !present {
            if self.host != HostState::Detached {
                self.log(|| "device gone".into());
                if !matches!(self.host, HostState::Attached(_)) {
                    self.events.push(UsbEvent::Detached);
                }
                self.host = HostState::Detached;
                self.ctl = None;
                self.out_q.clear();
                self.audio_step = AudioStep::Off;
            }
            return;
        }
        // SOF: the frame number, and the pending bit
        self.frame = (self.frame + 1) & 0x7ff;
        self.regs[0] |= SOF_PND;
        match self.host.clone() {
            HostState::Detached => {
                self.log(|| "pull-up: device attached".into());
                self.host = HostState::Attached(self.frames + 100);
            }
            HostState::Attached(at) if self.frames >= at => {
                self.log(|| "bus reset".into());
                self.bus_reset();
                self.addr = 0;
                self.host = HostState::Reset(self.frames + 20);
            }
            HostState::Reset(at) if self.frames >= at => {
                self.host = HostState::Enum(Step::DevDesc8);
                self.start_step(Step::DevDesc8);
            }
            HostState::Enum(step) => self.enumerate(dma, step),
            HostState::Configured => {
                self.midi_frame(dma);
                self.audio_frame(dma);
            }
            _ => {}
        }
    }

    fn start_step(&mut self, step: Step) {
        let (req, wv, wi, len): (u16, u16, u16, u16) = match step {
            Step::DevDesc8 => (0x8006, 0x0100, 0, 64),
            Step::SetAddress => (0x0005, 9, 0, 0),
            Step::DevDesc => (0x8006, 0x0100, 0, 18),
            Step::ConfHead => (0x8006, 0x0200, 0, 9),
            Step::Conf => (0x8006, 0x0200, 0, u16::from_le_bytes([self.conf[2], self.conf[3]])),
            Step::Lang => (0x8006, 0x0300, 0, 255),
            Step::Product => (0x8006, 0x0300 | self.dev_desc[15] as u16, self.lang, 255),
            Step::JackName(n) => (0x8006, 0x0300 | self.jack_strs[n as usize] as u16, self.lang, 255),
            Step::SetConfig => (0x0009, self.conf[5] as u16, 0, 0),
        };
        let s = [(req >> 8) as u8, req as u8, wv as u8, (wv >> 8) as u8, wi as u8, (wi >> 8) as u8, len as u8, (len >> 8) as u8];
        self.ctl = Some(Ctl { setup: s, want: len as usize, ..Default::default() });
    }

    /// Control transfer transactions for this frame; Some(data) when the transfer is done.
    fn control(&mut self, dma: &mut dyn Dma) -> Result<Option<Vec<u8>>, String> {
        let addr = self.addr;
        for _ in 0..8 {
            let Some(mut c) = self.ctl.take() else { return Ok(None) };
            let reply = match c.stage {
                Stage::Setup => self.dev_setup(dma, addr, &c.setup),
                Stage::DataIn => self.dev_in(dma, addr, 0, false),
                Stage::DataOut => {
                    let d = c.out.clone();
                    self.dev_ctl_out(dma, addr, &d)
                }
                Stage::StatusOut => self.dev_out(dma, addr, 0, &[]),
                Stage::StatusIn => self.dev_in(dma, addr, 0, true),
            };
            let req = u16::from_be_bytes([c.setup[0], c.setup[1]]);
            match reply {
                Reply::Nak | Reply::Silent => {
                    c.naks += 1;
                    if c.naks > 5000 {
                        return Err(format!("request {req:04x}: no answer in {:?} for 5 s{}", c.stage,
                                           if reply == Reply::Silent { " (not at its address)" } else { "" }));
                    }
                    self.ctl = Some(c);
                    return Ok(None);
                }
                Reply::Stall => return Err(format!("request {req:04x} stalled in {:?}", c.stage)),
                Reply::Ack => {
                    c.naks = 0;
                    c.stage = match c.stage {
                        Stage::Setup if c.want == 0 => Stage::StatusIn,
                        Stage::Setup if c.setup[0] & 0x80 == 0 => Stage::DataOut,
                        Stage::Setup => Stage::DataIn,
                        Stage::DataOut => Stage::StatusIn,
                        Stage::StatusOut => {
                            self.log(|| format!("{req:04x} done: {} bytes", c.got.len()));
                            return Ok(Some(c.got));
                        }
                        s => s,
                    };
                    self.ctl = Some(c);
                }
                Reply::Data(d) => {
                    c.naks = 0;
                    if c.stage == Stage::StatusIn {
                        self.log(|| format!("{req:04x} done"));
                        return Ok(Some(c.got));
                    }
                    let short = d.len() < 64;
                    c.got.extend_from_slice(&d);
                    if short || c.got.len() >= c.want {
                        c.got.truncate(c.want);
                        c.stage = Stage::StatusOut;
                    }
                    self.ctl = Some(c);
                }
            }
        }
        Ok(None)
    }

    fn enumerate(&mut self, dma: &mut dyn Dma, step: Step) {
        let got = match self.control(dma) {
            Ok(Some(d)) => d,
            Ok(None) => return,
            // (a jack's name the device will not give is a cable without one)
            Err(_) if matches!(step, Step::JackName(_)) => Vec::new(),
            Err(e) => return self.fail(e),
        };
        let string = |d: &[u8]| -> String { d.get(2..).unwrap_or(&[]).chunks(2).map(|c| c[0] as char).collect() };
        // the next jack name to read, or none left
        let name_step = |n: usize| if n < self.jack_strs.len() { Step::JackName(n as u8) } else { Step::SetConfig };
        let next = match step {
            Step::DevDesc8 => {
                if got.len() < 8 || got[1] != 1 {
                    return self.fail(format!("device descriptor: {got:02x?}"));
                }
                Step::SetAddress
            }
            Step::SetAddress => {
                self.addr = 9;
                Step::DevDesc
            }
            Step::DevDesc => {
                if got.len() < 18 {
                    return self.fail(format!("device descriptor: {} bytes", got.len()));
                }
                self.dev_desc = got;
                Step::ConfHead
            }
            Step::ConfHead => {
                if got.len() < 9 || got[1] != 2 {
                    return self.fail(format!("configuration descriptor: {got:02x?}"));
                }
                self.conf = got;
                Step::Conf
            }
            Step::Conf => {
                // (wTotalLength is the device's word: under 9, or another type, is not one)
                if got.len() < 9 || got[1] != 2 {
                    return self.fail(format!("configuration descriptor: {got:02x?}"));
                }
                self.conf = got;
                // (the names of its jacks are read only where they name ports: with several cables)
                self.midi = find_midi(&self.conf);
                self.jack_strs = if self.midi.several() { self.midi.name_strings() } else { Vec::new() };
                if self.dev_desc[15] == 0 && self.jack_strs.is_empty() {
                    Step::SetConfig
                } else {
                    Step::Lang
                }
            }
            Step::Lang => {
                self.lang = if got.len() >= 4 { u16::from_le_bytes([got[2], got[3]]) } else { 0x0409 };
                if self.dev_desc[15] == 0 {
                    name_step(0)
                } else {
                    Step::Product
                }
            }
            Step::Product => {
                self.product = string(&got);
                name_step(0)
            }
            Step::JackName(n) => {
                let (istr, name) = (self.jack_strs[n as usize], string(&got));
                for c in self.midi.out.iter_mut().chain(&mut self.midi.inp).filter(|c| c.istr == istr) {
                    c.name.clone_from(&name);
                }
                name_step(n as usize + 1)
            }
            Step::SetConfig => {
                self.audio_stream = find_audio(&self.conf);
                self.audio_step = AudioStep::Off;
                let vid = u16::from_le_bytes([self.dev_desc[8], self.dev_desc[9]]);
                let pid = u16::from_le_bytes([self.dev_desc[10], self.dev_desc[11]]);
                self.log(|| format!("configured: \"{}\" {vid:04x}:{pid:04x}, MIDI OUT ep {} IN ep {}{}",
                                    self.product, self.midi.out_ep, self.midi.in_ep & 0xf,
                                    if self.midi.several() { format!(", {} cables out, {} in", self.midi.out.len(), self.midi.inp.len()) } else { String::new() }));
                self.events.push(UsbEvent::Configured { product: self.product.clone(), vid, pid });
                self.host = HostState::Configured;
                self.ctl = None;
                if let (Some(_), Some(a)) = (self.audio_want, &self.audio_stream) {
                    self.log(|| format!("audio: IF {} alt {} ep {:#04x}, {} ch x {} B, {:?} Hz", a.interface, a.alt, a.ep,
                                        a.channels, a.sample_bytes, a.rates));
                    self.audio_step = AudioStep::SetInterface;
                    self.audio_control(AudioStep::SetInterface);
                }
                return;
            }
        };
        self.host = HostState::Enum(next);
        self.start_step(next);
    }

    fn midi_frame(&mut self, dma: &mut dyn Dma) {
        let addr = self.addr;
        if self.midi.out_ep != 0 && !self.out_q.is_empty() {
            let n = self.out_q.len().min(16);
            let data: Vec<u8> = self.out_q.iter().take(n).flatten().copied().collect();
            if self.dev_out(dma, addr, (self.midi.out_ep & 0xf) as usize, &data) == Reply::Ack {
                self.out_q.drain(..n);
                self.out_packets += 1;
                self.log(|| format!("OUT {data:02x?}"));
            }
        }
        if self.midi.in_ep != 0 {
            if let Reply::Data(d) = self.dev_in(dma, addr, (self.midi.in_ep & 0xf) as usize, false) {
                self.in_packets += 1;
                self.log(|| format!("IN {d:02x?}"));
                for p in d.chunks_exact(4) {
                    // (a cable the endpoint does not have is no port of the computer's: its driver drops it)
                    if usize::from(p[0] >> 4) < self.midi.inp.len() {
                        self.in_q.push_back([p[0], p[1], p[2], p[3]]);
                    } else {
                        self.in_stray += 1;
                        self.log(|| format!("IN on cable {}, which the endpoint does not have: dropped", p[0] >> 4));
                    }
                }
            }
        }
    }
}

impl Usb {
    /// Start the control transfer of one step of starting the stream.
    fn audio_control(&mut self, step: AudioStep) {
        let Some(a) = self.audio_stream.clone() else { return };
        let rate = self.audio_want.unwrap_or(44_100);
        let (s, out) = match step {
            // SET_INTERFACE (standard, to the interface): its alternate setting with the endpoint
            AudioStep::SetInterface => ([0x01, 0x0b, a.alt, 0, a.interface, 0, 0, 0], Vec::new()),
            // SET_CUR (class, to the endpoint) of SAMPLING_FREQ_CONTROL: 3 bytes, little endian
            AudioStep::SetRate => ([0x22, 0x01, 0x00, 0x01, a.ep, 0, 3, 0], rate.to_le_bytes()[..3].to_vec()),
            _ => return,
        };
        self.ctl = Some(Ctl { setup: s, want: out.len(), out, ..Default::default() });
    }

    /// The recording's part of a frame: the stream's start (control transfers), then one
    /// isochronous IN transaction a frame.
    fn audio_frame(&mut self, dma: &mut dyn Dma) {
        match self.audio_step {
            AudioStep::Off => {}
            AudioStep::SetInterface | AudioStep::SetRate => {
                let step = self.audio_step;
                match self.control(dma) {
                    Ok(None) => {}
                    Ok(Some(_)) => {
                        let rate = self.audio_want.unwrap_or(44_100);
                        let Some(a) = self.audio_stream.clone() else { return };
                        // SET_CUR only where the endpoint has the control and the format the rate;
                        // else the device's own rate
                        self.audio_step = if step == AudioStep::SetInterface && a.rate_control && a.offers(rate) {
                            AudioStep::SetRate
                        } else {
                            self.audio_rate = if step == AudioStep::SetRate { rate } else { a.default_rate() };
                            self.log(|| format!("audio: streaming at {} Hz", self.audio_rate));
                            AudioStep::Streaming
                        };
                        self.audio_control(self.audio_step);
                    }
                    Err(e) if step == AudioStep::SetRate => {
                        // (refused: the stream at the device's own rate)
                        self.ctl = None;
                        self.audio_rate = self.audio_stream.as_ref().map_or(0, |a| a.default_rate());
                        self.log(|| format!("audio: SET_CUR: {e}; streaming at {} Hz", self.audio_rate));
                        self.audio_step = AudioStep::Streaming;
                    }
                    Err(e) => {
                        self.log(|| format!("audio: {e}"));
                        self.ctl = None;
                        self.audio_step = AudioStep::Off;
                    }
                }
            }
            AudioStep::Streaming => {
                let Some(a) = self.audio_stream.clone() else { return };
                let addr = self.addr;
                if let Reply::Data(d) = self.dev_in(dma, addr, (a.ep & 0xf) as usize, false) {
                    self.audio_packets += 1;
                    if d.is_empty() {
                        self.audio_empty += 1;
                    }
                    let frame = (a.channels as usize * a.sample_bytes as usize).max(1);
                    let per_ms = self.audio_rate as usize / 1000;
                    if self.trace && !(per_ms.saturating_sub(2)..=per_ms + 2).contains(&(d.len() / frame)) {
                        self.log(|| format!("audio: a packet of {} frames ({} B, max {})", d.len() / frame, d.len(), a.max_packet));
                    }
                    if a.sample_bytes == 2 {
                        self.audio.extend(d.chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])));
                    }
                }
            }
        }
    }
}

/// The audio streaming interface (class 1, subclass 2) of a configuration: the first
/// alternate setting with an isochronous IN data endpoint (one its class-specific endpoint
/// descriptor follows: a synch endpoint has none) and no isochronous OUT one (a playback
/// interface), and the Type I format descriptor (CS_INTERFACE, FORMAT_TYPE) in it.
pub fn find_audio(conf: &[u8]) -> Option<AudioStream> {
    let mut i = 0usize;
    // the setting being read, its endpoint waiting for its class-specific descriptor, an iso OUT
    let (mut cur, mut pending, mut out): (Option<AudioStream>, Option<(u8, u16)>, bool) = (None, None, false);
    let done = |a: &Option<AudioStream>, out: bool| a.as_ref().is_some_and(|a| a.ep != 0 && !out);
    while i + 2 <= conf.len() {
        let (len, ty) = (conf[i] as usize, conf[i + 1]);
        if len < 2 || i + len > conf.len() {
            break;
        }
        let d = &conf[i..i + len];
        match ty {
            4 if len >= 9 => {
                if done(&cur, out) {
                    break; // the setting before had it all
                }
                cur = (d[5] == 1 && d[6] == 2).then(|| AudioStream { interface: d[2], alt: d[3], ..Default::default() });
                (pending, out) = (None, false);
            }
            0x24 if len >= 8 && d[2] == 2 && d[3] == 1 => {
                if let Some(a) = cur.as_mut() {
                    a.channels = d[4];
                    a.sample_bytes = d[5];
                    let n = d[7] as usize;
                    let at = |k: usize| u32::from(d[k]) | u32::from(d[k + 1]) << 8 | u32::from(d[k + 2]) << 16;
                    if n == 0 && len >= 14 {
                        a.rate_range = Some((at(8), at(11))); // a continuous range
                    } else {
                        a.rates = (0..n).filter(|k| 8 + 3 * k + 3 <= len).map(|k| at(8 + 3 * k)).collect();
                    }
                }
            }
            5 if len >= 7 && d[3] & 3 == 1 => {
                pending = None;
                if d[2] & 0x80 == 0 {
                    out = true;
                } else if cur.as_ref().is_some_and(|a| a.ep == 0) {
                    pending = Some((d[2], u16::from_le_bytes([d[4], d[5]])));
                }
            }
            0x25 if len >= 4 && d[2] == 1 => {
                // EP_GENERAL right after the endpoint: a data endpoint; bit 0, the rate's control
                if let (Some(a), Some((ep, maxp))) = (cur.as_mut(), pending.take()) {
                    (a.ep, a.max_packet, a.rate_control) = (ep, maxp, d[3] & 1 != 0);
                }
            }
            _ => pending = None,
        }
        i += len;
    }
    if done(&cur, out) { cur } else { None }
}

/// The bulk endpoints of a configuration's MIDI streaming interface (audio class, subclass 3):
/// the first each way, and each one's cables: the embedded jacks its class-specific descriptor
/// (CS_ENDPOINT, MS_GENERAL) lists, with the string each jack's descriptor names it by; one
/// cable without the descriptor.
pub fn find_midi(conf: &[u8]) -> MidiPorts {
    let mut m = MidiPorts::default();
    // in the MIDI streaming interface; its jacks so far (id, iJack); the endpoint just read (IN?)
    let (mut i, mut midi, mut jacks, mut pending) = (0usize, false, Vec::<(u8, u8)>::new(), None::<bool>);
    while i + 2 <= conf.len() {
        let len = conf[i] as usize;
        if len < 2 {
            break;
        }
        let d = &conf[i..(i + len).min(conf.len())];
        match d[1] {
            4 if d.len() >= 7 => {
                midi = d[5] == 1 && d[6] == 3;
                jacks.clear();
                pending = None;
            }
            // MIDI_IN_JACK / MIDI_OUT_JACK: its type, its id, (an OUT jack's sources,) iJack last
            0x24 if midi && d.len() == len && len >= 6 && matches!(d[2], 2 | 3) => jacks.push((d[4], d[len - 1])),
            5 if midi && d.len() >= 4 && d[3] & 3 == 2 => {
                let ep = d[2];
                pending = None;
                if ep & 0x80 != 0 && m.in_ep == 0 {
                    (m.in_ep, m.inp, pending) = (ep, vec![MidiCable::default()], Some(true));
                } else if ep & 0x80 == 0 && m.out_ep == 0 {
                    (m.out_ep, m.out, pending) = (ep, vec![MidiCable::default()], Some(false));
                }
            }
            // MS_GENERAL right after the endpoint: bNumEmbMIDIJack, then the jacks (16 at most:
            // the cable number is 4 bits)
            0x25 if d.len() >= 4 && d[2] == 1 => {
                if let Some(inp) = pending.take() {
                    let cables: Vec<MidiCable> = d[4..].iter().take((d[3] as usize).min(16)).map(|&jack| {
                        let istr = jacks.iter().find(|j| j.0 == jack).map_or(0, |j| j.1);
                        MidiCable { jack, istr, name: String::new() }
                    }).collect();
                    if !cables.is_empty() {
                        *if inp { &mut m.inp } else { &mut m.out } = cables;
                    }
                }
            }
            _ => pending = None,
        }
        i += len;
    }
    m
}

/// A complete MIDI message as USB-MIDI event packets (cable 0).
pub fn usb_midi_packets(msg: &[u8]) -> Vec<[u8; 4]> {
    let mut out = Vec::new();
    let Some(&st) = msg.first() else { return out };
    if st == 0xf0 {
        let mut chunks = msg.chunks(3).peekable();
        while let Some(c) = chunks.next() {
            let end = chunks.peek().is_none() && c.last() == Some(&0xf7);
            let cin = if end { 4 + c.len() as u8 } else { 4 };
            out.push([cin, c[0], *c.get(1).unwrap_or(&0), *c.get(2).unwrap_or(&0)]);
        }
        return out;
    }
    let cin = match st {
        0x80..=0xef => st >> 4,
        0xf1 | 0xf3 => 2,
        0xf2 => 3,
        0xf6 | 0xf7 => 5,
        0xf8..=0xff => 0xf,
        _ => return out,
    };
    out.push([cin, st, *msg.get(1).unwrap_or(&0), *msg.get(2).unwrap_or(&0)]);
    out
}

/// One USB-MIDI event packet into complete messages (`sysex` holds a SysEx under way).
pub fn midi_from_packet(p: &[u8; 4], sysex: &mut Vec<u8>, out: &mut Vec<Vec<u8>>) {
    let n = match p[0] & 0xf {
        0x4 => {
            sysex.extend_from_slice(&p[1..4]);
            return;
        }
        0x5 | 0xf => 1,
        0x2 | 0x6 | 0xc | 0xd => 2,
        0x3 | 0x7 | 0x8..=0xb | 0xe => 3,
        _ => return,
    };
    let cin = p[0] & 0xf;
    if (5..=7).contains(&cin) && (!sysex.is_empty() || p[1] == 0xf0) {
        sysex.extend_from_slice(&p[1..1 + (cin as usize - 4)]);
        out.push(std::mem::take(sysex));
        return;
    }
    out.push(p[1..1 + n].to_vec());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn midi_packets_round_trip() {
        let msgs: Vec<Vec<u8>> = vec![
            vec![0x90, 60, 100],
            vec![0xc0, 4],
            vec![0xf0, 0x00, 0x32, 0x45, 0x00, 0x00, 0x00, 0x40, 0x7f, 0xf7],
            vec![0xf0, 0x22, 0x24, 0x35, 0x7f, 0xf7],
            vec![0xf0, 1, 0xf7],
            vec![0xf8],
        ];
        let mut sx = Vec::new();
        let mut out = Vec::new();
        for m in &msgs {
            for p in usb_midi_packets(m) {
                midi_from_packet(&p, &mut sx, &mut out);
            }
        }
        assert_eq!(out, msgs);
    }

    /// RAM for the endpoints' DMA.
    struct Ram(Vec<u8>);
    impl Dma for Ram {
        fn dma_read8(&mut self, addr: u32) -> u8 {
            self.0[addr as usize & 0xfff]
        }
        fn dma_write8(&mut self, addr: u32, v: u8) {
            self.0[addr as usize & 0xfff] = v;
        }
    }

    const EP0_BUF: u32 = 0x100;
    const EP1_TX: u32 = 0x200;
    const EP1_RX: u32 = 0x300;
    const EP4_TX: u32 = 0x400;

    /// A USB-MIDI device's firmware that polls the SIE, as Felucca's usb.c does: EP0's
    /// requests from a descriptor table, then MIDI on EP1 both ways.
    struct Fw {
        t: u64,
        conf: Vec<u8>,
        addr: Option<u8>,
        got: Vec<u8>,
        /// USB audio: the alternate setting the host chose, SET_CUR's rate (its data stage
        /// pending), and the next frame's value; `feed` off: no packet queued.
        alt: u8,
        rate: u32,
        cur_data: bool,
        next: u16,
        feed: bool,
        /// SET_CUR stalled (a device with a fixed rate).
        refuse_cur: bool,
        /// The rest of a descriptor longer than a packet (EP0 sends 64 bytes at a time).
        rest: Vec<u8>,
        /// The descriptors the host asked for (GET_DESCRIPTOR's wValue).
        asked: Vec<u16>,
    }
    impl Fw {
        fn new(conf: Vec<u8>) -> Self {
            Fw { t: 0, conf, addr: None, got: Vec::new(), alt: 0, rate: 0, cur_data: false, next: 0, feed: true,
                 refuse_cur: false, rest: Vec::new(), asked: Vec::new() }
        }
        fn w(&mut self, u: &mut Usb, r: u32, v: u8) {
            u.write(USB_LO + 4, r << 8 | v as u32, self.t);
            self.t += 10;
        }
        fn r(&mut self, u: &mut Usb, r: u32) -> u8 {
            u.write(USB_LO + 4, r << 8 | 0x4000, self.t);
            self.t += 10;
            let v = u.read(USB_LO + 4, self.t);
            assert!(v & 0x8000 != 0, "the SIE answers");
            v as u8
        }
        fn desc(&self, wv: u16) -> Vec<u8> {
            match wv {
                0x0100 => vec![18, 1, 0x10, 1, 0, 0, 0, 64, 0x34, 0x12, 0x78, 0x56, 0, 1, 0, 2, 0, 1],
                0x0200 => self.conf.clone(),
                0x0300 => vec![4, 3, 0x09, 0x04],
                0x0302 => vec![10, 3, b'T', 0, b'e', 0, b's', 0, b't', 0],
                // (jack names, for the configurations that have them)
                0x0303 => vec![10, 3, b'K', 0, b'e', 0, b'y', 0, b's', 0],
                0x0304 => vec![16, 3, b'C', 0, b'o', 0, b'n', 0, b't', 0, b'r', 0, b'o', 0, b'l', 0],
                _ => Vec::new(),
            }
        }
        /// After each frame: what the main loop does.
        fn poll(&mut self, u: &mut Usb, ram: &mut Ram) {
            let tx = self.r(u, S_INTRTX1);
            if tx & 1 != 0 {
                self.w(u, S_INDEX, 0);
                let csr = self.r(u, S_CSR0);
                if csr & 1 == 0 && !self.rest.is_empty() {
                    if csr & 2 == 0 {
                        // the packet before went: the next one
                        let d = std::mem::take(&mut self.rest);
                        self.ep0_in(u, ram, &d, 0);
                    }
                } else if csr & 1 == 0 {
                    if let Some(a) = self.addr.take() {
                        self.w(u, S_FADDR, a); // after SET_ADDRESS's status stage
                    }
                } else if self.cur_data {
                    // SET_CUR's data stage: 3 bytes, the rate
                    let n = self.r(u, S_COUNT0) as u32;
                    let d: Vec<u8> = (0..n).map(|i| ram.dma_read8(EP0_BUF + i)).collect();
                    self.rate = u32::from(d[0]) | u32::from(d[1]) << 8 | u32::from(d[2]) << 16;
                    self.cur_data = false;
                    self.w(u, S_CSR0, 0x40 | 0x08);
                } else {
                    let s: Vec<u8> = (0..8).map(|i| ram.dma_read8(EP0_BUF + i)).collect();
                    let (wv, wl) = (u16::from_le_bytes([s[2], s[3]]), u16::from_le_bytes([s[6], s[7]]) as usize);
                    match (s[0], s[1]) {
                        // (a descriptor it does not have: stalled)
                        (0x80, 6) if self.desc(wv).is_empty() => {
                            self.asked.push(wv);
                            self.w(u, S_CSR0, 0x40 | 0x20);
                        }
                        (0x80, 6) => {
                            self.asked.push(wv);
                            let d = self.desc(wv);
                            let n = d.len().min(wl);
                            self.ep0_in(u, ram, &d[..n], 0x40);
                        }
                        (0, 5) => {
                            self.addr = Some(s[2]);
                            self.w(u, S_CSR0, 0x40 | 0x08);
                        }
                        (0x01, 0x0b) => {
                            self.alt = s[2];
                            self.w(u, S_INDEX, 4);
                            self.w(u, S_TXCSR2, 0x40); // isochronous
                            self.w(u, S_INDEX, 0);
                            self.w(u, S_CSR0, 0x40 | 0x08);
                        }
                        (0x22, 0x01) if self.refuse_cur => self.w(u, S_CSR0, 0x40 | 0x20), // SendStall
                        (0x22, 0x01) => {
                            self.cur_data = true; // the data stage follows
                            self.w(u, S_CSR0, 0x40);
                        }
                        _ => self.w(u, S_CSR0, 0x40 | 0x08),
                    }
                }
            }
            if self.r(u, S_INTRRX1) & 2 != 0 {
                self.w(u, S_INDEX, 1);
                let n = self.r(u, S_COUNT0) as u32;
                self.got.extend((0..n).map(|i| ram.dma_read8(EP1_RX + i)));
                self.w(u, S_RXCSR1, 0);
            }
            if self.alt == 1 && self.feed {
                // a packet of 44 stereo frames on EP4 once the last one went: L = R = a counter
                self.w(u, S_INDEX, 4);
                if self.r(u, S_CSR0) & 1 == 0 {
                    for k in 0..44u32 {
                        for c in 0..2u32 {
                            let v = self.next.to_le_bytes();
                            ram.dma_write8(EP4_TX + 4 * k + 2 * c, v[0]);
                            ram.dma_write8(EP4_TX + 4 * k + 2 * c + 1, v[1]);
                        }
                        self.next = self.next.wrapping_add(1);
                    }
                    u.write(USB_LO + 0x34, 176, self.t);
                    self.w(u, S_CSR0, 1);
                }
            }
        }
        /// IN data on EP0, 64 bytes at a time (the rest after the host has taken this packet):
        /// `serviced` 0x40 with the first packet (ServicedRxPktRdy of its SETUP).
        fn ep0_in(&mut self, u: &mut Usb, ram: &mut Ram, d: &[u8], serviced: u8) {
            let n = d.len().min(64);
            for (i, &b) in d[..n].iter().enumerate() {
                ram.dma_write8(EP0_BUF + i as u32, b);
            }
            u.write(USB_LO + 8, n as u32, self.t);
            self.rest = d[n..].to_vec();
            // (a packet of exactly 64 that ends it: the host's short-packet rule needs a ZLP; not here)
            let end = if self.rest.is_empty() { 0x08 } else { 0 };
            self.w(u, S_CSR0, serviced | end | 0x02);
        }

        /// One USB-MIDI packet to the computer on EP1.
        fn send(&mut self, u: &mut Usb, ram: &mut Ram, p: [u8; 4]) {
            for (i, &b) in p.iter().enumerate() {
                ram.dma_write8(EP1_TX + i as u32, b);
            }
            u.write(USB_LO + 0xc, 4, self.t);
            self.w(u, S_INDEX, 1);
            self.w(u, S_CSR0, 1);
        }
    }

    /// A configuration with a MIDI streaming interface, bulk OUT 1 and IN 0x81.
    fn midi_conf(total: u16) -> Vec<u8> {
        let mut c = vec![9, 2, total as u8, (total >> 8) as u8, 2, 1, 0, 0x80, 50];
        c.extend([9, 4, 0, 0, 0, 1, 1, 0, 0]);
        c.extend([9, 4, 1, 0, 2, 1, 3, 0, 0]);
        c.extend([9, 5, 0x01, 2, 64, 0, 0, 0, 0]);
        c.extend([9, 5, 0x81, 2, 64, 0, 0, 0, 0]);
        c
    }

    fn device(conf: Vec<u8>) -> (Usb, Fw, Ram) {
        let mut u = Usb { cable: true, sie_cycles: 1, ..Default::default() };
        u.write(USB_LO, 1 | 4, 0); // on, the SIE out of reset, every endpoint's DMA on
        u.write(USB_LO + 0x18, EP0_BUF, 0);
        u.write(USB_LO + 0x1c, EP1_TX, 0);
        u.write(USB_LO + 0x20, EP1_RX, 0);
        u.write(USB_LO + 0x38, EP4_TX, 0);
        (u, Fw::new(conf), Ram(vec![0; 0x1000]))
    }

    fn run(u: &mut Usb, fw: &mut Fw, ram: &mut Ram, frames: usize) {
        for _ in 0..frames {
            u.frame(ram, true);
            fw.poll(u, ram);
        }
    }

    /// Enumeration step by step (descriptors, SET_ADDRESS at its status stage, the product
    /// string, SET_CONFIGURATION), then MIDI both ways.
    #[test]
    fn a_polling_device_enumerates_and_talks_midi() {
        let (mut u, mut fw, mut ram) = device(midi_conf(45));
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!(u.events, [UsbEvent::Configured { product: "Test".into(), vid: 0x1234, pid: 0x5678 }]);
        assert_eq!(u.product(), Some("Test"));
        assert_eq!(u.faddr, 9, "at the address the host gave");

        u.midi_send(&[0x90, 60, 100]);
        run(&mut u, &mut fw, &mut ram, 2);
        assert_eq!(fw.got, [0x09, 0x90, 60, 100]);

        fw.send(&mut u, &mut ram, [0x08, 0x80, 60, 0]);
        run(&mut u, &mut fw, &mut ram, 2);
        assert_eq!(u.midi_take(), [(0, vec![0x80, 60, 0])]);

        // the pull-up goes: off the bus
        u.frame(&mut ram, false);
        assert_eq!(u.events.last(), Some(&UsbEvent::Detached));
        assert_eq!(u.product(), None);
    }

    /// MIDI's configuration and a USB audio streaming interface: IF 2, alt 0 without an
    /// endpoint, alt 1 with an isochronous IN endpoint 0x84 and a Type I format of 2 channels of
    /// 16 bits at 44100 or 48000 Hz.
    fn audio_conf() -> Vec<u8> {
        audio_conf_with(true, &[2, 0x44, 0xac, 0x00, 0x80, 0xbb, 0x00])
    }

    /// `audio_conf` with or without SET_CUR (the CS endpoint's bit 0), and the format's rates
    /// (bSamFreqType and its 3-byte rates; 0: a range, low and high).
    fn audio_conf_with(rate_control: bool, rates: &[u8]) -> Vec<u8> {
        let mut c = midi_conf(0);
        c[4] = 3;
        c.extend([9, 4, 2, 0, 0, 1, 2, 0, 0]);
        c.extend([9, 4, 2, 1, 1, 1, 2, 0, 0]);
        c.extend([7, 0x24, 1, 2, 1, 1, 0]);
        c.extend([(8 + rates.len() - 1) as u8, 0x24, 2, 1, 2, 2, 16]);
        c.extend(rates);
        c.extend([9, 5, 0x84, 0x05, 196, 0, 1, 0, 0]);
        c.extend([7, 0x25, 1, rate_control as u8, 0, 0, 0]);
        let n = c.len() as u16;
        c[2..4].copy_from_slice(&n.to_le_bytes());
        c
    }

    /// The host records a USB audio device: it finds the stream, chooses its alternate setting
    /// (SET_INTERFACE), asks for 48 kHz (SET_CUR with its data stage), then takes a packet a
    /// frame; a frame the device queued nothing for comes back empty, with UnderRun set.
    #[test]
    fn a_usb_audio_device_is_recorded() {
        assert_eq!(find_audio(&audio_conf()), Some(AudioStream { interface: 2, alt: 1, ep: 0x84, max_packet: 196,
                                                                channels: 2, sample_bytes: 2, rates: vec![44_100, 48_000],
                                                                rate_range: None, rate_control: true }));
        assert_eq!(find_audio(&midi_conf(45)), None);
        // a continuous range offers what lies in it
        let a = find_audio(&audio_conf_with(true, &[0, 0x40, 0x1f, 0x00, 0x80, 0xbb, 0x00])).unwrap();
        assert_eq!((a.rate_range, a.offers(44_100), a.offers(96_000), a.default_rate()), (Some((8_000, 48_000)), true, false, 8_000));
        // a playback interface: an iso OUT data endpoint and its iso IN feedback endpoint (no CS endpoint
        // descriptor after it) is no recording
        let mut p = midi_conf(0);
        p[4] = 3;
        p.extend([9, 4, 2, 0, 0, 1, 2, 0, 0]);
        p.extend([9, 4, 2, 1, 2, 1, 2, 0, 0]);
        p.extend([11, 0x24, 2, 1, 2, 2, 16, 1, 0x44, 0xac, 0x00]);
        p.extend([9, 5, 0x03, 0x05, 196, 0, 1, 0, 0x83]);
        p.extend([7, 0x25, 1, 1, 0, 0, 0]);
        p.extend([9, 5, 0x83, 0x11, 3, 0, 1, 1, 0]);
        let n = p.len() as u16;
        p[2..4].copy_from_slice(&n.to_le_bytes());
        assert_eq!(find_audio(&p), None);
        let (mut u, mut fw, mut ram) = device(audio_conf());
        u.audio_record(48_000);
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!(u.product(), Some("Test"));
        assert_eq!((fw.alt, fw.rate, u.audio_rate), (1, 48_000, 48_000), "SET_INTERFACE, SET_CUR");
        let pkts = u.audio_packets;
        assert!(pkts > 10 && u.audio_empty == 0, "{pkts} packets, {} empty", u.audio_empty);
        let left: Vec<i16> = u.audio.iter().step_by(2).copied().collect();
        assert_eq!(left.len(), 44 * pkts as usize);
        assert!(left.windows(2).all(|w| w[1] == w[0].wrapping_add(1)), "every frame, in order");

        fw.feed = false; // nothing queued: an empty packet a frame, and UnderRun
        run(&mut u, &mut fw, &mut ram, 5);
        assert!(u.audio_empty >= 4 && u.audio_underruns == u.audio_empty, "{} empty", u.audio_empty);
        fw.w(&mut u, S_INDEX, 4);
        assert_eq!(fw.r(&mut u, S_CSR0) & 4, 4, "UnderRun");
        fw.w(&mut u, S_CSR0, 0);
        assert_eq!(fw.r(&mut u, S_CSR0) & 4, 0, "cleared by a write");

        // not asked for: no SET_INTERFACE, nothing recorded
        let (mut u, mut fw, mut ram) = device(audio_conf());
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!((fw.alt, u.audio_packets), (0, 0));

        // no rate control on the endpoint: no SET_CUR, its own (first) rate
        let (mut u, mut fw, mut ram) = device(audio_conf_with(false, &[2, 0x44, 0xac, 0x00, 0x80, 0xbb, 0x00]));
        u.audio_record(48_000);
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!((fw.alt, fw.rate, u.audio_rate), (1, 0, 44_100));
        assert!(u.audio_packets > 10);

        // SET_CUR stalled: the stream at the device's own rate all the same
        let (mut u, mut fw, mut ram) = device(audio_conf());
        fw.refuse_cur = true;
        u.audio_record(48_000);
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!((fw.alt, fw.rate, u.audio_rate), (1, 0, 44_100));
        assert!(u.audio_packets > 10, "{} packets", u.audio_packets);

        // a chip reset: a fresh controller (plugged again), the recording kept
        let n = u.audio.len();
        let mut fresh = Usb { cable: true, sie_cycles: 1, ..Default::default() };
        fresh.keep_recording(&mut u);
        assert_eq!((fresh.audio.len(), fresh.audio_want, fresh.audio_rate), (n, Some(48_000), 44_100));
    }

    /// A configuration whose wTotalLength is too short for one (or 0) fails the enumeration
    /// instead of reading past it.
    #[test]
    fn a_short_configuration_fails_the_enumeration() {
        for total in [0u16, 4, 8] {
            let (mut u, mut fw, mut ram) = device(midi_conf(total));
            run(&mut u, &mut fw, &mut ram, 200);
            assert!(matches!(u.events.as_slice(), [UsbEvent::Failed(_)]), "wTotalLength {total}: {:?}", u.events);
            assert_eq!(u.product(), None);
        }
    }

    /// A configuration as a USB-MIDI device with a cable a name in `names` each way describes
    /// them (Felucca's has one): a cable's embedded IN and OUT jack (4n + 1, 4n + 3; an external
    /// jack wired to each), both named by that string (0: no name), and each endpoint's
    /// class-specific descriptor with its jacks: bulk OUT 1 the embedded IN ones, IN 0x81 the
    /// embedded OUT ones.
    fn midi_cables_conf(names: &[u8]) -> Vec<u8> {
        let mut c = vec![9, 2, 0, 0, 2, 1, 0, 0x80, 50];
        c.extend([9, 4, 0, 0, 0, 1, 1, 0, 0]);
        c.extend([9, 0x24, 1, 0x00, 0x01, 9, 0, 1, 1]);
        c.extend([9, 4, 1, 0, 2, 1, 3, 0, 0]);
        c.extend([7, 0x24, 1, 0x00, 0x01, 0, 0]);
        let ms = c.len() - 7;
        let jack = |n: usize, k: u8| 4 * n as u8 + k;
        for (n, &name) in names.iter().enumerate() {
            c.extend([6, 0x24, 2, 1, jack(n, 1), name]);
            c.extend([6, 0x24, 2, 2, jack(n, 2), 0]);
            c.extend([9, 0x24, 3, 1, jack(n, 3), 1, jack(n, 2), 1, name]);
            c.extend([9, 0x24, 3, 2, jack(n, 4), 1, jack(n, 1), 1, 0]);
        }
        for (ep, k) in [(0x01, 1), (0x81, 3)] {
            c.extend([9, 5, ep, 2, 64, 0, 0, 0, 0]);
            c.extend([4 + names.len() as u8, 0x25, 1, names.len() as u8]);
            c.extend((0..names.len()).map(|n| jack(n, k)));
        }
        let (total, ms_total) = (c.len() as u16, (c.len() - ms) as u16);
        c[2..4].copy_from_slice(&total.to_le_bytes());
        c[ms + 5..ms + 7].copy_from_slice(&ms_total.to_le_bytes());
        c
    }

    fn cable(jack: u8, istr: u8, name: &str) -> MidiCable {
        MidiCable { jack, istr, name: name.into() }
    }

    /// The cables are the jacks each endpoint's class-specific descriptor lists; one cable
    /// without it. A port a cable, named as a computer names them.
    #[test]
    fn the_endpoints_jacks_are_the_devices_cables() {
        // no class-specific descriptors at all: the endpoints, a cable each
        let one = find_midi(&midi_conf(45));
        assert_eq!(one, MidiPorts { out_ep: 0x01, out: vec![cable(0, 0, "")], in_ep: 0x81, inp: vec![cable(0, 0, "")] });
        assert_eq!(one.names("Test (emu)"), (vec!["Test (emu)".to_string()], vec!["Test (emu)".to_string()]));
        // one cable, with its jacks (and USB audio after it): still the device's own name, whatever its jack's
        let mut felucca = audio_conf();
        felucca.truncate(27);
        felucca.extend(&midi_cables_conf(&[3])[36..]);
        felucca.extend(&audio_conf()[45..]);
        let one = find_midi(&felucca);
        assert_eq!(one, MidiPorts { out_ep: 0x01, out: vec![cable(1, 3, "")], in_ep: 0x81, inp: vec![cable(3, 3, "")] });
        assert!(!one.several());
        assert_eq!(one.names("Test (emu)").1, ["Test (emu)"]);
        // two cables each way, unnamed: Port 1 and Port 2
        let mut two = find_midi(&midi_cables_conf(&[0, 0]));
        assert_eq!(two, MidiPorts { out_ep: 0x01, out: vec![cable(1, 0, ""), cable(5, 0, "")],
                                    in_ep: 0x81, inp: vec![cable(3, 0, ""), cable(7, 0, "")] });
        let ports = vec!["Test (emu) Port 1".to_string(), "Test (emu) Port 2".to_string()];
        assert_eq!(two.names("Test (emu)"), (ports.clone(), ports.clone()));
        // two from the device and one to it: the one is Port 1 all the same; a jack's name is its port's
        two.out.truncate(1);
        two.inp[1].name = "Control".into();
        assert_eq!(two.names("Test (emu)"), (ports[..1].to_vec(), vec![ports[0].clone(), "Test (emu) Control".to_string()]));
        // an endpoint that says it has no jacks has its one cable; one cut short has those that are there
        let mut c = midi_cables_conf(&[0, 0]);
        let at = c.len() - 6;
        c[at + 3] = 0;
        assert_eq!(find_midi(&c).inp, [cable(0, 0, "")]);
        c[at + 3] = 9;
        assert_eq!(find_midi(&c).inp, [cable(3, 0, ""), cable(7, 0, "")]);
        assert_eq!(find_midi(&[]), MidiPorts::default());
    }

    /// A device with two cables each way: the computer has two ports, and what it sends on the
    /// second reaches the device on cable 1, what the device sends on cable 1 comes in on the
    /// second; a SysEx on each at once stays two messages.
    #[test]
    fn a_device_with_two_cables_is_two_ports() {
        let (mut u, mut fw, mut ram) = device(midi_cables_conf(&[0, 0]));
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!(u.events, [UsbEvent::Configured { product: "Test".into(), vid: 0x1234, pid: 0x5678 }]);
        assert_eq!((u.midi.out.len(), u.midi.inp.len()), (2, 2));
        assert_eq!(u.midi.names("Test").1, ["Test Port 1", "Test Port 2"]);
        assert_eq!(fw.asked, [0x0100, 0x0100, 0x0200, 0x0200, 0x0300, 0x0302], "no names to ask for");

        // to the device: the first port is cable 0, the second cable 1; there is no third
        u.midi_send(&[0x90, 60, 100]);
        assert!(u.midi_send_on(1, &[0xb0, 7, 100]));
        assert!(u.midi_send_on(1, &[0xf0, 0x7d, 1, 2, 0xf7]));
        assert!(!u.midi_send_on(2, &[0x90, 61, 100]));
        run(&mut u, &mut fw, &mut ram, 2);
        assert_eq!(fw.got, [0x09, 0x90, 60, 100, 0x1b, 0xb0, 7, 100, 0x14, 0xf0, 0x7d, 1, 0x16, 2, 0xf7, 0]);
        assert_eq!(u.midi_pending(), 0);

        // from the device: a message a cable, then a SysEx on each, their packets in turn
        for p in [[0x18, 0x80, 60, 0], [0x0b, 0xb0, 1, 2],
                  [0x04, 0xf0, 1, 2], [0x14, 0xf0, 0x7d, 9], [0x06, 3, 0xf7, 0], [0x17, 8, 7, 0xf7]] {
            fw.send(&mut u, &mut ram, p);
            run(&mut u, &mut fw, &mut ram, 1);
        }
        assert_eq!(u.midi_take(), [(1, vec![0x80, 60, 0]), (0, vec![0xb0, 1, 2]),
                                   (0, vec![0xf0, 1, 2, 3, 0xf7]), (1, vec![0xf0, 0x7d, 9, 8, 7, 0xf7])]);

        // a cable the endpoint does not have: no port of the computer's gets it
        fw.send(&mut u, &mut ram, [0x29, 0x90, 60, 100]);
        run(&mut u, &mut fw, &mut ram, 2);
        assert_eq!((u.midi_take(), u.in_stray), (vec![], 1));
    }

    /// The host reads the names of the jacks of a device with several cables, and they name its
    /// ports; a name the device does not give (stalled) leaves that cable "Port N". Of a device with
    /// one cable no name is asked for: it is enumerated as it always was.
    #[test]
    fn the_jacks_names_are_the_ports_names() {
        let (mut u, mut fw, mut ram) = device(midi_cables_conf(&[3, 4]));
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!(u.product(), Some("Test"));
        assert_eq!(fw.asked[4..], [0x0300, 0x0302, 0x0303, 0x0304]);
        assert_eq!(u.midi.inp, [cable(3, 3, "Keys"), cable(7, 4, "Control")]);
        let ports = vec!["Test (emu) Keys".to_string(), "Test (emu) Control".to_string()];
        assert_eq!(u.midi.names("Test (emu)"), (ports.clone(), ports));

        let (mut u, mut fw, mut ram) = device(midi_cables_conf(&[9, 4]));
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!(u.events, [UsbEvent::Configured { product: "Test".into(), vid: 0x1234, pid: 0x5678 }]);
        assert_eq!(fw.asked[6..], [0x0304, 0x0309]);
        assert_eq!(u.midi.names("Test").0, ["Test Port 1", "Test Control"]);
        u.midi_send_on(1, &[0xc0, 4]);
        run(&mut u, &mut fw, &mut ram, 2);
        assert_eq!(fw.got, [0x1c, 0xc0, 4, 0], "and the device goes on after the stall");

        let (mut u, mut fw, mut ram) = device(midi_cables_conf(&[3]));
        run(&mut u, &mut fw, &mut ram, 200);
        assert_eq!(fw.asked, [0x0100, 0x0100, 0x0200, 0x0200, 0x0300, 0x0302]);
        assert_eq!((u.midi.several(), u.midi.names("Test (emu)").0), (false, vec!["Test (emu)".to_string()]));
        // (and a cable number it does not have is not sent to it, nor taken from it)
        assert!(!u.midi_send_on(1, &[0x90, 60, 100]));
        assert_eq!(u.midi_pending(), 0);
        fw.send(&mut u, &mut ram, [0x19, 0x90, 60, 100]);
        run(&mut u, &mut fw, &mut ram, 2);
        assert_eq!((u.midi_take(), u.in_stray), (vec![], 1));
    }
}
