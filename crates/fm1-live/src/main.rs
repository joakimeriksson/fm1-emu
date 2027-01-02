//! Play the emulated FM-1 live.
//!
//!   fm1-live [--bin work/felucca_xip.bin] [--entry 0x02000120] [--mhz 240]
//!   fm1-live --bench 3000          # headless: how fast does it run?
//!   fm1-live --fwsc FM-1.fwsc [--syx bank.syx]   # M-VAVE's stock firmware, from its package
//!   fm1-live ... --flash unit.bin  # the flash chip from this file (if it is there), back to it at the end
//!
//! The emulator runs on its own thread, paced to the wall clock: its
//! emulated time stays a little ahead of real time and the I2S output is
//! streamed to the default audio device. The window is the FM-1's front
//! panel (panel.rs): click or drag across the keys (lower on a key = harder: the velocity
//! its pill lands at; dragging down on a held key = pressing it harder), click buttons, drag a
//! knob up/down or scroll over it; MASTER is the volume pot. Shift + click leaves a key or a button
//! held, for a chord or a firmware's two-button gesture; a click on it, or Esc, lets it go. Button
//! and key LEDs follow the firmware's LED lines.
//!
//! Keyboard: A W S E D F T G Y H U J K O L P ; ' = C4..F5 (piano layout),
//! Z / X = OCT- / OCT+, Space = PLAY, Shift+Space = REC (not a key among the notes, where a slip
//! would start a recording), 1..0 = FX SEL ENV LFO EDIT
//! GLO HOME SAVE ARP SEQ, Left/Right = SELECT, Up/Down = PRESETS,
//! , / . = ALGORITHM, Esc quits (with something left held by Shift + click: lets it go).
//!
//! MIDI: every MIDI input of this computer plays the synth through its MIDI IN jack
//! (`--midi none` turns that off, `--midi NAME` takes the inputs whose name contains NAME);
//! `--midi-ch N` sends channel messages to channel N (M-VAVE's firmware listens on 2).
//!
//! USB (`--usb`): a cable to this computer (fm1_soc::usb): the emulated FM-1 enumerates, and a
//! USB-MIDI firmware shows up here as a MIDI device named after it, "<product> (emu)", which
//! any program can play and talk to (Felucca's tools/fm1_install.py, the web installer, a DAW).
//! It goes when the firmware drops off USB (the update mode), as the real one does.
//! Headless (`--shot`): FM1_USB_SEND='MS:HEX…;MS:HEX…' sends those MIDI messages over USB at
//! those times, and what comes back is printed. FM1_USB_WAV=FILE (`--bench` or `--shot`): the
//! computer records the device's USB audio into FILE (FM1_USB_RATE: at that rate).
//!
//! `--flaky-core1 RATE [--seed N]`: core 1 misreads RAM now and then, as on some units;
//! `--cpu1-survives`: a fault on core 1 stops that core alone and cpu0 goes on, as the chip's
//! (fm1_soc::flaky), for trying a firmware's fallback to one core.

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use fm1_core::{Bus, Cpu};
use fm1_soc::{machine, machine::RAM_SIZE, Action, Soc, RAM_BASE};
use minifb::{Key, KeyRepeat, MouseButton, MouseMode, Window, WindowOptions};
use panel::{Ctl, ENCS, H, W};

#[path = "../../fm1-emu/src/buildinfo.rs"]
mod buildinfo;
mod fit;
#[cfg(windows)]
mod exclusive;
mod ctl;
mod labels;
mod panel;
mod remote;
mod wav;
mod panel_smk;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// `--record -` streams the frames on stdout: the run's reports go to stderr then.
static REPORTS_TO_STDERR: AtomicBool = AtomicBool::new(false);

/// println!, except that with `--record -` it prints to stderr (the frames own stdout).
macro_rules! println {
    ($($arg:tt)*) => { say(format_args!($($arg)*)) };
}

fn say(args: std::fmt::Arguments) {
    use std::io::Write;
    let _ = if REPORTS_TO_STDERR.load(Ordering::Relaxed) {
        writeln!(std::io::stderr(), "{args}")
    } else {
        writeln!(std::io::stdout(), "{args}")
    };
}

/// How far emulated time runs ahead of the wall clock before audio starts.
const LEAD_MS: f64 = 60.0;
/// Once the firmware streams audio, the emulator runs whenever less than the target of sound
/// is queued: the audio device sets the pace. The target starts at --latency and grows by this
/// much at each underrun, up to AUDIO_TARGET_MAX_MS: a played note waits about that long.
const AUDIO_TARGET_STEP_MS: f64 = 4.0;
const AUDIO_TARGET_MAX_MS: f64 = 80.0;
/// --latency's default: low on Windows, where it was measured; elsewhere the earlier 50 ms
/// (the JIT's warm-up can underrun at the start there).
const AUDIO_TARGET_DEFAULT_MS: f64 = if cfg!(windows) { 12.0 } else { 50.0 };
/// After this long without an underrun the target comes back down (see [`AudioTarget`]).
const AUDIO_TARGET_CALM: Duration = Duration::from_secs(10);

/// How much audio the emulator keeps queued ahead of the device. An underrun raises it by a
/// step. After a calm while it comes back down by a quarter of the way to the lowest it may
/// go (at least half a step), so a burst of underruns (the start, while the JIT compiles the
/// firmware's code, or another program busy for a moment) does not leave the latency high:
/// from 80 ms to 12 in about two minutes. A step down that underruns within the calm while
/// shows the device needs the level before it, which then becomes the lowest it goes for the
/// rest of the run: no probing down and clicking again every minute.
struct AudioTarget {
    ms: f64,
    /// --latency: the lowest asked for
    floor: f64,
    /// the lowest it goes now: --latency, or a level a step down from which underran
    low: f64,
    calm_since: Instant,
    /// the last step down: the level before it, and when
    probe: Option<(f64, Instant)>,
}

impl AudioTarget {
    fn new(floor: f64, now: Instant) -> AudioTarget {
        AudioTarget { ms: floor, floor, low: floor, calm_since: now, probe: None }
    }

    /// One look at the device: `underran` since the last.
    fn update(&mut self, underran: bool, now: Instant) {
        if underran {
            if let Some((before, at)) = self.probe.take() {
                if now.duration_since(at) < AUDIO_TARGET_CALM {
                    self.low = self.low.max(before);
                }
            }
            self.calm_since = now;
            self.ms = (self.ms + AUDIO_TARGET_STEP_MS).min(AUDIO_TARGET_MAX_MS.max(self.floor)).max(self.low);
        } else if self.ms > self.low && now.duration_since(self.calm_since) >= AUDIO_TARGET_CALM {
            let down = ((self.ms - self.low) / 4.0).max(AUDIO_TARGET_STEP_MS / 2.0);
            self.probe = Some((self.ms, now));
            self.calm_since = now;
            self.ms = (self.ms - down).max(self.low);
        }
    }
}

struct Opts {
    bin: String,
    entry: u32,
    mhz: u64,
    bench: Option<u64>,
    /// Headless: run this many ms with a chord held, save the panel image.
    shot: Option<u64>,
    /// --record DIR|-: a PPM frame every 16 ms and the audio while running --shot (Recorder).
    record: Option<String>,
    /// What runs, for the window title.
    name: String,
    /// A firmware from its update package (fm1_soc::stock_from_package): a community firmware's,
    /// M-VAVE's own; `--fw <id>` fills it with the catalog's
    fwsc: Option<String>,
    /// a DX7 32-voice bank for the stock firmware's slots 1-32
    syx: Option<String>,
    /// MIDI inputs to play from: "all", "none", or part of an input's name
    midi: String,
    /// channel messages sent to this channel (1-16; 0 = as sent)
    midi_ch: u8,
    /// a flaky core 1 (fm1_soc::flaky): the chance that one of its RAM loads misreads
    flaky_core1: Option<f64>,
    cpu1_survives: bool,
    /// its generator's seed (default 1)
    seed: Option<u64>,
    /// --lcd-only: --shot and --record take the 240x240 LCD alone, not the panel.
    lcd_only: bool,
    /// --flash FILE: the flash chip's contents from FILE at the start (if it exists; after the
    /// package is installed), written back to it at the end (bench, shot, or the window closed)
    flash: Option<String>,
    /// --usb: a USB cable to this computer (a host; USB-MIDI as a virtual MIDI device)
    usb: bool,
    usb_host: bool,
    /// --disk FILE: a FAT disk image for the virtual USB flash drive (requires --usb-mode host)
    disk: Option<String>,
    /// --theme NAME: the panel color theme (default, cool-gray, black, orange, black-green, purple, white-blue)
    theme: String,
    /// --flash-chip NAME: which part the FM-1's flash is (the stock Puya, or the newer units' UC25HQ80)
    flash_part: fm1_soc::FlashPart,
    /// --latency MS: the audio queued ahead of the device to start with (it grows on underruns)
    latency_ms: f64,
    /// --buffer FRAMES: ask the audio device for this buffer size
    buffer: Option<u32>,
    /// --exclusive (Windows): the output in WASAPI exclusive mode
    exclusive: bool,
    /// --map: the controller profile (crates/fm1-map): auto, none, a profile's name or a .json
    map: String,
    /// --midi-log: each MIDI message from the inputs and what the controller profile made of it
    midi_log: bool,
    /// --remote PORT: another program plays and reads this run (remote.rs); port 0: one the system picks
    remote: Option<u16>,
    /// --host ADDR: the address --remote listens on (127.0.0.1 when not given)
    host: Option<std::net::IpAddr>,
    /// --headless: no window, no sound and no MIDI inputs; --remote is the way in
    headless: bool,
}

/// The firmware catalog web/firmwares.json as (id, name, version, package path): each package is
/// reference/firmwares/<id>.fwsc (tools/fetch_firmwares.mjs), booted as the page boots it. A small
/// scan for the string fields, enough for this file; no JSON dependency.
fn catalog() -> Vec<(String, String, String, String)> {
    let Ok(text) = std::fs::read_to_string("web/firmwares.json") else { return Vec::new() };
    let field = |obj: &str, key: &str| -> Option<String> {
        let at = obj.find(&format!("\"{key}\": \""))? + key.len() + 5;
        Some(obj[at..at + obj[at..].find('"')?].to_string())
    };
    text.split("{ \"id\"").skip(1).filter_map(|chunk| {
        let obj = format!("{{ \"id\"{chunk}");
        if obj.contains("\"byo\": true") {
            return None; // M-VAVE's own, brought by the user: --fwsc FM-1.fwsc
        }
        let id = field(&obj, "id")?;
        let path = format!("reference/firmwares/{id}.fwsc");
        Some((id, field(&obj, "name")?, field(&obj, "version")?, path))
    }).collect()
}

/// `--fw ID`: the catalog's firmware `want` as (the window's title, its package), or what to say:
/// the catalog is read from the current directory, so outside a checkout there is none.
fn catalog_pick(cat: Vec<(String, String, String, String)>, want: &str) -> Result<(String, String), String> {
    if cat.is_empty() {
        return Err("--fw: no firmware catalog here: web/firmwares.json is looked for in the current directory, so --fw \
                    works from the top of a checkout (anywhere else: --fwsc FILE)".into());
    }
    let (_, name, ver, path) = cat.into_iter().find(|f| f.0 == want)
        .ok_or_else(|| format!("--fw: no firmware {want:?} in web/firmwares.json (--fw list lists them)"))?;
    Ok((format!("{name} {ver}"), path))
}

fn parse() -> Option<Opts> {
    parse_args(std::env::args().collect())
}

/// The options that only do something together: refused rather than ignored.
fn check_opts(o: &Opts) -> Result<(), String> {
    if o.usb && o.usb_host {
        return Err("--usb / --usb-mode device conflicts with --usb-mode host".into());
    }
    if o.disk.is_some() && !o.usb_host {
        return Err("--disk requires --usb-mode host".into());
    }
    if o.seed.is_some() && o.flaky_core1.is_none() {
        return Err("--seed needs --flaky-core1 (it seeds its misreads)".into());
    }
    if o.record.is_some() && o.shot.is_none() {
        return Err("--record needs --shot (it records that run)".into());
    }
    if o.remote.is_none() && (o.host.is_some() || o.headless) {
        return Err("--host and --headless need --remote PORT (the address it listens on; a run with nothing but it)".into());
    }
    if o.remote.is_some() && (o.shot.is_some() || o.bench.is_some()) {
        return Err("--remote is for the live run: --shot and --bench take their input from FM1_BENCH_KEYS".into());
    }
    Ok(())
}

fn parse_args(a: Vec<String>) -> Option<Opts> {
    let mut o = Opts { bin: "work/felucca_xip.bin".into(), entry: 0x0200_0120, mhz: 240, bench: None, shot: None,
                       record: None, lcd_only: false, name: "Felucca".into(), fwsc: None, syx: None, midi: "all".into(), midi_ch: 0,
                       flaky_core1: None, cpu1_survives: false, seed: None, flash: None, usb: false,
                       usb_host: false, disk: None, theme: "default".into(),
                       flash_part: fm1_soc::FlashPart::P25q80, latency_ms: AUDIO_TARGET_DEFAULT_MS, buffer: None, exclusive: false,
                       map: "auto".into(), midi_log: false, remote: None, host: None, headless: false };
    let mut i = 1;
    while i < a.len() {
        if a[i] == "--usb" {
            o.usb = true;
            i += 1;
            continue;
        }
        if a[i] == "--exclusive" {
            o.exclusive = true;
            i += 1;
            continue;
        }
        if a[i] == "--midi-log" {
            o.midi_log = true;
            i += 1;
            continue;
        }
        if a[i] == "--headless" {
            o.headless = true;
            i += 1;
            continue;
        }
        if a[i] == "--lcd-only" {
            o.lcd_only = true;
            i += 1;
            continue;
        }
        match a[i].as_str() {
            "--usb-mode" => match a.get(i + 1)?.as_str() {
                "device" => o.usb = true,
                "host" => o.usb_host = true,
                _ => return None,
            },
            "--disk" => o.disk = Some(a.get(i + 1)?.clone()),
            "--bin" => {
                o.bin = a.get(i + 1)?.clone();
                o.name = o.bin.rsplit('/').next().unwrap_or("").trim_end_matches(".bin").trim_end_matches(".xip").to_string();
            }
            "--fw" => {
                // a firmware from web/firmwares.json by id (`--fw list` lists them)
                let want = a.get(i + 1)?;
                let cat = catalog();
                if want == "list" && !cat.is_empty() {
                    for (id, name, ver, path) in &cat {
                        let have = if std::path::Path::new(path).exists() { "" } else { "  (missing: node tools/fetch_firmwares.mjs)" };
                        println!("{id:14} {name} {ver}{have}");
                    }
                    std::process::exit(0);
                }
                let (name, path) = catalog_pick(cat, want).unwrap_or_else(|e| {
                    eprintln!("error: {e}");
                    std::process::exit(2);
                });
                o.fwsc = Some(path);
                o.name = name;
            }
            "--fwsc" => {
                let path = a.get(i + 1)?;
                o.fwsc = Some(path.clone());
                // (the window's title: the package's name, `FM-1` for M-VAVE's own FM-1.fwsc)
                o.name = std::path::Path::new(path).file_stem().map_or("".into(), |s| s.to_string_lossy().into_owned());
            }
            "--syx" => o.syx = Some(a.get(i + 1)?.clone()),
            "--midi" => o.midi = a.get(i + 1)?.clone(),
            "--midi-ch" => o.midi_ch = a.get(i + 1)?.parse().ok().filter(|c| *c <= 16)?,
            "--entry" => o.entry = u32::from_str_radix(a.get(i + 1)?.trim_start_matches("0x"), 16).ok()?,
            "--mhz" => o.mhz = a.get(i + 1)?.parse().ok()?,
            "--bench" => o.bench = Some(a.get(i + 1)?.parse().ok()?),
            "--shot" => o.shot = Some(a.get(i + 1)?.parse().ok()?),
            "--flaky-core1" => o.flaky_core1 = Some(a.get(i + 1)?.parse::<f64>().ok().filter(|r| (0.0..=1.0).contains(r))?),
            "--seed" => o.seed = Some(a.get(i + 1)?.parse().ok()?),
            "--cpu1-survives" => { o.cpu1_survives = true; i -= 1; }
            "--flash" => o.flash = Some(a.get(i + 1)?.clone()),
            "--theme" => o.theme = a.get(i + 1)?.clone(),
            "--flash-chip" => o.flash_part = fm1_soc::FlashPart::parse(a.get(i + 1)?)?,
            "--record" => o.record = Some(a.get(i + 1)?.clone()),
            "--latency" => o.latency_ms = a.get(i + 1)?.parse::<f64>().ok().filter(|v| (1.0..=500.0).contains(v))?,
            "--buffer" => o.buffer = Some(a.get(i + 1)?.parse().ok().filter(|v| (16..=8192).contains(v))?),
            "--map" => o.map = a.get(i + 1)?.clone(),
            "--remote" => o.remote = Some(a.get(i + 1)?.parse().ok()?),
            "--host" => o.host = Some(match a.get(i + 1)?.as_str() {
                "localhost" => std::net::Ipv4Addr::LOCALHOST.into(),
                addr => addr.parse().ok()?,
            }),
            _ => return None,
        }
        i += 2;
    }
    Some(o)
}

struct DiskImage {
    file: std::fs::File,
    sectors: u32,
}

impl DiskImage {
    fn open(path: &str) -> Result<Self, std::io::Error> {
        use std::io::{Error, ErrorKind};
        let file = std::fs::OpenOptions::new().read(true).write(true).open(path)
            .map_err(|e| Error::new(e.kind(), format!("{path}: {e}")))?;
        file.try_lock()
            .map_err(|e| Error::new(ErrorKind::Other, format!("{path}: lock failed: {e}")))?;
        let len = file.metadata()?.len();
        if len == 0 {
            return Err(Error::new(ErrorKind::InvalidData, format!("{path}: empty file")));
        }
        if len % 512 != 0 {
            return Err(Error::new(ErrorKind::InvalidData, format!("{path}: size {len} is not a multiple of 512")));
        }
        let sectors = len / 512;
        if sectors > u32::MAX as u64 {
            return Err(Error::new(ErrorKind::InvalidData, format!("{path}: too large ({sectors} sectors)")));
        }
        Ok(Self { file, sectors: sectors as u32 })
    }
}

impl fm1_soc::usb::SectorStorage for DiskImage {
    fn sectors(&self) -> u32 { self.sectors }
    fn read_sector(&mut self, lba: u32, data: &mut [u8; 512]) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(lba as u64 * 512))?;
        self.file.read_exact(data)
    }
    fn write_sector(&mut self, lba: u32, data: &[u8; 512]) -> std::io::Result<()> {
        use std::io::{Write, Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(lba as u64 * 512))?;
        self.file.write_all(data)
    }
}

/// The machine: fm1_soc::machine's (its `cpu`, `cpu1` and `soc` are reached through `Deref`), with
/// this program's debugging hooks.
struct Machine {
    m: machine::Machine,
    /// FM1_SKIP_LOG: where idle skips happen (pc -> count).
    skip_log: Option<std::collections::HashMap<u32, u64>>,
    /// Run micro-ops in blocks (FM1_NO_BLOCKS=1: the reference per-step loop).
    blocks: bool,
    /// FM1_WATCH_LEDPUT=after_ms: report led_put(…, 25, on) calls (debug)
    watch_call: Option<(u32, u64)>,
    watch_hits: u32,
    /// FM1_FLAG_AUDIT=file (with FM1_NO_BLOCKS=1): every flag read against the writer it got its
    /// flags from (`FlagAudit`)
    flag_audit: Option<FlagAudit>,
    /// --remote: what the firmware has played, for FM1.getAudioMetrics
    heard: remote::Heard,
    /// --remote: the keys FM1.pressButton holds down, and when each goes up
    held: remote::Held,
}

/// FM1_FLAG_AUDIT: while the reference loop steps cpu0, every instruction that reads psr flags is
/// matched, flag by flag, with the instruction each one came from. Compiled code runs some flag-writing
/// micro-ops off the careful path without their flags (`flags_read_later` found no reader within its
/// window), so a read of a flag that came from one of those would see a stale one there: `stale` lists
/// them. A flag comes from the last instruction that changed it or that writes all four (an add or
/// subtract, `testset`, a write of psr): one that writes only some (a logic form N and Z; a shift C too,
/// unless its count is 0) and left a flag at the value it had is passed over, so a carry read after
/// `add; and; ...; + c` counts against the add however far back it is. That errs to the listed side: a
/// shift that wrote the carry it already held leaves it with the writer before. A psr push and its pop
/// carry the origins across (an interrupt's prologue and epilogue, a context switch): a read after the
/// pop counts against the instructions that wrote the flags before the push. Also the reads by distance
/// from their writer (the farthest of the flags read), and the `ifeq` / `ifne` whose Z did not come from
/// the instruction just before.
#[derive(Default)]
struct FlagAudit {
    /// each flag's origin (psr bits 0..3: V, C, Z, N): writer pc, compiled without its flags, syntax;
    /// instructions since
    last: [Option<(u32, bool, &'static str)>; 4],
    since: [u64; 4],
    /// the origins a psr push saved, by the sp it left
    #[allow(clippy::type_complexity)]
    saved: std::collections::HashMap<u32, ([Option<(u32, bool, &'static str)>; 4], [u64; 4])>,
    /// what each pc does with the flags (`Cpu::flag_audit`)
    uses: std::collections::HashMap<u32, Option<fm1_core::FlagUse>>,
    steps: u64,
    reads: u64,
    /// reads by distance from their writer: 1, 2..8, 9..32, 33..256, more
    dist: [u64; 5],
    /// (writer pc, reader pc, flag) -> (reads, farthest, writer syntax, reader syntax)
    stale: std::collections::BTreeMap<(u32, u32, char), (u64, u64, &'static str, &'static str)>,
    /// `ifeq` / `ifne`: right after their writer; else (writer syntax, distance) -> reads
    if_next: u64,
    if_other: std::collections::BTreeMap<(&'static str, u64), u64>,
}

impl FlagAudit {
    fn use_at(&mut self, cpu: &mut Cpu, soc: &mut Soc, pc: u32) -> Option<fm1_core::FlagUse> {
        *self.uses.entry(pc).or_insert_with(|| cpu.flag_audit(soc, pc))
    }

    fn step(&mut self, pc: u32, u: Option<fm1_core::FlagUse>, flags: (u32, u32), sp: (u32, u32)) {
        self.steps += 1;
        self.since.iter_mut().for_each(|s| *s += 1);
        let Some(u) = u else { return };
        if u.psr_push {
            self.saved.insert(sp.1, (self.last, self.since));
            return;
        }
        if u.psr_pop {
            if let Some((last, since)) = self.saved.remove(&sp.0) {
                (self.last, self.since) = (last, since);
            }
            return;
        }
        if u.reads != 0 {
            self.reads += 1;
            let read = (0..4).filter(|b| u.reads >> b & 1 != 0);
            let far = read.clone().map(|b| self.since[b]).max().unwrap_or(0);
            self.dist[match far { 0..=1 => 0, 2..=8 => 1, 9..=32 => 2, 33..=256 => 3, _ => 4 }] += 1;
            for b in read {
                let Some((w, dropped, ws)) = self.last[b] else { continue };
                if dropped {
                    let e = self.stale.entry((w, pc, ['V', 'C', 'Z', 'N'][b])).or_insert((0, 0, ws, u.syntax));
                    e.0 += 1;
                    e.1 = e.1.max(self.since[b]);
                }
                if u.syntax.starts_with("ifeq") || u.syntax.starts_with("ifne") {
                    if self.since[b] == 1 {
                        self.if_next += 1;
                    } else {
                        *self.if_other.entry((ws, self.since[b].min(1000))).or_insert(0) += 1;
                    }
                }
            }
        }
        // (a writer of some flags is the origin of those it changed: a write of the value a flag held
        // shows only for the forms that write all four)
        for b in 0..4 {
            if (u.writes && u.all) || (flags.0 ^ flags.1) >> b & 1 != 0 {
                self.last[b] = Some((pc, u.dropped, u.syntax));
                self.since[b] = 0;
            }
        }
    }

    fn report(&self) -> String {
        let stale: Vec<String> = self.stale.iter().map(|((w, r, flag), (n, far, ws, rs))| {
            format!("{{\"writer\": \"{w:#010x}\", \"reader\": \"{r:#010x}\", \"flag\": \"{flag}\", \"reads\": {n}, \"farthest\": {far}, \"writer_syntax\": {ws:?}, \"reader_syntax\": {rs:?}}}")
        }).collect();
        let other: Vec<String> = self.if_other.iter().map(|((ws, d), n)| {
            format!("{{\"writer_syntax\": {ws:?}, \"distance\": {d}, \"reads\": {n}}}")
        }).collect();
        format!("{{\"steps\": {}, \"reads\": {}, \"distance\": {:?}, \"stale\": [{}], \"if_right_after\": {}, \"if_other\": [{}]}}\n",
                self.steps, self.reads, self.dist, stale.join(", "), self.if_next, other.join(", "))
    }
}

impl Machine {
    fn new(o: &Opts) -> std::io::Result<Self> {
        check_opts(o).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        let stock = match &o.fwsc {
            Some(path) => {
                let syx = o.syx.as_ref().map(std::fs::read).transpose()?;
                let pkg = std::fs::read(path)?;
                let st = fm1_soc::stock_from_package(&pkg, syx.as_deref())
                    .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{path}: {e}")))?;
                Some(st)
            }
            None => None,
        };
        let opts = machine::Options {
            mhz: o.mhz,
            jit: std::env::var("FM1_NO_JIT").is_err(),
            // the SPL hands cpu0 over in user mode (see fm1-emu)
            user: std::env::var_os("FM1_SUPERVISOR_START").is_none(),
            // FM1_STRICT: as an FM-1 is (misaligned RAM accesses fault, the LCD's transfers take their
            // time) and as it is timed (`Options::strict`)
            strict: std::env::var_os("FM1_STRICT").is_some(),
            // (FM1_STRICT or FM1_LCD_TIMED; FM1_LCD_INSTANT turns it off again)
            lcd_timed: fm1_soc::lcd_timed_from_env(),
            flash_part: o.flash_part,
            cpu1_survives: o.cpu1_survives,
            flaky_core1: o.flaky_core1.map(|rate| (rate, o.seed.unwrap_or(1))),
            // (the SFC with the chip key, as the loader leaves it: a `--flash` file reads through it)
            sfc: true,
            ..Default::default()
        };
        let mut m = match stock {
            Some(st) => machine::Machine::from_stock(st, &opts),
            None => machine::Machine::from_image(std::fs::read(&o.bin)?, o.entry, &opts),
        };
        if std::env::var_os("FM1_ISA_HIST").is_some() {
            m.cpu.isa_hist = Some(Default::default());
        }
        let soc = &mut m.soc;
        if let Some(path) = o.flash.as_ref().filter(|p| std::path::Path::new(p).exists()) {
            let f = std::fs::read(path)?;
            if f.len() != fm1_soc::FLASH_SIZE {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{path}: not a {} byte flash image", fm1_soc::FLASH_SIZE)));
            }
            // (through the SFC as the loader leaves it, and again when the firmware sets its window)
            soc.restore_flash(&f);
        }
        if o.usb {
            soc.usb_plug();
        }
        if o.usb_host {
            if let Some(path) = &o.disk {
                let disk = DiskImage::open(path)?;
                soc.usb_peer(Box::new(fm1_soc::usb::MscDevice::new(Box::new(disk))));
            } else {
                soc.usb_peer(Box::new(fm1_soc::usb::LoopbackDevice::new()));
            }
        }
        let skip_log = std::env::var("FM1_SKIP_LOG").ok().map(|_| Default::default());
        let blocks = std::env::var("FM1_NO_BLOCKS").is_err();
        let watch_call = std::env::var("FM1_WATCH_LEDPUT").ok().and_then(|v| v.parse().ok()).map(|ms| (0x0201_ad60u32, ms));
        let blocks = blocks && watch_call.is_none();
        let flag_audit = std::env::var_os("FM1_FLAG_AUDIT").map(|_| FlagAudit::default());
        Ok(Self { m, skip_log, blocks, watch_call, watch_hits: 0, flag_audit, heard: Default::default(), held: Default::default() })
    }

    /// Run n instructions of cpu0, and of cpu1 alongside once it is running
    /// (fm1_soc::machine). FM1_NO_BLOCKS: the per-step reference loop, cpu0 only.
    fn run(&mut self, n: u32) -> Result<(), String> {
        if !self.blocks {
            return self.run_steps(n);
        }
        self.m.run(n)
    }

    /// The reference loop: one instruction per iteration.
    fn run_steps(&mut self, n: u32) -> Result<(), String> {
        self.m.soc.take_boot(&self.m.cpu);
        for _ in 0..n {
            if self.soc.periph.tick() {
                self.soc.advance(0);
            }
            if self.soc.reset_due() {
                self.m.soc.chip_reset(&mut self.m.cpu); // (as run_blocks: cpu0 from its start)
                self.cpu1 = None;
            }
            // (as run_blocks: the PC limits, the interrupt due, the exception taken once)
            machine::cpu0_between(&mut self.m.cpu, &mut self.m.soc);
            if let Some((bpc, after)) = self.watch_call {
                if self.cpu.pc == bpc && self.cpu.regs[2] != 0 && self.soc.periph.ms() >= after && self.watch_hits < 60 {
                    self.watch_hits += 1;
                    println!("led_put(arr {:#x}, id {}, on {}) from {:#010x}", self.cpu.regs[0], self.cpu.regs[1], self.cpu.regs[2], self.cpu.rets);
                }
            }
            let (pc, sk) = (self.cpu.pc, self.soc.periph.skipped);
            let audit = match self.flag_audit.as_mut() {
                Some(a) => Some((a.use_at(&mut self.m.cpu, &mut self.m.soc, pc), self.m.cpu.flags, self.m.cpu.sp)),
                None => None,
            };
            machine::cpu0_step(&mut self.m.cpu, &mut self.m.soc)?;
            if let (Some(a), Some((u, f0, sp0))) = (self.flag_audit.as_mut(), audit) {
                a.step(pc, u, (f0, self.m.cpu.flags), (sp0, self.m.cpu.sp));
            }
            if self.skip_log.is_some() && self.soc.periph.skipped != sk {
                *self.skip_log.as_mut().unwrap().entry(pc).or_insert(0) += 1;
            }
        }
        Ok(())
    }
}

impl std::ops::Deref for Machine {
    type Target = machine::Machine;
    fn deref(&self) -> &machine::Machine {
        &self.m
    }
}

impl std::ops::DerefMut for Machine {
    fn deref_mut(&mut self) -> &mut machine::Machine {
        &mut self.m
    }
}

/// Ask for a performance core: macOS runs default-QoS background threads on
/// the efficiency cores, which made the emulator ~40% slower than on main.
/// While it lives (Windows): the 1 ms timer period [`high_priority`] asked for.
#[must_use]
struct Priority;

#[cfg(windows)]
#[link(name = "winmm")]
extern "system" {
    fn timeBeginPeriod(ms: u32) -> u32;
    fn timeEndPeriod(ms: u32) -> u32;
}

impl Drop for Priority {
    fn drop(&mut self) {
        // SAFETY: pairs the timeBeginPeriod(1) in high_priority
        #[cfg(windows)]
        unsafe {
            timeEndPeriod(1);
        }
    }
}

/// The calling thread above normal (the emulation, a benchmark); on Windows also 1 ms timer
/// ticks for its short sleeps, until the [`Priority`] returned is dropped.
fn high_priority() -> Priority {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_HIGHEST: i32 = 2;
        // SAFETY: plain calls on the current thread
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            timeBeginPeriod(1);
        }
    }
    #[cfg(target_os = "macos")]
    {
        extern "C" {
            fn pthread_set_qos_class_self_np(qos_class: u32, relative_priority: i32) -> i32;
        }
        const QOS_CLASS_USER_INTERACTIVE: u32 = 0x21;
        unsafe {
            pthread_set_qos_class_self_np(QOS_CLASS_USER_INTERACTIVE, 0);
        }
    }
    Priority
}

/// Why `Machine::new` made no machine, for the user. An error that names its file (a package that
/// does not unpack, a --flash file of another size) is said as it is; one from reading a file is
/// the first of the run's files that cannot be read (one that opens may still not read: a folder),
/// in the order they are read: the package's bank, the firmware (the package of --fwsc or --fw,
/// else the --bin image), the --flash file, which is read only when it is there.
fn load_error(o: &Opts, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::InvalidData {
        return e.to_string();
    }
    let firmware = o.fwsc.as_ref().unwrap_or(&o.bin);
    let unread = |p: &&String| std::fs::read(p.as_str()).is_err();
    let which = [o.syx.as_ref().filter(|_| o.fwsc.is_some()), Some(firmware)].into_iter().flatten().find(unread)
        .or(o.flash.as_ref().filter(|p| std::path::Path::new(p.as_str()).exists() && unread(p)))
        .unwrap_or(firmware);
    format!("cannot read {which}: {e}")
}

fn bench(o: &Opts, ms: u64, theme: &'static panel::Theme) {
    let mut m = match Machine::new(o) {
        Ok(m) => m,
        Err(e) => { eprintln!("{}", load_error(o, &e)); std::process::exit(1); },
    };
    usb_audio_arm(&mut m);
    if std::env::var("FM1_BENCH_NOKEYS").is_ok() {
        m.soc.periph.script.clear();
    } else if script_keys(&mut m) {
    } else {
        for (at, id) in [(800, 21), (900, 25), (1000, 28)] {
            let at = m.soc.periph.cycle_of_ms(at);
            m.soc.periph.script.push_back((at, Action::Key { id, down: true }));
        }
    }
    m.cpu.profile = std::env::var("FM1_BENCH_ROUTES").is_ok();
    let warmup = std::env::var("FM1_WARMUP_MS").ok().and_then(|v| v.parse::<u64>().ok()).unwrap_or(1000).min(ms.saturating_sub(1));
    let mut steady = None;
    let t = Instant::now();
    let mut insns = 0u64;
    let mut pcs: std::collections::HashMap<u32, u64> = std::collections::HashMap::new();
    let sample = std::env::var("FM1_BENCH_PCS").is_ok();
    let panel = std::env::var_os("FM1_BENCH_PANEL").is_some();
    let mut led_tail = false;
    // FM1_BENCH_FRAMES=DIR[,MS]: a film of the run: the panel every MS emulated ms (40: 25 fps)
    // as DIR/000000.ppm, 000001.ppm, ..., the keys the script holds down and the LEDs as they
    // were lit since the last frame, and DIR/audio.raw, the audio from the boot (silence until
    // the firmware starts its DAC), so frame 0 and sample 0 are the same instant
    let film: Option<(String, u64)> = std::env::var("FM1_BENCH_FRAMES").ok().map(|v| {
        let (dir, step) = v.split_once(',').unwrap_or((&v, "40"));
        (dir.to_string(), step.parse().ok().filter(|&s| s > 0).unwrap_or(40))
    });
    let (mut next_frame, mut nframes) = (0u64, 0u32);
    if let Some((dir, _)) = &film {
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("{dir}: {e}");
            std::process::exit(1);
        }
        let _ = m.soc.periph.led_take();
    }
    while m.soc.periph.ms() < ms {
        if let Some((dir, step)) = &film {
            while m.soc.periph.ms() >= next_frame {
                // (as the live panel shows them: a dim LED does not flicker in a film either)
                let leds = m.soc.periph.led_shown();
                let down = m.soc.periph.keys_down;
                if let Err(e) = write_panel(&mut m, &down, &leds, &format!("{dir}/{nframes:06}.ppm"), theme) {
                    eprintln!("{dir}: {e}");
                    std::process::exit(1);
                }
                nframes += 1;
                next_frame += step;
            }
        }
        if panel && !led_tail && m.soc.periph.ms() + 40 >= ms {
            // (the LEDs' on-fractions from here: the last 40 ms, as --shot shows them)
            let _ = m.soc.periph.led_take();
            led_tail = true;
        }
        if steady.is_none() && m.soc.periph.ms() >= warmup {
            steady = Some((Instant::now(), m.soc.periph.ms()));
        }
        if sample && m.soc.periph.ms() > ms / 2 {
            for _ in 0..1000 {
                if let Err(e) = m.run(97) {
                    usb_audio_save(&m);
                    halted(&e);
                    std::process::exit(1);
                }
                *pcs.entry(m.cpu.pc).or_insert(0) += 1;
            }
            insns += 97_000;
            continue;
        }
        if let Err(e) = m.run(100_000) {
            usb_audio_save(&m);
            halted(&e);
            std::process::exit(1);
        }
        insns += 100_000;
        if std::env::var_os("FM1_BENCH_TRACE").is_some() {
            // a checkpoint to diff between runs (JIT against the interpreter)
            eprintln!("cp {insns} cyc {} pc {:#010x} sp {:#x} r {:x?}", m.soc.periph.cycles, m.cpu.pc, m.cpu.sp, &m.cpu.regs[..8]);
        }
    }
    if sample {
        let mut v: Vec<_> = pcs.into_iter().collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        let tot: u64 = v.iter().map(|x| x.1).sum();
        for (pc, n) in v.iter().take(25) {
            println!("pc {pc:#010x} {:5.1}%", 100.0 * *n as f64 / tot as f64);
        }
    }
    let wall = t.elapsed().as_secs_f64();
    let steady_rt = steady.map(|(t, start)| (m.soc.periph.ms() - start) as f64 / 1000.0 / t.elapsed().as_secs_f64());
    let frames = m.soc.periph.audio.len() / 2;
    println!("steady: {:?}x real time; {frames} real audio frames", steady_rt);
    let starved = m.soc.refill.starved;
    println!("starved: {starved} audio halves the firmware did not refill in time");
    if let Ok(path) = std::env::var("FM1_BENCH_JSON") {
        let json = format!("{{\"emulatedMs\":{},\"wallSeconds\":{wall},\"realtime\":{},\"audioFrames\":{frames},\"steadyRealtime\":{},\"starvedHalves\":{starved}}}\n",
            m.soc.periph.ms(), m.soc.periph.ms() as f64 / 1000.0 / wall,
            steady_rt.map_or_else(|| "null".to_owned(), |v| v.to_string()));
        std::fs::write(path, json).expect("write benchmark JSON");
    }
    println!("icache: {} decodes for {} instructions", m.cpu.decodes, insns);
    if let (Some(path), Some(a)) = (std::env::var_os("FM1_FLAG_AUDIT"), m.flag_audit.as_ref()) {
        let _ = std::fs::write(&path, a.report());
    }
    if let Some(c1) = &m.cpu1 {
        println!("cpu1: {} instructions ({:.1} M per emulated s)", c1.insn_count, c1.insn_count as f64 / 1e3 / ms as f64);
    }
    let ls = &m.soc.loop_skip;
    if ls.enabled {
        println!("loop skip: {:.1}% of cycles ({} probes, {} found a loop)", 100.0 * ls.skipped as f64 / m.soc.periph.cycles.max(1) as f64, ls.probes, ls.hits);
    }
    if let Some(f) = &m.soc.flaky_core1 {
        println!("flaky core 1: {} misreads in {} RAM loads", f.misreads, f.loads);
    }
    if let Ok(path) = std::env::var("FM1_BENCH_WAV") {
        let bytes: Vec<u8> = m.soc.periph.audio.iter().flat_map(|s| s.to_le_bytes()).collect();
        let _ = std::fs::write(&path, bytes);
        println!("audio: {} samples -> {path}", m.soc.periph.audio.len());
    }
    if let Some((dir, step)) = &film {
        // (the stream runs without a gap once started: its start is the end less its length)
        let a = &m.soc.periph.audio;
        let start_ms = m.soc.periph.ms() as f64 - a.len() as f64 / 2.0 / 44.1;
        let pad = (start_ms.max(0.0) * 44.1).round() as usize * 2;
        let mut bytes = vec![0u8; pad * 2];
        bytes.extend(a.iter().flat_map(|s| s.to_le_bytes()));
        let path = format!("{dir}/audio.raw");
        match std::fs::write(&path, bytes) {
            Ok(()) => println!("film: {nframes} frames every {step} ms -> {dir}/, audio from {start_ms:.1} ms -> {path}"),
            Err(e) => eprintln!("{path}: {e}"),
        }
    }
    usb_audio_save(&m);
    dump_ram(&mut m);
    if let Ok(path) = std::env::var("FM1_BENCH_PANEL") {
        let leds = m.soc.periph.led_take();
        match write_panel(&mut m, &[false; 41], &leds, &path, theme) {
            Ok(()) => println!("panel at {} ms -> {path}", m.soc.periph.ms()),
            Err(e) => eprintln!("{path}: {e}"),
        }
    }
    save_flash(&m, o.flash.as_ref());
    if m.cpu.profile {
        println!("JIT cpu0: {}", m.cpu.jit_profile_json());
        if let Some(c1) = &m.cpu1 { println!("JIT cpu1: {}", c1.jit_profile_json()); }
        let tot: u64 = m.cpu.route_hist.iter().sum();
        println!("slow path: {} of {} instructions ({:.1}%)", tot, insns, 100.0 * tot as f64 / insns as f64);
        for (i, n) in m.cpu.route_hist.iter().enumerate().filter(|(_, n)| **n > 0) {
            println!("route {i:2}: {:5.1}%", 100.0 * *n as f64 / tot as f64);
        }
        let mut v: Vec<_> = m.cpu.slow_hist.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        for (name, n) in v.iter().take(40) {
            println!("slow {name:28} {:5.2}%", 100.0 * **n as f64 / tot as f64);
        }
        if let Some(c1) = &m.cpu1 {
            let t1: u64 = c1.route_hist.iter().sum();
            let mut v: Vec<_> = c1.slow_hist.iter().collect();
            v.sort_by(|a, b| b.1.cmp(a.1));
            println!("cpu1 slow path: {} of {} counted", t1 - c1.route_hist[31], t1);
            for (name, n) in v.iter().take(25) {
                println!("cpu1 slow {name:28} {:5.2}%", 100.0 * **n as f64 / t1.max(1) as f64);
            }
        }
    }
    let p = &m.soc.periph;
    println!(
        "{} ms emulated at {} MHz in {:.2} s wall: {:.2}x real time, {:.1} M instructions/s, {:.0}% of cycles skipped as idle",
        p.ms(),
        o.mhz,
        wall,
        p.ms() as f64 / 1000.0 / wall,
        insns as f64 / wall / 1e6,
        100.0 * p.skipped as f64 / p.cycles.max(1) as f64
    );
}

// ---------------------------------------------------------------- audio --

struct AudioRing {
    q: Mutex<VecDeque<i16>>,
    /// Set once the firmware has produced sound (silence before that is boot).
    started: AtomicBool,
    underruns: AtomicU64,
    /// The stream died after it had started (the exclusive one: the device unplugged or no
    /// longer answering): the emulation goes by the clock instead.
    dead: AtomicBool,
}

fn start_audio(ring: Arc<AudioRing>, buffer: Option<u32>) -> Result<cpal::Stream, String> {
    let host = cpal::default_host();
    let dev = host.default_output_device().ok_or("no audio output device")?;
    let cfg = dev.default_output_config().map_err(|e| e.to_string())?;
    if cfg.sample_format() != cpal::SampleFormat::F32 {
        return Err(format!("output format {:?} not handled (f32 only)", cfg.sample_format()));
    }
    let mut config = cfg.config();
    if let Some(n) = buffer {
        let ok = match cfg.buffer_size() {
            cpal::SupportedBufferSize::Range { min, max } => (*min..=*max).contains(&n),
            cpal::SupportedBufferSize::Unknown => true,
        };
        if ok {
            config.buffer_size = cpal::BufferSize::Fixed(n);
        } else {
            eprintln!("audio: the device does not take a {n}-frame buffer ({:?}); its own it is", cfg.buffer_size());
        }
    }
    let stream = match output_stream(&dev, &config, ring.clone()) {
        Ok(s) => s,
        Err(e) if config.buffer_size != cpal::BufferSize::Default => {
            eprintln!("audio: a {:?} buffer: {e}; the device's own it is", config.buffer_size);
            config.buffer_size = cpal::BufferSize::Default;
            output_stream(&dev, &config, ring)?
        }
        Err(e) => return Err(e),
    };
    eprintln!("audio: {} at {} Hz, {} channels, buffer {:?}", dev.name().unwrap_or_default(), config.sample_rate.0, config.channels, config.buffer_size);
    stream.play().map_err(|e| e.to_string())?;
    Ok(stream)
}

/// The output stream: the ring's 44.1 kHz frames, resampled to the device's rate.
fn output_stream(dev: &cpal::Device, config: &cpal::StreamConfig, ring: Arc<AudioRing>) -> Result<cpal::Stream, String> {
    let channels = config.channels as usize;
    let step = 44_100.0 / config.sample_rate.0 as f64; // source frames per output frame
    let (mut pos, mut cur, mut next) = (0.0f64, (0.0f32, 0.0f32), (0.0f32, 0.0f32));
    dev.build_output_stream(
        config,
        move |out: &mut [f32], _| {
            let mut q = ring.q.lock().unwrap();
            let mut starved = false;
            for frame in out.chunks_mut(channels) {
                pos += step;
                while pos >= 1.0 {
                    pos -= 1.0;
                    cur = next;
                    next = match (q.pop_front(), q.pop_front()) {
                        (Some(l), Some(r)) => (l as f32 / 32768.0, r as f32 / 32768.0),
                        _ => {
                            starved = true;
                            (0.0, 0.0)
                        }
                    };
                }
                let f = pos as f32;
                let (l, r) = (cur.0 + (next.0 - cur.0) * f, cur.1 + (next.1 - cur.1) * f);
                for (c, s) in frame.iter_mut().enumerate() {
                    *s = if c % 2 == 0 { l } else { r };
                }
            }
            if starved && ring.started.load(Ordering::Relaxed) {
                ring.underruns.fetch_add(1, Ordering::Relaxed);
            }
        },
        |e| eprintln!("audio: {e}"),
        None,
    )
    .map_err(|e| e.to_string())
}

/// --flash: the flash chip back to its file; and how many erases / programs it saw
fn save_flash(m: &Machine, path: Option<&String>) {
    let f = &m.soc.flash;
    if f.ops > 0 || path.is_some() {
        let cut = if f.cut() { format!(", power cut at op {}", f.cut_at.unwrap_or(0)) } else { String::new() };
        println!("flash: {} erases / programs{cut}", f.ops);
    }
    if let Some(path) = path {
        // (a new file renamed over the old: a run killed mid-save leaves the last save whole)
        let tmp = format!("{path}.tmp");
        if let Err(e) = std::fs::write(&tmp, &f.mem).and_then(|_| std::fs::rename(&tmp, path)) {
            eprintln!("{path}: {e}");
        }
    }
}

/// A halt, with the binary that halted: a stale one is the first suspect.
fn halted(e: &str) {
    eprintln!("halt: {e}");
    eprintln!("{}", buildinfo::halt_note("fm1-live"));
}

/// FM1_BENCH_KEYS=ms:id[,ms:id^,ms:eN:clicks...]: queue key presses (`^`: release) and
/// encoder turns, `ms:mHEX` MIDI bytes into the MIDI IN jack (`@FILE`: the script from FILE).
/// False when the variable is unset.
fn script_keys(m: &mut Machine) -> bool {
    let Ok(mut keys) = std::env::var("FM1_BENCH_KEYS") else { return false };
    if let Some(path) = keys.strip_prefix('@') {
        // (@FILE: the script from a file; a deploy of a whole firmware is megabytes of MIDI)
        keys = std::fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("FM1_BENCH_KEYS {path}: {e}");
            String::new()
        });
    }
    fm1_soc::script::queue(&mut m.soc, keys.trim());
    true
}

/// A frame every 16 ms: 62.5 fps, what tools/bench_video.sh muxes at.
const FRAME_MS: u64 = 16;

/// `--record`: the panel (or the LCD) every 16 ms and the audio of a --shot run, as numbered
/// PPMs plus audio.raw in a directory, or (`-`) the PPMs as one stream on stdout with
/// audio.raw in work/. The panel art is rasterized once; one buffer serves every frame.
struct Recorder {
    sink: RecSink,
    audio: std::io::BufWriter<std::fs::File>,
    audio_path: String,
    lcd_only: bool,
    frame: u64,
    /// when the next frame is due (ms of firmware time)
    next_ms: u64,
    base: Vec<u32>,
    w: usize,
    h: usize,
    buf: Vec<u32>,
}

enum RecSink {
    Dir(String),
    Stream(Box<dyn std::io::Write>),
}

impl Recorder {
    fn new(target: &str, lcd_only: bool, board: fm1_soc::Board, theme: &panel::Theme) -> std::io::Result<Self> {
        let (sink, audio_path) = if target == "-" {
            std::fs::create_dir_all("work")?;
            (RecSink::Stream(Box::new(std::io::BufWriter::new(std::io::stdout()))), "work/audio.raw".to_string())
        } else {
            std::fs::create_dir_all(target)?;
            (RecSink::Dir(target.to_string()), format!("{target}/audio.raw"))
        };
        let audio = std::io::BufWriter::new(std::fs::File::create(&audio_path)?);
        let (base, w, h) = panel_base(board, theme);
        Ok(Self { sink, audio, audio_path, lcd_only, frame: 0, next_ms: 0, buf: vec![0; w * h], base, w, h })
    }

    /// The audio: silence from boot until the firmware started its DMA, then all it played.
    fn finish(mut self, soc: &Soc) -> std::io::Result<String> {
        use std::io::Write;
        let pad = leading_silence(soc.periph.audio_frames_so_far(), soc.periph.audio.len());
        self.audio.write_all(&vec![0u8; pad * 4])?;
        for s in &soc.periph.audio {
            self.audio.write_all(&s.to_le_bytes())?;
        }
        self.audio.flush()?;
        if let RecSink::Stream(w) = &mut self.sink {
            w.flush()?;
        }
        let frames = match &self.sink {
            RecSink::Dir(dir) => format!("{} frames -> {dir}/", self.frame),
            RecSink::Stream(_) => format!("{} frames on stdout", self.frame),
        };
        Ok(format!("recorded {frames} + {}", self.audio_path))
    }
}

/// Stereo frames of silence before the firmware's first audio: the DAC clock has counted
/// `frames` I2S frames since boot, the firmware has made `samples` / 2 of them.
fn leading_silence(frames: u64, samples: usize) -> usize {
    (frames as usize).saturating_sub(samples / 2)
}

/// One frame: the panel with the keys the script holds (the SMK-37: its own keys and LEDs),
/// or the LCD alone. The audio stays in the machine until the end (Recorder::finish).
fn record_frame(m: &mut Machine, rec: &mut Recorder, theme: &panel::Theme) {
    let leds = m.soc.periph.led_take();
    let smk_leds = m.soc.periph.smk.led_take();
    record_frame_leds(m, rec, &leds, &smk_leds, theme);
}

/// `record_frame` with the LEDs' on-fractions given: the tail's frames peek at them, leaving
/// the window to the final panel.
fn record_frame_leds(m: &Machine, rec: &mut Recorder, leds: &[f32; 41], smk_leds: &[f32; fm1_soc::smk::NLED], theme: &panel::Theme) {
    use std::io::Write;
    let ppm = if rec.lcd_only {
        lcd_ppm(&m.soc.lcd.fb)
    } else {
        let down = m.soc.periph.keys_down;
        render_panel(m, &rec.base, &down, leds, smk_leds, &[0; 7], &mut rec.buf, theme);
        panel_ppm(&rec.buf, rec.w, rec.h)
    };
    match &mut rec.sink {
        RecSink::Dir(dir) => std::fs::write(format!("{dir}/{:06}.ppm", rec.frame), ppm).expect("write frame PPM"),
        RecSink::Stream(w) => w.write_all(&ppm).expect("write the frame to stdout"),
    }
    rec.frame += 1;
    rec.next_ms = rec.frame * FRAME_MS;
}

/// The last 40 ms of a shot, an instruction at a time: how many ran, and how many of them in
/// ISRs. The frames due in them are recorded too; they peek at the LEDs' on-fractions, so the
/// window the final panel reports stays the whole 40 ms.
fn run_tail(m: &mut Machine, ms: u64, mut rec: Option<&mut Recorder>, theme: &panel::Theme) -> Result<(u64, u64), String> {
    let (mut in_isr, mut total) = (0u64, 0u64);
    while m.soc.periph.ms() < ms {
        if let Some(r) = rec.as_deref_mut() {
            if m.soc.periph.ms() >= r.next_ms {
                let leds = m.soc.periph.led_peek();
                let smk_leds = m.soc.periph.smk.led_peek();
                record_frame_leds(m, r, &leds, &smk_leds, theme);
            }
        }
        m.run(1)?;
        total += 1;
        if !m.cpu.irq_levels.is_empty() {
            in_isr += 1;
        }
    }
    Ok((in_isr, total))
}

/// Headless panel picture: C4-E4-G4 held from 0.8 s, PLAY pressed at 1.2 s,
/// the panel drawn at `ms` into work/panel.ppm.
fn shot(o: &Opts, ms: u64, theme: &'static panel::Theme) {
    if o.record.as_deref() == Some("-") {
        REPORTS_TO_STDERR.store(true, Ordering::Relaxed);
    }
    let mut m = match Machine::new(o) {
        Ok(m) => m,
        Err(e) => { eprintln!("{}", load_error(o, &e)); std::process::exit(1); },
    };
    usb_audio_arm(&mut m);
    if std::env::var("FM1_NO_SKIP").is_ok() {
        m.soc.periph.skip_idle = false;
    }
    let scripted = script_keys(&mut m);
    let held: &[u8] = if scripted { &[] } else { &[21u8, 25, 28] };
    let key_at: u64 = std::env::var("FM1_KEY_AT").ok().and_then(|v| v.parse().ok()).unwrap_or(800);
    let key_up: Option<u64> = std::env::var("FM1_KEY_UP").ok().and_then(|v| v.parse().ok());
    for &id in held {
        let at = m.soc.periph.cycle_of_ms(key_at);
        m.soc.periph.script.push_back((at, Action::Key { id, down: true }));
        if let Some(up) = key_up {
            let at = m.soc.periph.cycle_of_ms(up);
            m.soc.periph.script.push_back((at, Action::Key { id, down: false }));
        }
    }
    m.soc.periph.script.make_contiguous().sort_by_key(|(c, _)| *c);
    if std::env::var("FM1_NO_PLAY").is_err() && !scripted {
        let at = m.soc.periph.cycle_of_ms(1200);
        m.soc.periph.script.push_back((at, Action::Key { id: 12, down: true }));
        let at = m.soc.periph.cycle_of_ms(1350);
        m.soc.periph.script.push_back((at, Action::Key { id: 12, down: false }));
    }
    let skip_from: u64 = std::env::var("FM1_SKIP_FROM").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let want_skip = m.soc.periph.skip_idle;
    m.soc.periph.skip_idle = want_skip && skip_from == 0;
    let mut usb_sends = usb_script();
    let mut rec = o.record.as_deref().map(|target| {
        Recorder::new(target, o.lcd_only, m.soc.board, theme).unwrap_or_else(|e| {
            eprintln!("--record {target}: {e}");
            std::process::exit(1);
        })
    });

    // FM1_TPROF=PATH,FROM_MS,TO_MS: time-weighted PC samples of both cores (every 8 cycles,
    // one instruction at a time) and the flash cache's misses by line, into PATH
    let tprof: Option<(String, u64, u64)> = std::env::var("FM1_TPROF").ok().and_then(|v| {
        let mut it = v.split(',');
        Some((it.next()?.to_string(), it.next()?.parse().ok()?, it.next()?.parse().ok()?))
    });
    let mut tp0: std::collections::HashMap<u32, u64> = Default::default();
    let mut tp1: std::collections::HashMap<u32, u64> = Default::default();
    while m.soc.periph.ms() + 40 < ms {
        if want_skip && m.soc.periph.ms() >= skip_from {
            m.soc.periph.skip_idle = true;
        }
        if let Some((_, from, to)) = &tprof {
            let now = m.soc.periph.ms();
            if now >= *from && now < *to {
                if m.soc.miss_hist.is_none() {
                    m.soc.miss_hist = Some(Default::default());
                }
                const P: u64 = 64;
                for _ in 0..20000 {
                    let pc0 = m.cpu.pc;
                    let c0 = m.soc.periph.cycles;
                    if let Err(e) = m.run(1) {
                        return halted(&e);
                    }
                    let n = m.soc.periph.cycles / P - c0 / P;
                    if n > 0 {
                        *tp0.entry(pc0).or_insert(0) += n;
                        if let Some(c) = m.cpu1.as_ref() {
                            *tp1.entry(c.pc).or_insert(0) += n;
                        }
                    }
                }
                continue;
            }
            if now >= *to && m.soc.miss_hist.is_some() {
                let mut o = String::new();
                for (pc, n) in tp0.iter() { o += &format!("0 {pc:#010x} {n}\n"); }
                for (pc, n) in tp1.iter() { o += &format!("1 {pc:#010x} {n}\n"); }
                for (k, n) in m.soc.miss_hist.take().unwrap().iter() { o += &format!("m{} {:#010x} {n}\n", k >> 32, k & 0xffff_ffff); }
                let _ = std::fs::write(&tprof.as_ref().unwrap().0, o);
            }
        }
        if let Err(e) = m.run(100_000) {
            usb_audio_save(&m);
            halted(&e);
            std::process::exit(1);
        }
        usb_headless(&mut m, &mut usb_sends);
        if let Some(r) = &mut rec {
            if m.soc.periph.ms() >= r.next_ms {
                record_frame(&mut m, r, theme);
            }
        }
    }
    if o.usb {
        let u = &m.soc.usb;
        println!("usb: {} SIE accesses ({:.1} ms of CPU at {} cycles each), {} packets out, {} in",
                 u.sie_accesses, u.sie_accesses as f64 * u.sie_cycles as f64 * 1000.0 / m.soc.periph.hz as f64,
                 u.sie_cycles, u.out_packets, u.in_packets);
        usb_audio_save(&m);
    }
    println!("irq levels at the end: {:?}, ie {}, skipped {} cycles", m.cpu.irq_levels, m.cpu.ie, m.soc.periph.skipped);
    // (the LEDs' on-fractions from here: the last 40 ms, on either board, recorded or not)
    let _ = m.soc.periph.led_take();
    let _ = m.soc.periph.smk.led_take();
    let (in_isr, total) = match run_tail(&mut m, ms, rec.as_mut(), theme) {
        Ok(v) => v,
        Err(e) => {
            usb_audio_save(&m);
            halted(&e);
            std::process::exit(1);
        }
    };
    println!(
        "last 40 ms: {:.0}% of instructions in ISRs = {:.1} M ISR instructions per second (clock {} MHz)",
        100.0 * in_isr as f64 / total.max(1) as f64,
        in_isr as f64 / 0.04 / 1e6,
        m.soc.periph.hz / 1_000_000
    );
    let leds = m.soc.periph.led_take();
    if let (Some(path), Some(a)) = (std::env::var_os("FM1_FLAG_AUDIT"), m.flag_audit.as_ref()) {
        let _ = std::fs::write(&path, a.report());
    }
    if let (Some(path), Some(h)) = (std::env::var_os("FM1_ISA_HIST"), m.cpu.isa_hist.as_ref()) {
        // executed instructions by ISA form, as JSON {syntax: count} (FM1_NO_BLOCKS: every step)
        let mut v: Vec<_> = h.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        let body: Vec<String> = v.iter().map(|(k, n)| format!("{:?}: {n}", k)).collect();
        let _ = std::fs::write(&path, format!("{{{}}}\n", body.join(", ")));
    }
    if m.soc.lcd_timed {
        // the screen's share of the run: a firmware whose main loop waits for whole frames gets that
        // little else done (FM-1 SID's silent tunes on the device, 2026-10-24)
        let p = &m.soc.periph;
        let share = 100.0 * p.spi1_wire as f64 / p.cycles.max(1) as f64;
        println!("LCD: on the wire {:.0}% of the run ({:.0} ms of {:.0} ms)", share,
            p.spi1_wire as f64 * 1000.0 / p.hz as f64, p.cycles as f64 * 1000.0 / p.hz as f64);
        if share > 50.0 {
            println!("warning: the LCD's transfers take {share:.0}% of the time: a main loop that waits for them \
                      has little left for anything else (send only what changed; FM1_LCD_INSTANT=1: the instant LCD)");
        }
    }
    if let Some(log) = &m.skip_log {
        let mut v: Vec<_> = log.iter().collect();
        v.sort_by(|a, b| b.1.cmp(a.1));
        for (pc, n) in v.iter().take(12) {
            println!("skip at {:#010x} x{n}", pc);
        }
    }
    let mut down = [false; 41];
    if key_up.is_none() {
        for &id in held {
            down[id as usize] = true;
        }
    }
    if let Some(a) = std::env::var("FM1_DUMP").ok().and_then(|v| u32::from_str_radix(v.trim_start_matches("0x"), 16).ok()) {
        let w: Vec<String> = (0..4).map(|i| format!("{:08x}", m.soc.read32(a + 4 * i))).collect();
        println!("dump {a:#x}: {}", w.join(" "));
    }
    dump_ram(&mut m);
    let fr: Vec<String> = (0..41).filter(|&i| leds[i] > 0.0).map(|i| format!("{i}:{:.3}", leds[i])).collect();
    println!("LED on-fractions: {}", fr.join(" "));
    if m.soc.board == fm1_soc::Board::Smk37 {
        let p = &m.soc.periph.smk;
        let pads: Vec<String> = p.pads.iter().map(|c| format!("{c:06x}")).collect();
        println!("SMK-37 pads ({} frames): {}", p.pad_frames, pads.join(" "));
    }
    let lit: Vec<usize> = (0..41).filter(|&i| leds[i] > 0.01).collect();
    let glow: Vec<usize> = (0..41).filter(|&i| leds[i] > 0.0 && leds[i] <= 0.01).collect();
    let panel_path = if o.lcd_only { "work/lcd.ppm" } else { "work/panel.ppm" };
    let panel_res = if o.lcd_only {
        write_lcd(&m.soc.lcd.fb, panel_path)
    } else {
        write_panel(&mut m, &down, &leds, panel_path, theme)
    };
    match panel_res {
        Ok(()) => {
            let a = &m.soc.periph.audio;
            let tail = &a[a.len().saturating_sub(44_100)..];
            let peak = tail.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0);
            println!("{panel_path} at {} ms; LEDs lit: {lit:?}, glowing: {glow:?}; audio peak over the last 0.5 s: {peak}", m.soc.periph.ms())
        }
        Err(e) => eprintln!("{panel_path}: {e}"),
    }
    if let Some(rec) = rec {
        match rec.finish(&m.soc) {
            Ok(what) => println!("{what}"),
            Err(e) => { eprintln!("audio.raw: {e}"); std::process::exit(1); },
        }
    }
    save_flash(&m, o.flash.as_ref());
}

/// FM1_USB_SEND='MS:HEX…;MS:HEX…': MIDI messages to send over USB at those times (ms); `@PATH` reads them
/// from a file (a whole deploy is longer than an environment variable may be).
fn usb_script() -> VecDeque<(u64, Vec<u8>)> {
    let mut sends = std::env::var("FM1_USB_SEND").unwrap_or_default();
    if let Some(path) = sends.strip_prefix('@') {
        sends = std::fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("FM1_USB_SEND {path}: {e}");
            String::new()
        });
    }
    let mut q: Vec<(u64, Vec<u8>)> = sends.split(';').filter_map(|item| {
        let (t, hex) = item.trim().split_once(':')?;
        let hex: String = hex.chars().filter(|c| c.is_ascii_hexdigit()).collect();
        let bytes = (0..hex.len() / 2).map(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).ok()).collect::<Option<Vec<u8>>>()?;
        Some((t.trim().parse().ok()?, bytes))
    }).collect();
    q.sort_by_key(|(t, _)| *t);
    q.into()
}

/// --usb with FM1_USB_WAV=FILE (--bench, --shot): the computer records the device's USB audio,
/// asking for FM1_USB_RATE (default 44100).
fn usb_audio_arm(m: &mut Machine) {
    if std::env::var_os("FM1_USB_WAV").is_some() && m.soc.usb.cable {
        let rate = std::env::var("FM1_USB_RATE").ok().and_then(|v| v.parse().ok()).unwrap_or(44_100);
        m.soc.usb.audio_record(rate);
    }
}

/// --usb with FM1_USB_WAV=FILE: what the computer recorded from the device's USB audio (the
/// samples as sent, interleaved as its channels come, s16le, no header).
fn usb_audio_save(m: &Machine) {
    let Ok(path) = std::env::var("FM1_USB_WAV") else { return };
    let u = &m.soc.usb;
    if !u.cable {
        return println!("usb audio: no USB cable (--usb); nothing -> {path}");
    }
    let Some(a) = &u.audio_stream else {
        return println!("usb audio: the device has no audio streaming interface; nothing -> {path}");
    };
    if a.sample_bytes != 2 {
        println!("usb audio: {}-byte samples are not decoded (16-bit only); nothing recorded", a.sample_bytes);
    }
    let bytes: Vec<u8> = u.audio.iter().flat_map(|s| s.to_le_bytes()).collect();
    let _ = std::fs::write(&path, bytes);
    println!("usb audio: {} ch at {} Hz, {} samples in {} packets ({} empty, {} of them underruns) -> {path}",
             a.channels, u.audio_rate, u.audio.len(), u.audio_packets, u.audio_empty, u.audio_underruns);
}

/// --shot with --usb: the scripted MIDI out over USB, and what happened on the bus.
fn usb_headless(m: &mut Machine, sends: &mut VecDeque<(u64, Vec<u8>)>) {
    let now = m.soc.periph.ms();
    while sends.front().is_some_and(|(t, _)| *t <= now) {
        let (_, msg) = sends.pop_front().unwrap();
        println!("[{now:6} ms] usb out: {}", hex(&msg));
        m.soc.usb.midi_send(&msg);
    }
    for ev in m.soc.usb.events.drain(..) {
        println!("[{now:6} ms] usb: {ev:?}");
    }
    for msg in m.soc.usb.midi_take() {
        println!("[{now:6} ms] usb in:  {}", hex(&msg));
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect::<Vec<_>>().join(" ")
}

/// --usb, live: the device as a virtual MIDI device on this computer while it is on the bus.
#[derive(Default)]
struct UsbPorts {
    out: Option<midir::MidiOutputConnection>,
    _inp: Option<midir::MidiInputConnection<()>>,
}

impl UsbPorts {
    /// The bus's news, MIDI both ways.
    fn service(&mut self, m: &mut Machine, rx: &mpsc::Receiver<Vec<u8>>, tx: &mpsc::Sender<Vec<u8>>) {
        while let Ok(msg) = rx.try_recv() {
            m.soc.usb.midi_send(&msg);
        }
        for ev in m.soc.usb.events.drain(..) {
            match ev {
                fm1_soc::usb::UsbEvent::Configured { product, vid, pid } => {
                    let name = format!("{product} (emu)");
                    self.open(&name, tx);
                    let ok = self.out.is_some() && self._inp.is_some();
                    eprintln!("USB: \"{product}\" ({vid:04x}:{pid:04x}) on the bus{}", if ok { format!(", MIDI device \"{name}\"") } else { ", no MIDI device (virtual ports failed)".into() });
                }
                fm1_soc::usb::UsbEvent::Detached => {
                    eprintln!("USB: the device left the bus");
                    *self = UsbPorts::default();
                }
                fm1_soc::usb::UsbEvent::Failed(why) => eprintln!("USB: enumeration failed: {why}"),
            }
        }
        for msg in m.soc.usb.midi_take() {
            if let Some(out) = self.out.as_mut() {
                let _ = out.send(&msg);
            }
        }
    }
}

impl UsbPorts {
    /// The virtual MIDI device (CoreMIDI, ALSA; Windows has none: the bus runs without one).
    #[cfg(unix)]
    fn open(&mut self, name: &str, tx: &mpsc::Sender<Vec<u8>>) {
        use midir::os::unix::{VirtualInput, VirtualOutput};
        self.out = midir::MidiOutput::new("fm1-live").ok().and_then(|o| o.create_virtual(name).ok());
        self._inp = midir::MidiInput::new("fm1-live").ok().and_then(|mut i| {
            i.ignore(midir::Ignore::None);
            let tx = tx.clone();
            i.create_virtual(name, move |_, msg, _| { let _ = tx.send(msg.to_vec()); }, ()).ok()
        });
    }
    #[cfg(not(unix))]
    fn open(&mut self, _name: &str, _tx: &mpsc::Sender<Vec<u8>>) {}
}

/// FM1_DUMPRAM=FILE: the RAM as the run left it.
fn dump_ram(m: &mut Machine) {
    if let Ok(path) = std::env::var("FM1_DUMPRAM") {
        let bytes: Vec<u8> = (0..RAM_SIZE as u32 / 4).flat_map(|i| m.soc.read32(RAM_BASE + 4 * i).to_le_bytes()).collect();
        let _ = std::fs::write(&path, bytes);
    }
}

/// RGB565 (the LCD's pixels) to 8 bits per channel, the low bits filled from the high ones.
fn rgb565_to_rgb888(px: u16) -> [u8; 3] {
    let r = ((px >> 11) & 0x1f) as u8;
    let g = ((px >> 5) & 0x3f) as u8;
    let b = (px & 0x1f) as u8;
    [(r << 3) | (r >> 2), (g << 2) | (g >> 4), (b << 3) | (b >> 2)]
}

/// A binary PPM: the P6 header, then `rgb` (3 bytes per pixel, rows top down).
fn ppm(w: usize, h: usize, rgb: &[u8]) -> Vec<u8> {
    let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
    out.extend_from_slice(rgb);
    out
}

/// The 240x240 LCD as a PPM.
fn lcd_ppm(fb: &[u16]) -> Vec<u8> {
    let rgb: Vec<u8> = fb.iter().flat_map(|&px| rgb565_to_rgb888(px)).collect();
    ppm(240, 240, &rgb)
}

/// A panel image (0xRRGGBB a pixel, `w` by `h`) as a PPM.
fn panel_ppm(buf: &[u32], w: usize, h: usize) -> Vec<u8> {
    let rgb: Vec<u8> = buf.iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, *p as u8]).collect();
    ppm(w, h, &rgb)
}

/// The board's panel art, rasterized, and its size.
fn panel_base(board: fm1_soc::Board, theme: &panel::Theme) -> (Vec<u32>, usize, usize) {
    if board == fm1_soc::Board::Smk37 { (panel_smk::base(), panel_smk::W, panel_smk::H) } else { (panel::base(theme), W, H) }
}

/// The LCD as the machine shows it now, as a PPM file.
fn write_lcd(fb: &[u16], path: &str) -> std::io::Result<()> {
    std::fs::write(path, lcd_ppm(fb))
}

/// The panel as the machine shows it now over its art `base` into `buf`: keys `down` held,
/// `leds` lit (the SMK-37: its own keys, and `smk_leds`), the encoders at `enc_clicks`.
fn render_panel(m: &Machine, base: &[u32], down: &[bool; 41], leds: &[f32; 41], smk_leds: &[f32; fm1_soc::smk::NLED], enc_clicks: &[i32; 7], buf: &mut [u32], theme: &panel::Theme) {
    if m.soc.board == fm1_soc::Board::Smk37 {
        let p = &m.soc.periph.smk;
        let (pads, force, faders) = (p.pads, std::array::from_fn(|i| p.analog(i as u8)), std::array::from_fn(|i| p.analog(16 + i as u8)));
        let mut sdown = [false; 64];
        sdown[..55].copy_from_slice(&p.down);
        let st = panel_smk::State {
            lcd: &m.soc.lcd.fb,
            enc_clicks: &[0; 8],
            turning: &[0; 8],
            down: &sdown,
            leds: smk_leds,
            pads: &pads,
            pad_force: &force,
            faders: &faders,
            pitch: p.analog(fm1_soc::smk::ANALOG_PITCH),
            modw: p.analog(fm1_soc::smk::ANALOG_MOD),
        };
        panel_smk::draw(buf, base, &st);
    } else {
        let st = panel::State { lcd: &m.soc.lcd.fb, enc_clicks, pot: m.soc.periph.adc_value[4], down, leds, turning: &[0; 8] };
        panel::draw(buf, base, &st, theme);
    }
}

/// The panel as the machine shows it now, keys `down` held and `leds` lit, as a PPM file.
fn write_panel(m: &mut Machine, down: &[bool; 41], leds: &[f32; 41], path: &str, theme: &panel::Theme) -> std::io::Result<()> {
    let (base, w, h) = panel_base(m.soc.board, theme);
    let smk_leds = m.soc.periph.smk.led_take();
    if m.soc.board == fm1_soc::Board::Smk37 {
        println!("SMK-37 button LEDs: {}", smk_leds.iter().enumerate().filter(|(_, &f)| f > 0.01).map(|(k, f)| format!("{k}:{f:.2}")).collect::<Vec<_>>().join(" "));
    }
    let mut buf = vec![0u32; w * h];
    render_panel(m, &base, down, leds, &smk_leds, &[0, 0, 0, 3, -2, 0, 5], &mut buf, theme);
    std::fs::write(path, panel_ppm(&buf, w, h))
}

// ---------------------------------------------------------------- input --

fn piano(k: Key) -> Option<u8> {
    // C4 = note key 7 = matrix id 21
    let semis = match k {
        Key::A => 0, Key::W => 1, Key::S => 2, Key::E => 3, Key::D => 4, Key::F => 5, Key::T => 6,
        Key::G => 7, Key::Y => 8, Key::H => 9, Key::U => 10, Key::J => 11, Key::K => 12, Key::O => 13,
        Key::L => 14, Key::P => 15, Key::Semicolon => 16, Key::Apostrophe => 17,
        _ => return None,
    };
    Some(21 + semis)
}

/// `shift`: Space went down with Shift held, and is REC, PLAY's neighbour on the panel.
fn button(k: Key, shift: bool) -> Option<u8> {
    Some(match k {
        Key::Z => 0, Key::X => 1, Key::Space if shift => 13, Key::Space => 12,
        Key::Key1 => 2, Key::Key2 => 3, Key::Key3 => 4, Key::Key4 => 5, Key::Key5 => 6,
        Key::Key6 => 7, Key::Key7 => 8, Key::Key8 => 9, Key::Key9 => 10, Key::Key0 => 11,
        _ => return None,
    })
}

/// The MIDI inputs `--midi` asks for, by name.
fn midi_input_names(o: &Opts) -> Vec<String> {
    if o.midi == "none" {
        return Vec::new();
    }
    let Ok(probe) = midir::MidiInput::new("fm1-live") else { return Vec::new() };
    probe.ports().iter().filter_map(|p| probe.port_name(p).ok())
        .filter(|n| o.midi == "all" || n.to_lowercase().contains(&o.midi.to_lowercase()))
        .collect()
}

/// Connect the MIDI inputs `--midi` asks for: their messages go through the controller profile
/// (crates/fm1-map) to the panel and the MIDI IN jack, or with `--map none` to the jack as they
/// are. The connections live as long as the returned value.
fn midi_inputs(o: &Opts, tx: &mpsc::Sender<Action>, control: &Arc<ctl::Ctl>) -> Vec<midir::MidiInputConnection<()>> {
    let mut conns = Vec::new();
    if o.midi == "none" {
        return conns;
    }
    let probe = match midir::MidiInput::new("fm1-live") {
        Ok(m) => m,
        Err(e) => {
            eprintln!("MIDI in: {e}");
            return conns;
        }
    };
    for port in probe.ports() {
        let Ok(name) = probe.port_name(&port) else { continue };
        if o.midi != "all" && !name.to_lowercase().contains(&o.midi.to_lowercase()) {
            continue;
        }
        let Ok(mut input) = midir::MidiInput::new("fm1-live") else { continue };
        input.ignore(midir::Ignore::None);
        let (tx, ch, mapping) = (tx.clone(), o.midi_ch, control.clone());
        // (--map auto: only the controller the profile is for; a DAW's port plays as it comes)
        let mapped = control.maps(&name);
        let got = input.connect(&port, "fm1-live in", move |_, msg, _| {
            if mapped && !msg.is_empty() && msg[0] != 0xf0 {
                mapping.feed(msg, &tx);
                return;
            }
            for (i, &b) in msg.iter().enumerate() {
                let b = if i == 0 && ch != 0 && (0x80..0xf0).contains(&b) { (b & 0xf0) | (ch - 1) } else { b };
                let _ = tx.send(Action::Midi { b });
            }
        }, ());
        match got {
            Ok(c) => {
                eprintln!("MIDI in: {name}{}", if mapped { " (through the controller profile)" } else { "" });
                control.inputs.lock().unwrap().push(name);
                conns.push(c);
            }
            Err(e) => eprintln!("MIDI in: {name}: {e}"),
        }
    }
    if conns.is_empty() {
        eprintln!("MIDI in: no inputs{}", if o.midi == "all" { String::new() } else { format!(" matching {:?}", o.midi) });
    }
    conns
}

/// Pixels of vertical mouse drag per encoder click.
const DRAG_PER_CLICK: f32 = 12.0;

const USAGE: &str = "usage: fm1-live --fwsc FIRMWARE.fwsc   (a firmware package: a community firmware, or M-VAVE's own)
       fm1-live --fw ID | --fw list    (the page's list, in a checkout: node tools/fetch_firmwares.mjs)
       fm1-live --bin XIP.bin [--entry 0x02000120]
options: [--mhz 240] [--syx BANK.syx] [--midi all|none|NAME] [--midi-ch N] [--flash FILE]
         [--usb | --usb-mode device | --usb-mode host]
         [--theme NAME] [--latency MS] (12 on Windows, else 50)
                                 audio queued ahead of the device to start with; it grows by itself
                                 on underruns and back down after 10 s without one, no lower
                                 than a level that underran
         [--buffer FRAMES]       the audio device's buffer, if it takes one
         [--exclusive]           Windows: the output in WASAPI exclusive mode, the device's shortest
                                 period (lowest latency; other programs can't play on it meanwhile)
         [--flash-chip p25q80|uc25hq80]
                                 the FM-1's flash part: the stock Puya P25Q80 (85 60 14), or the
                                 UC25HQ80 (B3 60 14) of units sold since autumn 2026
         [--map auto|none|NAME|FILE.json]  a MIDI controller as the panel (profiles: crates/fm1-map;
                                 yours in %APPDATA%\\fm1-emu\\controllers or ~/.config/fm1-emu/controllers);
                                 auto: the profile made for a controller, for that input only
         [--midi-log]            print each MIDI message and what the profile made of it
         [--flaky-core1 RATE [--seed N]] [--cpu1-survives] [--version] [--help]
window: right-click a control, then move or press one of your controller's: MIDI learn (right-click
        again: cancel, Delete: unbind); F1 labels, F2 keys: panel / MIDI / auto; F3 records a WAV
remote:   --remote PORT  another program plays and reads this run: JSON-RPC over a WebSocket on PORT,
                         and a page with the LCD at http://127.0.0.1:PORT (README: Remote control)
          --host ADDR    with --remote: listen on ADDR, not 127.0.0.1 (0.0.0.0: every interface). There is
                         no password: whoever reaches the address can play and read the emulator
          --headless     with --remote: no window, no sound, no MIDI inputs. It runs until FM1.quit (which
                         saves --flash, as closing the window does); killed, it saves nothing
headless: --bench MS   run MS emulated ms as fast as it goes, report the speed
          --shot MS    run MS ms, then write the panel to work/panel.ppm
          --record DIR with --shot: a PPM frame every 16 ms (62.5 fps) as DIR/000000.ppm…, and the audio
                       from boot as DIR/audio.raw (44118 Hz stereo s16le; silence until the DMA starts)
          --record -   the frames as one PPM stream on stdout (tools/bench_video.sh pipes it into ffmpeg),
                       audio.raw in work/; the run's reports go to stderr then
          --lcd-only   --shot, --record: the 240x240 LCD alone (work/lcd.ppm), not the panel
env: FM1_BENCH_KEYS='T:PLAY,T:PLAY^,T:C4@100,T:e0:+3,T:pot:512,T:mHEX'  scripted input (--bench, --shot;
                         times in ms; ^ releases, @VEL the velocity, eN an encoder's clicks, mHEX: MIDI
                         bytes into the DIN jack; @FILE: the script from a file)
     FM1_BENCH_WAV=FILE    --bench: the audio (44.1 kHz stereo s16le, no header)
     FM1_BENCH_PANEL=FILE  --bench: the panel at the end (PPM)
     FM1_BENCH_FRAMES=DIR[,MS]  --bench: a film: the panel every MS ms (40) as DIR/000000.ppm..., and
                           DIR/audio.raw from the boot (tools/film.py turns them into a video)
     FM1_DUMPRAM=FILE      --bench, --shot: the 1 MiB of RAM at the end
     FM1_BENCH_JSON=FILE   --bench: the speed and the starved audio halves as JSON
     FM1_BENCH_NOKEYS, FM1_WARMUP_MS=N (1000), FM1_BENCH_THREAD, FM1_BENCH_TRACE, FM1_BENCH_PCS,
     FM1_BENCH_ROUTES      --bench: no default keys, the steady-speed start, a thread, checkpoints, profiles
     FM1_KEY_AT, FM1_KEY_UP, FM1_NO_PLAY, FM1_NO_SKIP, FM1_SKIP_FROM, FM1_DUMP=ADDR  --shot
     FM1_NO_JIT            the interpreter (byte-identical, slower); FM1_NO_BLOCKS: a step at a time
     FM1_NO_LOOPSKIP       run polling loops round by round instead of skipping them (byte-identical, slower)
     FM1_FLASH_CUT=N       cut the power half way through the Nth flash erase / program (--flash keeps what is left)
     FM1_USB_SEND='MS:HEX;…'  --shot --usb: MIDI messages over USB at those times (@PATH: from a file); FM1_USB_TRACE: the bus
     FM1_USB_SIE_NS=N      --usb: each SIE register access takes N ns (default 1000)
     FM1_USB_WAV=FILE      --usb, --bench / --shot: record the USB audio as a computer would (s16le, no header);
                           FM1_USB_RATE=HZ asks for that rate if the device lists it (default 44100)
     FM1_ADC_QUIET=1       the keys' pills read without their count of noise: a held key's pressure is steady
                           (runs that must not depend on when the firmware reads it)
     FM1_LCD_TIMED=1       the LCD's transfers take their time at the SPI clock, as on an FM-1 (a 240 x 240
                           frame ~77 ms at 12 MHz; by default they finish at once). On with FM1_STRICT too;
                           FM1_LCD_INSTANT=1 turns it off again
     FM1_STRICT=1          as an FM-1 is: a misaligned 16- / 32-bit RAM access faults (EMU_MSG bit 0), the
                           LCD is timed (FM1_LCD_TIMED), and each instruction takes its measured cycles (a
                           taken branch ~5, a call ~5, ALU ~0.6), both cores, the flash cache's misses each
                           core's own; the interpreter, no JIT: slower. FM1_STRICT_LOG: list misaligned
                           accesses
     FM1_TPROF=PATH,FROM,TO  --shot: both cores' time-weighted PCs and the flash cache's misses by line from
                           FROM to TO ms, into PATH (with FM1_STRICT: where the cycles go)";

/// A firmware package from a file dialog (Windows, macOS).
#[cfg(any(windows, target_os = "macos"))]
fn pick_firmware() -> Option<std::path::PathBuf> {
    rfd::FileDialog::new().add_filter("FM-1 firmware", &["fwsc"]).set_title("Open an FM-1 firmware").pick_file()
}

/// F4: pick another firmware package; the arguments to start again on it. The run then ends as
/// on Esc (the emulation stopped, a WAV being recorded finished, MIDI and audio let go of) and
/// [`restart`] starts the new one.
fn open_another() -> Option<Vec<String>> {
    #[cfg(any(windows, target_os = "macos"))]
    if let Some(path) = pick_firmware() {
        let now: Vec<String> = std::env::args().skip(1).collect();
        let mut args = carried_over(&now);
        args.push("--fwsc".into());
        args.push(path.to_string_lossy().into_owned());
        return Some(args);
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    eprintln!("F4: give the firmware on the command line here (--fwsc FILE)");
    None
}

/// The options that carry over to another firmware: how it runs, not what it is. A firmware's
/// own (`--flash`, its saves; `--syx`, its sounds; `--entry` and the rest) stay behind, so the
/// new one never loads or overwrites the old one's flash.
#[cfg_attr(not(any(windows, target_os = "macos")), allow(dead_code))]
fn carried_over(args: &[String]) -> Vec<String> {
    const WITH_VALUE: [&str; 7] = ["--mhz", "--midi", "--midi-ch", "--latency", "--buffer", "--map", "--flash-chip"];
    const FLAGS: [&str; 3] = ["--usb", "--exclusive", "--midi-log"];
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if WITH_VALUE.contains(&a) && i + 1 < args.len() {
            out.extend_from_slice(&args[i..i + 2]);
            i += 2;
            continue;
        }
        if FLAGS.contains(&a) {
            out.push(args[i].clone());
        }
        i += 1;
    }
    out
}

/// F4's new run, once this one has stopped. On Unix it takes this process's place (the same
/// terminal, Ctrl-C reaches it); on Windows this process waits for it and exits as it does.
fn restart(args: &[String]) {
    let exe = match std::env::current_exe() {
        Ok(e) => e,
        Err(e) => return eprintln!("F4: cannot start again: {e}"),
    };
    let mut cmd = std::process::Command::new(exe);
    cmd.args(args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        eprintln!("F4: cannot start again: {e}");
    }
    #[cfg(not(unix))]
    match cmd.status() {
        Ok(st) => std::process::exit(st.code().unwrap_or(1)),
        Err(e) => eprintln!("F4: cannot start again: {e}"),
    }
}

/// Started with a double-click, not from a terminal or a script: on Windows the program has a
/// console of its own (no other process on it); on macOS launchd started it (Finder) and its
/// input is no terminal.
#[cfg(any(windows, target_os = "macos"))]
fn double_clicked() -> bool {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn GetConsoleProcessList(list: *mut u32, count: u32) -> u32;
        }
        let mut ids = [0u32; 4];
        // SAFETY: the buffer holds the count given
        unsafe { GetConsoleProcessList(ids.as_mut_ptr(), ids.len() as u32) == 1 }
    }
    #[cfg(target_os = "macos")]
    {
        use std::io::IsTerminal;
        extern "C" {
            fn getppid() -> i32;
        }
        // SAFETY: getppid takes nothing and cannot fail
        !std::io::stdin().is_terminal() && unsafe { getppid() } == 1
    }
}

fn main() {
    fit::dpi_aware();
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("{}", buildinfo::version("fm1-live"));
        if let Some(w) = buildinfo::stale() {
            println!("warning: {w}");
        }
        return;
    }
    if std::env::args().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return;
    }
    // started with nothing by a double-click: ask for a firmware package (from a terminal or a
    // script: the usage, as before)
    #[cfg(any(windows, target_os = "macos"))]
    if std::env::args().len() == 1 && double_clicked() {
        if let Some(path) = pick_firmware() {
            let run = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).arg("--fwsc").arg(&path).status());
            // a firmware that would not load: its error stays readable, not gone with the console
            let failed = match run {
                Ok(st) if st.success() => None,
                Ok(st) => Some(format!("fm1-live stopped ({st})")),
                Err(e) => Some(format!("cannot start fm1-live: {e}")),
            };
            if let Some(why) = failed {
                eprintln!("\n{why}. Press Enter to close.");
                let _ = std::io::stdin().read_line(&mut String::new());
                std::process::exit(1);
            }
        }
        return;
    }
    let Some(o) = parse() else {
        eprintln!("{USAGE}");
        std::process::exit(2);
    };
    if let Err(e) = check_opts(&o) {
        eprintln!("error: {e}");
        std::process::exit(2);
    }
    let theme = panel::Theme::try_by_name(&o.theme).unwrap_or_else(|| {
        let names: Vec<&str> = panel::THEMES.iter().map(|(n, _, _)| *n).collect();
        eprintln!("error: unknown --theme {:?}; available: {}", o.theme, names.join(", "));
        std::process::exit(2);
    });
    if let Some(ms) = o.shot {
        return shot(&o, ms, theme);
    }
    if let Some(ms) = o.bench {
        if std::env::var("FM1_BENCH_THREAD").is_ok() {
            let o2 = Opts { bin: o.bin.clone(), ..o };
            return std::thread::spawn(move || { let _p = high_priority(); bench(&o2, ms, theme) }).join().unwrap();
        }
        return bench(&o, ms, theme);
    }
    let mut m = match Machine::new(&o) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("{}", load_error(&o, &e));
            if std::env::args().len() == 1 {
                eprintln!("(no firmware given)\n{USAGE}");
            }
            std::process::exit(1);
        }
    };
    let mut pot = m.soc.periph.adc_value[4];

    let ring = Arc::new(AudioRing { q: Mutex::new(VecDeque::new()), started: AtomicBool::new(false), underruns: AtomicU64::new(0), dead: AtomicBool::new(false) });
    #[cfg(windows)]
    let exclusive_on = o.exclusive
        && !o.headless
        && match exclusive::start(ring.clone()) {
            Ok(msg) => {
                eprintln!("{msg}");
                true
            }
            Err(e) => {
                eprintln!("--exclusive: {e}; the shared output it is");
                false
            }
        };
    #[cfg(not(windows))]
    let exclusive_on = {
        if o.exclusive {
            eprintln!("--exclusive: Windows only; the default output it is");
        }
        false
    };
    let _stream = if exclusive_on || o.headless {
        None
    } else {
        match start_audio(ring.clone(), o.buffer) {
            Ok(s) => Some(s),
            Err(e) => {
                eprintln!("audio off: {e}");
                None
            }
        }
    };
    let lcd = Arc::new(Mutex::new(vec![0u16; 240 * 240]));
    let leds = Arc::new(Mutex::new([0f32; 41]));
    let pads = Arc::new(Mutex::new([0u32; 16]));
    let board = m.soc.board;
    let status = Arc::new(Mutex::new(String::from("booting")));
    let quit = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel::<Action>();
    // the MIDI inputs, through the controller profile (--map) to the panel and the MIDI IN jack
    // (the profiles are the FM-1's panel: an SMK-37 firmware takes MIDI as it comes)
    let names = if o.headless { Vec::new() } else { midi_input_names(&o) };
    let profile = match ctl::choose(&o.map, &names) {
        Ok(p) if board == fm1_soc::Board::Fm1 => p,
        Ok(_) => None,
        Err(e) => {
            eprintln!("--map: {e}");
            std::process::exit(2);
        }
    };
    if let Some(p) = &profile {
        eprintln!("controller: {} (F1 shows what is bound where; right-click a control to learn)", p.name);
    }
    let mut control = ctl::Ctl::new(profile, o.midi_ch);
    control.log = o.midi_log;
    control.auto = o.map == "auto";
    let control = Arc::new(control);
    let _midi = if o.headless { Vec::new() } else { midi_inputs(&o, &tx, &control) };
    // --remote: its server (threads of its own), and what they ask of the machine, for the emulation thread
    let jobs = o.remote.map(|port| {
        let host = o.host.unwrap_or(std::net::Ipv4Addr::LOCALHOST.into());
        match remote::start(host, port, &o.name, board, leds.clone(), status.clone(), o.headless.then(|| quit.clone())) {
            Ok((mut addr, jobs)) => {
                // (listening on every interface: this computer's own is the one to show)
                if addr.ip().is_unspecified() {
                    addr.set_ip(if addr.is_ipv4() { std::net::Ipv4Addr::LOCALHOST.into() } else { std::net::Ipv6Addr::LOCALHOST.into() });
                }
                eprintln!("remote: http://{addr} (the LCD, in a browser) and ws://{addr} (JSON-RPC)");
                if !host.is_loopback() {
                    eprintln!("remote: listening on {host}: every computer that reaches it can play and read this emulator");
                }
                jobs
            }
            Err(e) => {
                eprintln!("--remote: cannot listen on {host} port {port}: {e}");
                std::process::exit(1);
            }
        }
    });
    let (usb_tx, usb_rx) = mpsc::channel::<Vec<u8>>();
    let usb_on = o.usb;
    // F3: a WAV of what the firmware plays, written as the emulation makes it
    let recorder: Arc<Mutex<Option<wav::Wav>>> = Arc::new(Mutex::new(None));

    let audio_ok = _stream.is_some() || exclusive_on;
    let emu = {
        let (ring, lcd, leds, pads, status, quit) = (ring.clone(), lcd.clone(), leds.clone(), pads.clone(), status.clone(), quit.clone());
        let flash = o.flash.clone();
        let recorder = recorder.clone();
        let floor_ms = o.latency_ms;
        let headless = o.headless;
        std::thread::spawn(move || {
            let _priority = high_priority();
            let start = Instant::now();
            let mut offset_ms = 0.0f64; // wall-clock time given up after falling behind
            let mut last_lcd = Instant::now();
            let mut last_stat = Instant::now();
            let (mut stat_emu, mut stat_wall) = (0u64, Instant::now());
            let mut usb_ports = UsbPorts::default();
            let mut target = AudioTarget::new(floor_ms, Instant::now());
            let mut underruns_seen = 0u64;
            let mut audio_lost = false;
            while !quit.load(Ordering::Relaxed) {
                while let Ok(a) = rx.try_recv() {
                    m.soc.periph.apply(&a);
                }
                if let Some(jobs) = &jobs {
                    jobs.run(&mut m);
                }
                if usb_on {
                    usb_ports.service(&mut m, &usb_rx, &usb_tx);
                }
                let real = start.elapsed().as_secs_f64() * 1000.0 - offset_ms;
                let emu_ms = m.soc.periph.cycles as f64 * 1000.0 / m.soc.periph.hz as f64;
                if real - emu_ms > 250.0 {
                    offset_ms += real - emu_ms - LEAD_MS; // too far behind: resync, do not race
                }
                let buffered = ring.q.lock().unwrap().len() as f64 / 88.2;
                // an underrun: a little more queued from now on; a calm while: a little less
                let u = ring.underruns.load(Ordering::Relaxed);
                target.update(u > underruns_seen, Instant::now());
                underruns_seen = u;
                // the audio stream died (the exclusive one, a device unplugged): the clock paces
                // the emulation from here, so it does not stop waiting for a device that is gone
                if audio_ok && !audio_lost && ring.dead.load(Ordering::Relaxed) {
                    audio_lost = true;
                    offset_ms = start.elapsed().as_secs_f64() * 1000.0 - emu_ms;
                }
                let behind = if audio_ok && !audio_lost && m.soc.periph.audio_halves > 0 {
                    buffered < target.ms
                } else {
                    emu_ms < real + LEAD_MS
                };
                if behind {
                    if let Err(e) = m.run(20_000) {
                        *status.lock().unwrap() = format!("halted: {e}");
                        halted(&e);
                        break;
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                }
                if !m.soc.periph.audio.is_empty() {
                    let stopped = {
                        let mut r = recorder.lock().unwrap();
                        if let Some(w) = r.as_mut() {
                            w.write(&m.soc.periph.audio);
                        }
                        if r.as_ref().is_some_and(|w| w.error.is_some()) { r.take() } else { None }
                    };
                    // a failed write or the size limit: the take ends here, and says why
                    if let Some(w) = stopped {
                        if let Err(e) = w.finish() {
                            eprintln!("recording: {e}");
                        }
                    }
                    if jobs.is_some() {
                        m.heard.add(&m.m.soc.periph.audio);
                    }
                    let mut q = ring.q.lock().unwrap();
                    q.extend(m.soc.periph.audio.drain(..));
                    ring.started.store(true, Ordering::Relaxed);
                    let cap = 44_100 * 2 / 4; // 250 ms
                    if q.len() > cap {
                        let extra = q.len() - cap;
                        q.drain(..extra);
                    }
                }
                if last_lcd.elapsed() >= Duration::from_millis(16) {
                    lcd.lock().unwrap().copy_from_slice(&m.soc.lcd.fb);
                    if m.soc.board == fm1_soc::Board::Smk37 {
                        let mut l = [0f32; 41];
                        l[..fm1_soc::smk::NLED].copy_from_slice(&m.soc.periph.smk.led_take());
                        *leds.lock().unwrap() = l;
                        *pads.lock().unwrap() = m.soc.periph.smk.pads;
                    } else {
                        *leds.lock().unwrap() = m.soc.periph.led_shown();
                    }
                    last_lcd = Instant::now();
                }
                if last_stat.elapsed() >= Duration::from_millis(500) {
                    let e = m.soc.periph.ms();
                    let speed = (e - stat_emu) as f64 / stat_wall.elapsed().as_secs_f64() / 1000.0;
                    let buffered = ring.q.lock().unwrap().len() as f64 / 88.2;
                    *status.lock().unwrap() = format!(
                        "{:.2}x real time | {} MHz | audio {:.0} ms queued (target {:.0}), {} underruns{}",
                        speed, m.soc.periph.hz / 1_000_000, buffered, target.ms, ring.underruns.load(Ordering::Relaxed),
                        if audio_lost { " | AUDIO STOPPED" } else { "" }
                    );
                    // (not from a headless run: what started it may not be reading what it says, and
                    // a pipe that is full would stop this thread; FM1.getInfo has the line)
                    if e / 2000 != stat_emu / 2000 && !headless {
                        eprintln!("[{:5.1} s] {}", e as f64 / 1000.0, status.lock().unwrap());
                    }
                    stat_emu = e;
                    stat_wall = Instant::now();
                    last_stat = Instant::now();
                }
            }
            save_flash(&m, flash.as_ref());
        })
    };

    if o.headless {
        // no window to close: it runs until FM1.quit (its --flash saved as the thread ends), until
        // the machine halts, or until it is killed
        if emu.join().is_err() {
            std::process::exit(101); // (the emulation thread panicked, and has said so)
        }
        if status.lock().unwrap().starts_with("halted") {
            std::process::exit(1);
        }
        std::thread::sleep(Duration::from_millis(100)); // (FM1.quit's answer leaves before the program does)
        return;
    }
    if board == fm1_soc::Board::Smk37 {
        window_smk(&o, &tx, &lcd, &leds, &pads, &status);
        quit.store(true, Ordering::Relaxed);
        let _ = emu.join();
        return;
    }
    // as large as the display scaling asks, no larger than the screen; resizable (fit.rs)
    let ((ww, wh), at) = fit::start(W, H, None);
    // (elsewhere the window stays as it was: minifb scales it for the display itself)
    let opts = if cfg!(windows) {
        WindowOptions { resize: true, scale_mode: minifb::ScaleMode::UpperLeft, ..WindowOptions::default() }
    } else {
        WindowOptions::default()
    };
    let mut win = match Window::new(&format!("FM-1 · {} (emulated)", o.name), ww, wh, opts) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("window: {e}");
            quit.store(true, Ordering::Relaxed);
            let _ = emu.join();
            return;
        }
    };
    win.set_target_fps(60);
    if let Some((x, y)) = at {
        win.set_position(x, y);
    }
    let mut fit = fit::Fit::new(W, H);
    let base = panel::base(theme);
    let mut buf = vec![0u32; W * H];
    let mut drawn = panel::Drawn::default();
    let mut fb = Vec::new();
    let mut down = [false; 41];
    let mut enc_clicks = [0i32; 7];
    let mut turning = [0u32; 8];
    let mut scroll_acc = [0f32; 8];
    let mut grab: Option<Ctl> = None;
    let mut was_pressed = false;
    let mut mouse_vel = 0u8;                    // the key under the mouse: how hard (its height; lower = harder)
    let (mut last_y, mut drag_acc) = (0f32, 0f32);
    let mut last_title = Instant::now();
    // the controller: its labels over the panel, MIDI learn, the keys' mode
    let mut labels = false;
    let mut right_was = false;
    let mut note = String::new(); // what the title says for a few seconds
    let mut note_at = Instant::now();
    let say = |s: String, note: &mut String, note_at: &mut Instant| {
        eprintln!("{s}");
        *note = s;
        *note_at = Instant::now();
    };
    let mut space_rec = false;
    eprintln!("mouse: click/drag the keys (lower = harder; drag down on a held key = aftertouch), click buttons, drag or scroll the knobs (MASTER = volume); Shift + click leaves a key or button held, a click on it or Esc lets it go");
    eprintln!("keys: A W S E D F T G Y H U J K O L P ; ' = C4..F5, Z/X OCT, Space PLAY, Shift+Space REC, 1..0 buttons, arrows and , . for SELECT/PRESETS/ALGORITHM; F3 records a WAV (to Music/fm1-emu); F4 another firmware; Esc quits");
    if control.on {
        eprintln!("controller: right-click a control, then move or press one of yours (MIDI learn; right-click again cancels, Delete unbinds); F1 labels, F2 keys: panel / MIDI / auto");
    }

    // F4 picked another firmware: what to start once this run has ended
    let mut next: Option<Vec<String>> = None;
    let mut stuck = Stuck::<41>::new();
    while win.is_open() && !stuck.esc(win.is_key_down(Key::Escape)) && next.is_none() {
        let turn = |i: usize, clicks: i32, enc_clicks: &mut [i32; 7], turning: &mut [u32; 8]| {
            enc_clicks[i] += clicks;
            turning[i] = 10;
            let _ = tx.send(Action::Enc { enc: ENCS[i].1, clicks });
        };

        // ---- mouse
        let pos = mouse_pos(&win).map(|(x, y)| fit.to_panel(x, y));
        let pressed = win.get_mouse_down(MouseButton::Left);
        if let Some((mx, my)) = pos {
            if pressed && !was_pressed {
                grab = panel::hit(mx, my);
                last_y = my;
                drag_acc = 0.0;
                if let Some(Ctl::Key(k)) = grab {
                    mouse_vel = panel::key_vel(k, my);
                }
                if let Some(Ctl::Key(id) | Ctl::Btn(id)) = grab {
                    if !stuck.press(id, shift_down(&win)) {
                        grab = None;
                    }
                }
            } else if pressed {
                match grab {
                    // glissando: the held note follows the pointer across keys; on the same key,
                    // its height is the pressure (aftertouch)
                    Some(Ctl::Key(k0)) => {
                        if let Some(Ctl::Key(k)) = panel::hit(mx, my) {
                            let v = panel::key_vel(k, my);
                            if k != k0 {
                                if !stuck.stays {
                                    grab = Some(Ctl::Key(k));
                                    mouse_vel = v;
                                }
                            } else if v.abs_diff(mouse_vel) >= 4 {
                                mouse_vel = v;
                                let _ = tx.send(Action::Pressure { id: k, vel: v });
                            }
                        }
                    }
                    Some(Ctl::Enc(i)) => {
                        drag_acc += last_y - my;
                        while drag_acc >= DRAG_PER_CLICK {
                            drag_acc -= DRAG_PER_CLICK;
                            turn(i, 1, &mut enc_clicks, &mut turning);
                        }
                        while drag_acc <= -DRAG_PER_CLICK {
                            drag_acc += DRAG_PER_CLICK;
                            turn(i, -1, &mut enc_clicks, &mut turning);
                        }
                    }
                    Some(Ctl::Pot) => {
                        let v = (pot as f32 + (last_y - my) * 4.0).clamp(0.0, 1023.0) as u16;
                        if v != pot {
                            pot = v;
                            turning[7] = 10;
                            let _ = tx.send(Action::Adc { ch: 4, value: pot });
                        }
                    }
                    _ => {}
                }
                last_y = my;
            }
            if let Some((_, dy)) = win.get_scroll_wheel() {
                match panel::hit(mx, my) {
                    Some(Ctl::Enc(i)) => {
                        scroll_acc[i] += dy;
                        while scroll_acc[i] >= 1.0 {
                            scroll_acc[i] -= 1.0;
                            turn(i, 1, &mut enc_clicks, &mut turning);
                        }
                        while scroll_acc[i] <= -1.0 {
                            scroll_acc[i] += 1.0;
                            turn(i, -1, &mut enc_clicks, &mut turning);
                        }
                    }
                    Some(Ctl::Pot) => {
                        pot = (pot as f32 + dy * 24.0).clamp(0.0, 1023.0) as u16;
                        turning[7] = 10;
                        let _ = tx.send(Action::Adc { ch: 4, value: pot });
                    }
                    _ => {}
                }
            }
        }
        if !pressed {
            grab = None;
        }
        was_pressed = pressed;

        // ---- MIDI learn: right-click a control, then move or press one of the controller's
        let right = win.get_mouse_down(MouseButton::Right);
        if right && !right_was && control.on {
            if let Some(c) = pos.and_then(|(mx, my)| panel::hit(mx, my)) {
                let t = ctl::target_of(c);
                let mut mp = control.mapper.lock().unwrap();
                if mp.learning() == Some(t) {
                    mp.learn(None);
                    drop(mp);
                    say("learn: cancelled".into(), &mut note, &mut note_at);
                } else {
                    mp.learn(Some(t));
                    drop(mp);
                    labels = true;
                    let what = if matches!(t, fm1_map::Target::Key(_)) { "press the note that should play it" } else { "move or press a control" };
                    say(format!("learn {t}: {what} (right-click again: cancel, Delete: unbind)"), &mut note, &mut note_at);
                }
            }
        }
        right_was = right;

        // ---- what the controller did since the last frame
        let midi_down;
        {
            let mut v = control.view.lock().unwrap();
            midi_down = v.down;
            for i in 0..7 {
                if v.enc[i] != 0 {
                    enc_clicks[i] += v.enc[i];
                    turning[i] = 10;
                    v.enc[i] = 0;
                }
            }
            if let Some(p) = v.pot.take() {
                pot = p;
                turning[7] = 10;
            }
            let events = std::mem::take(&mut v.events);
            drop(v);
            for e in events {
                match e {
                    ctl::Ui::Labels => labels = !labels,
                    ctl::Ui::Record => toggle_record(&recorder, &o.name),
                    ctl::Ui::KeysMode(k) => say(format!("keys: {}", k.name()), &mut note, &mut note_at),
                    ctl::Ui::Learned => {
                        let p = control.mapper.lock().unwrap().profile().clone();
                        match fm1_map::save_user(&p) {
                            Ok(path) => say(format!("learned; {} saved to {}", p.name, path.display()), &mut note, &mut note_at),
                            Err(e) => say(format!("learned, not saved: {e}"), &mut note, &mut note_at),
                        }
                    }
                }
            }
        }
        for k in win.get_keys_pressed(KeyRepeat::No) {
            match k {
                Key::F1 => labels = !labels,
                Key::F2 if control.on => {
                    // (mapper, then view: the order the MIDI thread takes them in)
                    let mut mp = control.mapper.lock().unwrap();
                    let mut v = control.view.lock().unwrap();
                    let next = mp.keys_mode().next();
                    mp.set_keys_mode(next, &mut |out| ctl::apply(out, &tx, &mut v, control.midi_ch));
                    drop(mp);
                    v.events.retain(|e| !matches!(e, ctl::Ui::KeysMode(_)));
                    drop(v);
                    say(format!("keys: {}", next.name()), &mut note, &mut note_at);
                }
                Key::Delete | Key::Backspace if control.on => {
                    let mut mp = control.mapper.lock().unwrap();
                    if let Some(t) = mp.learning() {
                        let t = if matches!(t, fm1_map::Target::Key(_)) { fm1_map::Target::Keys } else { t };
                        mp.learn(None);
                        mp.unbind(t);
                        let p = mp.profile().clone();
                        drop(mp);
                        let saved = fm1_map::save_user(&p).map_or_else(|e| format!(", not saved: {e}"), |_| String::new());
                        say(format!("{t}: unbound{saved}"), &mut note, &mut note_at);
                    }
                }
                _ => {}
            }
        }

        // ---- held keys and buttons: computer keyboard + mouse
        let mut want = stuck.held;
        // Space is REC when Shift was held as it went down, until it comes up (Shift let go first or not)
        if win.is_key_pressed(Key::Space, KeyRepeat::No) {
            space_rec = shift_down(&win);
        }
        let shift = space_rec;
        for k in win.get_keys() {
            if let Some(id) = piano(k).or_else(|| button(k, shift)) {
                want[id as usize] = true;
            }
        }
        if let Some(Ctl::Key(id) | Ctl::Btn(id)) = grab {
            want[id as usize] = true;
        }
        for id in 0..41 {
            if want[id] != down[id] {
                down[id] = want[id];
                if want[id] && id >= 14 {
                    // the mouse's key at its height, the computer keyboard's at 100
                    let mouse = matches!(grab, Some(Ctl::Key(k)) if k as usize == id);
                    let _ = tx.send(Action::KeyVel { vel: if mouse { mouse_vel } else { 100 } });
                }
                let _ = tx.send(Action::Key { id: id as u8, down: want[id] });
            }
        }
        for k in win.get_keys_pressed(KeyRepeat::Yes) {
            match k {
                Key::Left => turn(0, -1, &mut enc_clicks, &mut turning),
                Key::Right => turn(0, 1, &mut enc_clicks, &mut turning),
                Key::Down => turn(1, -1, &mut enc_clicks, &mut turning),
                Key::Up => turn(1, 1, &mut enc_clicks, &mut turning),
                Key::Comma => turn(2, -1, &mut enc_clicks, &mut turning),
                Key::Period => turn(2, 1, &mut enc_clicks, &mut turning),
                Key::F4 => next = open_another(),
                _ => {}
            }
        }
        if win.is_key_pressed(Key::F3, KeyRepeat::No) {
            toggle_record(&recorder, &o.name);
        }
        for t in turning.iter_mut() {
            *t = t.saturating_sub(1);
        }

        // ---- draw
        {
            // the emulator thread waits on this lock to publish a frame: copy, then draw unlocked
            fb.clone_from(&lcd.lock().unwrap());
            let lit = *leds.lock().unwrap();
            // (the controller's buttons and keys show as pressed too)
            let mut shown_down = down;
            for i in 0..41 {
                shown_down[i] |= midi_down[i];
            }
            let st = panel::State { lcd: &fb, enc_clicks: &enc_clicks, pot, down: &shown_down, leds: &lit, turning: &turning };
            let tags = (labels && control.on).then(|| control.labels_shown());
            let rec = recorder.lock().unwrap().as_ref().map(|w| w.frames / 44_100);
            if st.changed(&mut drawn, (tags, rec)) {
                panel::draw(&mut buf, &base, &st, theme);
                if tags.is_some() {
                    control.draw_labels(&mut buf);
                }
                if let Some(s) = rec {
                    panel::text(&mut buf, (W - 90) as f32, 12.0, &format!("REC {}:{:02}", s / 60, s % 60), 2, 0xff5050);
                }
            }
        }
        let (ww, wh) = if cfg!(windows) { win.get_size() } else { (W, H) };
        let (frame, fw, fh) = fit.frame(&buf, ww, wh);
        if win.update_with_buffer(frame, fw, fh).is_err() {
            break;
        }
        if last_title.elapsed() >= Duration::from_millis(500) {
            let mut extra = String::new();
            if control.on {
                let mp = control.mapper.lock().unwrap();
                extra = format!(" | {} · keys: {}", mp.profile().name, mp.keys_mode().name());
            }
            if note_at.elapsed() < Duration::from_secs(6) && !note.is_empty() {
                extra += &format!(" | {note}");
            }
            win.set_title(&format!("FM-1 · {} — {}{extra}", o.name, status.lock().unwrap()));
            last_title = Instant::now();
        }
    }
    quit.store(true, Ordering::Relaxed);
    let _ = emu.join();
    // the window closed while recording: the file keeps what was played, with its length
    let last = recorder.lock().unwrap().take();
    if let Some(w) = last {
        match w.finish() {
            Ok(p) => eprintln!("recorded {}", p.display()),
            Err(e) => eprintln!("recording: {e}"),
        }
    }
    // F4: the new firmware, now that this one has stopped, with the window, the MIDI inputs
    // (WinMM's are one program's at a time) and the audio device let go of first
    if let Some(args) = next {
        drop(win);
        drop(_midi);
        drop(_stream);
        restart(&args);
    }
}

/// F3: start a WAV of the output (in the Music folder's fm1-emu), or finish the one being written.
/// (The file is finished or created outside the lock, which the emulation thread takes for every
/// block: a slow disk must not hold up the audio.)
fn toggle_record(rec: &Mutex<Option<wav::Wav>>, name: &str) {
    let taken = rec.lock().unwrap().take();
    match taken {
        Some(w) => match w.finish() {
            Ok(p) => eprintln!("recorded {}", p.display()),
            Err(e) => eprintln!("recording: {e}"),
        },
        None => match wav::Wav::create(name) {
            Ok(w) => {
                eprintln!("recording to {} (F3 stops)", w.path.display());
                *rec.lock().unwrap() = Some(w);
            }
            Err(e) => eprintln!("recording: {e}"),
        },
    }
}

/// The keys and buttons (by their matrix ids) a Shift + click left held, as on the page: the mouse is
/// one pointer, and a chord or a firmware's gesture (one button held while another is pressed) needs
/// more. A click on one lets it go and presses nothing; Esc lets all of them go.
struct Stuck<const N: usize> {
    held: [bool; N],
    /// The press the mouse is in now leaves its key held: it stays on that key (no glissando)
    stays: bool,
    esc: bool,
}

impl<const N: usize> Stuck<N> {
    fn new() -> Self {
        Self { held: [false; N], stays: false, esc: false }
    }

    /// The mouse goes down on `id`, with Shift or without: whether that presses it.
    fn press(&mut self, id: u8, shift: bool) -> bool {
        let held = &mut self.held[id as usize];
        let was = *held;
        *held = shift && !was;
        self.stays = *held;
        !was
    }

    /// Esc is down or up, once a frame: whether to quit. With something held it lets go of that
    /// instead, and quits when it is pressed again.
    fn esc(&mut self, down: bool) -> bool {
        let pressed = down && !self.esc;
        self.esc = down;
        pressed && !std::mem::replace(&mut self.held, [false; N]).contains(&true)
    }
}

/// Shift, as it is now. minifb hears of it only as it goes down or up with this window in front: held
/// while another program was there (Shift, then the click that brings this one up) it stays unknown,
/// so on a Mac the system is asked as well.
fn shift_down(win: &Window) -> bool {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        extern "C" {
            fn CGEventSourceFlagsState(state: i32) -> u64;
        }
        const SESSION: i32 = 0; // kCGEventSourceStateCombinedSessionState
        const SHIFT: u64 = 1 << 17; // kCGEventFlagMaskShift
        // SAFETY: takes a constant and gives back the modifier bits; needs no permission and keeps nothing
        if unsafe { CGEventSourceFlagsState(SESSION) } & SHIFT != 0 {
            return true;
        }
    }
    win.is_key_down(Key::LeftShift) || win.is_key_down(Key::RightShift)
}

/// The mouse in the window, clamped to it. Not minifb's MouseMode::Clamp: in 0.28 it panics on a
/// window of no size (minimized: `width - 1` is negative, and f32::clamp asserts min <= max).
fn mouse_pos(win: &Window) -> Option<(f32, f32)> {
    let (w, h) = win.get_size();
    let (w, h) = ((w as f32 - 1.0).max(0.0), (h as f32 - 1.0).max(0.0));
    win.get_mouse_pos(MouseMode::Pass).map(|(x, y)| (x.clamp(0.0, w), y.clamp(0.0, h)))
}

/// The SMK-37's window: its panel (panel_smk.rs), the mouse on its keys (velocity: how far down
/// a key is hit), pads, faders, wheels and knobs; the computer keyboard as on the page.
fn window_smk(o: &Opts, tx: &mpsc::Sender<Action>, lcd: &Mutex<Vec<u16>>, leds: &Mutex<[f32; 41]>, pads: &Mutex<[u32; 16]>, status: &Mutex<String>) {
    use fm1_soc::smk::{ANALOG_MOD, ANALOG_PITCH, MOD_REST, PITCH_REST};
    use panel_smk::Ctl as S;
    let (w, h) = (panel_smk::W, panel_smk::H);
    let mut win = match Window::new(&format!("SMK-37 · {} (emulated)", o.name), w, h, WindowOptions { resize: true, ..WindowOptions::default() }) {
        Ok(w) => w,
        Err(e) => return eprintln!("window: {e}"),
    };
    win.set_target_fps(60);
    let base = panel_smk::base();
    let mut buf = vec![0u32; w * h];
    let mut drawn = panel::Drawn::default();
    let mut fb = Vec::new();
    let btn0 = fm1_soc::smk::BTN0;
    let (mut down, mut enc_clicks, mut turning) = ([false; 64], [0i32; 8], [0u32; 8]);
    let mut analog = [0u16; 23];
    analog[ANALOG_PITCH as usize] = PITCH_REST;
    analog[ANALOG_MOD as usize] = MOD_REST;
    let set_analog = |analog: &mut [u16; 23], i: usize, v: u16| {
        if analog[i] != v {
            analog[i] = v;
            let _ = tx.send(Action::Adc { ch: i as u8, value: v });
        }
    };
    let turn = |i: usize, clicks: i32, enc_clicks: &mut [i32; 8], turning: &mut [u32; 8]| {
        enc_clicks[i] += clicks;
        turning[i] = 10;
        let _ = tx.send(Action::Enc { enc: i as u8, clicks });
    };
    // 0 (softest) .. 1 (hardest) -> 80 ms .. 2 ms between a key's two contacts
    let vel = |f: f32| Action::Vel { us: (80_000f32.ln() + (2_000f32.ln() - 80_000f32.ln()) * f.clamp(0.0, 1.0)).exp() as u32 };
    let (mut grab, mut was_pressed, mut last_y, mut drag_acc, mut scroll_acc) = (None, false, 0f32, 0f32, [0f32; 8]);
    let mut last_title = Instant::now();
    let mut space_rec = false;
    eprintln!("SMK-37: click the keys (lower = harder), pads, buttons; drag faders, wheels, knobs; Shift + click leaves a key or button held, a click on it or Esc lets it go. A..' C4..F5, Z/X OCTAVE, Space SEQ PLAY, Shift+Space SEQ REC, 1..8 pads, arrows K1/K2; Esc quits");
    let mut stuck = Stuck::<64>::new();
    while win.is_open() && !stuck.esc(win.is_key_down(Key::Escape)) {
        let pressed = win.get_mouse_down(MouseButton::Left);
        if let Some((mx, my)) = mouse_pos(&win) {
            // (the window may be resized: back to panel coordinates)
            let (ww, wh) = win.get_size();
            let (mx, my) = (mx * w as f32 / ww.max(1) as f32, my * h as f32 / wh.max(1) as f32);
            if pressed && !was_pressed {
                grab = panel_smk::hit(mx, my);
                last_y = my;
                drag_acc = 0.0;
                if let Some(S::Key(id, _) | S::Btn(id)) = grab {
                    if !stuck.press(id, shift_down(&win)) {
                        grab = None;
                    }
                }
                match grab {
                    Some(S::Key(_, f)) => { let _ = tx.send(vel(f)); }
                    Some(S::Pad(p)) => set_analog(&mut analog, p, 700),
                    _ => {}
                }
            }
            if pressed {
                match grab {
                    Some(S::Key(k, _)) => {
                        if let Some(S::Key(k2, f)) = panel_smk::hit(mx, my) {
                            if k2 != k && !stuck.stays {
                                let _ = tx.send(vel(f));
                                grab = Some(S::Key(k2, f));
                            }
                        }
                    }
                    Some(S::Enc(i)) => {
                        drag_acc += last_y - my;
                        while drag_acc >= DRAG_PER_CLICK { drag_acc -= DRAG_PER_CLICK; turn(i, 1, &mut enc_clicks, &mut turning); }
                        while drag_acc <= -DRAG_PER_CLICK { drag_acc += DRAG_PER_CLICK; turn(i, -1, &mut enc_clicks, &mut turning); }
                    }
                    Some(S::Fader(f)) => set_analog(&mut analog, 16 + f, panel_smk::fader_value(f, my)),
                    Some(S::Pitch) => set_analog(&mut analog, ANALOG_PITCH as usize, panel_smk::wheel_value(true, my)),
                    Some(S::Mod) => set_analog(&mut analog, ANALOG_MOD as usize, panel_smk::wheel_value(false, my)),
                    _ => {}
                }
                last_y = my;
            }
            if let Some((_, dy)) = win.get_scroll_wheel() {
                if let Some(S::Enc(i)) = panel_smk::hit(mx, my) {
                    scroll_acc[i] += dy;
                    while scroll_acc[i] >= 1.0 { scroll_acc[i] -= 1.0; turn(i, 1, &mut enc_clicks, &mut turning); }
                    while scroll_acc[i] <= -1.0 { scroll_acc[i] += 1.0; turn(i, -1, &mut enc_clicks, &mut turning); }
                }
            }
        }
        if !pressed {
            match grab {
                Some(S::Pad(p)) => set_analog(&mut analog, p, 0),
                Some(S::Pitch) => set_analog(&mut analog, ANALOG_PITCH as usize, PITCH_REST),
                _ => {}
            }
            grab = None;
        }
        was_pressed = pressed;

        // held keys and buttons: the computer keyboard (as on the page) and the mouse
        let mut want = stuck.held;
        let mut pad_keys = [false; 8];
        // Space is REC when Shift was held as it went down, until it comes up (Shift let go first or not)
        if win.is_key_pressed(Key::Space, KeyRepeat::No) {
            space_rec = shift_down(&win);
        }
        let shift = space_rec;
        for k in win.get_keys() {
            if let Some(id) = piano(k) {
                want[(id - 21 + 12) as usize] = true; // (piano() gives the FM-1's ids, C4 = 21)
            }
            let b = match k { Key::Z => Some(4), Key::X => Some(5), Key::Space if shift => Some(17), Key::Space => Some(16), _ => None };
            if let Some(b) = b {
                want[(btn0 + b) as usize] = true;
            }
            let pad = [Key::Key1, Key::Key2, Key::Key3, Key::Key4, Key::Key5, Key::Key6, Key::Key7, Key::Key8].iter().position(|&p| p == k);
            if let Some(p) = pad {
                pad_keys[p] = true;
            }
        }
        for (p, &on) in pad_keys.iter().enumerate() {
            if grab != Some(S::Pad(p)) {
                set_analog(&mut analog, p, if on { 700 } else { 0 });
            }
        }
        match grab {
            Some(S::Key(id, _)) | Some(S::Btn(id)) => want[id as usize] = true,
            _ => {}
        }
        for id in 0..55 {
            if want[id] != down[id] {
                if want[id] && id < 37 && !matches!(grab, Some(S::Key(k, _)) if k as usize == id) {
                    let _ = tx.send(vel(0.75));
                }
                down[id] = want[id];
                let _ = tx.send(Action::Key { id: id as u8, down: want[id] });
            }
        }
        for k in win.get_keys_pressed(KeyRepeat::Yes) {
            match k {
                Key::Left => turn(0, -1, &mut enc_clicks, &mut turning),
                Key::Right => turn(0, 1, &mut enc_clicks, &mut turning),
                Key::Down => turn(1, -1, &mut enc_clicks, &mut turning),
                Key::Up => turn(1, 1, &mut enc_clicks, &mut turning),
                Key::Comma => turn(2, -1, &mut enc_clicks, &mut turning),
                Key::Period => turn(2, 1, &mut enc_clicks, &mut turning),
                _ => {}
            }
        }
        for t in turning.iter_mut() {
            *t = t.saturating_sub(1);
        }
        {
            fb.clone_from(&lcd.lock().unwrap());
            let l = *leds.lock().unwrap();
            let pc = *pads.lock().unwrap();
            let st = panel_smk::State {
                lcd: &fb,
                enc_clicks: &enc_clicks,
                turning: &turning,
                down: &down,
                leds: &std::array::from_fn(|k| l[k]),
                pads: &pc,
                pad_force: &std::array::from_fn(|p| analog[p]),
                faders: &std::array::from_fn(|f| analog[16 + f]),
                pitch: analog[ANALOG_PITCH as usize],
                modw: analog[ANALOG_MOD as usize],
            };
            if st.changed(&mut drawn, ()) {
                panel_smk::draw(&mut buf, &base, &st);
            }
        }
        if win.update_with_buffer(&buf, w, h).is_err() {
            break;
        }
        if last_title.elapsed() >= Duration::from_millis(500) {
            win.set_title(&format!("SMK-37 · {} — {}", o.name, status.lock().unwrap()));
            last_title = Instant::now();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AudioTarget;
    use std::time::{Duration, Instant};

    /// The target over a run: `needs` ms keep the device fed; each look is a second apart.
    fn run(t: &mut AudioTarget, t0: Instant, from_s: u64, to_s: u64, needs: f64) -> Vec<f64> {
        let mut seen = Vec::new();
        for s in from_s..to_s {
            t.update(t.ms < needs, t0 + Duration::from_secs(s));
            seen.push(t.ms);
        }
        seen
    }

    #[test]
    fn shift_click_leaves_held_until_a_click_or_esc() {
        let mut s = Stuck::<41>::new();
        // a plain click presses and leaves nothing
        assert!(s.press(20, false) && !s.stays && !s.held.contains(&true));
        // two with Shift: both held, each press staying on its key
        assert!(s.press(20, true) && s.stays);
        assert!(s.press(3, true) && s.stays);
        // a plain click on another presses that one, and the two stay
        assert!(s.press(22, false) && !s.stays);
        assert!(s.held[20] && s.held[3] && !s.held[22]);
        // a click on a held one lets it go and presses nothing, with Shift or without
        assert!(!s.press(20, false) && !s.held[20]);
        assert!(!s.press(3, true) && !s.held[3] && !s.stays);
    }

    #[test]
    fn esc_lets_go_first_and_quits_when_nothing_is_held() {
        let mut s = Stuck::<41>::new();
        s.press(20, true);
        assert!(!s.esc(false));
        assert!(!s.esc(true) && !s.held.contains(&true)); // lets go
        assert!(!s.esc(true)); // still down, frames later: does not quit
        assert!(!s.esc(false));
        assert!(s.esc(true)); // pressed again: quits
        assert!(Stuck::<41>::new().esc(true));
    }

    #[test]
    fn the_target_settles_where_the_device_is_fed_and_stays() {
        let t0 = Instant::now();
        let mut t = AudioTarget::new(12.0, t0);
        // a device that needs 20 ms (WASAPI shared: a 10 ms period and jitter)
        let first = run(&mut t, t0, 0, 120, 20.0);
        let settled = t.ms;
        assert!((20.0..=24.0).contains(&settled), "settled at {settled}: {first:?}");
        // then an hour: no more underruns, no more probing below what it needs
        let later = run(&mut t, t0, 120, 3720, 20.0);
        assert!(later.iter().all(|&ms| ms >= 20.0), "went under 20: {:?}", later.iter().cloned().fold(f64::MAX, f64::min));
        assert_eq!(later.last(), later.first(), "it still moves: {:?}", &later[..40]);
    }

    #[test]
    fn a_burst_at_the_start_comes_back_down_in_minutes() {
        let t0 = Instant::now();
        let mut t = AudioTarget::new(12.0, t0);
        // the JIT's warm-up: underruns all the way up to the cap
        for s in 0..20 {
            t.update(true, t0 + Duration::from_secs(s));
        }
        assert_eq!(t.ms, 80.0);
        // then a device that is fine at 12 ms
        let mut s = 20;
        while t.ms > 12.0 {
            s += 1;
            t.update(false, t0 + Duration::from_secs(s));
            assert!(s < 20 + 180, "still at {} ms after {} s", t.ms, s - 20);
        }
    }

    #[test]
    fn a_high_latency_stays_where_it_was_set() {
        let t0 = Instant::now();
        let mut t = AudioTarget::new(200.0, t0);
        t.update(true, t0 + Duration::from_secs(1));
        assert_eq!(t.ms, 200.0);
    }

    #[test]
    fn f4_carries_over_how_it_runs_not_the_firmware() {
        let a: Vec<String> = ["--fwsc", "a.fwsc", "--flash", "a.bin", "--mhz", "320", "--syx", "b.syx", "--usb",
                              "--midi", "MPK", "--entry", "0x02000120", "--midi-ch", "2", "--latency", "20", "--flash-chip", "uc25hq80"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(super::carried_over(&a), ["--mhz", "320", "--usb", "--midi", "MPK", "--midi-ch", "2", "--latency", "20",
                                              "--flash-chip", "uc25hq80"]);
    }
    use super::*;

    #[test]
    fn usb_roles_are_exclusive_in_either_order() {
        for a in [
            vec!["--usb", "--usb-mode", "host"],
            vec!["--usb-mode", "host", "--usb"],
            vec!["--usb-mode", "device", "--usb-mode", "host"],
            vec!["--usb-mode", "host", "--usb-mode", "device"],
            vec!["--disk", "x.img"],
        ] {
            assert!(check_opts(&parse_args(args(&a)).unwrap()).is_err(), "{a:?}");
        }
        for a in [vec!["--usb"], vec!["--usb-mode", "device"],
                  vec!["--usb-mode", "host"],
                  vec!["--usb-mode", "host", "--disk", "x.img"]] {
            assert!(check_opts(&parse_args(args(&a)).unwrap()).is_ok(), "{a:?}");
        }
        for a in [vec!["--usb-mode", "bad"], vec!["--usb-mode"]] {
            assert!(parse_args(args(&a)).is_none());
        }
    }

    #[test]
    fn disk_image_is_exclusive_bounded_and_persistent() {
        let dir = std::env::temp_dir().join("fm1_disk_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("test.img");
        std::fs::write(&path, vec![0u8; 2048]).unwrap();
        let mut img = DiskImage::open(path.to_str().unwrap()).unwrap();
        assert_eq!(fm1_soc::usb::SectorStorage::sectors(&img), 4);
        let pattern: [u8; 512] = std::array::from_fn(|i| (i * 7) as u8);
        fm1_soc::usb::SectorStorage::write_sector(&mut img, 1, &pattern).unwrap();
        let mut buf = [0u8; 512];
        fm1_soc::usb::SectorStorage::read_sector(&mut img, 1, &mut buf).unwrap();
        assert_eq!(buf, pattern);
        drop(img);
        let mut img2 = DiskImage::open(path.to_str().unwrap()).unwrap();
        fm1_soc::usb::SectorStorage::read_sector(&mut img2, 1, &mut buf).unwrap();
        assert_eq!(buf, pattern, "data must persist after reopen");
        drop(img2);
        assert!(DiskImage::open(dir.join("nonexistent.img").to_str().unwrap()).is_err());
        std::fs::write(dir.join("odd.img"), vec![0u8; 513]).unwrap();
        assert!(DiskImage::open(dir.join("odd.img").to_str().unwrap()).is_err());
        std::fs::write(dir.join("empty.img"), b"").unwrap();
        assert!(DiskImage::open(dir.join("empty.img").to_str().unwrap()).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rgb565_expands_to_the_full_range() {
        assert_eq!(rgb565_to_rgb888(0x0000), [0, 0, 0]);
        assert_eq!(rgb565_to_rgb888(0xffff), [255, 255, 255]);
        assert_eq!(rgb565_to_rgb888(0xf800), [255, 0, 0]);
        assert_eq!(rgb565_to_rgb888(0x07e0), [0, 255, 0]);
        assert_eq!(rgb565_to_rgb888(0x001f), [0, 0, 255]);
        assert_eq!(rgb565_to_rgb888(0x8410), [132, 130, 132]);
    }

    #[test]
    fn ppm_is_a_p6_header_then_the_bytes() {
        let p = ppm(2, 1, &[1, 2, 3, 4, 5, 6]);
        assert_eq!(&p[..11], b"P6\n2 1\n255\n");
        assert_eq!(&p[11..], &[1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn lcd_ppm_is_240_by_240_rgb() {
        let mut fb = vec![0u16; 240 * 240];
        fb[0] = 0xf800;
        let p = lcd_ppm(&fb);
        assert_eq!(p.len(), "P6\n240 240\n255\n".len() + 240 * 240 * 3);
        assert_eq!(&p[15..18], &[255, 0, 0]);
    }

    #[test]
    fn panel_ppm_unpacks_0xrrggbb() {
        let p = panel_ppm(&[0x112233, 0xaabbcc], 2, 1);
        assert_eq!(&p[11..], &[0x11, 0x22, 0x33, 0xaa, 0xbb, 0xcc]);
    }

    #[test]
    fn leading_silence_is_the_frames_before_the_dma_started() {
        assert_eq!(leading_silence(7628, 7000 * 2), 628);
        assert_eq!(leading_silence(1000, 0), 1000);
        assert_eq!(leading_silence(1000, 1000 * 2), 0);
    }

    #[test]
    fn leading_silence_never_underflows() {
        assert_eq!(leading_silence(1000, 1200 * 2), 0);
    }

    fn args(a: &[&str]) -> Vec<String> {
        std::iter::once("fm1-live").chain(a.iter().copied()).map(String::from).collect()
    }

    #[test]
    fn record_needs_shot() {
        let o = parse_args(args(&["--record", "frames"])).unwrap();
        assert!(check_opts(&o).is_err());
        let o = parse_args(args(&["--record", "frames", "--bench", "100"])).unwrap();
        assert!(check_opts(&o).is_err());
        let o = parse_args(args(&["--record", "-", "--shot", "100"])).unwrap();
        assert!(check_opts(&o).is_ok());
    }

    #[test]
    fn the_remote_listens_on_this_computer_unless_told_and_its_options_need_it() {
        let o = parse_args(args(&["--remote", "8137"])).unwrap();
        assert_eq!((o.remote, o.host, o.headless), (Some(8137), None, false));
        assert!(check_opts(&o).is_ok());
        let o = parse_args(args(&["--remote", "0", "--host", "0.0.0.0", "--headless"])).unwrap();
        assert_eq!((o.remote, o.host, o.headless), (Some(0), Some("0.0.0.0".parse().unwrap()), true));
        assert!(check_opts(&o).is_ok());
        assert_eq!(parse_args(args(&["--remote", "1", "--host", "localhost"])).unwrap().host, Some("127.0.0.1".parse().unwrap()));
        assert_eq!(parse_args(args(&["--remote", "1", "--host", "::1"])).unwrap().host, Some("::1".parse().unwrap()));
        // an address, not a name; a port that is one
        assert!(parse_args(args(&["--remote", "1", "--host", "example.com"])).is_none());
        assert!(parse_args(args(&["--remote", "70000"])).is_none());
        assert!(parse_args(args(&["--remote"])).is_none());
        // --host and --headless are the remote's; the remote is the live run's
        assert!(check_opts(&parse_args(args(&["--host", "0.0.0.0"])).unwrap()).is_err());
        assert!(check_opts(&parse_args(args(&["--headless"])).unwrap()).is_err());
        assert!(check_opts(&parse_args(args(&["--remote", "1", "--shot", "100"])).unwrap()).is_err());
        assert!(check_opts(&parse_args(args(&["--remote", "1", "--bench", "100"])).unwrap()).is_err());
    }

    #[test]
    fn fw_says_why_it_finds_no_firmware() {
        let cat = || vec![("felucca".to_string(), "Felucca".to_string(), "0.7".to_string(), "reference/firmwares/felucca.fwsc".to_string())];
        assert_eq!(catalog_pick(cat(), "felucca"), Ok(("Felucca 0.7".into(), "reference/firmwares/felucca.fwsc".into())));
        let unknown = catalog_pick(cat(), "feluca").unwrap_err();
        assert!(unknown.contains("no firmware \"feluca\"") && unknown.contains("--fw list"), "{unknown}");
        // outside a checkout (web/firmwares.json is not there): nothing to pick from, whatever is asked for
        for want in ["felucca", "list"] {
            let none = catalog_pick(Vec::new(), want).unwrap_err();
            assert!(none.contains("web/firmwares.json") && none.contains("--fwsc FILE"), "{none}");
        }
    }

    #[test]
    fn a_firmware_that_does_not_load_is_named_by_its_own_file() {
        let dir = std::env::temp_dir().join(format!("fm1-live-load-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (there, gone) = (dir.join("there.fwsc"), dir.join("gone.fwsc"));
        std::fs::write(&there, [0u8; 16]).unwrap();
        let (there, gone, bank) = (there.to_string_lossy().into_owned(), gone.to_string_lossy().into_owned(), dir.join("gone.syx").to_string_lossy().into_owned());
        let said = |a: &[&str]| {
            let o = parse_args(args(a)).unwrap();
            let e = Machine::new(&o).err().expect("nothing to boot");
            load_error(&o, &e)
        };
        // a package that is not there: its own name, not the default --bin image's
        let s = said(&["--fwsc", &gone]);
        assert!(s.starts_with(&format!("cannot read {gone}: ")), "{s}");
        // a package that is there and is none says so itself, once; its bank that is not there is the file named
        let s = said(&["--fwsc", &there]);
        assert!(s.starts_with(&format!("{there}: ")) && !s.contains("cannot read"), "{s}");
        let s = said(&["--fwsc", &there, "--syx", &bank]);
        assert!(s.starts_with(&format!("cannot read {bank}: ")), "{s}");
        // and with no package the image is
        let s = said(&["--bin", &gone]);
        assert!(s.starts_with(&format!("cannot read {gone}: ")), "{s}");
        // a file that opens and does not read (a folder) is the one named, not the firmware before it
        let folder = dir.to_string_lossy().into_owned();
        let s = said(&["--fwsc", &there, "--syx", &folder]);
        assert!(s.starts_with(&format!("cannot read {folder}: ")), "{s}");
        let s = said(&["--bin", &there, "--flash", &folder]);
        assert!(s.starts_with(&format!("cannot read {folder}: ")), "{s}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn seed_needs_flaky_core1() {
        let o = parse_args(args(&["--seed", "3", "--shot", "100"])).unwrap();
        assert!(check_opts(&o).is_err());
        let o = parse_args(args(&["--seed", "3", "--flaky-core1", "0.1", "--shot", "100"])).unwrap();
        assert!(check_opts(&o).is_ok());
    }

    /// Needs reference/firmwares/felucca.fwsc (tools/fetch_firmwares.mjs); skipped without it.
    #[test]
    fn a_shot_records_the_key_it_plays_and_the_audio_starts_after_boot() {
        let fwsc = concat!(env!("CARGO_MANIFEST_DIR"), "/../../reference/firmwares/felucca.fwsc");
        if !std::path::Path::new(fwsc).exists() {
            return eprintln!("no {fwsc}: skipped");
        }
        let o = parse_args(args(&["--fwsc", fwsc, "--shot", "2000"])).unwrap();
        let mut m = Machine::new(&o).unwrap();
        let at = m.soc.periph.cycle_of_ms(1500);
        m.soc.periph.script.push_back((at, Action::Key { id: 21, down: true }));
        let dir = std::env::temp_dir().join(format!("fm1-live-test-{}", std::process::id()));
        let theme = panel::Theme::by_name("default");
        let mut rec = Recorder::new(&dir.to_string_lossy(), false, m.soc.board, theme).unwrap();
        while m.soc.periph.ms() < 1600 {
            if m.soc.periph.ms() >= rec.next_ms {
                record_frame(&mut m, &mut rec, theme);
            }
            m.run(100_000).unwrap();
        }
        assert!(m.soc.periph.keys_down[21], "the scripted key is down");
        assert!(!m.soc.periph.audio.is_empty(), "the firmware streams audio");
        let pad = leading_silence(m.soc.periph.audio_frames_so_far(), m.soc.periph.audio.len());
        let pad_ms = pad * 1000 / 44_100;
        assert!((50..500).contains(&pad_ms), "the DMA started {pad_ms} ms after boot");
        assert_eq!(rec.frame, 100, "a frame every 16 ms over 1600 ms");
        assert!(dir.join("000099.ppm").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Needs reference/firmwares/felucca.fwsc; skipped without it.
    #[test]
    fn the_last_40_ms_of_a_shot_have_frames_too() {
        let fwsc = concat!(env!("CARGO_MANIFEST_DIR"), "/../../reference/firmwares/felucca.fwsc");
        if !std::path::Path::new(fwsc).exists() {
            return eprintln!("no {fwsc}: skipped");
        }
        let o = parse_args(args(&["--fwsc", fwsc, "--shot", "2000"])).unwrap();
        let mut m = Machine::new(&o).unwrap();
        let dir = std::env::temp_dir().join(format!("fm1-live-tail-{}", std::process::id()));
        let theme = panel::Theme::by_name("default");
        let mut rec = Recorder::new(&dir.to_string_lossy(), false, m.soc.board, theme).unwrap();
        // shot()'s main loop stops 40 ms short; its tail runs the rest an instruction at a time
        while m.soc.periph.ms() + 40 < 2000 {
            if m.soc.periph.ms() >= rec.next_ms {
                record_frame(&mut m, &mut rec, theme);
            }
            m.run(100_000).unwrap();
        }
        let before = rec.frame;
        run_tail(&mut m, 2000, Some(&mut rec), theme).unwrap();
        assert_eq!(rec.frame, 125, "frames every 16 ms up to 1984 ms ({before} before the tail)");
        assert!(dir.join("000124.ppm").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
