//! The FM-1 emulator as an instrument plugin. One CLAP plugin written with nih-plug (its VST3
//! bindings left out: they are GPL); clap-wrapper makes the AU and the VST3 of it
//! (crates/fm1-plugin/wrap).
//!
//! The firmware is a `.fwsc` package the user loads in the plugin's window: its bytes are saved
//! with the host's project, and so is every flash sector the firmware writes (its patches), so a
//! project reopens with the same firmware and sounds. The host's MIDI goes to the MIDI IN jack
//! (channel messages optionally moved to one channel: M-VAVE's own firmware listens on 2), and
//! the machine's 44.1 kHz output is resampled to the host's rate.

use nih_plug::midi::MidiResult;
use nih_plug::prelude::*;
use nih_plug_egui::EguiState;
use serde::{Deserialize, Serialize};
use std::sync::{mpsc, Arc, Mutex};

mod clock;
mod editor;
pub mod engine;
pub mod savefile;
#[path = "../../fm1-live/src/wav.rs"]
pub mod wav;
pub mod map;
#[path = "../../fm1-live/src/labels.rs"]
mod labels;
#[path = "../../fm1-live/src/panel.rs"]
#[allow(dead_code)]
mod panel;
#[path = "../../fm1-live/src/panel_smk.rs"]
#[allow(dead_code)]
mod panel_smk;

use engine::{Cmd, Midi, Shared, View, RATE};

/// The firmware package, saved with the project.
#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Firmware {
    pub name: String,
    #[serde(with = "b64")]
    pub pkg: Arc<Vec<u8>>,
}

/// A flash sector the firmware wrote, saved with the project.
#[derive(Clone, Serialize, Deserialize)]
pub struct Sector {
    pub at: u32,
    #[serde(with = "b64")]
    pub data: Arc<Vec<u8>>,
}

/// The recorder: the file being written and its frames, and what last happened (for the status bar).
#[derive(Default)]
pub struct RecView {
    pub file: Option<(std::path::PathBuf, u64)>,
    pub msg: Option<String>,
}

#[derive(Params)]
pub struct Fm1Params {
    #[persist = "editor-state"]
    editor_state: Arc<EguiState>,
    #[persist = "firmware"]
    pub firmware: Mutex<Firmware>,
    #[persist = "flash"]
    pub flash: Mutex<Vec<Sector>>,
    /// Counts the times `flash` changed (not saved): the window turns it into `flash_rev`.
    pub flash_changes: std::sync::atomic::AtomicU32,
    /// The recorder, as the machine's thread reports it to the window (not saved).
    pub rec: Mutex<RecView>,
    /// The MIDI controller profile (crates/fm1-map), with what was learned in it.
    #[persist = "controller"]
    pub controller: Mutex<map::Controller>,
    /// What the machine's thread tells the window about the controller (not saved).
    pub map: Mutex<map::MapView>,
    /// Why the firmware loaded does not run, as the machine's thread tells the window (not saved):
    /// it did not boot, or it halted.
    pub halt: Mutex<Option<String>>,

    /// The MASTER pot.
    #[id = "master"]
    pub master: FloatParam,
    /// 0: channel messages as the host sends them; 1..16: moved to that channel.
    #[id = "channel"]
    pub channel: IntParam,
    /// The emulated CPU's clock. Changing it reboots the firmware (its flash is kept).
    #[id = "clock"]
    pub clock: EnumParam<Clock>,
    /// How far ahead of the host the machine runs beyond one host block: the delay a played
    /// note hears. Changing it changes the latency the plugin reports.
    #[id = "lead"]
    pub lead: EnumParam<Lead>,
    /// Whether the host's tempo and transport go to the machine as MIDI clock, start and stop.
    #[id = "hostsync"]
    pub host_sync: BoolParam,
    /// Moves whenever the firmware writes its flash (its settings), so a host that only asks a
    /// plugin for its state when a parameter changed (StageRig's autosave and sound change) asks
    /// for it. Hidden; only the open window can move it, since a plugin has no other way to tell
    /// the host a parameter changed.
    #[id = "flashrev"]
    pub flash_rev: IntParam,
}

/// The emulated clock. The emulator runs one instruction a cycle at the chip's nominal 240 MHz,
/// while the AC791N runs some instructions in dual-issue pairs, so a firmware that runs out of
/// time can be given more. A firmware that idles in loops the emulator cannot skip costs host
/// CPU in proportion to the clock, so a lower one lets a heavy firmware keep up on a slower
/// computer (CS-1 and FM-106 run about 1.3x as fast at 160 MHz as at 240, 1.5x at 120), as long
/// as the firmware still has the time it needs.
///
/// v0.2.0 saved the clock as its variant's index, so 240, 320 and 400 keep theirs (0, 1, 2) and
/// the lower clocks come after them; each now saves its id. [`Clock::ALL`] is the menu's order.
#[derive(Enum, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Clock {
    #[id = "240"]
    #[name = "240 MHz"]
    Mhz240,
    #[id = "320"]
    #[name = "320 MHz"]
    Mhz320,
    #[id = "400"]
    #[name = "400 MHz"]
    Mhz400,
    #[id = "120"]
    #[name = "120 MHz"]
    Mhz120,
    #[id = "160"]
    #[name = "160 MHz"]
    Mhz160,
}

impl Clock {
    pub const ALL: [Clock; 5] = [Clock::Mhz120, Clock::Mhz160, Clock::Mhz240, Clock::Mhz320, Clock::Mhz400];

    pub fn mhz(self) -> u64 {
        match self {
            Clock::Mhz120 => 120,
            Clock::Mhz160 => 160,
            Clock::Mhz240 => 240,
            Clock::Mhz320 => 320,
            Clock::Mhz400 => 400,
        }
    }

    pub fn name(self) -> String {
        format!("{} MHz", self.mhz())
    }
}

/// The machine's lead over the host beyond one host block: room for a DMA half buffer (half the
/// firmwares hand out 256 or 512 frames at once) and for the emulation's uneven pace. A note
/// played live waits this long, plus the host's own buffers, before it sounds; the host makes up
/// the reported latency only for notes it places itself. 1024 frames is the lead the plugin had
/// through 0.4.0; a shorter one shows as "frames late" in the status bar when the emulation
/// falls behind for longer than it. The machine's thread reads it every round; the plugin
/// reports the new latency from `process`, which an AU host does not take while it runs (see
/// the README). Each saves its frames as its id; [`Lead::ALL`] is the menu's order.
#[derive(Enum, Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lead {
    #[id = "1024"]
    Safe,
    #[id = "512"]
    Low,
    #[id = "256"]
    Lowest,
}

impl Lead {
    pub const ALL: [Lead; 3] = [Lead::Lowest, Lead::Low, Lead::Safe];

    pub fn frames(self) -> usize {
        match self {
            Lead::Safe => 1024,
            Lead::Low => 512,
            Lead::Lowest => 256,
        }
    }

    pub fn name(self) -> String {
        format!("{} ms", (self.frames() as f64 / 44.1).round())
    }
}

impl Default for Fm1Params {
    fn default() -> Self {
        Self {
            editor_state: EguiState::from_size(960, 660),
            firmware: Mutex::new(Firmware::default()),
            flash: Mutex::new(Vec::new()),
            flash_changes: Default::default(),
            rec: Mutex::new(RecView::default()),
            controller: Mutex::new(map::Controller::default()),
            map: Mutex::new(map::MapView::default()),
            halt: Mutex::new(None),
            master: FloatParam::new("Master", 900.0 / 1023.0, FloatRange::Linear { min: 0.0, max: 1.0 })
                .with_unit(" %")
                .with_value_to_string(formatters::v2s_f32_percentage(0))
                .with_string_to_value(formatters::s2v_f32_percentage()),
            channel: IntParam::new("MIDI channel", 0, IntRange::Linear { min: 0, max: 16 })
                .with_value_to_string(Arc::new(|v| if v == 0 { "as sent".into() } else { v.to_string() })),
            clock: EnumParam::new("CPU clock", Clock::Mhz240).non_automatable(),
            lead: EnumParam::new("Lead", Lead::Safe).non_automatable(),
            host_sync: BoolParam::new("Host sync", true).non_automatable(),
            flash_rev: IntParam::new("Settings revision", 0, IntRange::Linear { min: 0, max: 255 })
                .hide()
                .hide_in_generic_ui()
                .non_automatable(),
        }
    }
}

/// What the plugin's three threads share: the machine's thread runs the firmware, the editor
/// asks it for things, the audio thread takes its frames.
pub struct Link {
    pub shared: Arc<Shared>,
    pub cmds: mpsc::Sender<Cmd>,
}

impl Link {
    /// The project's state to the machine: the firmware and its saved flash in the parameters, which
    /// the machine's thread reads when it gets to this (`Cmd::Init`) and boots unless that is what it
    /// runs: the host initializes again for a new sample rate, and also after loading a state, which
    /// may be the same firmware with other sectors (a preset, an undo).
    pub fn boot(&self) {
        let _ = self.cmds.send(Cmd::Init);
    }
}

pub struct Fm1 {
    params: Arc<Fm1Params>,
    link: Option<Arc<Link>>,
    thread: Option<std::thread::JoinHandle<()>>,
    midi: Option<rtrb::Producer<Midi>>,
    audio: Option<rtrb::Consumer<[f32; 2]>>,
    /// machine frames per host sample
    ratio: f64,
    /// how far ahead of the host the machine runs, in its frames: a host block and the lead chosen
    lead: usize,
    block: usize,
    lead_of: Lead,
    /// frames taken from the ring, and the resampler between the last two
    taken: u64,
    frac: f64,
    cur: [f32; 2],
    next: [f32; 2],
    /// MIDI clock from the host's transport
    clock: clock::Clock,
    /// the button lights as last sent to the host, and the samples since they were all sent
    lights: [u32; 14],
    lights_age: usize,
}

impl Default for Fm1 {
    fn default() -> Self {
        Self {
            params: Arc::new(Fm1Params::default()),
            link: None,
            thread: None,
            midi: None,
            audio: None,
            ratio: 1.0,
            lead: 2048,
            block: 1024,
            lead_of: Lead::Safe,
            taken: 0,
            frac: 0.0,
            cur: [0.0; 2],
            next: [0.0; 2],
            clock: clock::Clock::default(),
            lights: [0; 14],
            lights_age: 0,
        }
    }
}

impl Fm1 {
    /// The machine's thread, once per plugin instance (hosts make instances only to scan them).
    fn start(&mut self) -> Arc<Link> {
        if let Some(l) = &self.link {
            return l.clone();
        }
        let shared = Arc::new(Shared {
            view: Mutex::new(View {
                lcd: vec![0; 240 * 240],
                leds: [0.0; 41],
                pads: [0; 16],
                board: fm1_soc::Board::Fm1,
                booted: false,
                halted: false,
                speed: 0.0,
                starved: 0,
                late: 0,
            }),
            quit: Default::default(),
            lights: Default::default(),
        });
        let (tx, rx) = mpsc::channel();
        let (midi_tx, midi_rx) = rtrb::RingBuffer::new(4096);
        let (audio_tx, audio_rx) = rtrb::RingBuffer::new(16384);
        let (sh, params) = (shared.clone(), self.params.clone());
        self.thread = Some(
            std::thread::Builder::new()
                .name("fm1-machine".into())
                .spawn(move || engine::run(sh, params, rx, midi_rx, audio_tx))
                .expect("the machine's thread"),
        );
        self.midi = Some(midi_tx);
        self.audio = Some(audio_rx);
        let link = Arc::new(Link { shared, cmds: tx });
        self.link = Some(link.clone());
        link
    }
}

impl Drop for Fm1 {
    fn drop(&mut self) {
        if let Some(l) = &self.link {
            l.shared.quit.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// The length of a channel message from its status byte (0: not one).
fn midi_len(status: u8) -> u8 {
    match status & 0xf0 {
        0x80 | 0x90 | 0xa0 | 0xb0 | 0xe0 => 3,
        0xc0 | 0xd0 => 2,
        _ => 0,
    }
}

/// A button's light (`engine::light_word`) as the event that shows it, lit or (`off`) out.
fn light_event(word: u32, off: bool) -> NoteEvent<()> {
    let (status, note, value) = ((word >> 16) as u8, (word >> 8) as u8, word as u8);
    let (timing, voice_id, channel) = (0, None, status & 0x0f);
    let value = if off { 0.0 } else { value as f32 / 127.0 };
    match status & 0xf0 {
        0xb0 => NoteEvent::MidiCC { timing, channel, cc: note, value },
        _ if off => NoteEvent::NoteOff { timing, voice_id, channel, note, velocity: 0.0 },
        _ => NoteEvent::NoteOn { timing, voice_id, channel, note, velocity: value },
    }
}

impl Plugin for Fm1 {
    const NAME: &'static str = "FM-1";
    const VENDOR: &'static str = "fm1-emu";
    const URL: &'static str = "https://github.com/joakimeriksson/fm1-emu";
    const EMAIL: &'static str = "";
    const VERSION: &'static str = env!("CARGO_PKG_VERSION");

    const AUDIO_IO_LAYOUTS: &'static [AudioIOLayout] = &[AudioIOLayout {
        main_input_channels: None,
        main_output_channels: NonZeroU32::new(2),
        ..AudioIOLayout::const_default()
    }];
    const MIDI_INPUT: MidiConfig = MidiConfig::MidiCCs;
    const MIDI_OUTPUT: MidiConfig = MidiConfig::MidiCCs;
    const SAMPLE_ACCURATE_AUTOMATION: bool = false;

    type SysExMessage = ();
    type BackgroundTask = ();

    fn params(&self) -> Arc<dyn Params> {
        self.params.clone()
    }

    fn editor(&mut self, _async_executor: AsyncExecutor<Self>) -> Option<Box<dyn Editor>> {
        let link = self.start();
        editor::create(self.params.clone(), link)
    }

    /// A project saved before controller profiles has no "controller" in its state: it gets
    /// one that was chosen and is none, so it plays its MIDI as it did, whatever profile this
    /// instance had and whenever the host loads the state (before or after `initialize`, which
    /// nih-plug runs again after a state is loaded).
    ///
    /// Likewise one saved without "hostsync" gets it off, so its firmware keeps its own tempo.
    fn filter_state(state: &mut PluginState) {
        state.fields.entry("controller".into()).or_insert_with(|| map::Controller::before_profiles().to_json());
        state.params.entry("hostsync".into()).or_insert(nih_plug::wrapper::state::ParamValue::Bool(false));
    }

    fn initialize(&mut self, _layout: &AudioIOLayout, cfg: &BufferConfig, ctx: &mut impl InitContext<Self>) -> bool {
        let link = self.start();
        self.ratio = RATE / cfg.sample_rate as f64;
        // a host block's frames, and the lead chosen: room for a DMA half and the emulation's unevenness
        self.block = (cfg.max_buffer_size as f64 * self.ratio).ceil() as usize;
        self.lead_of = self.params.lead.value();
        self.lead = self.block + self.lead_of.frames();
        let _ = link.cmds.send(Cmd::Block(self.block));
        ctx.set_latency_samples((self.lead as f64 / self.ratio).round() as u32);
        link.boot();
        // the project's controller. One never chosen is a new project (a saved one always has
        // its "controller", see filter_state): it takes the last choice and keeps it.
        let profile = {
            let mut c = self.params.controller.lock().unwrap();
            if !c.chosen {
                if let Some(last) = map::last_choice() {
                    c.profile = last;
                }
                c.chosen = true;
            }
            c.profile.clone()
        };
        let _ = link.cmds.send(Cmd::Map(profile));
        true
    }

    fn reset(&mut self) {
        self.clock.reset();
    }

    fn process(&mut self, buffer: &mut Buffer, _aux: &mut AuxiliaryBuffers, ctx: &mut impl ProcessContext<Self>) -> ProcessStatus {
        // a new lead: the machine's thread reads the parameter itself; the host hears of the
        // latency here (through nih-plug a restart request, which the AU wrapper does not act on:
        // an AU host keeps the latency it was told until the plugin is loaded again)
        let want = self.params.lead.value();
        if want != self.lead_of {
            self.lead_of = want;
            self.lead = self.block + want.frames();
            ctx.set_latency_samples((self.lead as f64 / self.ratio).round() as u32);
        }
        let start = self.taken;
        let t = ctx.transport();
        let t_rate = t.sample_rate;
        let on = self.params.host_sync.value();
        let clock = self.clock.block(on, t.playing, t.tempo, t.pos_beats(), t.sample_rate as f64, buffer.samples());
        let mut clock = clock.as_slice().iter().copied().peekable();
        // a message `at` samples into the block, to the machine
        let (ratio, lead) = (self.ratio, self.lead as u64);
        let frame_of = |at: u32| start + (at as f64 * ratio) as u64 + lead;
        while let Some(ev) = ctx.next_event() {
            let at = ev.timing();
            // (the machine takes its messages in order: the clock's up to here go first)
            while let Some((t, b)) = clock.next_if(|c| c.0 <= at) {
                if let Some(m) = self.midi.as_mut() {
                    let _ = m.push(Midi { frame: frame_of(t), bytes: [b, 0, 0], len: 1 });
                }
            }
            let Some(MidiResult::Basic(b)) = ev.as_midi() else { continue };
            let len = midi_len(b[0]);
            if len == 0 {
                continue;
            }
            // (the machine's thread moves the channel when the message is due, with or without
            // a profile, so a profile switched on or off meanwhile routes it the new way)
            let frame = frame_of(at);
            if let Some(m) = self.midi.as_mut() {
                let _ = m.push(Midi { frame, bytes: b, len });
            }
        }
        for (t, b) in clock {
            if let Some(m) = self.midi.as_mut() {
                let _ = m.push(Midi { frame: frame_of(t), bytes: [b, 0, 0], len: 1 });
            }
        }
        // the panel's button lights, to the controller: what changed, and the lit ones again every
        // second (a controller that changed its pads' mode has forgotten them)
        self.lights_age += buffer.samples();
        let again = self.lights_age as f32 >= t_rate;
        if again {
            self.lights_age = 0;
        }
        if let Some(l) = &self.link {
            const LIT: u32 = 1 << 24;
            for (last, now) in self.lights.iter_mut().zip(&l.shared.lights) {
                let now = now.load(std::sync::atomic::Ordering::Relaxed);
                // (out, or bound to another control now: the old one goes dark)
                if *last & LIT != 0 && *last != now {
                    ctx.send_event(light_event(*last, true));
                }
                if now & LIT != 0 && (*last != now || again) {
                    ctx.send_event(light_event(now, false));
                }
                *last = now;
            }
        }
        let Some(rx) = self.audio.as_mut() else { return ProcessStatus::Normal };
        let out = buffer.as_slice();
        let n = out[0].len();
        let mut starved = 0u64;
        for i in 0..n {
            self.frac += self.ratio;
            while self.frac >= 1.0 {
                match rx.pop() {
                    Ok(f) => {
                        self.cur = self.next;
                        self.next = f;
                        self.taken += 1;
                        self.frac -= 1.0;
                    }
                    Err(_) => {
                        // the machine is behind: hold, and take the frame next time
                        self.frac = self.frac.min(1.0);
                        starved += 1;
                        break;
                    }
                }
            }
            let t = self.frac.min(1.0) as f32;
            for c in 0..2 {
                out[c][i] = self.cur[c] + (self.next[c] - self.cur[c]) * t;
            }
        }
        if starved > 0 {
            if let Some(l) = &self.link {
                if let Ok(mut v) = l.shared.view.try_lock() {
                    v.starved += starved;
                }
            }
        }
        ProcessStatus::KeepAlive
    }
}

impl ClapPlugin for Fm1 {
    const CLAP_ID: &'static str = "io.github.joakimeriksson.fm1-emu";
    const CLAP_DESCRIPTION: Option<&'static str> = Some("The M-VAVE FM-1 emulated: its community firmwares as an instrument");
    const CLAP_MANUAL_URL: Option<&'static str> = Some(Self::URL);
    const CLAP_SUPPORT_URL: Option<&'static str> = None;
    const CLAP_FEATURES: &'static [ClapFeature] = &[ClapFeature::Instrument, ClapFeature::Synthesizer, ClapFeature::Stereo];
}

nih_export_clap!(Fm1);

/// Bytes as base64 in the saved state (a package is ~600 KB).
mod b64 {
    use base64::Engine;
    use serde::{Deserialize, Deserializer, Serializer};
    use std::sync::Arc;

    pub fn serialize<S: Serializer>(v: &Arc<Vec<u8>>, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(v.as_slice()))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Arc<Vec<u8>>, D::Error> {
        let s = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD.decode(s).map(Arc::new).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v0_2_0_projects_keep_their_clock() {
        // v0.2.0 saved the clock as its index: 0, 1, 2 for 240, 320, 400
        assert_eq!([0, 1, 2].map(|i| Clock::from_index(i).mhz()), [240, 320, 400]);
        // the menu goes up the clocks, and each saves an id of its own
        assert!(Clock::ALL.windows(2).all(|w| w[0].mhz() < w[1].mhz()));
        let ids = Clock::ids().unwrap();
        assert!(Clock::ALL.iter().all(|c| ids[c.to_index()] == c.mhz().to_string()));
    }

    #[test]
    fn a_state_saved_without_host_sync_loads_with_it_off() {
        let load = |params: &str| {
            let json = format!(r#"{{"version":"0.0.0","params":{{{params}}},"fields":{{}}}}"#);
            let mut state: PluginState = serde_json::from_str(&json).unwrap();
            Fm1::filter_state(&mut state);
            serde_json::to_value(&state).unwrap()["params"]["hostsync"]["bool"].as_bool()
        };
        assert_eq!(load(""), Some(false));
        assert_eq!(load(r#""hostsync":{"bool":true}"#), Some(true), "a saved choice is kept");
    }

    #[test]
    fn leads_save_their_frames_and_the_menu_goes_up() {
        let ids = Lead::ids().unwrap();
        assert_eq!(Lead::ALL.len(), Lead::variants().len());
        assert!(Lead::ALL.iter().all(|l| ids[l.to_index()] == l.frames().to_string()));
        assert!(Lead::ALL.windows(2).all(|w| w[0].frames() < w[1].frames()));
        assert_eq!(Lead::Safe.frames(), 1024, "the lead the plugin had through 0.4.0");
        assert_eq!(Lead::ALL.map(Lead::name), ["6 ms", "12 ms", "23 ms"]);
    }
}
