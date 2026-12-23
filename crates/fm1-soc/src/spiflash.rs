//! SPI0 (0x11C00) driving the external SPI NOR flash.
//!
//! The firmware talks to the flash directly (with the SFC/XIP switched off)
//! for JEDEC probing, status reads, sector erase and page program — the
//! stock app in `norflash_*`, Felucca in `hal/fm1_flash.h`. Register use as
//! seen there: CON bit15 = transfer pending (set when a byte transfer
//! completes), bit14 = clear pending (write), bit12 = direction (1 = rx),
//! bit3 = enable; BUF holds the byte to send / the byte received. Chip
//! select is PD0, driven as a GPIO by the firmware.
//!
//! The flash is a 1 MiB part reporting JEDEC `85 60 14` (the Puya of most real
//! units), or `B3 60 14` (the UC25HQ80 of the newer ones: `FlashPart`). A larger chip
//! (`SpiFlash::with_size`, up to 16 MiB) reports its size in the last byte, as these parts do
//! (log2 of the bytes: 0x14 is 1 MiB, 0x16 4 MiB). Commands modelled: 9F (JEDEC id), 4B (unique id), 05/35 (status
//! 1/2), 06/04 (WREN/WRDI), 03/0B (read / fast read), 20 (4 KiB erase),
//! D8 (64 KiB erase), 02 (page program). Erase/program are instantaneous;
//! status never reports busy.
//!
//! Power cuts (FM1_FLASH_CUT=N): the Nth erase or page program is cut half way (the first
//! half of its bytes changed, the rest as before), and nothing after it reaches the chip, as if
//! the power went there. With fm1-live's `--flash FILE` the next run boots from what was left.

pub const SPI0_BASE: u32 = 0x11c00;
/// The FM-1's flash size, and the default of every chip made without one.
pub const FLASH_SIZE: usize = 1 << 20;
/// The largest chip: the three address bytes of a read, an erase or a program reach 16 MiB.
pub const FLASH_SIZE_MAX: usize = 1 << 24;

/// `size` as a chip's size: a power of two from `FLASH_SIZE` to `FLASH_SIZE_MAX`.
pub fn check_flash_size(size: usize) -> Result<usize, String> {
    if size.is_power_of_two() && (FLASH_SIZE..=FLASH_SIZE_MAX).contains(&size) {
        Ok(size)
    } else {
        Err(format!("{size} is not a flash size: a power of two from 1 MiB to 16 MiB"))
    }
}

/// The FM-1's flash part. Units sold until autumn 2026 carry a Puya P25Q80; the ones sold since
/// (mostly from AliExpress) a UC25HQ80 (fm1-base device/fm1_flash_ok.h). Both are 1 MiB with the
/// same plain SPI NOR commands, so only the JEDEC id the firmware reads tells them apart; a
/// firmware that knows only the Puya takes the newer units for unknown (its saves stay in RAM,
/// its update loader refuses to install). The SMK-37 Pro has its own part (`Soc::set_board`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FlashPart {
    /// Puya P25Q80, JEDEC 85 60 14: the stock FM-1's
    #[default]
    P25q80,
    /// UC25HQ80, JEDEC B3 60 14: the newer units'
    Uc25hq80,
}

impl FlashPart {
    pub const NAMES: &'static str = "p25q80 (the stock part), uc25hq80 (units sold since autumn 2026)";

    pub fn jedec(self) -> [u8; 3] {
        match self {
            FlashPart::P25q80 => [0x85, 0x60, 0x14],
            FlashPart::Uc25hq80 => [0xb3, 0x60, 0x14],
        }
    }

    /// By its name (`p25q80`, `puya`; `uc25hq80`, `uc25`, `new`), in any case.
    pub fn parse(name: &str) -> Option<FlashPart> {
        match name.to_ascii_lowercase().as_str() {
            "p25q80" | "puya" | "stock" | "old" => Some(FlashPart::P25q80),
            "uc25hq80" | "uc25" | "new" => Some(FlashPart::Uc25hq80),
            _ => None,
        }
    }
}

pub struct SpiFlash {
    pub mem: Vec<u8>,
    pub con: u32,
    pub buf: u32,
    cs_low: bool,
    cmd: u8,
    nbytes: usize,
    addr: u32,
    wel: bool,
    /// bytes in the current command (after the opcode), for address assembly
    pending_prog: Vec<u8>,
    /// FM1_FLASH_TRACE: log each command on CS release
    trace: bool,
    /// JEDEC / unique-id reads
    pub jedec: [u8; 3],
    /// The flash range the last erase or page program changed (`Soc` mirrors it into the XIP
    /// window), taken by the reader.
    pub changed: Option<(usize, usize)>,
    /// Persistence generation, independent of the range consumed by XIP synchronization.
    pub revision: u32,
    /// Erases and page programs so far (the power-cut points)
    pub ops: u32,
    /// FM1_FLASH_CUT: the op that is cut half way; none reach the chip after it
    pub cut_at: Option<u32>,
}

impl Default for SpiFlash {
    fn default() -> Self {
        Self::new()
    }
}

impl SpiFlash {
    pub fn new() -> Self {
        Self::with_size(FLASH_SIZE)
    }

    /// A chip of `size` bytes (`check_flash_size`: a power of two from 1 MiB to 16 MiB), erased.
    pub fn with_size(size: usize) -> Self {
        let size = check_flash_size(size).unwrap_or_else(|e| panic!("{e}"));
        let mut jedec = FlashPart::P25q80.jedec();
        jedec[2] = size.trailing_zeros() as u8;
        Self {
            mem: vec![0xff; size],
            con: 0,
            buf: 0,
            cs_low: false,
            cmd: 0,
            nbytes: 0,
            addr: 0,
            wel: false,
            pending_prog: Vec::new(),
            jedec,
            trace: std::env::var_os("FM1_FLASH_TRACE").is_some(),
            changed: None,
            revision: 0,
            ops: 0,
            cut_at: std::env::var("FM1_FLASH_CUT").ok().and_then(|v| v.parse().ok()),
        }
    }

    /// The chip's size in bytes.
    pub fn size(&self) -> usize {
        self.mem.len()
    }

    /// The JEDEC id's last byte, the capacity: log2 of the size (0x14 for the FM-1's 1 MiB).
    pub fn capacity_byte(&self) -> u8 {
        self.size().trailing_zeros() as u8
    }

    /// Load a flash image at offset 0 (the rest stays erased).
    pub fn load(&mut self, image: &[u8]) {
        let n = image.len().min(self.mem.len());
        self.mem[..n].copy_from_slice(&image[..n]);
    }

    pub fn busy(&self) -> bool { self.cs_low }

    pub fn set_cs(&mut self, low: bool) {
        if !low && self.cs_low && self.trace && self.nbytes > 0 {
            eprintln!("flash cmd {:02x} addr {:06x} bytes {}", self.cmd, self.addr, self.nbytes);
        }
        if low && !self.cs_low {
            self.cmd = 0;
            self.nbytes = 0;
            self.pending_prog.clear();
        }
        if !low && self.cs_low && self.cmd == 0x02 {
            // page program commits on CS release
            let n = match self.op() { Some(true) => self.pending_prog.len(), Some(false) => self.pending_prog.len() / 2, None => 0 };
            let size = self.size();
            for (i, b) in self.pending_prog.iter().take(n).enumerate() {
                let a = (self.addr as usize + i) & (size - 1);
                self.mem[a] &= *b;
            }
            let a = self.addr as usize & (size - 1);
            if n > 0 {
                self.changed = Some((a, (a + n).min(size)));
                self.revision = self.revision.wrapping_add(1);
            }
            self.pending_prog.clear();
            self.wel = false;
        }
        self.cs_low = low;
    }

    /// One byte exchanged on MOSI; returns the byte on MISO.
    fn transfer(&mut self, out: u8) -> u8 {
        if !self.cs_low {
            return 0xff;
        }
        let i = self.nbytes;
        self.nbytes += 1;
        if i == 0 {
            self.cmd = out;
            self.addr = 0;
            match out {
                0x06 => self.wel = true,
                0x04 => self.wel = false,
                _ => {}
            }
            return 0xff;
        }
        let k = i - 1; // byte index after the opcode
        match self.cmd {
            0x9f => self.jedec.get(k).copied().unwrap_or(0xff),
            0x4b => {
                // 4 dummy bytes then a 16-byte unique id
                if k < 4 { 0xff } else { [0x46, 0x4d, 0x31, 0x2d][(k - 4) & 3] }
            }
            0x05 => if self.wel { 0x02 } else { 0x00 },
            0x35 => 0x00,
            0x03 | 0x0b | 0x20 | 0xd8 | 0x02 => {
                if k < 3 {
                    self.addr = (self.addr << 8) | out as u32;
                    if k == 2 {
                        match self.cmd {
                            0x20 => self.erase(0x1000),
                            0xd8 => self.erase(0x10000),
                            _ => {}
                        }
                    }
                    0xff
                } else if self.cmd == 0x0b && k == 3 {
                    0xff // fast-read dummy byte
                } else if self.cmd == 0x02 {
                    // (every byte is programmed, onwards from the address: `set_cs`. One command
                    // can reach the whole chip once; what it sends past that is not kept, so the
                    // bytes held for it are the chip's size at most)
                    if self.pending_prog.len() < self.size() {
                        self.pending_prog.push(out);
                    }
                    0xff
                } else if self.cmd == 0x03 || self.cmd == 0x0b {
                    let off = if self.cmd == 0x0b { k - 4 } else { k - 3 };
                    self.mem[(self.addr as usize + off) & (self.size() - 1)]
                } else {
                    0xff
                }
            }
            _ => 0xff,
        }
    }

    /// One more erase / program: Some(true) done whole, Some(false) cut half way, None after the cut.
    fn op(&mut self) -> Option<bool> {
        self.ops += 1;
        match self.cut_at {
            Some(c) if self.ops > c => None,
            Some(c) if self.ops == c => Some(false),
            _ => Some(true),
        }
    }

    /// The chip reset (`Soc::chip_reset`): SPI0 back to off, and the command in progress, if
    /// chip select was low, abandoned (a page program's bytes are not programmed). The flash
    /// itself keeps its power, its contents and its write enable.
    pub fn chip_reset(&mut self) {
        (self.con, self.buf, self.cs_low, self.cmd, self.nbytes) = (0, 0, false, 0, 0);
        self.pending_prog.clear();
    }

    /// Has the power been cut (FM1_FLASH_CUT reached)?
    pub fn cut(&self) -> bool { self.cut_at.is_some_and(|c| self.ops >= c) }

    fn erase(&mut self, size: usize) {
        if !self.wel {
            return;
        }
        let n = match self.op() { Some(true) => size, Some(false) => size / 2, None => 0 };
        let chip = self.size();
        let base = (self.addr as usize) & !(size - 1) & (chip - 1);
        self.wel = false;
        if n == 0 {
            return;
        }
        for b in &mut self.mem[base..(base + n).min(chip)] {
            *b = 0xff;
        }
        self.changed = Some((base, (base + n).min(chip)));
        self.revision = self.revision.wrapping_add(1);
    }

    pub fn read(&mut self, addr: u32) -> u32 {
        match addr - SPI0_BASE {
            0x0 => self.con,
            0x8 => self.buf,
            _ => 0,
        }
    }

    pub fn write(&mut self, addr: u32, value: u32) {
        match addr - SPI0_BASE {
            0x0 => {
                // bit14 clears the pending flag; bit15 itself is read-only
                let mut v = (value & !0x8000) | (self.con & 0x8000);
                if value & 0x4000 != 0 {
                    v &= !0xc000;
                }
                self.con = v;
            }
            0x8 => {
                // a BUF write starts one byte transfer (tx or, in rx mode, a
                // dummy out byte); the received byte lands in BUF with PND set
                let rx = self.transfer(value as u8);
                self.buf = if self.con & 0x1000 != 0 { rx as u32 } else { value & 0xff };
                self.con |= 0x8000;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod part_tests {
    use super::FlashPart;
    use crate::{Board, Soc};

    /// The FM-1 reads the part asked for at its JEDEC probe; the SMK-37 Pro keeps its own.
    #[test]
    fn the_flash_part_sets_the_fm1s_jedec_id() {
        assert_eq!(FlashPart::parse("UC25HQ80"), Some(FlashPart::Uc25hq80));
        assert_eq!(FlashPart::parse("new"), Some(FlashPart::Uc25hq80));
        assert_eq!(FlashPart::parse("puya"), Some(FlashPart::P25q80));
        assert_eq!(FlashPart::parse("w25q80"), None);
        let mut soc = Soc::new(64 * 1024, vec![0; 64]);
        assert_eq!(soc.flash.jedec, [0x85, 0x60, 0x14], "the stock Puya unless asked");
        soc.set_flash_part(FlashPart::Uc25hq80);
        assert_eq!(soc.flash.jedec, [0xb3, 0x60, 0x14]);
        soc.set_board(Board::Fm1);
        assert_eq!(soc.flash.jedec, [0xb3, 0x60, 0x14], "a boot keeps the part");
        soc.set_board(Board::Smk37);
        assert_eq!(soc.flash.jedec, [0xeb, 0x60, 0x14], "the SMK-37 Pro's own part");
    }

    /// A page program programs every byte it is sent, onwards from its address: past the end of
    /// its 256-byte page into the next (the chip itself wraps within the page and keeps the last
    /// 256 it was sent: not modelled), and past the end of the chip on from its start. The bytes
    /// held for a command are the chip's size at most: what it sends past that is not kept.
    #[test]
    fn a_page_program_programs_every_byte_up_to_the_chips_size() {
        use super::{SpiFlash, FLASH_SIZE, SPI0_BASE};
        let cmd = |f: &mut SpiFlash, head: &[u8], data: &[u8]| {
            f.set_cs(true);
            for &b in head.iter().chain(data) {
                f.write(SPI0_BASE + 8, b as u32);
            }
            f.set_cs(false);
        };
        let program = |f: &mut SpiFlash, at: u32, data: &[u8]| {
            cmd(f, &[0x06], &[]);
            cmd(f, &[0x02, (at >> 16) as u8, (at >> 8) as u8, at as u8], data);
        };
        let mut f = SpiFlash::new();
        f.cut_at = None;
        // a whole page, as firmwares send it
        let page: Vec<u8> = (0..=255).collect();
        program(&mut f, 0xf1000, &page);
        assert_eq!(&f.mem[0xf1000..0xf1100], &page[..]);
        // 300 bytes from 16 below a page's end: on into the next page and the one after, in order
        let long: Vec<u8> = (0..300u32).map(|i| (i * 7 + 1) as u8).collect();
        program(&mut f, 0xf00f0, &long);
        assert_eq!(&f.mem[0xf00f0..0xf00f0 + 300], &long[..]);
        assert!(f.mem[0xf0000..0xf00f0].iter().all(|&b| b == 0xff), "nothing wrapped to the page's start");
        assert_eq!(f.changed, Some((0xf00f0, 0xf00f0 + 300)));
        // 32 bytes from 16 below the chip's end: the last 16 on from its start (the range the XIP
        // window is told of stops at the chip's end)
        program(&mut f, 0xffff0, &long[..32]);
        assert_eq!((&f.mem[0xffff0..], &f.mem[..16]), (&long[..16], &long[16..32]));
        assert_eq!(f.changed, Some((0xffff0, FLASH_SIZE)));
        // more than the chip holds, from its start: the chip's size of 0xF0 is programmed, over
        // what is there (bits only go to 0); the 5000 bytes of 0x0F after them are not kept, which
        // would have gone on from the start again and cleared its first 5000 bytes
        let mut f = SpiFlash::new();
        f.cut_at = None;
        program(&mut f, 0, &[vec![0xf0; FLASH_SIZE], vec![0x0f; 5000]].concat());
        assert!(f.mem.iter().all(|&b| b == 0xf0));
        assert!(f.pending_prog.capacity() <= 2 * FLASH_SIZE, "nor held");
        assert_eq!((f.ops, f.revision), (1, 1));
    }

    /// The chip's size is the instance's: 1 MiB unless made larger, reporting it in its id, and
    /// only a power of two from 1 MiB to 16 MiB is a chip.
    #[test]
    fn the_flash_size_is_the_chips_and_defaults_to_one_mebibyte() {
        use super::{check_flash_size, SpiFlash, FLASH_SIZE, FLASH_SIZE_MAX};
        let f = SpiFlash::new();
        assert_eq!((f.size(), f.mem.len(), f.jedec), (FLASH_SIZE, 1 << 20, [0x85, 0x60, 0x14]));
        for (size, cap) in [(1 << 20, 0x14), (2 << 20, 0x15), (4 << 20, 0x16), (8 << 20, 0x17), (16 << 20, 0x18)] {
            let f = SpiFlash::with_size(size);
            assert_eq!((f.mem.len(), f.jedec, f.capacity_byte()), (size, [0x85, 0x60, cap], cap));
        }
        let mut soc = Soc::with_flash_size(64 * 1024, vec![0; 64], 4 << 20);
        assert_eq!(soc.flash.jedec, [0x85, 0x60, 0x16]);
        soc.set_flash_part(FlashPart::Uc25hq80);
        assert_eq!(soc.flash.jedec, [0xb3, 0x60, 0x16], "the part's id, the chip's capacity");
        soc.set_board(Board::Smk37);
        assert_eq!(soc.flash.jedec, [0xeb, 0x60, 0x16]);
        for ok in [FLASH_SIZE, 2 << 20, FLASH_SIZE_MAX] {
            assert_eq!(check_flash_size(ok), Ok(ok));
        }
        for bad in [0, 1, 512 << 10, (1 << 20) + 1, 3 << 20, 24 << 20, 32 << 20, usize::MAX] {
            assert!(check_flash_size(bad).is_err(), "{bad}");
        }
    }

    /// A 4 MiB chip reads, programs and erases above 1 MiB, and its addresses wrap at 4 MiB (not
    /// at 1 MiB); the XIP window shows it up to its end, and the 1 MiB chip is as it was.
    #[test]
    fn a_larger_chip_reads_programs_and_erases_above_one_mebibyte() {
        use super::{SpiFlash, SPI0_BASE};
        const SIZE: usize = 4 << 20;
        let cmd = |f: &mut SpiFlash, head: &[u8], data: &[u8]| -> Vec<u8> {
            f.set_cs(true);
            let out = head.iter().chain(data).map(|&b| { f.write(SPI0_BASE + 8, b as u32); f.buf as u8 }).collect();
            f.set_cs(false);
            out
        };
        let at = |a: usize| [(a >> 16) as u8, (a >> 8) as u8, a as u8];
        let mut f = SpiFlash::with_size(SIZE);
        f.cut_at = None;
        f.con = 0x1000;
        // the JEDEC id says 4 MiB
        assert_eq!(&cmd(&mut f, &[0x9f], &[0; 3])[1..], &[0x85, 0x60, 0x16]);
        // a program at 3 MiB lands there, and reads back from there
        let page: Vec<u8> = (0..=255).collect();
        cmd(&mut f, &[0x06], &[]);
        cmd(&mut f, &[&[0x02][..], &at(0x30_0100)].concat(), &page);
        assert_eq!(&f.mem[0x30_0100..0x30_0200], &page[..]);
        assert!(f.mem[..1 << 20].iter().all(|&b| b == 0xff), "nothing wrapped to the first mebibyte");
        assert_eq!(f.changed, Some((0x30_0100, 0x30_0200)));
        let read = cmd(&mut f, &[&[0x03][..], &at(0x30_0100)].concat(), &[0; 4]);
        assert_eq!(&read[4..], &page[..4]);
        // an address past the chip wraps at 4 MiB: 0x400100 is 0x100, not 0x100 + 3 MiB
        assert_eq!(&cmd(&mut f, &[&[0x03][..], &at(0x70_0100)].concat(), &[0; 2])[4..], &page[..2], "0x700100 wraps to 0x300100");
        // a 4 KiB erase and a 64 KiB erase above 1 MiB
        cmd(&mut f, &[0x06], &[]);
        cmd(&mut f, &[&[0x20][..], &at(0x30_0000)].concat(), &[]);
        assert!(f.mem[0x30_0000..0x30_1000].iter().all(|&b| b == 0xff));
        assert_eq!(f.changed, Some((0x30_0000, 0x30_1000)));
        f.mem[0x20_0000] = 0;
        f.mem[0x21_0000] = 0;
        cmd(&mut f, &[0x06], &[]);
        cmd(&mut f, &[&[0xd8][..], &at(0x20_ffff)].concat(), &[]);
        assert_eq!((f.mem[0x20_0000], f.mem[0x21_0000], f.changed), (0xff, 0, Some((0x20_0000, 0x21_0000))));
        // a program that runs off the chip's end goes on from its start, as a 1 MiB chip's does
        f.mem.fill(0xff);
        cmd(&mut f, &[0x06], &[]);
        cmd(&mut f, &[&[0x02][..], &at(SIZE - 2)].concat(), &[1, 2, 3, 4]);
        assert_eq!((&f.mem[SIZE - 2..], &f.mem[..2]), (&[1u8, 2][..], &[3u8, 4][..]));
        assert_eq!(f.changed, Some((SIZE - 2, SIZE)));
        // the chip holds its own size in one command at most
        f.mem.fill(0xff);
        cmd(&mut f, &[0x06], &[]);
        cmd(&mut f, &[0x02, 0, 0, 0], &vec![0x0f; SIZE + 5000]);
        assert!(f.mem.iter().all(|&b| b == 0x0f), "the bytes past the chip's size are not kept");
        assert!(f.pending_prog.capacity() <= 2 * SIZE, "nor held");
    }

    /// The SoC's views of a larger chip: the XIP window reads it above 1 MiB (to its end), a saved
    /// flash of its size restores, and the changed sectors are its own.
    #[test]
    fn the_soc_shows_a_larger_chip_through_the_xip_window() {
        use crate::{XIP_BASE, XIP_FLASH_OFFSET};
        use fm1_core::Bus;
        const SIZE: usize = 16 << 20;
        let mut soc = Soc::with_flash_size(64 * 1024, vec![0; 64], SIZE);
        let mut image = vec![0xffu8; SIZE];
        for at in [0x10_0000usize, 0x40_0000, SIZE - 4] {
            image[at..at + 4].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
        }
        soc.restore_flash(&image);
        assert_eq!(soc.flash.mem, image);
        let window = |off: usize| XIP_BASE + (off - XIP_FLASH_OFFSET) as u32;
        for at in [0x10_0000usize, 0x40_0000, SIZE - 4] {
            assert_eq!(soc.read32(window(at)), 0x4433_2211, "flash {at:#x} through the window");
        }
        assert!(window(SIZE - 4) < 0x0300_0000 && window(SIZE - 4) < crate::OVL_BASE);
        // the 1 MiB chip's window ends with it
        let small = Soc::new(64 * 1024, vec![0; 64]);
        assert_eq!(small.flash.size(), crate::FLASH_SIZE);
        assert!(!matches!(small.region(window(crate::FLASH_SIZE)), crate::Region::XipFlash));
        assert!(matches!(small.region(window(crate::FLASH_SIZE - 4)), crate::Region::XipFlash));
        assert!(matches!(soc.region(window(SIZE - 4)), crate::Region::XipFlash));
    }
}
